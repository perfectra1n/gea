//! Reading *and writing* the local git repository, by **shelling out to `git`**.
//!
//! ## Why not `git2`/libgit2
//!
//! libgit2 does not honour `url.<base>.insteadOf` / `pushInsteadOf` rewrites, and does not
//! process `includeIf` in gitconfig. Both are common in corporate setups — an `insteadOf`
//! rule that rewrites `https://forge.internal/` to `ssh://git@forge.internal:2222/`, or an
//! `includeIf "gitdir:~/work/"` block that sets a different identity per directory tree.
//!
//! With libgit2 we would read the *unrewritten* URL, disagree with what the user's real
//! `git` uses for the very same remote, and then report "not a configured host" for a
//! repository they can clone and push to. That bug is nearly impossible to diagnose from the
//! error message. Shelling out inherits the user's actual configuration for free, matches
//! what `gh` does, and drops a C dependency from the build.
//!
//! On the write side the argument is stronger still. A clone URL the API handed us is
//! rewritten exactly as the user's own `git clone` would rewrite it — on a corporate forge the
//! API's `https://` URL is frequently unusable and the `insteadOf` rule is the only thing that
//! makes it work at all. Credential helpers, SSH agents and `includeIf` identities all apply,
//! which means **this crate never sees or handles a git credential**: the strongest possible
//! statement about not leaking one.
//!
//! The cost — a process spawn per operation — is real but small. `GIT_OPTIONAL_LOCKS=0` is set
//! on every invocation so that a read of a repository does not take `index.lock` and race with
//! an editor's background `git status`. Nothing is ever run through a shell: arguments are
//! passed as an argv, so a branch called `; rm -rf /` is a branch name and not a command.
//!
//! ## Shape
//!
//! [`GitCtx`] has two kinds of method. A handful are **required**: the reads repository
//! resolution needs, the two config writes, and [`GitCtx::exec`], which runs an argv. Everything
//! else — clone, fetch, push, checkout, branch creation, the AGit push — is a **provided**
//! method written once in terms of `exec`. So there is exactly one implementation of "what
//! argv does an AGit push produce", the real [`GitCli`] and the test [`FakeGit`] cannot drift
//! apart in it, and a test can assert on the argv a fake recorded rather than on a real
//! repository's state.
//!
//! Errors carry **git's own stderr**, never a generic replacement. `git push` refusals
//! ("Updates were rejected because the tip of your current branch is behind") and Gitea's
//! AGit refusals both arrive there, and a wrapper that replaced them with "push failed" would
//! be the bug this project criticises `tea` for. Every message is run through `scrub` first,
//! because a remote URL can carry an embedded credential and an error is exactly the text that
//! gets pasted into a public bug report.

pub mod agit;
mod cli;
mod fake;
pub mod refname;
mod scrub;
mod spec;
mod trust;

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use crate::error::{AgitRemedy, Error, ErrorKind, Result};

pub use agit::{AgitOutcome, AgitPush, AgitRef};

/// A git release, major and minor: as much as anything adapting to an older git needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct GitVersion(pub u32, pub u32);

impl GitVersion {
    /// From `git version`'s line: `git version 2.39.2`, `git version 2.39.2.windows.1`,
    /// `git version 2.39.3 (Apple Git-146)`.
    pub fn parse(line: &str) -> Option<Self> {
        let number = line.trim().strip_prefix("git version ")?.split_whitespace().next()?;
        let mut parts = number.split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?.parse().ok()?;
        Some(Self(major, minor))
    }
}
pub use cli::{GitCli, REPOSITORY_ENV, find_repository_from_dir};
pub use fake::{FakeGit, GitAction};
pub use spec::{Checkout, CloneSpec, CommitMessage, FetchSpec, GitIo, GitOutput, PushSpec};
pub use trust::{GitTls, InstanceRoot, Learned, RootRefusal, TrustedRoots};

/// One git remote. `fetch` and `push` URLs differ whenever `pushInsteadOf` or an explicit
/// `remote.<name>.pushurl` is configured, and the fetch URL is the one that names the forge
/// we read from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remote {
    pub name: String,
    pub fetch: Option<String>,
    /// The first push URL.
    pub push: Option<String>,
    /// Every push URL, in git's order: a remote with `pushurl` set more than once pushes to
    /// each. `push` is the first of them.
    pub push_urls: Vec<String>,
}

/// A local branch: `refs/heads/<name>`, the commit at its tip, and the remote it tracks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalBranch {
    pub name: String,
    /// The full object id at the branch's tip.
    pub tip: String,
    /// `branch.<name>.remote`, when the branch tracks one.
    pub remote: Option<String>,
    /// The branch it tracks on that remote (`main` for `origin/main`; for remote `.`, the local
    /// branch it tracks), when it tracks one.
    pub upstream: Option<String>,
}

