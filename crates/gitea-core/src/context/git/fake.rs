//! Canned git state for tests.
//!
//! Every test in this crate that touches git uses this: no temporary repositories, no
//! `git init`, no process spawns, so the suite runs in microseconds and cannot be affected by
//! the developer's global gitconfig — or by whether `git` is installed at all.
//!
//! The fake does **not** reimplement git. It answers the reads from canned state and records
//! the writes as the argv they would have produced. That is deliberate: the thing worth
//! testing about `push_agit` is that it produces
//! `push --force origin HEAD:refs/for/main/topic -o title=…`, and a fake that simulated a
//! receive-pack would be testing itself.
//!
//! Because the derived reads go through [`GitCtx::exec`] like everything else, the fake
//! recognises them **by their exact argv**. If a provided method's argv changes, the fake
//! stops recognising it and the test fails — which is the coupling we want, not an accident.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsString;
use std::path::PathBuf;

use crate::error::Result;

use super::spec::{CommitMessage, GitIo, GitOutput};
use super::{GitCtx, LocalBranch, Remote};

/// One recorded `git` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitAction {
    pub argv: Vec<String>,
    pub io: GitIo,
}

impl GitAction {
    /// The argv as one space-separated line, for a readable assertion.
    pub fn line(&self) -> String {
        self.argv.join(" ")
    }

    /// Whether this invocation starts with `prefix`.
    pub fn starts_with(&self, prefix: &[&str]) -> bool {
        self.argv.len() >= prefix.len() && self.argv.iter().zip(prefix).all(|(a, b)| a == b)
    }
}

/// A programmable [`GitCtx`].
#[derive(Debug, Default)]
pub struct FakeGit {
    git_dir: Option<PathBuf>,
    remotes: RefCell<Vec<Remote>>,
    config: RefCell<BTreeMap<String, String>>,
    branch: Option<String>,
    /// What `git rev-parse --show-prefix` prints in a repository.
    prefix: String,
    remote_heads: BTreeMap<String, String>,
    /// What `git ls-remote <remote> <ref>` advertises, by ref: one id per call, in order, the
    /// last repeated — so a test can stage a ref that moves between two calls.
    advertised: RefCell<BTreeMap<String, VecDeque<String>>>,

    // ---- canned answers for the derived reads
    revs: BTreeSet<String>,
    ancestors: BTreeSet<(String, String)>,
    status: String,
    log: BTreeMap<String, Vec<CommitMessage>>,
    ff_only_succeeds: bool,
    /// Remotes (names or URLs) `ls-remote` cannot reach.
    unreachable: Vec<String>,
    /// Remotes (names or URLs) whose `ls-remote` is refused, as an authentication failure is.
    refusing: Vec<String>,
    /// Whether `git status` fails (an index git cannot read).
    status_fails: bool,
    /// `git status --porcelain -z` interrupted (Ctrl-C) rather than failed.
    status_cancelled: bool,
    /// Other refs than branches, by full name, and the ids they point at.
    refs: BTreeMap<String, String>,
    /// A config key (its ending) whose write git refuses, for a test of what a failed write does.
    refused_config: Option<String>,
    /// Whether `git_dir` fails, as git refusing an unsafe directory does.
    git_dir_fails: bool,
    /// What `commits_only_in` finds for a revision, as `<id> <subject>` lines.
    only_in: BTreeMap<String, Vec<String>>,
    branches: RefCell<Vec<LocalBranch>>,
    /// Untracked or ignored files `checkout` and `merge --ff-only` refuse to overwrite.
    in_the_way: Vec<String>,
    /// Untracked files `merge --ff-only` refuses to remove.
    removed_in_the_way: Vec<String>,
    /// Directories `merge --ff-only` and checkout refuse to replace over the files in them.
    emptied_in_the_way: Vec<String>,
    /// Branches checked out in other worktrees, for `git worktree list --porcelain`.
    worktree_branches: Vec<String>,

