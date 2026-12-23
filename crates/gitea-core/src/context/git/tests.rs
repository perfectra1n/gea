//! Unit tests for the git write surface. Everything here runs against [`FakeGit`]: no
//! repositories, no process spawns, no network.

use super::*;

fn lines(git: &FakeGit) -> Vec<String> {
    git.command_lines()
}

/// Unwrap the `GitFailed` an unsuccessful invocation must produce. Asserting on the variant's
/// own fields rather than on a rendered string is the point: the command, the exit status, and
/// git's stderr each have to survive individually.
fn git_failed(err: &crate::Error) -> (String, String, Option<i32>) {
    match err.kind() {
        ErrorKind::GitFailed { command, stderr, status } => {
            (command.clone(), stderr.clone(), *status)
        }
        other => panic!("expected ErrorKind::GitFailed, got {other:?}"),
    }
}

// ------------------------------------------------------------------------------------- clone

#[test]
fn a_clone_shows_progress_and_reports_where_it_landed() {
    let git = FakeGit::repo();
    let dir = git
        .clone_repo(&CloneSpec::new("https://forge/them/proj.git"))
        .expect("the fake clone succeeds");
    assert_eq!(dir, PathBuf::from("proj"));
    let action = git.action_starting_with(&["clone"]).expect("a clone ran");
    assert_eq!(action.line(), "clone https://forge/them/proj.git");
    // Bug this prevents: capturing `git clone`'s progress meter, which turns a visible
    // thirty-second download into an apparently hung command.
    assert_eq!(action.io, GitIo::Inherit);
}

#[test]
fn a_clone_into_a_named_directory_passes_it_to_git() {
    let git = FakeGit::repo();
    let dir = git
        .clone_repo(&CloneSpec::new("https://forge/them/proj.git").into_dir("elsewhere"))
        .expect("clone");
    assert_eq!(dir, PathBuf::from("elsewhere"));
    assert_eq!(lines(&git), ["clone https://forge/them/proj.git elsewhere"]);
}

/// The whole point of shelling out: a failing git is reported in git's own words, not
/// replaced by "clone failed".
#[test]
fn a_failed_clone_carries_gits_own_stderr() {
    let git = FakeGit::repo().with_response(GitOutput::failure(128, "fatal: repository not found"));
    let err = git.clone_repo(&CloneSpec::new("https://forge/them/proj.git")).unwrap_err();
    let (command, stderr, status) = git_failed(&err);
    assert_eq!(command, "git clone https://forge/them/proj.git");
    assert_eq!(stderr, "fatal: repository not found");
    assert_eq!(status, Some(128));
}

/// Bug this prevents: an error quoting a clone URL with an embedded token, which the user
/// then pastes into a public issue.
#[test]
fn a_failed_clone_never_prints_an_embedded_credential() {
    let secret = "gho_aVeryRealLookingToken";
    let url = format!("https://me:{secret}@forge/them/proj.git");
    let git = FakeGit::repo()
        .with_response(GitOutput::failure(128, format!("fatal: could not read from '{url}'")));
    let err = git.clone_repo(&CloneSpec::new(&url)).unwrap_err();
    let (command, stderr, _) = git_failed(&err);
    // Both halves are covered: the argv we passed and the stderr git handed back.
    assert!(!command.contains(secret), "the token leaked into the command: {command}");
    assert!(!stderr.contains(secret), "the token leaked into the stderr: {stderr}");
    assert!(command.contains("<redacted>@forge"), "{command}");
    assert!(stderr.contains("<redacted>@forge"), "{stderr}");
}

// ------------------------------------------------------------------------------------- fetch

#[test]
fn a_fetch_renders_force_and_every_refspec() {
    let git = FakeGit::repo();
    git.fetch(
        &FetchSpec::new("upstream")
            .with_refspec("refs/pull/7/head")
            .with_refspec("main:main")
            .forced(true),
    )
    .expect("fetch");
    assert_eq!(lines(&git), ["fetch --force upstream refs/pull/7/head main:main"]);
}

/// A best-effort fetch (after adding an `upstream` remote to a `--filter=blob:none` clone)
/// must not draw a progress meter and then fail silently behind it.
#[test]
fn a_quiet_fetch_is_captured_rather_than_inherited() {
    let git = FakeGit::repo();
    git.fetch(&FetchSpec::new("upstream").quiet()).expect("fetch");
    assert_eq!(git.actions()[0].io, GitIo::Capture);
}

