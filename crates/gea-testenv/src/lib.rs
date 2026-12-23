//! How the tests start `git` and `gea`: through [`command`] or [`git`], always.
//!
//! Whoever runs the tests may have git's repository variables set: a git hook does, and so does
//! `git rebase --exec`. They outrank the directory a command runs in, so a test's `git init` in a
//! temporary directory would act on the repository being rebased instead. `gea` itself goes by
//! them, as git does, and the tests must not.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The variables that belong to one repository, as `git rev-parse --local-env-vars` lists them:
/// those that point git at it, and those that hand it that repository's settings.
pub const REPOSITORY_VARS: [&str; 15] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_CONFIG",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_PARAMETERS",
    "GIT_DIR",
    "GIT_GRAFT_FILE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PREFIX",
    "GIT_REPLACE_REF_BASE",
    "GIT_SHALLOW_FILE",
    "GIT_WORK_TREE",
];

/// `program`, without the variables that would point it at the repository of whoever runs the
/// tests.
pub fn command(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    for var in REPOSITORY_VARS {
        command.env_remove(var);
    }
    command
}

/// `git`, as [`command`] starts it.
pub fn git() -> Command {
    command("git")
}

/// Write `contents` to `path` as a program anyone may run, ready to be started at once.
///
/// Written by a child process, never by this one. Starting a program fails with "Text file
/// busy" (`ETXTBSY`) while any process holds it open for writing, and a process forked while
/// this one held it (another test's `git` or `gea`, under `cargo test`, which runs the tests as
/// threads of one process) keeps that until it starts its own program: one written here with
/// `std::fs::write` could be refused when the test ran it, now and then. No other process can
/// hold what the child wrote, as nothing forks from it.
///
/// # Panics
///
/// When the program cannot be written: `sh` failed, with what it said.
#[cfg(unix)]
pub fn write_program(path: impl AsRef<Path>, contents: impl AsRef<[u8]>) {
    use std::io::Write as _;
    use std::process::Stdio;
    let path = path.as_ref();
    let mut child = command("sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("sh runs");
    // A `sh` that stopped early closes the pipe: what it said, and its status, are the report.
    let handed = child.stdin.take().expect("its stdin").write_all(contents.as_ref());
    let out = child.wait_with_output().expect("sh ends");
    assert!(
        out.status.success() && handed.is_ok(),
        "could not write {} ({}, handing it over: {handed:?}): {}",
        path.display(),
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Run the calling test binary's tests whose names contain one of `filters` again, one at a
/// time, with the [`REPOSITORY_VARS`] that name a repository pointing at a throwaway one, and
/// those that hand git settings (`GIT_CONFIG_PARAMETERS`, `GIT_CONFIG_COUNT`) set to values git
/// stops at; every other one of them is removed. Check that the tests pass and leave that
/// repository as it was.
///
/// # Panics
///
/// When they fail, when any filter matches no test that ran, or when anything in the repository
/// changed.
pub fn assert_tests_leave_the_callers_repository_alone(filters: &[&str]) {
    rerun_against_a_throwaway_repository(filters, true);
}

/// [`assert_tests_leave_the_callers_repository_alone`], for unit tests that run gea's own git in
/// process rather than through [`git`]: only the variables that name the repository point at the
/// throwaway one, and every other one of [`REPOSITORY_VARS`] is removed, so no setting is handed
/// on. gea keeps the settings a `git -c` hands it
/// (`GIT_CONFIG_PARAMETERS`, `GIT_CONFIG_COUNT`) for a git it runs in another repository, as git
/// does for a submodule, so a setting git stops at would stop those tests for a reason that is
/// not theirs.
///
/// # Panics
///
/// As [`assert_tests_leave_the_callers_repository_alone`].
pub fn assert_tests_leave_the_callers_repository_location_alone(filters: &[&str]) {
    rerun_against_a_throwaway_repository(filters, false);
}

/// The two checks above: with `settings`, the variables that hand git settings are set as well,
/// to values git stops at.
fn rerun_against_a_throwaway_repository(filters: &[&str], settings: bool) {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let theirs = dir.path();
    let made = git().current_dir(theirs).args(["init", "-q", "."]).status().expect("git runs");
    assert!(made.success(), "could not make the throwaway repository");
    std::fs::write(theirs.join("kept"), "as it was").expect("write a file");
    let staged = git().current_dir(theirs).args(["add", "kept"]).status().expect("git runs");
    assert!(staged.success(), "could not fill the throwaway repository");
    let before = contents(theirs);

    let dot_git = theirs.join(".git");
    // Started through `command`, so of `REPOSITORY_VARS` only those set here reach it: the
    // check does not depend on what the environment of whoever runs it holds. One test at a
    // time, so the rerun adds no load to tests that run beside it.
    let mut again = command(std::env::current_exe().expect("this test binary"));
    again
        .args(filters)
        .args(["--test-threads=1", "--format=pretty", "--color=never"])
        .env("GIT_DIR", &dot_git)
        .env("GIT_COMMON_DIR", &dot_git)
        .env("GIT_WORK_TREE", theirs)
        .env("GIT_INDEX_FILE", dot_git.join("index"))
        .env("GIT_OBJECT_DIRECTORY", dot_git.join("objects"))
        .env("GIT_PREFIX", "sub/")
        .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", dot_git.join("objects"))
        .env("GIT_SHALLOW_FILE", dot_git.join("shallow"));
    if settings {
        again.env("GIT_CONFIG_PARAMETERS", "not quoted").env("GIT_CONFIG_COUNT", "not a number");
    }
    let out = again.output().expect("this test binary runs again");
    let said = String::from_utf8_lossy(&out.stdout);

    let after = contents(theirs);
    let changed: Vec<_> = before
        .keys()
        .chain(after.keys())
        .filter(|path| before.get(*path) != after.get(*path))
        .collect();
    assert!(changed.is_empty(), "the tests changed the caller's repository: {changed:?}\n{said}");
    assert!(out.status.success(), "{said}\n{}", String::from_utf8_lossy(&out.stderr));
    // Each filter on its own, so a test renamed away from its filter does not drop out of the
    // check unnoticed while another filter still matches something.
    let ran: Vec<&str> = said
        .lines()
        .filter_map(|line| line.strip_prefix("test ")?.strip_suffix(" ... ok"))
        .collect();
    let unmatched: Vec<&&str> =
        filters.iter().filter(|filter| !ran.iter().any(|name| name.contains(**filter))).collect();
    assert!(unmatched.is_empty(), "no test that ran is called like {unmatched:?}:\n{said}");
}

/// Every file and directory under `dir`, with what the files hold.
fn contents(dir: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut found = BTreeMap::new();
    let mut left = vec![dir.to_owned()];
    while let Some(dir) = left.pop() {
        for entry in std::fs::read_dir(&dir).expect("a readable directory") {
            let path = entry.expect("a readable entry").path();
            if path.is_dir() {
                left.push(path.clone());
                found.insert(path, None);
            } else {
                let held = std::fs::read(&path).expect("a readable file");
                found.insert(path, Some(held));
            }
        }
    }
    found
}