    // ---- what an unrecognised invocation returns
    responses: RefCell<VecDeque<GitOutput>>,

    /// What `git version` says; `None` is a current git.
    version: Option<String>,

    actions: RefCell<Vec<GitAction>>,
}

impl FakeGit {
    /// A directory that is not a git repository.
    pub fn not_a_repo() -> Self {
        Self::default()
    }

    /// A repository with no remotes.
    pub fn repo() -> Self {
        Self {
            git_dir: Some(PathBuf::from(".git")),
            // A fast-forward works unless a test says otherwise; the interesting case is the
            // divergence, and it should have to be asked for.
            ff_only_succeeds: true,
            ..Self::default()
        }
    }

    /// What `git version` answers, e.g. `git version 2.28.0`, for code that adapts to an older
    /// git. The answer is not recorded as an action: asking is not something a command does.
    #[must_use]
    pub fn with_version(mut self, line: &str) -> Self {
        self.version = Some(line.to_owned());
        self
    }

    /// Adds a remote whose fetch and push URLs are the same, which is the usual case.
    #[must_use]
    pub fn with_remote(self, name: &str, url: &str) -> Self {
        self.remotes.borrow_mut().push(Remote {
            name: name.to_owned(),
            fetch: Some(url.to_owned()),
            push: Some(url.to_owned()),
            push_urls: vec![url.to_owned()],
        });
        self
    }

    /// Adds a remote with distinct fetch and push URLs, as `pushInsteadOf` or an explicit
    /// `pushurl` produces.
    #[must_use]
    pub fn with_split_remote(self, name: &str, fetch: &str, push: &str) -> Self {
        self.remotes.borrow_mut().push(Remote {
            name: name.to_owned(),
            fetch: Some(fetch.to_owned()),
            push: Some(push.to_owned()),
            push_urls: vec![push.to_owned()],
        });
        self
    }

    /// Adds a remote that pushes to every one of `pushes` (`pushurl` set more than once).
    #[must_use]
    pub fn with_push_urls(self, name: &str, fetch: &str, pushes: &[&str]) -> Self {
        self.remotes.borrow_mut().push(Remote {
            name: name.to_owned(),
            fetch: Some(fetch.to_owned()),
            push: pushes.first().map(|p| (*p).to_owned()),
            push_urls: pushes.iter().map(|p| (*p).to_owned()).collect(),
        });
        self
    }

    #[must_use]
    pub fn with_config(self, key: &str, value: &str) -> Self {
        self.config.borrow_mut().insert(key.to_owned(), value.to_owned());
        self
    }

    /// Where the working directory is in the work tree, as `git rev-parse --show-prefix`
    /// prints it (`docs/`); a repository's root, the empty prefix, unless a test says otherwise.
    #[must_use]
    pub fn with_prefix(mut self, prefix: &str) -> Self {
        self.prefix = prefix.to_owned();
        self
    }

    #[must_use]
    pub fn with_branch(mut self, name: &str) -> Self {
        self.branch = Some(name.to_owned());
        self
    }

    #[must_use]
    pub fn with_remote_head(mut self, remote: &str, branch: &str) -> Self {
        self.remote_heads.insert(remote.to_owned(), branch.to_owned());
        self
    }

    /// A revision that resolves — `git rev-parse --verify` will succeed for it.
    #[must_use]
    pub fn with_rev(mut self, rev: &str) -> Self {
        self.revs.insert(rev.to_owned());
        self
    }

    /// The remote advertises `refname` at `id` (`git ls-remote`). Called again for the same
    /// ref, the next `ls-remote` answers with the next id: a ref force-pushed in between.
    #[must_use]
    pub fn with_advertised(self, refname: &str, id: &str) -> Self {
        self.advertised
            .borrow_mut()
            .entry(refname.to_owned())
            .or_default()
            .push_back(id.to_owned());
        self
    }