// -------------------------------------------------------------------------------------- push

#[test]
fn an_ordinary_push_can_set_the_upstream() {
    let git = FakeGit::repo();
    git.push_or_fail(&PushSpec::new("origin").with_refspec("HEAD").setting_upstream(true))
        .expect("push");
    assert_eq!(lines(&git), ["push -u origin HEAD"]);
}

/// A refused push is *not* an error from [`GitCtx::push`]: the caller has to be able to relay
/// the server's reply, which arrives on the stderr of the very invocation that failed.
#[test]
fn push_hands_back_a_refusal_instead_of_swallowing_it() {
    let git = FakeGit::repo()
        .with_response(GitOutput::failure(1, "! [rejected] main -> main (non-fast-forward)"));
    let out = git.push(&PushSpec::new("origin").with_refspec("HEAD")).expect("git ran");
    assert!(!out.ok);
    assert!(out.stderr.contains("non-fast-forward"));
    // ...and the failing variant turns the same thing into an error that keeps the words.
    let git = FakeGit::repo().with_response(GitOutput::failure(1, "! [rejected] nope"));
    let err = git.push_or_fail(&PushSpec::new("origin").with_refspec("HEAD")).unwrap_err();
    assert_eq!(git_failed(&err).1, "! [rejected] nope");
}

// -------------------------------------------------------------------------------------- AGit

/// The feature `gh` structurally cannot match: a pull request with no branch and no fork,
/// created entirely by a push to `refs/for/<base>/<topic>`.
#[test]
fn an_agit_push_is_a_push_to_refs_for_base_topic() {
    let git = FakeGit::repo().with_response(
        GitOutput::success().with_stderr("remote: https://forge/them/proj/pulls/7\n"),
    );
    let push = AgitPush::new("origin", AgitRef::new("main", "fix-parser").unwrap())
        .with_title("Fix the parser")
        .with_body("Fixes #12");

    let outcome = git.push_agit(&push).expect("the push is accepted");
    assert_eq!(outcome.pull_index, Some(7));
    assert!(outcome.stderr.contains("pulls/7"), "the server's reply is handed back verbatim");
    assert_eq!(
        lines(&git),
        [
            "push origin HEAD:refs/for/main/fix-parser -o title=Fix the parser -o description=Fixes #12"
        ]
    );
    // Captured, not inherited: the pull request URL is *in* that stderr.
    assert_eq!(git.actions()[0].io, GitIo::Capture);
}

/// Rule 3: an AGit update must fast-forward, so an amended history needs a force push.
#[test]
fn an_amended_agit_push_is_forced() {
    let git = FakeGit::repo();
    let push =
        AgitPush::new("origin", AgitRef::new("main", "t").unwrap()).with_title("x").forced(true);
    git.push_agit(&push).expect("push");
    assert_eq!(lines(&git), ["push --force origin HEAD:refs/for/main/t -o title=x"]);
}

/// Rule 2: the same topic updates the same pull request, so the refspec must be stable
/// across runs. A topic that silently changed would open a second pull request.
#[test]
fn the_same_topic_produces_the_same_refspec() {
    let a = AgitPush::new("origin", AgitRef::new("main", "fix").unwrap()).refspec();
    let b = AgitPush::new("origin", AgitRef::new("main", "fix").unwrap()).refspec();
    assert_eq!(a, b);
    assert_ne!(a, AgitPush::new("origin", AgitRef::new("main", "fix2").unwrap()).refspec());
}

/// A refusal keeps git's own words *and* adds the one piece of advice the message lacks.
///
/// Asserted on the RENDERED error rather than on `to_string()`: a headline is contractually one
/// plain line, so the advice and git's words now live in the facts and the "what to do" block
/// where the three-part shape puts them. `to_string()` would see only the first line.
#[test]
fn a_refused_agit_push_explains_itself_without_discarding_the_server() {
    let git = FakeGit::repo().with_response(GitOutput::failure(
        1,
        "remote: Gitea: user does not have permission\n\
         ! [remote rejected] HEAD -> refs/for/main/t (non-fast-forward)",
    ));
    let push = AgitPush::new("origin", AgitRef::new("main", "t").unwrap()).with_title("x");
    let err = git.push_agit(&push).unwrap_err();

    // The classification is what decides which remedy the user is given, so pin it directly
    // rather than inferring it from the prose.
    let ErrorKind::AgitRefused { refspec, remedy, .. } = err.kind() else {
        panic!("expected AgitRefused, got {:?}", err.kind());
    };
    assert_eq!(refspec, "HEAD:refs/for/main/t");
    assert_eq!(*remedy, AgitRemedy::ForcePush);

    let message = crate::error::render::render(&err, crate::error::render::Color::Never);
    assert!(message.contains("HEAD:refs/for/main/t"), "{message}");
    assert!(message.contains("force"), "{message}");
    assert!(message.contains("user does not have permission"), "{message}");
}