/// [`GitCtx::local_branches`]: the `for-each-ref` lines (name and tip, NUL-separated), with
/// each branch's upstream from its configuration (`config --get-regexp ^branch\.`).
///
/// The upstream is `branch.<name>.merge` on `branch.<name>.remote`, read as configured rather
/// than through `%(upstream)`, which maps the merge ref through the remote's fetch refspec and
/// is empty when the refspec does not cover it (a single-branch clone tracking another branch).
/// The name is what lies between `branch.` and the last `.`, so `release.1.x` is one name.
pub(crate) fn parse_local_branches(refs: &str, config: &[(String, String)]) -> Vec<LocalBranch> {
    let setting = |name: &str, key: &str| {
        config
            .iter()
            .find(|(k, _)| {
                k.strip_prefix("branch.")
                    .and_then(|rest| rest.rsplit_once('.'))
                    .is_some_and(|(n, var)| n == name && var.eq_ignore_ascii_case(key))
            })
            .map(|(_, v)| v.as_str())
            .filter(|v| !v.is_empty())
    };
    refs.lines()
        .filter_map(|line| {
            let mut parts = line.split('\0');
            let name = parts.next().filter(|n| !n.is_empty())?.to_owned();
            let tip = parts.next().unwrap_or_default().to_owned();
            let remote = setting(&name, "remote").map(str::to_owned);
            let upstream = remote
                .as_ref()
                .and_then(|_| setting(&name, "merge"))
                .and_then(|merge| merge.strip_prefix("refs/heads/"))
                .filter(|u| !u.is_empty())
                .map(str::to_owned);
            Some(LocalBranch { name, tip, remote, upstream })
        })
        .collect()
}

impl Remote {
    /// The URLs to try, fetch first.
    ///
    /// Fetch before push because a triangular workflow pushes to a fork and fetches from
    /// upstream; the fetch URL is the one that identifies the repository the command is
    /// *about*.
    pub fn urls(&self) -> impl Iterator<Item = &str> {
        self.fetch.as_deref().into_iter().chain(self.push.as_deref())
    }
}

/// Everything this crate does with the local git repository.
pub trait GitCtx {
    // ------------------------------------------------------------------------ the primitive

    /// Run `git` with `argv`.
    ///
    /// A non-zero exit is reported in [`GitOutput::ok`], **not** as an `Err`: several git
    /// commands use exit status to mean "no" rather than "failed" (`config --get` exits 1 for
    /// a missing key, `merge-base --is-ancestor` exits 1 for "no"). Only a failure to *start*
    /// git at all is an error, and the message then says so — "not a git repository" and "git
    /// is not installed" need completely different remedies.
    fn exec(&self, argv: &[OsString], io: GitIo) -> Result<GitOutput>;

    // ----------------------------------------------------------------------- required reads

    /// `git rev-parse --git-dir`. `Ok(None)` means "not inside a git work tree", which is a
    /// normal state (`gea api user` works anywhere), not an error.
    fn git_dir(&self) -> Result<Option<PathBuf>>;

    /// `git remote -v`, in the order git lists them (alphabetical).
    fn remotes(&self) -> Result<Vec<Remote>>;

    /// `git config --get <key>`.
    fn config_get(&self, key: &str) -> Result<Option<String>>;

    /// `git config --get-regexp <pattern>`, as `(key, value)` pairs.
    fn config_get_regexp(&self, pattern: &str) -> Result<Vec<(String, String)>>;

    /// `git config --local <key> <value>`, used by `gea repo set-default`.
    fn config_set_local(&self, key: &str, value: &str) -> Result<()>;

    /// `git config --local --unset <key>`. Idempotent: unsetting a key that was never set is
    /// success, so `gea repo set-default --unset` does not fail the second time it is run.
    fn config_unset_local(&self, key: &str) -> Result<()>;

    /// The branch HEAD is on (`git symbolic-ref HEAD`, read as `branch --show-current` reads it). `None` on a detached HEAD.
    fn current_branch(&self) -> Result<Option<String>>;

    /// `git symbolic-ref refs/remotes/<remote>/HEAD`, reduced to the branch name.
    /// `None` when the ref is absent, which is the common case until someone runs
    /// `git remote set-head`.
    fn remote_head(&self, remote: &str) -> Result<Option<String>>;

    /// The common git directory the environment names (`GIT_COMMON_DIR`) to the git this runs,
    /// absolute, if it passes one on: what a git older than 2.31 honours but cannot report.
    /// `None` unless an implementation runs git with an environment of its own.
    fn named_common_dir(&self) -> Option<PathBuf> {
        None
    }

    /// The git release underneath, from `git version`; `None` when the answer does not parse.
    /// Asked only by what adapts to an older git (a dry run's `fetch` and `status`).
    fn git_version(&self) -> Option<GitVersion> {
        let out = self.exec(&to_argv(&["version"]), GitIo::Capture).ok()?;
        GitVersion::parse(&out.stdout)
    }