    /// `ancestor` is reachable from `descendant`, so a fast-forward between them is possible.
    #[must_use]
    pub fn with_ancestor(mut self, ancestor: &str, descendant: &str) -> Self {
        self.ancestors.insert((ancestor.to_owned(), descendant.to_owned()));
        self
    }

    /// What `git status --porcelain` says. Non-empty means a dirty work tree.
    #[must_use]
    pub fn with_status(mut self, porcelain: &str) -> Self {
        self.status = porcelain.to_owned();
        self
    }

    /// The commits in a revision range, oldest first.
    #[must_use]
    pub fn with_log(mut self, range: &str, commits: &[(&str, &str)]) -> Self {
        self.log.insert(
            range.to_owned(),
            commits
                .iter()
                .map(|(s, b)| CommitMessage { subject: (*s).to_owned(), body: (*b).to_owned() })
                .collect(),
        );
        self
    }

    /// A local branch at `tip`, tracking `remote` if given, for `git for-each-ref refs/heads`.
    /// `git branch -D` removes it again.
    #[must_use]
    pub fn with_local_branch(self, name: &str, tip: &str, remote: Option<&str>) -> Self {
        match remote {
            Some(remote) => self.with_tracking_branch(name, tip, remote, name),
            None => {
                self.branches.borrow_mut().push(LocalBranch {
                    name: name.to_owned(),
                    tip: tip.to_owned(),
                    remote: None,
                    upstream: None,
                });
                self
            }
        }
    }

    /// A local branch at `tip` that tracks `remote`'s branch `upstream`, under another name.
    #[must_use]
    pub fn with_tracking_branch(self, name: &str, tip: &str, remote: &str, upstream: &str) -> Self {
        self.branches.borrow_mut().push(LocalBranch {
            name: name.to_owned(),
            tip: tip.to_owned(),
            remote: Some(remote.to_owned()),
            upstream: Some(upstream.to_owned()),
        });
        // Where `local_branches` reads the tracking from, as `git branch -u` writes it.
        self.with_config(&format!("branch.{name}.remote"), remote)
            .with_config(&format!("branch.{name}.merge"), &format!("refs/heads/{upstream}"))
    }

    /// Files in the way of the next `checkout` or `merge --ff-only`, which git refuses to
    /// overwrite (with `--no-overwrite-ignore`, ignored ones too), naming them.
    #[must_use]
    pub fn with_in_the_way(mut self, paths: &[&str]) -> Self {
        self.in_the_way.extend(paths.iter().map(|p| (*p).to_owned()));
        self
    }

    /// Untracked files the next `merge --ff-only` or checkout would remove, which git refuses
    /// to do, naming them (a file deleted from the index but kept on disk, that the target deletes).
    #[must_use]
    pub fn with_removed_in_the_way(mut self, paths: &[&str]) -> Self {
        self.removed_in_the_way.extend(paths.iter().map(|p| (*p).to_owned()));
        self
    }

    /// Directories the next `merge --ff-only` or checkout would replace with a file, which git
    /// refuses to do over the files in them, naming only the directory.
    #[must_use]
    pub fn with_emptied_in_the_way(mut self, dirs: &[&str]) -> Self {
        self.emptied_in_the_way.extend(dirs.iter().map(|d| (*d).to_owned()));
        self
    }

    /// A branch checked out in another worktree of the clone.
    #[must_use]
    pub fn with_worktree_branch(mut self, branch: &str) -> Self {
        self.worktree_branches.push(branch.to_owned());
        self
    }