/// Rule 1, enforced before a round trip: Gitea refuses `refs/for/<base>` with no topic and
/// its own error does not say why.
#[test]
fn an_agit_push_without_a_topic_cannot_be_constructed() {
    assert!(AgitRef::new("main", "").is_err());
    assert!(AgitRef::new("main", "\t \n").is_err());
}

// ---------------------------------------------------------------------------------- checkout

#[test]
fn checkout_covers_switching_detaching_and_creating() {
    let git = FakeGit::repo();
    git.checkout(&Checkout::Rev("main".into())).expect("switch");
    git.checkout(&Checkout::Detach("FETCH_HEAD".into())).expect("detach");
    git.checkout(&Checkout::new_branch("pr/7").from_point("FETCH_HEAD")).expect("create");
    assert_eq!(
        lines(&git),
        [
            "checkout --no-overwrite-ignore main --",
            "checkout --no-overwrite-ignore --detach FETCH_HEAD --",
            "checkout --no-overwrite-ignore -b pr/7 FETCH_HEAD --",
        ]
    );
}

/// The best-effort case: after a merge, switching away from the merged branch so it can be
/// deleted. Failing the whole command because a local checkout could not be switched would
/// report a failure for something that already succeeded on the server.
#[test]
fn try_checkout_reports_a_refusal_as_false() {
    let git = FakeGit::repo()
        .with_response(GitOutput::failure(1, "error: Your local changes would be overwritten"));
    assert!(!git.try_checkout(&Checkout::Rev("main".into())).expect("git ran"));
}

#[test]
fn branches_are_created_and_deleted() {
    let git = FakeGit::repo();
    git.create_branch("topic", Some("origin/main"), false).expect("create");
    git.create_branch("topic", None, true).expect("recreate");
    assert!(git.delete_branch("topic", true).expect("git ran"));
    assert_eq!(
        lines(&git),
        [
            "branch --end-of-options topic origin/main",
            "branch --force --end-of-options topic",
            "branch -D --end-of-options topic",
        ]
    );
}

/// git refuses `-d` on an unmerged branch, and that refusal is information rather than a
/// failure — the caller decides whether losing commits is acceptable.
#[test]
fn deleting_an_unmerged_branch_is_a_false_not_an_error() {
    let git = FakeGit::repo()
        .with_response(GitOutput::failure(1, "error: the branch 'topic' is not fully merged"));
    assert!(!git.delete_branch("topic", false).expect("git ran"));
}

// ------------------------------------------------------------------------------------ config

/// The key the resolver's step 4 reads: `remote.<name>.gea-resolved`, written by
/// `gea repo set-default`.
#[test]
fn the_resolved_key_round_trips_through_config() {
    let git = FakeGit::repo();
    git.config_set_local("remote.origin.gea-resolved", "base").expect("write");
    assert_eq!(git.config_get("remote.origin.gea-resolved").unwrap().as_deref(), Some("base"));
    assert_eq!(
        git.config_snapshot().get("remote.origin.gea-resolved").map(String::as_str),
        Some("base")
    );
    git.config_unset_local("remote.origin.gea-resolved").expect("unset");
    assert_eq!(git.config_get("remote.origin.gea-resolved").unwrap(), None);
}

/// Bug this prevents: `gea repo set-default --unset` failing the second time it is run,
/// because git exits 5 for a key that was not there.
#[test]
fn unsetting_an_absent_key_is_not_a_failure() {
    let git = FakeGit::repo();
    git.config_unset_local("remote.origin.gea-resolved").expect("idempotent unset");
}

#[test]
fn config_regexp_finds_the_resolved_keys() {
    let git = FakeGit::repo()
        .with_config("remote.origin.gea-resolved", "base")
        .with_config("remote.origin.url", "https://x/y/z")
        .with_config("branch.main.remote", "origin");
    let found = git.config_get_regexp(r"^remote\..*\.gea-resolved$").unwrap();
    assert_eq!(found, vec![("remote.origin.gea-resolved".to_owned(), "base".to_owned())]);
}