    /// `--end-of-options`, where this git takes it (2.24 and later; an unknown version is taken
    /// to be current): put before the names a command reads as revisions, so none is read as an
    /// option. An older git rejects it as an unknown option; there the names are kept from git's
    /// options by [`refname::refuse_option`] alone, which every caller applies first.
    fn end_of_options(&self) -> Option<&'static str> {
        match self.git_version() {
            Some(v) if v < GitVersion(2, 24) => None,
            _ => Some("--end-of-options"),
        }
    }

    // ------------------------------------------------------------------- generic escape hatch

    /// Run `git`, capturing both streams, treating a non-zero exit as data rather than failure.
    fn try_run(&self, args: &[&str]) -> Result<GitOutput> {
        self.exec(&to_argv(args), GitIo::Capture)
    }

    /// Run `git` and fail if it did, with git's own (redacted) stderr in the message.
    fn run(&self, args: &[&str]) -> Result<GitOutput> {
        let out = self.try_run(args)?;
        if !out.ok {
            return Err(failed(args, &out));
        }
        Ok(out)
    }

    /// Whether `git` exited zero, treating a non-zero exit as a plain `false`.
    fn succeeds(&self, args: &[&str]) -> Result<bool> {
        Ok(self.try_run(args)?.ok)
    }

    /// The captured stdout of a successful `git`, trimmed.
    fn stdout_of(&self, args: &[&str]) -> Result<String> {
        Ok(self.run(args)?.stdout.trim_end().to_owned())
    }

    // ------------------------------------------------------------------------- derived reads

    /// Whether a revision resolves in this repository.
    ///
    /// `--quiet` as well as `--verify`, so a missing revision is an exit code and not a line
    /// of noise on the user's terminal.
    fn rev_exists(&self, rev: &str) -> Result<bool> {
        refname::refuse_option("a revision", rev)?;
        self.succeeds(&["rev-parse", "--verify", "--quiet", rev])
    }

    /// `git rev-parse --show-prefix`: where the working directory is in the work tree, as a
    /// path from its root ending in `/` (`docs/`), empty at the root. `None` outside a work
    /// tree, which is not an error.
    fn show_prefix(&self) -> Result<Option<String>> {
        let out = self.try_run(&["rev-parse", "--show-prefix"])?;
        Ok(out.ok.then(|| out.stdout.trim_end_matches(['\n', '\r']).to_owned()))
    }

    /// Whether `ancestor` is reachable from `descendant` — "can this fast-forward".
    fn is_ancestor(&self, ancestor: &str, descendant: &str) -> Result<bool> {
        refuse_options(&[("a revision", ancestor), ("a revision", descendant)])?;
        let mut args = vec!["merge-base", "--is-ancestor"];
        args.extend(self.end_of_options());
        args.extend([ancestor, descendant]);
        self.succeeds(&args)
    }

    /// `git status --porcelain`, trimmed. Empty means a clean work tree.
    ///
    /// Untracked files are asked for explicitly: with `status.showUntrackedFiles=no` a plain
    /// `status` hides them, and a caller about to move a branch under `-f` would take a tree
    /// with untracked files in it for a clean one.
    fn porcelain_status(&self) -> Result<String> {
        let out = self.run(&["status", "--porcelain", "--untracked-files=normal"])?;
        Ok(out.stdout.trim().to_owned())
    }

    /// Every local branch, by name, with its tip and the remote and branch it tracks
    /// (`git for-each-ref refs/heads`, and the branch configuration: no network).
    fn local_branches(&self) -> Result<Vec<LocalBranch>> {
        let refs = self.stdout_of(&[
            "for-each-ref",
            "--format=%(refname:lstrip=2)%00%(objectname)",
            "refs/heads",
        ])?;
        let config = self.config_get_regexp("^branch\\.")?;
        Ok(parse_local_branches(&refs, &config))
    }

    /// Whether the work tree has no uncommitted changes.
    fn is_clean(&self) -> Result<bool> {
        Ok(self.porcelain_status()?.is_empty())
    }

    /// Whether no *tracked* file has uncommitted changes. Untracked files do not count: a
    /// checkout or merge leaves them alone (git refuses one it would overwrite itself). Not before
    /// a `-f` that moves the branch, which promises a clean tree: ask [`is_clean`] there.
    ///
    /// [`is_clean`]: GitCtx::is_clean
    fn tracked_clean(&self) -> Result<bool> {
        let out = self.run(&["status", "--porcelain", "--untracked-files=no"])?;
        Ok(out.stdout.trim().is_empty())
    }

    /// Subject lines of `<range>`, oldest first, the commits with one: what `pr create --fill`
    /// lists. Read from the same records as [`GitCtx::commit_records`], so a count of subjects
    /// and a choice of message never disagree.
    fn commit_subjects(&self, range: &str) -> Result<Vec<String>> {
        Ok(self
            .commit_records(range)?
            .into_iter()
            .map(|m| m.subject)
            .filter(|s| !s.is_empty())
            .collect())
    }

    /// Subject and body of every commit in `<range>`, oldest first — `--fill-verbose`, which has
    /// nothing to say for a commit with an empty message, and leaves it out.
    fn commit_messages(&self, range: &str) -> Result<Vec<CommitMessage>> {
        Ok(self
            .commit_records(range)?
            .into_iter()
            .filter(|m| !m.subject.is_empty() || !m.body.is_empty())
            .collect())
    }

    /// Every commit in `<range>`, oldest first, one record each, an empty message kept: what the
    /// two readings above, and `--fill-first`, choose from.
    fn commit_records(&self, range: &str) -> Result<Vec<CommitMessage>> {
        Ok(message_records(&self.log_messages(range)?))
    }

    /// `git log` of every message in `<range>`, oldest first, each followed by a NUL.
    #[doc(hidden)]
    fn log_messages(&self, range: &str) -> Result<String> {
        refname::refuse_option("a revision range", range)?;
        self.stdout_of(&["log", "--reverse", "--no-merges", "--pretty=format:%B%x00", range, "--"])
    }

    // ----------------------------------------------------------------------------- remotes

    fn remote_exists(&self, name: &str) -> Result<bool> {
        Ok(self.remotes()?.iter().any(|r| r.name == name))
    }

    /// The object id `remote` advertises for exactly `refname` (`git ls-remote REMOTE REF`), or
    /// `None` when it advertises no such ref. A read: nothing local changes, and no object is
    /// fetched.
    fn ls_remote_ref(&self, remote: &str, refname: &str) -> Result<Option<String>> {
        refuse_options(&[("a remote", remote), ("a ref", refname)])?;
        let out = self.run(&["ls-remote", remote, refname])?;
        Ok(out.stdout.lines().find_map(|line| {
            let (id, name) = line.split_once('\t')?;
            (name.trim() == refname && !id.trim().is_empty()).then(|| id.trim().to_owned())
        }))
    }

    fn remote_add(&self, name: &str, url: &str) -> Result<()> {
        refuse_options(&[("a remote's name", name), ("a remote's URL", url)])?;
        self.run(&["remote", "add", name, url]).map(|_| ())
    }

    /// `git remote rename`, which also rewrites every `branch.*.remote` that referred to it.
    fn remote_rename(&self, from: &str, to: &str) -> Result<()> {
        refuse_options(&[("a remote's name", from), ("a remote's name", to)])?;
        self.run(&["remote", "rename", from, to]).map(|_| ())
    }

    // ------------------------------------------------------------------------------ writes

    /// `git clone`, with git's progress meter on the terminal. Returns where it landed.
    fn clone_repo(&self, spec: &CloneSpec) -> Result<PathBuf> {
        refname::refuse_option("a URL to clone", &spec.url)?;
        self.checked(&spec.argv(), GitIo::Inherit)?;
        Ok(spec.target_dir())
    }

    /// `git fetch`.
    fn fetch(&self, spec: &FetchSpec) -> Result<()> {
        refname::refuse_option("a remote", &spec.remote)?;
        for refspec in &spec.refspecs {
            refname::refuse_option("a refspec", refspec)?;
        }
        let io = if spec.progress { GitIo::Inherit } else { GitIo::Capture };
        self.checked(&spec.argv(), io).map(|_| ())
    }

    /// `git push`, **without** failing on a refusal.
    ///
    /// The caller gets the [`GitOutput`] either way, because a push's stderr is the server's
    /// entire reply — the pull request URL on success, the reason on refusal — and a wrapper
    /// that turned a refusal into an `Err` before the caller could relay it would discard the
    /// only useful part. Use [`GitCtx::push_or_fail`] when there is nothing to read.
    fn push(&self, spec: &PushSpec) -> Result<GitOutput> {
        refname::refuse_option("a remote", &spec.remote)?;
        for refspec in &spec.refspecs {
            refname::refuse_option("a refspec", refspec)?;
        }
        let io = if spec.progress { GitIo::Inherit } else { GitIo::Capture };
        self.exec(&spec.argv(), io)
    }

    /// `git push`, failing with git's own stderr if the server refused.
    fn push_or_fail(&self, spec: &PushSpec) -> Result<GitOutput> {
        let out = self.push(spec)?;
        if !out.ok {
            return Err(failed(&spec.argv(), &out));
        }
        Ok(out)
    }

    /// Open or update a pull request over AGit — no branch, no fork. See [`agit`].
    ///
    /// On refusal this returns [`ErrorKind::AgitRefused`], which carries the refspec, the
    /// classified remedy and git's own (scrubbed) words, since there is no successful return
    /// for a caller to relay them from. A caller that wants to print the server's reply *as it
    /// arrives* should use [`GitCtx::push`] with [`AgitPush::to_push_spec`] and call
    /// [`agit::pull_index`] itself; this method is the convenience over exactly that.
    ///
    /// The remedy is classified from the SCRUBBED stderr, not the raw text, so the advice and
    /// the words displayed underneath it can never disagree about what git said.
    fn push_agit(&self, push: &AgitPush) -> Result<AgitOutcome> {
        let out = self.push(&push.to_push_spec())?;
        if !out.ok {
            let stderr = scrub::text(out.detail()).into_owned();
            return Err(Error::new(ErrorKind::AgitRefused {
                refspec: push.refspec(),
                remedy: AgitRemedy::from_stderr(&stderr),
                stderr,
            }));
        }
        Ok(AgitOutcome { pull_index: agit::pull_index(&out.stderr), stderr: out.stderr })
    }

    /// `git checkout`.
    fn checkout(&self, what: &Checkout) -> Result<()> {
        refuse_options(&what.operands())?;
        self.checked(&what.argv(), GitIo::Capture).map(|_| ())
    }

    /// `git checkout`, reporting a refusal as `false` rather than as an error.
    ///
    /// For the best-effort cases — switching away from a branch that was just merged so it can
    /// be deleted — where failing the whole command for something that already succeeded on
    /// the server would be reporting the wrong outcome.
    fn try_checkout(&self, what: &Checkout) -> Result<bool> {
        refuse_options(&what.operands())?;
        Ok(self.exec(&what.argv(), GitIo::Capture)?.ok)
    }

    /// `git show-ref --verify --hash <refname>`: the id `refname` (a full ref name) points at, or
    /// `None` when there is no such ref.
    fn ref_id(&self, refname: &str) -> Result<Option<String>> {
        refname::refuse_option("a ref", refname)?;
        let out = self.try_run(&["show-ref", "--verify", "--hash", refname])?;
        Ok(out.ok.then(|| out.stdout.trim().to_owned()).filter(|id| !id.is_empty()))
    }

    /// `git update-ref <refname> <new> <old>`: move `refname` to `new` only if it is still at
    /// `old` (with `None`, only if it does not exist yet) — a compare-and-swap, so a ref someone
    /// moved meanwhile is refused rather than overwritten.
    fn update_ref(&self, refname: &str, new: &str, old: Option<&str>) -> Result<()> {
        refuse_options(&[("a ref", refname), ("a commit", new), ("a commit", old.unwrap_or(""))])?;
        self.checked(&to_argv(&["update-ref", refname, new, old.unwrap_or("")]), GitIo::Capture)
            .map(|_| ())
    }

    /// `git branch [-f] <name> [<start-point>]` — create a branch without switching to it.
    fn create_branch(&self, name: &str, start_point: Option<&str>, force: bool) -> Result<()> {
        refuse_options(&[
            ("a branch to create", name),
            ("a start point", start_point.unwrap_or("")),
        ])?;
        let mut args: Vec<&str> = vec!["branch"];
        if force {
            args.push("--force");
        }
        args.extend(self.end_of_options());
        args.push(name);
        if let Some(start) = start_point {
            args.push(start);
        }
        self.run(&args).map(|_| ())
    }

    /// `git branch -d/-D <name>`, reporting a refusal as `false`.
    ///
    /// git refuses `-d` for an unmerged branch, and that refusal is information rather than a
    /// failure — the caller decides whether losing the commits is acceptable.
    fn delete_branch(&self, name: &str, force: bool) -> Result<bool> {
        refname::refuse_option("a branch to delete", name)?;
        let mut args = vec!["branch", if force { "-D" } else { "-d" }];
        args.extend(self.end_of_options());
        args.push(name);
        self.succeeds(&args)
    }

    /// `git merge --ff-only <target>`, reporting "it would not fast-forward" as `false`.
    fn merge_ff_only(&self, target: &str) -> Result<bool> {
        refname::refuse_option("a revision to fast-forward to", target)?;
        let mut args = vec!["merge", "--ff-only", "--no-overwrite-ignore"];
        args.extend(self.end_of_options());
        args.push(target);
        let out = self.try_run(&args)?;
        // Untracked or ignored files in the way, that the move would remove, or in a directory
        // it would replace, are not a divergence: the caller says which.
        if !out.ok
            && (files_in_the_way(&out.stderr).is_some()
                || files_git_would_remove(&out.stderr).is_some()
                || dirs_git_would_empty(&out.stderr).is_some())
        {
            return Err(failed(&args, &out));
        }
        Ok(out.ok)
    }

    /// The branches checked out in any worktree of this clone, the main one included (`git
    /// worktree list --porcelain`): what git refuses to check out a second time, and whose ref
    /// moves a work tree when it moves.
    fn checked_out_branches(&self) -> Result<Vec<String>> {
        let out = self.stdout_of(&["worktree", "list", "--porcelain"])?;
        Ok(out
            .lines()
            .filter_map(|l| l.strip_prefix("branch refs/heads/"))
            .map(str::to_owned)
            .collect())
    }

    /// The worktree of this clone `branch` is checked out in, the main one included, if any: its
    /// path, from `git worktree list --porcelain`. What a refusal over a branch git will not check
    /// out twice names.
    fn worktree_of(&self, branch: &str) -> Result<Option<PathBuf>> {
        let out = self.stdout_of(&["worktree", "list", "--porcelain"])?;
        let mut path = None;
        for line in out.lines() {
            if let Some(p) = line.strip_prefix("worktree ") {
                path = Some(PathBuf::from(p));
            } else if line.strip_prefix("branch refs/heads/") == Some(branch) {
                return Ok(path);
            }
        }
        Ok(None)
    }

    /// The worktree `branch` is in use in, if any, by git's own reckoning (`find_shared_symref`):
    /// checked out there, or the branch a rebase stopped there will move (`rebase-merge` or
    /// `rebase-apply`'s `head-name`), or the one a bisect there started from (`BISECT_START`).
    /// A rebase or a bisect leaves `HEAD` detached, so [`GitCtx::worktree_of`] misses them, and
    /// git still refuses to move or delete the branch. What every refusal over a branch another
    /// worktree holds asks.
    fn branch_in_use(&self, branch: &str) -> Result<Option<PathBuf>> {
        let out = self.stdout_of(&["worktree", "list", "--porcelain"])?;
        let full = format!("refs/heads/{branch}");
        let mut worktrees: Vec<PathBuf> = Vec::new();
        for line in out.lines() {
            if let Some(p) = line.strip_prefix("worktree ") {
                worktrees.push(PathBuf::from(p));
            } else if line.strip_prefix("branch ") == Some(full.as_str()) {
                return Ok(worktrees.last().cloned());
            }
        }
        let read = |path: PathBuf| std::fs::read_to_string(path).unwrap_or_default();
        let common = self.common_git_dir().ok();
        for worktree in worktrees {
            // Read from the worktree's own files, not by running git there: a repository the
            // environment names (`GIT_DIR=~/.dotfiles`) is found by no git run in its work tree.
            let Some(git_dir) = worktree_git_dir(&worktree, common.as_deref()) else { continue };
            let rebasing = ["rebase-merge/head-name", "rebase-apply/head-name"]
                .iter()
                .any(|f| read(git_dir.join(f)).trim() == full);
            let bisecting = read(git_dir.join("BISECT_START")).trim() == branch;
            if rebasing || bisecting {
                return Ok(Some(worktree));
            }
        }
        Ok(None)
    }

    /// The repository's common git directory, absolute: the one every worktree of it shares,
    /// where `git worktree add` keeps them. The work tree's own git directory, or the one its
    /// `commondir` file names. Asked of the repository git is pointed at, not by running git
    /// elsewhere, so one the environment names (`GIT_DIR`) is found too.
    fn common_git_dir(&self) -> Result<PathBuf> {
        // git's own answer, absolute (2.31 and later), which honours `GIT_COMMON_DIR` too.
        let asked = self.try_run(&["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
        let answer = asked.stdout.trim_end_matches(['\n', '\r']);
        if asked.ok && Path::new(answer).is_absolute() {
            return Ok(PathBuf::from(answer));
        }
        // An older git: the `GIT_COMMON_DIR` it is given, then the git directory's `commondir`.
        if let Some(named) = self.named_common_dir() {
            return Ok(named);
        }
        let dir = PathBuf::from(self.stdout_of(&["rev-parse", "--absolute-git-dir"])?);
        Ok(match std::fs::read_to_string(dir.join("commondir")) {
            Ok(common) => lexical_join(&dir, common.trim_end_matches(['\n', '\r'])),
            Err(_) => dir,
        })
    }

    /// Whether a cherry-pick is stopped in this work tree: one commit's (`CHERRY_PICK_HEAD`), or
    /// a sequence's, which a pick that stopped before it began a commit (an untracked file in
    /// the way) leaves with no `CHERRY_PICK_HEAD` at all, only the `sequencer` directory.
    fn cherry_pick_in_progress(&self) -> Result<bool> {
        if self.rev_exists("CHERRY_PICK_HEAD")? {
            return Ok(true);
        }
        let dir = self.try_run(&["rev-parse", "--absolute-git-dir"])?;
        Ok(dir.ok && Path::new(dir.stdout.trim_end()).join("sequencer").is_dir())
    }

    /// The operation stopped half-way in this work tree, if any: a rebase, `git am`, a merge, a
    /// cherry-pick, a revert or a bisect, each found by the state it keeps in the work tree's own
    /// git directory. Switching branches under one breaks it without a word: a rebase goes on
    /// rebasing onto the wrong branch, a merge commits with the wrong parents.
    fn operation_in_progress(&self) -> Result<Option<InProgress>> {
        let dir = self.try_run(&["rev-parse", "--absolute-git-dir"])?;
        if !dir.ok {
            return Ok(None);
        }
        let dir = Path::new(dir.stdout.trim_end());
        if let Some(op) =
            InProgress::ALL.into_iter().find(|op| op.marks().iter().any(|m| dir.join(m).exists()))
        {
            return Ok(Some(op));
        }
        // A cherry-pick or revert sequence stopped before a commit began leaves only the
        // `sequencer`, whose next step names which it is.
        if !dir.join("sequencer").is_dir() {
            return Ok(None);
        }
        let todo = std::fs::read_to_string(dir.join("sequencer/todo")).unwrap_or_default();
        let next = todo.split_whitespace().next().unwrap_or_default();
        Ok(Some(if next == "revert" { InProgress::Revert } else { InProgress::CherryPick }))
    }

    /// The commits reachable from `rev` and from none of `exclude` (`--branches`, `--remotes`,
    /// a ref or a commit), newest first, as `(id, subject)`: what moving away from `rev` would
    /// leave behind, or what a branch has that nothing else holds.
    fn commits_only_in(&self, rev: &str, exclude: &[&str]) -> Result<Vec<(String, String)>> {
        refname::refuse_option("a revision", rev)?;
        let mut args = vec!["log", "--format=%H %s", rev, "--not"];
        args.extend(exclude);
        args.push("--");
        let out = self.stdout_of(&args)?;
        Ok(out
            .lines()
            .filter_map(|l| {
                let (id, subject) = l.split_once(' ').unwrap_or((l, ""));
                (!id.is_empty()).then(|| (id.to_owned(), subject.to_owned()))
            })
            .collect())
    }

    /// `git worktree add [--detach] <path> <rev>`.
    fn worktree_add(&self, path: &Path, rev: &str, detach: bool) -> Result<()> {
        refname::refuse_option("a revision for a worktree", rev)?;
        let mut argv: Vec<OsString> = vec!["worktree".into(), "add".into()];
        if detach {
            argv.push("--detach".into());
        }
        argv.extend(self.end_of_options().map(OsString::from));
        argv.push(path.as_os_str().to_owned());
        argv.push(OsString::from(rev));
        self.checked(&argv, GitIo::Capture).map(|_| ())
    }

    /// `git submodule update --init --recursive`, with progress.
    ///
    /// `--init` as well as `--recursive`: a submodule added by the change being checked out
    /// has never been initialised here, and without it `git submodule update` silently skips
    /// it.
    fn update_submodules(&self) -> Result<()> {
        self.checked(&to_argv(&["submodule", "update", "--init", "--recursive"]), GitIo::Inherit)
            .map(|_| ())
    }

    /// [`GitCtx::exec`] plus "a non-zero exit is an error, carrying git's own words".
    ///
    /// Not part of the public surface anyone should call directly; it exists so the write
    /// methods above share one failure path.
    #[doc(hidden)]
    fn checked(&self, argv: &[OsString], io: GitIo) -> Result<GitOutput> {
        let out = self.exec(argv, io)?;
        if !out.ok {
            return Err(failed(argv, &out));
        }
        Ok(out)
    }
}

/// An operation git stopped half-way in a work tree: [`GitCtx::operation_in_progress`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum InProgress {
    Rebase,
    /// `git am`, or a rebase with the apply backend: both keep `rebase-apply`.
    Apply,
    Merge,
    CherryPick,
    Revert,
    Bisect,
}