    /// git's refusal over [`FakeGit::with_in_the_way`]'s files and
    /// [`FakeGit::with_removed_in_the_way`]'s, as `what` says it: each kind under its own line,
    /// both at once when there are both, as git does.
    fn refused(&self, what: &str) -> GitOutput {
        let section = |paths: &[String], does: &str| {
            if paths.is_empty() {
                return String::new();
            }
            let listed: String = paths.iter().map(|p| format!("\t{p}\n")).collect();
            format!(
                "error: The following untracked working tree files would be {does} by \
                 {what}:\n{listed}Please move or remove them before you {what}.\n"
            )
        };
        let emptied = if self.emptied_in_the_way.is_empty() {
            String::new()
        } else {
            let listed: String =
                self.emptied_in_the_way.iter().map(|d| format!("\t{d}\n")).collect();
            format!(
                "error: Updating the following directories would lose untracked files in them:\n{listed}\n"
            )
        };
        let said = section(&self.in_the_way, "overwritten")
            + &section(&self.removed_in_the_way, "removed")
            + &emptied;
        GitOutput::failure(1, format!("{said}Aborting"))
    }

    /// The commits reachable from `rev` that nothing excluded holds, as `<id> <subject>` lines:
    /// what [`GitCtx::commits_only_in`] finds for it, whatever it excludes.
    #[must_use]
    pub fn with_commits_only_in(mut self, rev: &str, lines: &[&str]) -> Self {
        self.only_in.insert(rev.to_owned(), lines.iter().map(|l| (*l).to_owned()).collect());
        self
    }

    /// Make `ls-remote` of `remote` (a name or a URL) fail, as an unreachable one does.
    #[must_use]
    pub fn with_unreachable(mut self, remote: &str) -> Self {
        self.unreachable.push(remote.to_owned());
        self
    }

    /// Make `ls-remote` of `remote` (a name or a URL) fail as one that refuses the credentials
    /// does (HTTP 403).
    #[must_use]
    pub fn with_refusing(mut self, remote: &str) -> Self {
        self.refusing.push(remote.to_owned());
        self
    }

    /// Make `git status --porcelain -z` interrupted, as Ctrl-C does: [`crate::ErrorKind::Cancelled`].
    #[must_use]
    pub fn with_cancelled_status(mut self) -> Self {
        self.status_cancelled = true;
        self
    }

    /// Make `git status --porcelain -z` fail, as it does over an index git cannot read.
    #[must_use]
    pub fn with_failing_status(mut self) -> Self {
        self.status_fails = true;
        self
    }

    /// A ref other than a branch (`refs/gea/pr/7`), at `id`, as `show-ref` reads it.
    #[must_use]
    pub fn with_ref(mut self, refname: &str, id: &str) -> Self {
        self.refs.insert(refname.to_owned(), id.to_owned());
        self
    }

    /// Make every `config --local` write of a key ending in `key` fail, as a locked config file
    /// does.
    #[must_use]
    pub fn with_refused_config(mut self, key: &str) -> Self {
        self.refused_config = Some(key.to_owned());
        self
    }

    /// Make finding the repository (`git_dir`) fail, as git refusing a directory owned by
    /// another user does.
    #[must_use]
    pub fn with_failing_git_dir(mut self) -> Self {
        self.git_dir_fails = true;
        self
    }

    /// Make `git merge --ff-only` refuse, as it does on a diverged branch.
    #[must_use]
    pub fn with_diverged_branch(mut self) -> Self {
        self.ff_only_succeeds = false;
        self
    }

    /// Queue what the next unrecognised invocation (a push, a clone, a checkout) returns.
    /// Queued in order; once the queue is empty, invocations succeed silently.
    #[must_use]
    pub fn with_response(self, out: GitOutput) -> Self {
        self.responses.borrow_mut().push_back(out);
        self
    }

    /// What `config_set_local` recorded, so a test can assert on what would have been
    /// written.
    pub fn config_snapshot(&self) -> BTreeMap<String, String> {
        self.config.borrow().clone()
    }

    /// Every `git` invocation, in order.
    pub fn actions(&self) -> Vec<GitAction> {
        self.actions.borrow().clone()
    }