// ----------------------------------------------------------------------------------- remotes

#[test]
fn adding_and_renaming_a_remote_changes_what_resolution_sees() {
    let git = FakeGit::repo().with_remote("origin", "https://forge/me/fork.git");
    assert!(git.remote_exists("origin").unwrap());
    assert!(!git.remote_exists("upstream").unwrap());

    git.remote_add("upstream", "https://forge/them/proj.git").expect("add");
    assert!(git.remote_exists("upstream").unwrap());

    // `gea repo fork --remote` renames the remote that pointed at the source.
    git.remote_rename("origin", "old").expect("rename");
    assert!(git.remote_exists("old").unwrap());
    assert!(!git.remote_exists("origin").unwrap());
}

// ----------------------------------------------------------------------------- derived reads

#[test]
fn rev_exists_asks_git_to_verify_quietly() {
    let git = FakeGit::repo().with_rev("upstream/main");
    assert!(git.rev_exists("upstream/main").unwrap());
    assert!(!git.rev_exists("upstream/nope").unwrap());
    // `--quiet` as well as `--verify`: without it a missing revision is a line of noise on
    // the user's terminal.
    assert_eq!(git.actions()[0].line(), "rev-parse --verify --quiet upstream/main");
}

/// `pr checkout` uses this to refuse clobbering a local branch that has commits the pull
/// request does not.
#[test]
fn is_ancestor_answers_can_this_fast_forward() {
    let git = FakeGit::repo().with_ancestor("pr/7", "FETCH_HEAD");
    assert!(git.is_ancestor("pr/7", "FETCH_HEAD").unwrap());
    assert!(!git.is_ancestor("FETCH_HEAD", "pr/7").unwrap());
}

/// Bug this prevents: `repo sync -f` moving the branch over uncommitted work.
/// `-f` is about the branch's history; nobody types it meaning "and delete the file I am
/// editing".
#[test]
fn a_dirty_work_tree_is_visible_before_a_hard_reset() {
    let clean = FakeGit::repo();
    assert!(clean.is_clean().unwrap());

    let dirty = FakeGit::repo().with_status(" M src/main.rs\n?? notes.txt");
    assert!(!dirty.is_clean().unwrap());
    assert!(dirty.porcelain_status().unwrap().contains("src/main.rs"));
}

#[test]
fn merge_ff_only_reports_a_divergence_as_false() {
    assert!(FakeGit::repo().merge_ff_only("origin/main").unwrap());
    assert!(!FakeGit::repo().with_diverged_branch().merge_ff_only("origin/main").unwrap());
}

/// Bug this prevents: `--fill` reading commits newest-first, so a two-commit branch's
/// generated body lists them in the reverse of the order they will be applied in.
#[test]
fn commit_subjects_are_oldest_first() {
    let git = FakeGit::repo()
        .with_log("origin/main..HEAD", &[("first thing", ""), ("second thing", "with a body")]);
    assert_eq!(git.commit_subjects("origin/main..HEAD").unwrap(), ["first thing", "second thing"]);
    // The subjects alone, read from the records `--fill` chooses its message from, so the two
    // never count differently.
    assert!(git.actions()[0].line().contains("--pretty=format:%B%x00"));
    assert!(git.actions()[0].line().contains("--reverse"));
}

/// `--fill-verbose` reads every message, oldest first, each split like the first one.
#[test]
fn commit_messages_are_every_message_oldest_first() {
    let git = FakeGit::repo().with_log(
        "origin/main..HEAD",
        &[("add the thing", "why the thing\nis needed"), ("later commit", "")],
    );
    let messages = git.commit_messages("origin/main..HEAD").unwrap();
    let pairs: Vec<(&str, &str)> =
        messages.iter().map(|m| (m.subject.as_str(), m.body.as_str())).collect();
    assert_eq!(pairs, [("add the thing", "why the thing\nis needed"), ("later commit", "")]);
    assert!(git.commit_messages("nothing..HEAD").unwrap().is_empty());
}

/// A subject is the message's first paragraph, its lines joined by spaces, as git's `%s` reads
/// it; the body is what follows the first blank line.
#[test]
fn a_subject_is_the_whole_first_paragraph() {
    let git = FakeGit::repo().with_log("r", &[("line one\nline two", "the body")]);
    let first = git.commit_records("r").unwrap().into_iter().next().expect("a commit");
    assert_eq!(first.subject, "line one line two");
    assert_eq!(first.body, "the body");
    assert_eq!(git.commit_subjects("r").unwrap(), ["line one line two"]);
}