impl InProgress {
    const ALL: [Self; 6] =
        [Self::Rebase, Self::Apply, Self::Merge, Self::CherryPick, Self::Revert, Self::Bisect];

    /// The files (or directories) in the work tree's git directory that mark it.
    fn marks(self) -> &'static [&'static str] {
        match self {
            Self::Rebase => &["rebase-merge"],
            Self::Apply => &["rebase-apply"],
            Self::Merge => &["MERGE_HEAD"],
            // A sequence stopped before a commit began leaves only `sequencer`: told apart by
            // [`GitCtx::operation_in_progress`], after these.
            Self::CherryPick => &["CHERRY_PICK_HEAD"],
            Self::Revert => &["REVERT_HEAD"],
            Self::Bisect => &["BISECT_LOG"],
        }
    }

    /// What it is, as a noun: `a rebase`.
    pub fn noun(self) -> &'static str {
        match self {
            Self::Rebase => "a rebase",
            Self::Apply => "a rebase or `git am`",
            Self::Merge => "a merge",
            Self::CherryPick => "a cherry-pick",
            Self::Revert => "a revert",
            Self::Bisect => "a bisect",
        }
    }

    /// How to finish it or give it up, as git commands.
    pub fn way_out(self) -> &'static str {
        match self {
            Self::Rebase => "`git rebase --continue` or `git rebase --abort`",
            Self::Apply => "`git rebase --continue`/`git am --continue`, or `--abort`",
            Self::Merge => "commit the merge, or `git merge --abort`",
            Self::CherryPick => "`git cherry-pick --continue` or `git cherry-pick --abort`",
            Self::Revert => "`git revert --continue` or `git revert --abort`",
            Self::Bisect => "`git bisect reset`",
        }
    }
}