    /// Every invocation rendered as a command line, for a readable assertion.
    pub fn command_lines(&self) -> Vec<String> {
        self.actions.borrow().iter().map(GitAction::line).collect()
    }

    /// The first invocation starting with `prefix`, if any.
    pub fn action_starting_with(&self, prefix: &[&str]) -> Option<GitAction> {
        self.actions.borrow().iter().find(|a| a.starts_with(prefix)).cloned()
    }
}

/// The full message git would print for `--pretty=format:%B`.
fn full_message(c: &CommitMessage) -> String {
    if c.body.is_empty() { c.subject.clone() } else { format!("{}\n\n{}", c.subject, c.body) }
}

/// The commit a checked-out branch with no tip of its own is at, as `show-ref` and `rev-parse
/// HEAD` answer for it.
const FAKE_HEAD: &str = "fakehead";

impl GitCtx for FakeGit {
    fn exec(&self, argv: &[OsString], io: GitIo) -> Result<GitOutput> {
        let args: Vec<String> = argv.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        if args == ["version"] {
            let line = self.version.clone().unwrap_or_else(|| "git version 2.99.0".to_owned());
            return Ok(GitOutput::success().with_stdout(line));
        }
        self.actions.borrow_mut().push(GitAction { argv: args.clone(), io });
        // A dry run prefixes every read with `--no-optional-locks` and `-c key=value` pairs; the
        // reads below are recognised the same with or without them.
        let mut start = 0;
        while let Some(word) = args.get(start) {
            match word.as_str() {
                "--no-optional-locks" => start += 1,
                "-c" => start += 2,
                _ => break,
            }
        }
        let as_str: Vec<&str> = args.iter().skip(start).map(String::as_str).collect();

        // The derived reads, recognised by the exact argv their provided method builds.
        match as_str.as_slice() {
            // A local branch's tip, as `with_local_branch` set it.
            ["show-ref", "--verify", "--hash", refname] => {
                let tip = refname
                    .strip_prefix("refs/heads/")
                    .and_then(|name| {
                        self.branches
                            .borrow()
                            .iter()
                            .find(|b| b.name == name)
                            .map(|b| b.tip.clone())
                    })
                    .or_else(|| self.refs.get(*refname).cloned())
                    // The checked-out branch, at HEAD.
                    .or_else(|| {
                        let current = self.branch.as_deref()?;
                        (refname.strip_prefix("refs/heads/") == Some(current))
                            .then(|| FAKE_HEAD.to_owned())
                    });
                return Ok(match tip {
                    Some(tip) => GitOutput::success().with_stdout(format!("{tip}\n")),
                    None => GitOutput::failure(1, format!("fatal: '{refname}' - not a valid ref")),
                });
            }
            // HEAD, on a branch, where `show-ref` puts that branch: a commit of its own.
            ["rev-parse", "--verify", "--quiet", "HEAD"]
                if self.branch.is_some() && !self.revs.contains("HEAD") =>
            {
                // Where `show-ref` looks: the branches, then the refs.
                let current = self.branch.as_deref().unwrap_or_default();
                let at = self
                    .branches
                    .borrow()
                    .iter()
                    .find(|b| b.name == current)
                    .map(|b| b.tip.clone())
                    .or_else(|| self.refs.get(&format!("refs/heads/{current}")).cloned())
                    .unwrap_or_else(|| FAKE_HEAD.to_owned());
                return Ok(GitOutput::success().with_stdout(format!("{at}\n")));
            }
            ["rev-parse", "--verify", "--quiet", rev] => {
                return Ok(ok_or_no(self.revs.contains(*rev)));
            }
            ["ls-remote", remote, _] if self.unreachable.iter().any(|u| u == remote) => {
                return Ok(GitOutput::failure(
                    128,
                    format!("fatal: unable to access '{remote}': Could not resolve host: fake"),
                ));
            }
            ["ls-remote", remote, _] if self.refusing.iter().any(|u| u == remote) => {
                return Ok(GitOutput::failure(
                    128,
                    format!(
                        "fatal: unable to access '{remote}': The requested URL returned error: 403"
                    ),
                ));
            }
            ["ls-remote", _remote, refname] => {
                let mut advertised = self.advertised.borrow_mut();
                let id = advertised.get_mut(*refname).and_then(|ids| {
                    if ids.len() > 1 { ids.pop_front() } else { ids.front().cloned() }
                });
                let line = id.map(|id| format!("{id}\t{refname}\n")).unwrap_or_default();
                return Ok(GitOutput::success().with_stdout(line));
            }
            ["merge-base", "--is-ancestor", "--end-of-options", a, b]
            | ["merge-base", "--is-ancestor", a, b] => {
                let pair = ((*a).to_owned(), (*b).to_owned());
                return Ok(ok_or_no(self.ancestors.contains(&pair)));
            }
            // A git directory no backport worktree has been made in yet.
            ["worktree", "list", "--porcelain"] => {
                let main = self
                    .branch
                    .iter()
                    .map(|b| format!("worktree /fake/repo\nbranch refs/heads/{b}\n\n"));
                let others = self
                    .worktree_branches
                    .iter()
                    .map(|b| format!("worktree /fake/{b}\nbranch refs/heads/{b}\n\n"));
                return Ok(GitOutput::success().with_stdout(main.chain(others).collect::<String>()));
            }
            ["rev-parse", "--show-toplevel"] => {
                return Ok(GitOutput::success().with_stdout("/fake/repo\n".to_owned()));
            }
            // A directory nothing is in: no `sequencer`, no `commondir` (a stopped pick is
            // `with_rev("CHERRY_PICK_HEAD")`).
            ["rev-parse", "--path-format=absolute", "--git-common-dir"] => {
                return Ok(GitOutput::success().with_stdout("/fake/repo/.git\n".to_owned()));
            }
            ["rev-parse", "--absolute-git-dir"] => {
                return Ok(GitOutput::success().with_stdout("/fake/repo/.git\n".to_owned()));
            }
            ["rev-parse", "--show-prefix"] => {
                return Ok(match self.git_dir {
                    Some(_) => GitOutput::success().with_stdout(format!("{}\n", self.prefix)),
                    None => GitOutput::failure(128, "fatal: not a git repository"),
                });
            }
            ["status", "--porcelain", "--untracked-files=normal"]
            | ["status", "--porcelain", "--untracked-files=all", "--ignore-submodules=none"] => {
                return Ok(GitOutput::success().with_stdout(self.status.clone()));
            }
            ["status", "--porcelain", "-z", "--untracked-files=no"] if self.status_cancelled => {
                return Err(crate::Error::new(crate::ErrorKind::Cancelled));
            }
            ["status", "--porcelain", "-z", "--untracked-files=no"] if self.status_fails => {
                return Ok(GitOutput::failure(128, "fatal: unable to read the index"));
            }
            ["status", "--porcelain", "-z", "--untracked-files=no"] => {
                let tracked: Vec<&str> =
                    self.status.lines().filter(|l| !l.starts_with("??")).collect();
                let ended: String = tracked.iter().map(|l| format!("{l}\0")).collect();
                return Ok(GitOutput::success().with_stdout(ended));
            }
            ["status", "--porcelain", "--untracked-files=no"] => {
                let tracked: Vec<&str> =
                    self.status.lines().filter(|l| !l.starts_with("??")).collect();
                return Ok(GitOutput::success().with_stdout(tracked.join("\n")));
            }
            // git checks a branch out in one worktree at a time.
            ["checkout", "--no-overwrite-ignore", rev, "--"]
                if self.worktree_branches.iter().any(|b| b == rev) =>
            {
                return Ok(GitOutput::failure(
                    128,
                    format!("fatal: '{rev}' is already used by worktree at '/fake/{rev}'"),
                ));
            }
            ["checkout", "--no-overwrite-ignore", ..]
                if !self.in_the_way.is_empty()
                    || !self.removed_in_the_way.is_empty()
                    || !self.emptied_in_the_way.is_empty() =>
            {
                return Ok(self.refused("checkout"));
            }
            // Where a push through a remote goes: its push URLs, as `with_*remote` set them.
            ["remote", "get-url", "--push", "--all", name] => {
                let remotes = self.remotes.borrow();
                return Ok(match remotes.iter().find(|r| r.name == *name) {
                    Some(r) => GitOutput::success().with_stdout(r.push_urls.join("\n")),
                    None => GitOutput::failure(2, format!("error: No such remote '{name}'")),
                });
            }
            // Where a fetch through a remote comes from.
            ["remote", "get-url", name] => {
                let remotes = self.remotes.borrow();
                return Ok(match remotes.iter().find(|r| r.name == *name) {
                    Some(r) => {
                        GitOutput::success().with_stdout(r.fetch.clone().unwrap_or_default())
                    }
                    None => GitOutput::failure(2, format!("error: No such remote '{name}'")),
                });
            }
            // No file git was told to look away from.
            ["ls-files", "-v", "-z"] => return Ok(GitOutput::success()),
            // No `pr checkout --detach` records (`refs/gea/pr/*`) nor tips `-f` set aside, and
            // forgetting one succeeds.
            ["for-each-ref", .., "refs/gea/pr" | "refs/gea/kept"] => {
                return Ok(GitOutput::success());
            }
            ["update-ref", "-d", refname, ..] if refname.starts_with("refs/gea/") => {
                return Ok(GitOutput::success());
            }
            ["for-each-ref", format, "refs/heads"] if format.starts_with("--format=") => {
                let lines: Vec<String> = self
                    .branches
                    .borrow()
                    .iter()
                    .map(|b| format!("{}\0{}", b.name, b.tip))
                    .collect();
                return Ok(GitOutput::success().with_stdout(lines.join("\n")));
            }
            ["branch", "-D" | "-d", "--end-of-options", name] | ["branch", "-D" | "-d", name] => {
                self.branches.borrow_mut().retain(|b| b.name != *name);
                return Ok(self
                    .responses
                    .borrow_mut()
                    .pop_front()
                    .unwrap_or_else(GitOutput::success));
            }
            ["merge", "--ff-only", "--no-overwrite-ignore", "--end-of-options", _]
            | ["merge", "--ff-only", "--no-overwrite-ignore", _] => {
                if !self.in_the_way.is_empty()
                    || !self.removed_in_the_way.is_empty()
                    || !self.emptied_in_the_way.is_empty()
                {
                    return Ok(self.refused("merge"));
                }
                return Ok(if self.ff_only_succeeds {
                    GitOutput::success()
                } else {
                    GitOutput::failure(1, "fatal: Not possible to fast-forward, aborting.")
                });
            }
            ["log", "--format=%H %s", rev, "--not", ..] => {
                let only = self.only_in.get(*rev).cloned().unwrap_or_default();
                return Ok(GitOutput::success().with_stdout(only.join("\n")));
            }
            ["log", "--reverse", "--no-merges", pretty, range, "--"] => {
                let commits = self.log.get(*range).cloned().unwrap_or_default();
                let rendered = if *pretty == "--pretty=format:%s" {
                    commits.iter().map(|c| c.subject.clone()).collect::<Vec<_>>().join("\n")
                } else {
                    // `%B%x00`: each message followed by a NUL.
                    commits.iter().map(full_message).collect::<Vec<_>>().join("\0")
                };
                return Ok(GitOutput::success().with_stdout(rendered));
            }
            // Kept in sync with the fake's own remote list, so a test can add a remote and
            // then resolve against it.
            ["remote", "add", name, url] => {
                self.remotes.borrow_mut().push(Remote {
                    name: (*name).to_owned(),
                    fetch: Some((*url).to_owned()),
                    push: Some((*url).to_owned()),
                    push_urls: vec![(*url).to_owned()],
                });
                return Ok(GitOutput::success());
            }
            ["remote", "rename", from, to] => {
                let mut remotes = self.remotes.borrow_mut();
                match remotes.iter_mut().find(|r| r.name == *from) {
                    Some(r) => r.name = (*to).to_owned(),
                    None => {
                        return Ok(GitOutput::failure(
                            128,
                            format!("error: No such remote: '{from}'"),
                        ));
                    }
                }
                return Ok(GitOutput::success());
            }
            _ => {}
        }

        Ok(self.responses.borrow_mut().pop_front().unwrap_or_else(GitOutput::success))
    }