#[test]
fn an_empty_range_has_no_commits() {
    let git = FakeGit::repo().with_log("origin/main..HEAD", &[]);
    assert!(git.commit_records("origin/main..HEAD").unwrap().is_empty());
    assert!(git.commit_subjects("origin/main..HEAD").unwrap().is_empty());
}

// ----------------------------------------------------------------------- worktree, submodules

#[test]
fn a_worktree_is_added_detached_so_the_branch_stays_put() {
    let git = FakeGit::repo();
    git.worktree_add(Path::new("../review-42"), "pr/42", true).expect("worktree");
    assert_eq!(lines(&git), ["worktree add --detach --end-of-options ../review-42 pr/42"]);
}

#[test]
fn submodules_are_initialised_as_well_as_updated() {
    let git = FakeGit::repo();
    git.update_submodules().expect("submodules");
    assert_eq!(lines(&git), ["submodule update --init --recursive"]);
    // Progress goes to the terminal: a submodule update can take a long time.
    assert_eq!(git.actions()[0].io, GitIo::Inherit);
}

// ------------------------------------------------------------------------------------- errors

/// A git that fails silently still has to produce a message that says what ran.
#[test]
fn a_silent_failure_still_names_the_command_and_the_exit_code() {
    let git = FakeGit::repo().with_response(GitOutput::failure(129, String::new()));
    let err = git.checkout(&Checkout::Rev("main".into())).unwrap_err();
    let (command, stderr, status) = git_failed(&err);
    assert_eq!(command, "git checkout --no-overwrite-ignore main --");
    assert!(stderr.is_empty(), "{stderr}");
    assert_eq!(status, Some(129));
}

/// `GitCtx` must stay object-safe: `Runtime::git()` hands out a `&dyn GitCtx`, and a
/// non-object-safe method added here would break every call site in the binary.
#[test]
fn the_trait_is_object_safe() {
    let git = FakeGit::repo();
    let dynamic: &dyn GitCtx = &git;
    dynamic.checkout(&Checkout::Rev("main".into())).expect("checkout through a trait object");
    assert_eq!(lines(&git), ["checkout --no-overwrite-ignore main --"]);
}

/// Untracked files do not make the tree dirty for a checkout or a fast-forward.
#[test]
fn tracked_clean_ignores_untracked_files() {
    assert!(FakeGit::repo().with_status("?? notes.txt\n").tracked_clean().unwrap());
    assert!(!FakeGit::repo().with_status(" M f.rs\n?? notes.txt\n").tracked_clean().unwrap());
}

/// `pr clean` and `pr list --local` read every local branch with its tip and upstream remote.
#[test]
fn local_branches_lists_name_tip_and_remote() {
    let git = FakeGit::repo()
        .with_local_branch("main", "aaa", Some("origin"))
        .with_local_branch("topic", "bbb", None)
        .with_tracking_branch("stable", "ccc", "origin", "release/1");
    let branches = git.local_branches().unwrap();
    assert_eq!(branches.len(), 3);
    assert_eq!(branches[0].remote.as_deref(), Some("origin"));
    assert_eq!(branches[0].upstream.as_deref(), Some("main"));
    assert_eq!(branches[2].upstream.as_deref(), Some("release/1"));
    assert_eq!((branches[1].name.as_str(), branches[1].tip.as_str()), ("topic", "bbb"));
    assert_eq!(branches[1].remote, None);
    assert!(git.actions()[0].line().starts_with("for-each-ref --format="));
}