/// `path` (absolute, or relative to `base`) joined to `base`, with `.` and `..` folded lexically.
/// Not `canonicalize`, which on Windows answers a `\\?\\` verbatim path git misreads.
fn lexical_join(base: &Path, path: &str) -> PathBuf {
    let mut clean = PathBuf::new();
    for part in base.join(path).components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                clean.pop();
            }
            other => clean.push(other),
        }
    }
    clean
}

/// The git directory of the worktree at `worktree`, from its files: a linked worktree's `.git`
/// file names it (`gitdir: …`), a main worktree's `.git` is it, and a work tree with neither (a
/// bare repository's, `core.worktree`) has the `common` one.
fn worktree_git_dir(worktree: &Path, common: Option<&Path>) -> Option<PathBuf> {
    let dot_git = worktree.join(".git");
    if dot_git.is_dir() {
        return Some(dot_git);
    }
    if let Ok(file) = std::fs::read_to_string(&dot_git) {
        let named = file.lines().find_map(|l| l.strip_prefix("gitdir:"))?.trim();
        return Some(lexical_join(worktree, named));
    }
    common.map(Path::to_path_buf)
}

/// The commits of [`GitCtx::log_messages`]' output, one per NUL-ended record, empty ones kept:
/// git separates the records with a newline, and the text after the last NUL is not a record.
fn message_records(out: &str) -> Vec<CommitMessage> {
    if out.is_empty() {
        return Vec::new();
    }
    let mut records: Vec<&str> = out.split('\0').collect();
    if out.ends_with('\0') {
        records.pop();
    }
    records
        .into_iter()
        .map(|message| {
            // The subject is the first paragraph, its lines joined by spaces, as `%s` reads it;
            // the body is everything after the first blank line.
            let message = message.trim().replace("\r\n", "\n");
            let (subject, body) = message.split_once("\n\n").unwrap_or((&message, ""));
            let subject = subject.lines().map(str::trim).collect::<Vec<_>>().join(" ");
            CommitMessage { subject: subject.trim().to_owned(), body: body.trim().to_owned() }
        })
        .collect()
}