    fn git_dir(&self) -> Result<Option<PathBuf>> {
        if self.git_dir_fails {
            return Err(crate::error::usage("fatal: detected dubious ownership in repository"));
        }
        Ok(self.git_dir.clone())
    }

    fn remotes(&self) -> Result<Vec<Remote>> {
        Ok(self.remotes.borrow().clone())
    }

    fn config_get(&self, key: &str) -> Result<Option<String>> {
        Ok(self.config.borrow().get(key).cloned())
    }

    fn config_get_regexp(&self, pattern: &str) -> Result<Vec<(String, String)>> {
        // A deliberately tiny subset of regex: `^prefix`, `suffix$`, and plain substrings.
        // That covers every pattern this crate uses, and a fake that implemented real regex
        // would be testing the regex engine rather than the caller.
        let anchored_start = pattern.strip_prefix('^');
        let pattern_body = anchored_start.unwrap_or(pattern);
        let (body, anchored_end) = match pattern_body.strip_suffix('$') {
            Some(b) => (b, true),
            None => (pattern_body, false),
        };
        let literal = body.replace("\\.", ".").replace(".*", "\u{0}");
        let (head, tail) = literal.split_once('\u{0}').unwrap_or((literal.as_str(), ""));

        Ok(self
            .config
            .borrow()
            .iter()
            .filter(|(k, _)| {
                let head_ok =
                    if anchored_start.is_some() { k.starts_with(head) } else { k.contains(head) };
                let tail_ok = if anchored_end { k.ends_with(tail) } else { k.contains(tail) };
                head_ok && tail_ok
            })
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect())
    }