/// The upstream comes from `branch.<name>.remote` and `branch.<name>.merge`, not from a
/// remote-tracking ref: a single-branch clone (or any narrowed fetch refspec) has no
/// `refs/remotes/origin/feature` for `review`, and the branch still tracks `feature`. Whatever
/// the remote is called (`team/origin`), and for a branch tracking a local one (remote `.`).
#[test]
fn local_branches_read_the_upstream_from_branch_config() {
    let refs = "main\0aaa\nreview\0bbb\nstable\0ccc\nteam\0ddd\nrelease.1.x\0eee\nsolo\0fff\n";
    let config: Vec<(String, String)> = [
        ("branch.main.remote", "origin"),
        ("branch.main.merge", "refs/heads/main"),
        ("branch.review.remote", "origin"),
        ("branch.review.merge", "refs/heads/feature"),
        ("branch.stable.remote", "."),
        ("branch.stable.merge", "refs/heads/main"),
        ("branch.team.remote", "team/origin"),
        ("branch.team.merge", "refs/heads/release/1"),
        ("branch.release.1.x.remote", "origin"),
        ("branch.release.1.x.merge", "refs/heads/release.1.x"),
        ("branch.solo.description", "no upstream"),
    ]
    .iter()
    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
    .collect();
    let got: Vec<(String, Option<String>, Option<String>)> =
        super::parse_local_branches(refs, &config)
            .into_iter()
            .map(|b| (b.name, b.remote, b.upstream))
            .collect();
    let some = |s: &str| Some(s.to_owned());
    assert_eq!(
        got,
        [
            ("main".to_owned(), some("origin"), some("main")),
            ("review".to_owned(), some("origin"), some("feature")),
            ("stable".to_owned(), some("."), some("main")),
            ("team".to_owned(), some("team/origin"), some("release/1")),
            ("release.1.x".to_owned(), some("origin"), some("release.1.x")),
            ("solo".to_owned(), None, None),
        ]
    );
}

/// `local_branches` reads the refs and the branch configuration, and needs no network.
#[test]
fn local_branches_read_refs_and_branch_config_only() {
    let git = FakeGit::repo().with_tracking_branch("review", "bbb", "origin", "feature");
    let branches = git.local_branches().unwrap();
    assert_eq!(branches[0].upstream.as_deref(), Some("feature"));
    let lines = git.command_lines();
    assert!(
        lines.iter().all(|l| !l.starts_with("fetch") && !l.starts_with("ls-remote")),
        "{lines:?}"
    );
}

/// git's refusal to overwrite untracked or ignored files is read back as the paths it names;
/// any other failure, a divergence included, is not.
#[test]
fn files_in_the_way_reads_gits_refusal() {
    let said = "error: The following untracked working tree files would be overwritten by \
                checkout:\n\tconfig/local.toml\n\tdir\nPlease move or remove them before you \
                switch branches.\nAborting\n";
    assert_eq!(files_in_the_way(said).unwrap(), ["config/local.toml", "dir"]);
    assert!(files_in_the_way("fatal: Not possible to fast-forward, aborting.").is_none());
    // Refused for local changes as well: not only files in the way, so git's own error stands
    // rather than an advice that moving the files aside would be enough.
    let both = "error: Your local changes to the following files would be overwritten by \
                checkout:\n\tsrc/lib.rs\nPlease commit your changes or stash them before you \
                switch branches.\nerror: The following untracked working tree files would be \
                overwritten by checkout:\n\tconfig/local.toml\nPlease move or remove them before \
                you switch branches.\nAborting\n";
    assert!(files_in_the_way(both).is_none(), "local changes are in the refusal too");
    // Files git would *remove* (a tracked directory where an untracked file sits) are their own
    // refusal, not ones it would overwrite.
    let removed = "error: The following untracked working tree files would be removed by \
                   checkout:\n\told/file\nPlease move or remove them before you switch \
                   branches.\nAborting\n";
    assert!(files_in_the_way(removed).is_none(), "not overwritten");
    assert_eq!(files_git_would_remove(removed).unwrap(), ["old/file"]);
    assert!(files_git_would_remove(said).is_none());
    // A directory holding untracked files that would become a file: named by the directory.
    let emptied = "error: Updating the following directories would lose untracked files in \
                   them:\n\ta\n\nAborting\n";
    assert_eq!(dirs_git_would_empty(emptied).unwrap(), ["a"]);
    assert!(dirs_git_would_empty(removed).is_none() && files_git_would_remove(emptied).is_none());
    // Bug this prevents: a fast-forward refused so taken for a divergence (`Ok(false)`), and
    // the files never named. It is the refusal, as the other two kinds are.
    let git = FakeGit::repo().with_emptied_in_the_way(&["a"]);
    let e = git.merge_ff_only("origin/main").expect_err("in the way, not diverged");
    assert_eq!(emptied_in_the_way(&e).unwrap(), ["a"]);

    let git = FakeGit::repo().with_in_the_way(&["local.toml"]);
    let e = git.merge_ff_only("origin/main").expect_err("not a divergence");
    assert_eq!(in_the_way(&e).unwrap(), ["local.toml"]);
    let e = git.checkout(&Checkout::Rev("main".into())).expect_err("refused");
    assert_eq!(in_the_way(&e).unwrap(), ["local.toml"]);
}