/// The files git refused to overwrite, from its stderr: `checkout` and `merge` stop with "The
/// following untracked working tree files would be overwritten by …" and the paths, one per
/// tab-indented line. With `--no-overwrite-ignore` that includes ignored files, which git would
/// otherwise replace without a word. `None` when git stopped for another reason, or for
/// another reason as well: refused over local changes too, moving the files aside would not be
/// enough, and git's own error says both. Files git would *remove* are
/// [`files_git_would_remove`]'s.
pub fn files_in_the_way(stderr: &str) -> Option<Vec<String>> {
    refused_files(stderr, "untracked working tree files would be overwritten by")
}

/// The untracked files git refused to *remove* (a branch that deletes a directory an
/// untracked file sits in): "The following untracked working tree files would be removed by
/// …". `None` otherwise, or when local changes stopped it too.
pub fn files_git_would_remove(stderr: &str) -> Option<Vec<String>> {
    refused_files(stderr, "untracked working tree files would be removed by")
}

/// The directories git refused to replace over the untracked files in them (a branch that puts
/// a file where a directory holding untracked files is): "Updating the following directories
/// would lose untracked files in them: …". `None` otherwise, or when local changes stopped it
/// too.
pub fn dirs_git_would_empty(stderr: &str) -> Option<Vec<String>> {
    refused_files(stderr, "would lose untracked files in them")
}