    fn config_set_local(&self, key: &str, value: &str) -> Result<()> {
        self.actions.borrow_mut().push(GitAction {
            argv: vec!["config".to_owned(), "--local".to_owned(), key.to_owned(), value.to_owned()],
            io: GitIo::Capture,
        });
        if self.refused_config.as_deref().is_some_and(|k| key.ends_with(k)) {
            return Err(crate::error::usage(format!("error: could not lock config file ({key})")));
        }
        self.config.borrow_mut().insert(key.to_owned(), value.to_owned());
        Ok(())
    }

    fn config_unset_local(&self, key: &str) -> Result<()> {
        self.actions.borrow_mut().push(GitAction {
            argv: vec![
                "config".to_owned(),
                "--local".to_owned(),
                "--unset".to_owned(),
                key.to_owned(),
            ],
            io: GitIo::Capture,
        });
        // Idempotent, like the real thing: removing an absent key is success.
        self.config.borrow_mut().remove(key);
        Ok(())
    }

    fn current_branch(&self) -> Result<Option<String>> {
        Ok(self.branch.clone())
    }

    fn remote_head(&self, remote: &str) -> Result<Option<String>> {
        Ok(self.remote_heads.get(remote).cloned())
    }
}

/// git's "no" — exit 1 with nothing on stderr — versus its "yes".
fn ok_or_no(yes: bool) -> GitOutput {
    if yes { GitOutput::success() } else { GitOutput::failure(1, String::new()) }
}