/// A path from git is joined to the absolute directory it is relative to lexically, `.` and `..`
/// folded, and never canonicalized (which on Windows answers a `\\?\\` path git misreads).
#[test]
fn a_path_from_git_is_joined_lexically() {
    use std::path::Path;
    assert_eq!(super::lexical_join(Path::new("/r"), ".git"), Path::new("/r/.git"));
    assert_eq!(super::lexical_join(Path::new("/r/sub"), "../.git"), Path::new("/r/.git"));
    assert_eq!(super::lexical_join(Path::new("/r"), "./.git/"), Path::new("/r/.git"));
    assert_eq!(super::lexical_join(Path::new("/r/wt"), "/main/.git"), Path::new("/main/.git"));
}

/// Bug this prevents: every branch, merge, merge-base and worktree command failing on git
/// before 2.24, which rejects `--end-of-options` as an unknown option. It is passed only where
/// git takes it; below that, the names are kept from git's options by refusing one that
/// starts with `-` alone.
#[test]
fn end_of_options_is_passed_only_to_a_git_that_takes_it() {
    let run = |git: &FakeGit| {
        git.is_ancestor("a", "b").unwrap();
        git.create_branch("x", Some("a"), false).unwrap();
        git.delete_branch("x", true).unwrap();
        git.merge_ff_only("a").unwrap();
        git.worktree_add(std::path::Path::new("../wt"), "a", true).unwrap();
        git.command_lines()
    };
    let current = run(&FakeGit::repo());
    assert!(current.iter().all(|l| l.contains("--end-of-options")), "{current:?}");
    let old = run(&FakeGit::repo().with_version("git version 2.20.1"));
    assert!(old.iter().all(|l| !l.contains("--end-of-options")), "{old:?}");
    assert!(FakeGit::repo().with_version("git version 2.20.1").is_ancestor("-x", "b").is_err());
}