/// The tab-indented paths under git's refusal line containing `marker`, when that is the whole
/// of why it stopped.
fn refused_files(stderr: &str, marker: &str) -> Option<Vec<String>> {
    if stderr.contains("Your local changes to the following files would be overwritten") {
        return None;
    }
    let mut lines = stderr.lines().skip_while(|l| !l.contains(marker));
    lines.next()?;
    let paths: Vec<String> = lines.map_while(|l| l.strip_prefix('\t')).map(str::to_owned).collect();
    (!paths.is_empty()).then_some(paths)
}

/// [`files_in_the_way`] for a failed git command: the paths when `err` is git refusing to
/// overwrite untracked or ignored files.
pub fn in_the_way(err: &Error) -> Option<Vec<String>> {
    match err.kind() {
        ErrorKind::GitFailed { stderr, .. } => files_in_the_way(stderr),
        _ => None,
    }
}

/// [`files_git_would_remove`] for a failed git command.
pub fn removed_in_the_way(err: &Error) -> Option<Vec<String>> {
    match err.kind() {
        ErrorKind::GitFailed { stderr, .. } => files_git_would_remove(stderr),
        _ => None,
    }
}

/// [`dirs_git_would_empty`] for a failed git command.
pub fn emptied_in_the_way(err: &Error) -> Option<Vec<String>> {
    match err.kind() {
        ErrorKind::GitFailed { stderr, .. } => dirs_git_would_empty(stderr),
        _ => None,
    }
}

/// Whether `err` is a network git command (`ls-remote`, `fetch`, `push`) that could not reach
/// the remote at all, or could not get credentials for it: a host that does not resolve, a
/// connection refused or timed out, no username to be had where nothing may prompt. Not a
/// remote that answered and refused (an HTTP 401 or 403, `Authentication failed`, ssh's
/// `Permission denied`), nor one that is not a repository: those are answers.
pub fn could_not_reach(err: &Error) -> bool {
    let ErrorKind::GitFailed { stderr, .. } = err.kind() else { return false };
    let said = stderr.to_ascii_lowercase();
    const ANSWERED: [&str; 5] = [
        "the requested url returned error",
        "authentication failed",
        "permission denied",
        "does not appear to be a git repository",
        "repository not found",
    ];
    const UNREACHED: [&str; 14] = [
        "could not resolve host",
        "could not resolve hostname",
        "couldn't resolve host",
        "connection refused",
        "connection timed out",
        "operation timed out",
        "failed to connect to",
        "network is unreachable",
        "could not read username",
        "could not read password",
        "no route to host",
        "unable to look up",
        "name or service not known",
        "temporary failure in name resolution",
    ];
    !ANSWERED.iter().any(|a| said.contains(a)) && UNREACHED.iter().any(|u| said.contains(u))
}

/// [`refname::refuse_option`] for each `(what, value)`.
fn refuse_options(operands: &[(&str, &str)]) -> Result<()> {
    operands.iter().try_for_each(|(what, value)| refname::refuse_option(what, value))
}

fn to_argv(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

/// A `git` failure, carrying git's own stderr.
///
/// [`ErrorKind::GitFailed`] exists precisely so that the subprocess's diagnosis survives: it
/// renders the command, the exit status, and every line git said, because the subprocess is
/// the only party that knows what went wrong. Replacing that with "push failed" would be the
/// bug this project criticises `tea` for, one layer down.
///
/// Both the argv and git's output go through [`scrub`]: a remote URL can carry an embedded
/// credential, and this string is precisely the one that ends up in a bug report.
pub(super) fn failed<S: AsRef<OsStr>>(args: &[S], out: &GitOutput) -> Error {
    let err = Error::new(ErrorKind::GitFailed {
        command: format!("git {}", scrub::argv(args)),
        stderr: scrub::text(out.detail()).into_owned(),
        status: out.code,
    });
    match &out.hint {
        Some(hint) => err.with_hint(hint.clone()),
        None => err,
    }
}

#[cfg(test)]
mod tests;