/// Bug this prevents: the common git directory read from the git directory's `commondir` file
/// alone, so one the environment names (`GIT_COMMON_DIR`, beside `GIT_DIR`) was missed, and a
/// backport's worktree was made under the per-worktree directory. git itself is asked.
#[test]
fn the_common_git_dir_honours_the_environment() {
    let scratch = tempfile::tempdir().unwrap();
    let main = scratch.path().join("m");
    let init = gea_testenv::git()
        .args(["init", "-q", "-b", "main"])
        .arg(&main)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .status()
        .unwrap();
    assert!(init.success());
    let own = scratch.path().join("own");
    let work = scratch.path().join("work");
    std::fs::create_dir_all(&own).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(own.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let git = super::GitCli::new()
        .with_inherited_env("GIT_DIR", &own)
        .with_inherited_env("GIT_COMMON_DIR", main.join(".git"))
        .with_inherited_env("GIT_WORK_TREE", &work);
    let canonical = |p: &std::path::Path| p.canonicalize().unwrap();
    assert_eq!(canonical(&git.common_git_dir().unwrap()), canonical(&main.join(".git")));
}

/// A git older than 2.31, which cannot answer `rev-parse --path-format=absolute`: the rest is
/// the real git `inner` runs.
struct OldGit(super::GitCli, bool);

impl GitCtx for OldGit {
    fn exec(&self, argv: &[std::ffi::OsString], io: GitIo) -> crate::Result<GitOutput> {
        if argv.iter().any(|a| a == "--path-format=absolute") {
            return Ok(GitOutput::success().with_stdout("--path-format=absolute\n.git\n"));
        }
        // With `.1`, a git directory that cannot be read: what is not asked cannot fail.
        if self.1 && argv.iter().any(|a| a == "--absolute-git-dir") {
            return Ok(GitOutput::failure(128, "fatal: not a git repository"));
        }
        self.0.exec(argv, io)
    }
    fn git_dir(&self) -> crate::Result<Option<PathBuf>> {
        self.0.git_dir()
    }
    fn remotes(&self) -> crate::Result<Vec<Remote>> {
        self.0.remotes()
    }
    fn config_get(&self, key: &str) -> crate::Result<Option<String>> {
        self.0.config_get(key)
    }
    fn config_get_regexp(&self, pattern: &str) -> crate::Result<Vec<(String, String)>> {
        self.0.config_get_regexp(pattern)
    }
    fn config_set_local(&self, key: &str, value: &str) -> crate::Result<()> {
        self.0.config_set_local(key, value)
    }
    fn config_unset_local(&self, key: &str) -> crate::Result<()> {
        self.0.config_unset_local(key)
    }
    fn current_branch(&self) -> crate::Result<Option<String>> {
        self.0.current_branch()
    }
    fn remote_head(&self, remote: &str) -> crate::Result<Option<String>> {
        self.0.remote_head(remote)
    }
    fn named_common_dir(&self) -> Option<PathBuf> {
        self.0.named_common_dir()
    }
}

/// Bug this prevents: on a git older than 2.31, the common git directory taken from gea's own
/// `GIT_COMMON_DIR`, whether or not the git asked was given it (one run in a directory of gea's
/// choosing is not), and a relative one joined to gea's directory rather than git's. Only what
/// git is given counts.
#[test]
fn an_older_git_honours_only_the_common_dir_it_is_given() {
    let scratch = tempfile::tempdir().unwrap();
    let main = scratch.path().join("m");
    let init = gea_testenv::git()
        .args(["init", "-q", "-b", "main"])
        .arg(&main)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .status()
        .unwrap();
    assert!(init.success());
    let own = scratch.path().join("own");
    let work = scratch.path().join("work");
    std::fs::create_dir_all(&own).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(own.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let canonical = |p: &std::path::Path| p.canonicalize().unwrap();
    // Given to git (no directory of gea's choosing): honoured.
    let given = super::GitCli::new()
        .with_inherited_env("GIT_DIR", &own)
        .with_inherited_env("GIT_COMMON_DIR", main.join(".git"))
        .with_inherited_env("GIT_WORK_TREE", &work);
    // Bug this prevents: the git directory read first, and its failure the answer, though the
    // one named answers without it.
    assert_eq!(
        canonical(&OldGit(given, true).common_git_dir().unwrap()),
        canonical(&main.join(".git"))
    );
    // Run in a directory, git is not given it: the directory's own repository.
    let elsewhere = super::GitCli::in_dir(&main).with_inherited_env("GIT_COMMON_DIR", &own);
    assert_eq!(super::GitCli::in_dir(&main).named_common_dir(), None);
    // A relative one is git's from where it starts, gea's own directory (checked with git: a
    // `GIT_COMMON_DIR=../m/.git` started in `sub/` is `sub/../m/.git`).
    let relative = super::GitCli::new().with_inherited_env("GIT_COMMON_DIR", "rel/.git");
    assert_eq!(
        relative.named_common_dir(),
        Some(std::env::current_dir().unwrap().join("rel/.git"))
    );
    assert_eq!(elsewhere.named_common_dir(), None);
    assert_eq!(
        canonical(&OldGit(elsewhere, false).common_git_dir().unwrap()),
        canonical(&main.join(".git"))
    );
}

/// Bug this prevents: every failure of a network git command taken for an unreachable remote
/// (and gone past with a warning), an authentication refusal included. Only what says the
/// remote could not be reached, or that no credentials could be had, counts.
#[test]
fn a_remote_that_could_not_be_reached_is_told_from_one_that_refused() {
    let failed = |stderr: &str| {
        Error::new(ErrorKind::GitFailed {
            command: "git ls-remote".into(),
            stderr: stderr.into(),
            status: Some(128),
        })
    };
    for unreachable in [
        "fatal: unable to access 'https://h/o/r.git/': Could not resolve host: h",
        "fatal: unable to access 'https://h/o/r.git/': Failed to connect to h port 443: Connection refused",
        "fatal: unable to access 'https://h/o/r.git/': Connection timed out after 300000 milliseconds",
        "ssh: Could not resolve hostname h: Name or service not known\nfatal: Could not read from remote repository.",
        "ssh: connect to host h port 22: Connection refused\nfatal: Could not read from remote repository.",
        "fatal: could not read Username for 'https://h': terminal prompts disabled",
    ] {
        assert!(could_not_reach(&failed(unreachable)), "{unreachable}");
    }
    for refused in [
        "fatal: unable to access 'https://h/o/r.git/': The requested URL returned error: 403",
        "remote: Unauthorized\nfatal: Authentication failed for 'https://h/o/r.git/'",
        "git@h: Permission denied (publickey).\nfatal: Could not read from remote repository.",
        "fatal: 'nope' does not appear to be a git repository",
    ] {
        assert!(!could_not_reach(&failed(refused)), "{refused}");
    }
    assert!(!could_not_reach(&Error::new(ErrorKind::Cancelled)));
}
