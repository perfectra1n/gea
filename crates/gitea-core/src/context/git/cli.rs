//! `git` on `$PATH`.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::trust::TrustedRoots;
use crate::error::{Error, ErrorKind, Result, usage};

use super::spec::{GitIo, GitOutput};
use super::{GitCtx, Remote};

/// The real thing: `git` on `$PATH`.
#[derive(Debug, Clone, Default)]
pub struct GitCli {
    /// Directory to run in. `None` means the process's current directory.
    cwd: Option<PathBuf>,
    /// The instance roots git applies the instance's TLS settings to; empty is git's defaults.
    /// See [`TrustedRoots`].
    trusted: TrustedRoots,
    /// Asked as each git process starts: whether the person at the keyboard may be asked for
    /// something. `None` leaves git to prompt as it would. See [`GitCli::prompting_when`].
    may_prompt: Option<fn() -> bool>,
    /// Variables set as if gea had been started with them: see [`GitCli::with_inherited_env`].
    inherited: Vec<(OsString, OsString)>,
    /// How long one git process may run before it is stopped and its call fails: `None` is no
    /// limit. See [`GitCli::with_time_limit`].
    time_limit: Option<std::time::Duration>,
}

/// The configuration a git process that may not prompt runs with, beside its environment (see
/// [`GitCli::prompting_when`]): `core.askPass` emptied, so only the askpass gea names in
/// `GIT_ASKPASS` is asked, and `credential.interactive=false` (git 2.46 and later; an older git
/// ignores it), which tells git and the helpers that honour it, Git Credential Manager among
/// them, not to ask.
const NO_PROMPT_ARGS: [&str; 4] = ["-c", "core.askPass=", "-c", "credential.interactive=false"];

/// The askpass a git that may not prompt is given, for git and for ssh: `false`, which answers no.
///
/// Looked up on `PATH` as both look an askpass up (git through its own command lookup, OpenSSH
/// with `execlp`). Where there is a `false`, it exits 1 having printed nothing; where there is
/// none (a Windows `PATH` without Git's `usr/bin`), the askpass cannot be started, which both
/// read as no answer as well. Either way nothing is asked. Not gea itself: the credential helper
/// and hooks git runs share its environment, and a gea run that way must never be taken for it.
const REFUSING_ASKPASS: &str = "false";

/// What every git gea runs carries before its subcommand: see [`GitCli::command`].
const QUIET_SIGNATURES: [&str; 2] = ["-c", "log.showSignature=false"];

/// The variables that tell git which repository, work tree and index to use, wherever it runs:
/// git sets them for a hook, an `!` alias and `rebase --exec` (in a linked worktree, `GIT_DIR`
/// and `GIT_WORK_TREE` among them), and a gea started from one inherits them. A git that gea
/// points at another directory (`-C`, or a context made for another checkout) must find that
/// directory's repository, not the one in its environment: with `GIT_DIR` and `GIT_WORK_TREE`
/// inherited, a cherry-pick meant for a new worktree commits onto the branch checked out where
/// gea was started.
pub const REPOSITORY_ENV: [&str; 10] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_PREFIX",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_SHALLOW_FILE",
];

/// The `GIT_COMMON_DIR` gea itself was started with, which the git it runs in its own directory
/// is given.
#[cfg(not(test))]
fn own_common_dir() -> Option<OsString> {
    std::env::var_os("GIT_COMMON_DIR")
}

/// None in the unit tests, whose git ([`GitCli::command`]) is started without the variables of
/// the repository whoever runs the tests is in: what is asked of the environment agrees with
/// what git is given, as it does in gea. Only [`GitCli::with_inherited_env`] names one there.
#[cfg(test)]
fn own_common_dir() -> Option<OsString> {
    None
}

/// Remove [`REPOSITORY_ENV`] from `cmd`'s environment, for a git run in a directory of gea's
/// choosing (`-C`, or `current_dir`): there it finds the repository from that directory, as it
/// would run by hand.
pub fn find_repository_from_dir(cmd: &mut Command) -> &mut Command {
    for var in REPOSITORY_ENV {
        cmd.env_remove(var);
    }
    cmd
}

impl GitCli {
    pub fn new() -> Self {
        Self::default()
    }

    /// Run every git as if gea's own environment held `key=value`: how a test stands in for gea
    /// started by a hook or an `!` alias, or with `GIT_DIR` set by the user, without changing
    /// the test process's environment. What [`find_repository_from_dir`] removes is removed from
    /// these too.
    #[doc(hidden)]
    #[must_use]
    pub fn with_inherited_env(mut self, key: &str, value: impl AsRef<std::ffi::OsStr>) -> Self {
        self.inherited.push((key.into(), value.as_ref().to_owned()));
        self
    }

    /// Runs in `dir` instead of the current directory.
    pub fn in_dir(dir: impl Into<PathBuf>) -> Self {
        Self { cwd: Some(dir.into()), ..Self::default() }
    }

    /// Ask `may_prompt` as each git process starts, and when it says no, run git so that nothing
    /// it runs can prompt: git itself (`GIT_TERMINAL_PROMPT=0`, `credential.interactive=false`),
    /// Git Credential Manager (`GCM_INTERACTIVE=never`), and ssh, which asks for a passphrase, a
    /// password or a host key on its own. Every askpass (`GIT_ASKPASS`, `SSH_ASKPASS`) is
    /// `false`, which answers no, and `SSH_ASKPASS_REQUIRE=force` has ssh use it even
    /// on a terminal, so it fails at once instead of waiting on the keyboard.
    ///
    /// The limit: an OpenSSH older than 8.4 ignores `SSH_ASKPASS_REQUIRE`, and with a terminal
    /// can still ask on it.
    ///
    /// git runs in gea's own session and process group either way, so Ctrl-C, a hang-up and the
    /// Windows console reach it as they would without gea. Asked late rather than read once, so
    /// a setting learned after this context was made (a host's `prompt = "disabled"`) holds too.
    pub fn prompting_when(mut self, may_prompt: fn() -> bool) -> Self {
        self.may_prompt = Some(may_prompt);
        self
    }

    /// Stop any git process that runs longer than `limit`, failing its call: for work that must
    /// not wait on git (completion, on every TAB), where an answer without git beats a late one.
    pub fn with_time_limit(mut self, limit: std::time::Duration) -> Self {
        self.time_limit = Some(limit);
        self
    }

    /// The longest each git process may run, if limited. See [`GitCli::with_time_limit`].
    pub fn time_limit(&self) -> Option<std::time::Duration> {
        self.time_limit
    }

    /// Run every command under `trusted`: each git process carries `-c http.<root>.…` for each
    /// root in it (`sslVerify=false` with `followRedirects=false`, `sslCAInfo`, `sslCert`,
    /// `sslKey`), and nothing else changes.
    /// The settings live on that one process's command line and are never written to a
    /// configuration file.
    pub fn with_trusted_roots(mut self, trusted: TrustedRoots) -> Self {
        self.trusted = trusted;
        self
    }

    /// Where this will run. `None` is the process's current directory.
    pub fn dir(&self) -> Option<&Path> {
        self.cwd.as_deref()
    }

    /// `out`, with [`REDIRECT_HINT`] when it is a network command, on a remote under a root whose
    /// certificate checks are off, that failed: git follows no redirect there
    /// ([`super::trust::GitTls::settings_for`]), and its own words for one are only "The
    /// requested URL returned error: 302", which says nothing of why. Any other remote — another
    /// host, SSH, a URL outside the roots — was never relaxed, and gets nothing.
    ///
    /// With git's output captured (`io` is [`GitIo::Capture`]), only a failure that names a 3xx
    /// or a redirect gets it. With the output on the terminal ([`GitIo::Inherit`]: `clone` and
    /// `fetch` show progress there), gea never sees what git said, so the failed command alone
    /// decides, and the hint says what to look for.
    fn with_redirect_hint(&self, argv: &[OsString], io: GitIo, mut out: GitOutput) -> GitOutput {
        let network = subcommand(argv).is_some_and(is_network);
        if out.ok || !network || !self.trusted.checks_off() {
            return out;
        }
        if !self.remote_url(argv).is_some_and(|url| self.trusted.covers(&url)) {
            return out;
        }
        let lead = match io {
            GitIo::Capture => {
                let said = out.detail().to_ascii_lowercase();
                let redirected = said.contains("redirect")
                    || ["301", "302", "303", "307", "308"]
                        .iter()
                        .any(|code| said.contains(&format!("returned error: {code}")));
                if !redirected {
                    return out;
                }
                "the server answered with a redirect, which git did not follow"
            }
            // gea never saw what git said, so every word of it is conditional.
            GitIo::Inherit => {
                "if git reported an HTTP 3xx (\"returned error: 302\") or a redirect above, the \
                 server redirected and git did not follow"
            }
        };
        out.hint = Some(format!("{lead}: {REDIRECT_HINT}"));
        out
    }

    /// The URL a network command reached, resolved as git resolves it: the remote it names, or
    /// for a bare fetch, pull or push the current branch's (`branch.<b>.pushRemote`, then
    /// `remote.pushDefault`, for a push), else `origin`; then that remote's URL with `insteadOf`
    /// applied (`git ls-remote --get-url`), or for a push its push URL with `pushInsteadOf`
    /// (`git remote get-url --push`). A URL named directly goes through the same rewriting.
    fn remote_url(&self, argv: &[OsString]) -> Option<String> {
        let sub = subcommand(argv)?;
        let push = sub == "push";
        let name = match target(argv) {
            Some(name) => name.to_owned(),
            None => self.default_remote(push),
        };
        if push {
            // A URL is given a throwaway remote of its own, so `pushInsteadOf` applies to it too.
            let as_remote = format!("remote.gea-target.url={name}");
            return if name.contains("://") {
                self.stdout_of(&["-c", &as_remote, "remote", "get-url", "--push", "gea-target"])
            } else {
                self.stdout_of(&["remote", "get-url", "--push", &name])
            };
        }
        self.stdout_of(&["ls-remote", "--get-url", &name])
    }

    /// The remote a bare fetch, pull or push uses, as git picks it.
    fn default_remote(&self, push: bool) -> String {
        let branch = self.current_branch().ok().flatten();
        let get = |key: String| self.config_get(&key).ok().flatten();
        let mut keys = Vec::new();
        if push {
            keys.extend(branch.iter().map(|b| format!("branch.{b}.pushRemote")));
            keys.push("remote.pushDefault".to_owned());
        }
        keys.extend(branch.iter().map(|b| format!("branch.{b}.remote")));
        keys.into_iter().find_map(get).unwrap_or_else(|| "origin".to_owned())
    }

    /// git's stdout for `args`, trimmed, when it succeeds with some. Run directly, not through
    /// [`GitCtx::exec`]: it is how [`GitCli::with_redirect_hint`] looks a remote up, and must not
    /// be explained, or announced, as a network command itself.
    fn stdout_of(&self, args: &[&str]) -> Option<String> {
        let argv: Vec<OsString> = args.iter().map(OsString::from).collect();
        let mut cmd = self.command(&argv);
        cmd.env("LC_ALL", "C");
        let out = output_within(cmd, self.time_limit).ok()?;
        let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        (out.status.success() && !text.is_empty()).then_some(text)
    }

    fn command(&self, argv: &[OsString]) -> Command {
        #[cfg(not(test))]
        let cmd = Command::new("git");
        // The unit tests are often run by git, which then names the repository it is in.
        #[cfg(test)]
        let cmd = gea_testenv::git();
        self.command_from(cmd, argv)
    }

    /// [`GitCli::command`], made from `cmd`.
    fn command_from(&self, mut cmd: Command, argv: &[OsString]) -> Command {
        cmd.envs(self.inherited.iter().map(|(k, v)| (k, v)));
        if let Some(dir) = &self.cwd {
            cmd.current_dir(dir);
        }
        // In a directory gea chose (another checkout, a worktree, `--cwd`), the repository is
        // that directory's: see [`REPOSITORY_ENV`]. Run where gea itself was started, git keeps
        // the environment it was given, which may name the repository on purpose
        // (`GIT_DIR=~/.dotfiles gea …`); nothing gea asks of that repository goes through `-C`.
        if self.cwd.is_some() {
            find_repository_from_dir(&mut cmd);
        }
        cmd.args(self.trusted.git_args());
        // No gpg lines among a `log` or `show` gea parses, whatever the user's configuration
        // says: with `log.showSignature`, git prints them on stdout beside the commits.
        cmd.args(QUIET_SIGNATURES);
        if self.may_prompt.is_some_and(|may| !may()) {
            cmd.args(NO_PROMPT_ARGS)
                .env("GIT_TERMINAL_PROMPT", "0")
                .env("GCM_INTERACTIVE", "never");
            cmd.env("GIT_ASKPASS", REFUSING_ASKPASS)
                .env("SSH_ASKPASS", REFUSING_ASKPASS)
                .env("SSH_ASKPASS_REQUIRE", "force");
        }
        cmd.args(argv)
            // Do not take index.lock for a read: it races with an editor's background
            // `git status` and can make an `gea` invocation fail for no reason. Harmless on a
            // write, which takes the locks it actually needs explicitly.
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_PAGER", "cat")
            .stdin(Stdio::null());
        cmd
    }
}

/// Why git stopped at a redirect, and what to do: the second half of
/// [`GitCli::with_redirect_hint`]'s hint.
const REDIRECT_HINT: &str = "certificate checks are off for this instance, so git follows no \
     redirect from it: one could lead to another host with checks still off. For a renamed or \
     moved repository, point the remote at its new address (git remote set-url REMOTE NEW-URL); \
     otherwise trust the instance's CA (gea config set ca_file /path/to/ca.pem) and turn the \
     checks back on, so redirects are followed and verified.";

/// Whether git subcommand `sub` reaches a remote over the network.
fn is_network(sub: &str) -> bool {
    ["clone", "fetch", "pull", "push", "ls-remote"].contains(&sub)
}

/// The git subcommand `argv` runs: its first word that is not a global option or the value of
/// one (`-c key=value`, `-C dir`).
fn subcommand(argv: &[OsString]) -> Option<&str> {
    let mut words = argv.iter().filter_map(|a| a.to_str());
    while let Some(word) = words.next() {
        match word {
            "-c" | "-C" | "--git-dir" | "--work-tree" | "--namespace" => {
                words.next();
            }
            w if w.starts_with('-') => {}
            w => return Some(w),
        }
    }
    None
}

/// The word a network subcommand acts on — a remote's name or a URL: the first word after the
/// subcommand that is not an option. gea's own specs put only value-less options before it
/// (`--force`, `--prune`, `-u`), so none is mistaken for it.
fn target(argv: &[OsString]) -> Option<&str> {
    let sub = subcommand(argv)?;
    let mut words = argv.iter().filter_map(|a| a.to_str());
    words.find(|w| *w == sub)?;
    words.find(|w| !w.starts_with('-'))
}

impl GitCtx for GitCli {
    /// Asked of the `git` on `PATH` once per process, and remembered: it is the same program
    /// for every checkout, and a dry run may build many contexts.
    fn git_version(&self) -> Option<super::GitVersion> {
        static VERSION: std::sync::OnceLock<Option<super::GitVersion>> = std::sync::OnceLock::new();
        *VERSION.get_or_init(|| {
            let out = self.try_run(&["version"]).ok()?;
            super::GitVersion::parse(&out.stdout)
        })
    }

    /// Given to git only where it runs in gea's own directory ([`find_repository_from_dir`]
    /// removes it elsewhere): one [`GitCli::with_inherited_env`] names, else gea's own. git takes
    /// a relative one from the directory it was started in, which here is gea's own (no `cwd`).
    fn named_common_dir(&self) -> Option<PathBuf> {
        if self.cwd.is_some() {
            return None;
        }
        let named = self
            .inherited
            .iter()
            .rev()
            .find(|(k, _)| k == "GIT_COMMON_DIR")
            .map(|(_, v)| v.clone())
            .or_else(own_common_dir)
            .filter(|d| !d.is_empty())?;
        let named = PathBuf::from(named);
        Some(std::env::current_dir().map_or_else(|_| named.clone(), |cwd| cwd.join(&named)))
    }

    fn exec(&self, argv: &[OsString], io: GitIo) -> Result<GitOutput> {
        if subcommand(argv).is_some_and(is_network) {
            self.trusted.network_git_starting();
        }
        let mut cmd = self.command(argv);
        match io {
            GitIo::Capture => {
                // `LC_ALL=C` only here. Captured output is output we parse or match against —
                // `AgitRemedy::from_stderr` looks for "non-fast-forward", `is_clean()` looks at porcelain
                // status — and under a translated locale those matches silently stop working,
                // which is a bug nobody would ever report because it looks like the feature
                // simply does not exist. Inherited output goes straight to the user, so it
                // stays in the user's own language; see the other arm.
                cmd.env("LC_ALL", "C");
                let out =
                    output_within(cmd, self.time_limit).map_err(|e| stopped_error(argv, e))?;
                Ok(self.with_redirect_hint(
                    argv,
                    GitIo::Capture,
                    GitOutput {
                        ok: out.status.success(),
                        code: out.status.code(),
                        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
                        hint: None,
                    },
                ))
            }
            GitIo::Inherit => {
                // Deliberately *not* `LC_ALL=C`: this is `clone` and `fetch`, whose progress
                // meter the user reads. Forcing the C locale would un-translate it for
                // everyone who set a locale, to no benefit — nothing parses it.
                //
                // git's own text goes straight to the terminal, past gea's masking of what was
                // typed (`http::redact::Typed`): git masks a URL's userinfo itself, gea puts no
                // typed credential in an address it hands git (a credential reaches git through
                // its helper), and what follows `--` is git's own.
                let status = cmd
                    .stdout(Stdio::inherit())
                    .stderr(Stdio::inherit())
                    .status()
                    .map_err(spawn_error)?;
                Ok(self.with_redirect_hint(
                    argv,
                    GitIo::Inherit,
                    GitOutput {
                        ok: status.success(),
                        code: status.code(),
                        // Nothing was captured; git already printed it.
                        stdout: String::new(),
                        stderr: String::new(),
                        hint: None,
                    },
                ))
            }
        }
    }

    fn git_dir(&self) -> Result<Option<PathBuf>> {
        let out = self.try_run(&["rev-parse", "--git-dir"])?;
        let dir = out.stdout.trim();
        Ok(if out.ok && !dir.is_empty() { Some(PathBuf::from(dir)) } else { None })
    }

    fn remotes(&self) -> Result<Vec<Remote>> {
        let out = self.try_run(&["remote", "-v"])?;
        if !out.ok {
            return Ok(Vec::new());
        }
        Ok(parse_remote_v(&out.stdout))
    }

    fn config_get(&self, key: &str) -> Result<Option<String>> {
        let out = self.try_run(&["config", "--get", key])?;
        Ok(if out.ok { Some(out.stdout.trim().to_owned()) } else { None })
    }

    fn config_get_regexp(&self, pattern: &str) -> Result<Vec<(String, String)>> {
        let out = self.try_run(&["config", "--get-regexp", pattern])?;
        if !out.ok {
            // Exit 1 simply means no key matched.
            return Ok(Vec::new());
        }
        Ok(out
            .stdout
            .lines()
            .filter_map(|l| l.split_once(' '))
            .map(|(k, v)| (k.to_owned(), v.trim().to_owned()))
            .collect())
    }

    fn config_set_local(&self, key: &str, value: &str) -> Result<()> {
        let out = self.try_run(&["config", "--local", key, value])?;
        if !out.ok {
            return Err(super::failed(&["config", "--local", key, value], &out));
        }
        Ok(())
    }

    fn config_unset_local(&self, key: &str) -> Result<()> {
        let out = self.try_run(&["config", "--local", "--unset", key])?;
        // git exits 5 for "the key did not exist", which is success for an idempotent unset.
        // Matching on the exit code rather than on empty stderr, because a *real* failure with
        // a quiet git would otherwise be swallowed.
        if !out.ok && out.code != Some(5) {
            return Err(super::failed(&["config", "--local", "--unset", key], &out));
        }
        Ok(())
    }

    fn current_branch(&self) -> Result<Option<String>> {
        // `symbolic-ref`, which every git has (`branch --show-current` is git 2.22's): it fails,
        // quietly, on a detached HEAD, and names the branch of an unborn one too.
        let out = self.try_run(&["symbolic-ref", "--quiet", "HEAD"])?;
        let name = out.stdout.trim().strip_prefix("refs/heads/").unwrap_or_default();
        Ok(if out.ok && !name.is_empty() { Some(name.to_owned()) } else { None })
    }

    fn remote_head(&self, remote: &str) -> Result<Option<String>> {
        let refname = format!("refs/remotes/{remote}/HEAD");
        let out = self.try_run(&["symbolic-ref", &refname])?;
        if !out.ok {
            return Ok(None);
        }
        // refs/remotes/origin/main -> main
        Ok(out.stdout.trim().rsplit('/').next().filter(|s| !s.is_empty()).map(str::to_owned))
    }
}

/// `git` itself could not be started. Distinguished from "git ran and refused", because the
/// remedy is completely different and a caller that conflates them prints the wrong one.
fn spawn_error(e: std::io::Error) -> Error {
    if e.kind() == std::io::ErrorKind::NotFound {
        return usage(
            "`git` was not found on PATH; install git, or pass -R owner/name to skip repository \
             detection",
        );
    }
    Error::new(ErrorKind::Io(e))
}

/// Parses `git remote -v` output.
///
/// ```text
/// origin  https://git.example.org/o/r.git (fetch)
/// origin  ssh://git@git.example.org/o/r.git (push)
/// ```
///
/// The separator is a tab, but the URL may itself contain spaces (a local path remote), so
/// the trailing `(fetch)`/`(push)` marker is stripped from the end rather than split on.
pub(super) fn parse_remote_v(out: &str) -> Vec<Remote> {
    let mut by_name: BTreeMap<String, Remote> = BTreeMap::new();
    for line in out.lines() {
        let Some((name, rest)) = line.split_once('\t') else {
            continue;
        };
        let rest = rest.trim_end();
        let (url, kind) = match rest.rsplit_once(' ') {
            Some((u, k)) => (u.trim(), k),
            None => (rest, ""),
        };
        let entry = by_name.entry(name.to_owned()).or_insert_with(|| Remote {
            name: name.to_owned(),
            fetch: None,
            push: None,
            push_urls: Vec::new(),
        });
        match kind {
            "(fetch)" => entry.fetch = Some(url.to_owned()),
            // One line per push URL: the first is `push`, and every one is kept.
            "(push)" => {
                entry.push.get_or_insert_with(|| url.to_owned());
                entry.push_urls.push(url.to_owned());
            }
            // No marker at all: treat it as both, so a future git format change degrades
            // into something usable rather than into "no remotes".
            _ => {
                let whole = rest.to_owned();
                entry.fetch.get_or_insert_with(|| whole.clone());
                if entry.push.is_none() {
                    entry.push_urls.push(whole.clone());
                }
                entry.push.get_or_insert(whole);
            }
        }
    }
    by_name.into_values().collect()
}

/// `cmd`'s output, as [`Command::output`] gives it, but stopped (and an error of kind
/// `TimedOut`) once it has run longer than `limit`. Its stdout and stderr are read as it runs,
/// so a process that writes a lot cannot block on a full pipe.
///
/// git stays in gea's own process group, so Ctrl-C reaches it as usual. At the limit only git
/// itself is stopped, by its own handle while it is still this run's unreaped child. Once git has
/// exited, whatever it wrote is kept: a pipe that something it started still holds open is given
/// [`DRAIN_GRACE`], then left to its reader thread, which ends when that process closes it.
/// Nothing is signalled after git has been reaped.
fn output_within(
    mut cmd: Command,
    limit: Option<std::time::Duration>,
) -> std::io::Result<std::process::Output> {
    let Some(limit) = limit else { return cmd.output() };
    let mut child =
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    // Each pipe is read into a buffer shared with this thread, chunk by chunk, so what has been
    // read is there whenever it is taken; the channel says the pipe has closed.
    type Shared = std::sync::Arc<std::sync::Mutex<Vec<u8>>>;
    let drain = |pipe: Option<Box<dyn std::io::Read + Send>>| {
        let buf: Shared = std::sync::Arc::default();
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let filled = std::sync::Arc::clone(&buf);
        std::thread::spawn(move || {
            if let Some(pipe) = pipe {
                read_into(pipe, &filled);
            }
            let _ = tx.send(());
        });
        (buf, rx)
    };
    let stdout = drain(child.stdout.take().map(|p| Box::new(p) as Box<dyn std::io::Read + Send>));
    let stderr = drain(child.stderr.take().map(|p| Box::new(p) as Box<dyn std::io::Read + Send>));
    let deadline = std::time::Instant::now() + limit;
    // Stopped by its own handle, and reaped on a thread of its own: a git in an uninterruptible
    // wait (a stalled network filesystem) dies only once that returns, and the TAB that is
    // waiting must not wait for that.
    let stop = |mut child: std::process::Child| {
        let _ = child.kill();
        let _ = std::thread::Builder::new().name("git-reap".into()).spawn(move || {
            let _ = child.wait();
        });
    };
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => {
                stop(child);
                return Err(e);
            }
        }
        if std::time::Instant::now() >= deadline {
            stop(child);
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("stopped after it ran longer than {}ms", limit.as_millis()),
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    // Each pipe on its own: one still held open is waited for until the grace ends, and then
    // whatever was read from it by then is kept.
    let grace_ends = std::time::Instant::now() + DRAIN_GRACE;
    let take = |(buf, closed): &(Shared, std::sync::mpsc::Receiver<()>)| {
        let _ =
            closed.recv_timeout(grace_ends.saturating_duration_since(std::time::Instant::now()));
        buf.lock().map(|b| b.clone()).unwrap_or_default()
    };
    let stdout = take(&stdout);
    let stderr = take(&stderr);
    Ok(std::process::Output { status, stdout, stderr })
}

/// Read `pipe` to its end into `buf`, chunk by chunk, so what has arrived is there whenever it is
/// taken; a read a signal interrupted is tried again.
fn read_into(mut pipe: impl std::io::Read, buf: &std::sync::Mutex<Vec<u8>>) {
    let mut chunk = [0u8; 8192];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) => return,
            Ok(n) => {
                if let Ok(mut b) = buf.lock() {
                    b.extend_from_slice(&chunk[..n]);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

/// How long the output of a git that has exited is waited for, once it has: what is left in
/// the pipes is read at once, unless something git started holds them open.
const DRAIN_GRACE: std::time::Duration = std::time::Duration::from_millis(100);

/// A git that ran past its time limit and was stopped ([`output_within`]): a git failure naming
/// the command, rather than git not starting.
fn stopped_error(argv: &[OsString], e: std::io::Error) -> Error {
    if e.kind() != std::io::ErrorKind::TimedOut {
        return spawn_error(e);
    }
    Error::new(ErrorKind::GitFailed {
        command: format!("git {}", super::scrub::argv(argv)),
        stderr: e.to_string(),
        status: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: completion waiting as long as git took (a checkout on a stalled
    /// network filesystem, a slow `fsmonitor` hook) before offering anything. A git given a time
    /// limit is stopped at it, and the call fails, so completion goes on without it.
    #[cfg(unix)]
    #[test]
    fn a_time_limit_stops_a_slow_process() {
        let mut slow = gea_testenv::command("sh");
        slow.args(["-c", "sleep 5"]);
        let started = std::time::Instant::now();
        let e = output_within(slow, Some(std::time::Duration::from_millis(200))).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::TimedOut);
        assert!(started.elapsed() < std::time::Duration::from_secs(3), "{:?}", started.elapsed());
        let mut quick = gea_testenv::command("sh");
        quick.args(["-c", "echo ok"]);
        let out = output_within(quick, Some(std::time::Duration::from_secs(5))).unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "ok\n");
    }

    /// Bug this prevents: a git that exits while something it started (a hook's background
    /// job) still holds its stdout keeping completion waiting until that ends, past the limit,
    /// since the output was read until every writer had closed it.
    #[cfg(unix)]
    #[test]
    fn a_process_left_holding_the_output_does_not_outlast_the_limit() {
        let mut cmd = gea_testenv::command("sh");
        cmd.args(["-c", "sleep 5 & echo ok"]);
        let started = std::time::Instant::now();
        let _ = output_within(cmd, Some(std::time::Duration::from_millis(500)));
        assert!(started.elapsed() < std::time::Duration::from_secs(3), "{:?}", started.elapsed());
    }

    /// Bug this prevents: a git stopped at its time limit reported as git not starting (an I/O
    /// error), with nothing to say which command or why. It is a git failure that names the
    /// command and says it was stopped.
    #[cfg(unix)]
    #[test]
    fn a_stopped_git_is_a_git_failure_naming_the_command() {
        let git = GitCli::new().with_time_limit(std::time::Duration::from_millis(200));
        let argv: Vec<OsString> =
            ["-c", "alias.slow=!sleep 5", "slow"].iter().map(OsString::from).collect();
        let e = git.exec(&argv, GitIo::Capture).expect_err("stopped");
        let ErrorKind::GitFailed { command, stderr, status } = e.kind() else {
            panic!("{e:?}");
        };
        assert!(command.contains("slow"), "{command}");
        assert!(stderr.contains("stopped"), "{stderr}");
        assert_eq!(*status, None);
    }

    /// Bug this prevents: git's output cut short at a read a signal interrupted, which is not
    /// the end of it: such a read is tried again.
    #[test]
    fn an_interrupted_read_is_tried_again() {
        struct Flaky(Vec<std::io::Result<&'static [u8]>>);
        impl std::io::Read for Flaky {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                match self.0.pop() {
                    None => Ok(0),
                    Some(Err(e)) => Err(e),
                    Some(Ok(bytes)) => {
                        out[..bytes.len()].copy_from_slice(bytes);
                        Ok(bytes.len())
                    }
                }
            }
        }
        let interrupted = || std::io::Error::from(std::io::ErrorKind::Interrupted);
        let pipe = Flaky(vec![Ok(b"rest"), Err(interrupted()), Ok(b"start ")]);
        let buf = std::sync::Mutex::new(Vec::new());
        read_into(pipe, &buf);
        assert_eq!(buf.into_inner().unwrap(), b"start rest");
    }

    /// Bug this prevents: what git wrote lost because something it started still held the pipe
    /// at the end of the grace: the reader had read it, but its buffer was dropped with the wait.
    #[cfg(unix)]
    #[test]
    fn output_read_before_the_grace_ends_is_kept() {
        let mut cmd = gea_testenv::command("sh");
        cmd.args(["-c", "sleep 5 & echo ok"]);
        let out = output_within(cmd, Some(std::time::Duration::from_secs(4))).expect("its output");
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout), "ok\n");
    }

    /// Bug this prevents: a git that exited 0 with its output in hand reported as timed out,
    /// because something it started still held the other pipe: the output that had arrived was
    /// dropped with the wait for the rest.
    #[cfg(unix)]
    #[test]
    fn an_exited_process_keeps_the_output_that_arrived() {
        let mut cmd = gea_testenv::command("sh");
        cmd.args(["-c", "echo ok; (sleep 5 >/dev/null &)"]);
        let started = std::time::Instant::now();
        let out = output_within(cmd, Some(std::time::Duration::from_secs(4))).expect("its output");
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout), "ok\n");
        assert!(started.elapsed() < std::time::Duration::from_secs(2), "{:?}", started.elapsed());
    }

    /// Bug this prevents: a git that has exited, while something it started holds its output,
    /// keeping completion waiting for the rest of the limit. Once git has exited, its output is
    /// waited for only a moment.
    #[cfg(unix)]
    #[test]
    fn an_exited_process_is_not_waited_on_for_the_rest_of_the_limit() {
        let mut cmd = gea_testenv::command("sh");
        cmd.args(["-c", "sleep 5 & echo ok"]);
        let started = std::time::Instant::now();
        let _ = output_within(cmd, Some(std::time::Duration::from_secs(4)));
        assert!(started.elapsed() < std::time::Duration::from_secs(2), "{:?}", started.elapsed());
    }

    use crate::context::git::{Checkout, in_the_way};

    /// The arguments of `git fetch origin` as `git` builds them, without [`QUIET_SIGNATURES`],
    /// which every one carries (asserted here once).
    fn args_of(git: &GitCli) -> Vec<String> {
        let mut args: Vec<String> = git
            .command(&[OsString::from("fetch"), OsString::from("origin")])
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let at = args.windows(2).position(|w| w == QUIET_SIGNATURES).expect("quiet signatures");
        args.drain(at..at + 2);
        args
    }

    /// Bug this prevents: `--insecure-skip-tls-verify` reaching the API client but not the
    /// `git clone`/`fetch`/`push` the same command runs. The roots precede the subcommand, or
    /// git reads them as the subcommand's own options; with none, nothing is added.
    #[test]
    fn trusted_roots_reach_every_git_invocation_before_the_subcommand() {
        assert_eq!(args_of(&GitCli::new()), ["fetch", "origin"]);
        let roots = TrustedRoots::for_instance(
            "https://git.example.org/gitea/api/v1",
            super::super::trust::GitTls {
                insecure: crate::config::Insecure::SkipVerification,
                ..Default::default()
            },
        );
        assert_eq!(
            args_of(&GitCli::in_dir("/tmp").with_trusted_roots(roots)),
            [
                "-c",
                "http.https://git.example.org/gitea/.sslVerify=false",
                "-c",
                "http.https://git.example.org/gitea/.followRedirects=false",
                "fetch",
                "origin"
            ]
        );
    }

    #[test]
    fn the_subcommand_and_its_target_are_found_past_options() {
        let argv = |a: &[&str]| a.iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(subcommand(&argv(&["clone", "u"])), Some("clone"));
        assert_eq!(
            subcommand(&argv(&["-c", "a=b", "-C", "d", "--no-pager", "fetch"])),
            Some("fetch")
        );
        assert_eq!(subcommand(&argv(&["-c", "a=b"])), None);
        assert_eq!(target(&argv(&["fetch", "--force", "--prune", "up", "main"])), Some("up"));
        assert_eq!(target(&argv(&["push", "-u", "origin", "HEAD"])), Some("origin"));
        assert_eq!(
            target(&argv(&["clone", "https://h/o/r.git", "dir"])),
            Some("https://h/o/r.git")
        );
        assert_eq!(target(&argv(&["fetch"])), None);
    }

    /// Bug this prevents: `gea repo clone --no-input` hanging, because git, or the ssh it runs,
    /// asks for a password on the terminal whatever gea was told. A context whose gate says no
    /// points every askpass at one that answers no, and has ssh use it even on a terminal. One
    /// whose gate says yes, or that has none, is git's own, an inherited askpass included.
    #[test]
    fn a_git_that_may_not_prompt_has_only_an_askpass_that_answers_no() {
        let argv = [OsString::from("fetch"), OsString::from("origin")];
        let env_of = |git: &GitCli| -> Vec<(String, Option<String>)> {
            let mut env: Vec<_> = git
                .command(&argv)
                .get_envs()
                .map(|(k, v)| {
                    (k.to_string_lossy().into_owned(), v.map(|v| v.to_string_lossy().into_owned()))
                })
                .filter(|(k, _)| {
                    k.contains("ASKPASS") || k == "GIT_TERMINAL_PROMPT" || k == "GCM_INTERACTIVE"
                })
                .collect();
            env.sort();
            env
        };
        let set = |k: &str, v: &str| (k.to_owned(), Some(v.to_owned()));
        let refusing = GitCli::new().prompting_when(|| false);
        assert_eq!(
            args_of(&refusing),
            ["-c", "core.askPass=", "-c", "credential.interactive=false", "fetch", "origin"]
        );
        assert_eq!(
            env_of(&refusing),
            [
                set("GCM_INTERACTIVE", "never"),
                set("GIT_ASKPASS", "false"),
                set("GIT_TERMINAL_PROMPT", "0"),
                set("SSH_ASKPASS", "false"),
                set("SSH_ASKPASS_REQUIRE", "force"),
            ]
        );
        for git in [GitCli::new(), GitCli::new().prompting_when(|| true)] {
            assert_eq!(args_of(&git), ["fetch", "origin"]);
            assert!(env_of(&git).is_empty());
        }
    }

    /// Bug this prevents: `pr backport` run from a hook, an `!` alias or `rebase --exec` in a
    /// linked worktree, where git has set `GIT_DIR` and `GIT_WORK_TREE`: its cherry-pick in the
    /// backport's own worktree found the user's checkout through them, and committed onto the
    /// branch checked out there. A git gea runs in a directory it chose, or with `-C`, finds that
    /// directory's repository; one run where gea was started keeps the environment it was given.
    #[test]
    fn a_git_run_in_another_directory_does_not_inherit_the_repository_from_the_environment() {
        let removed = |git: &GitCli, argv: &[&str]| -> Vec<String> {
            let argv: Vec<OsString> = argv.iter().map(OsString::from).collect();
            // Never run, only read: what gea's own git is given, without what the tests'
            // `gea_testenv::git` takes away besides.
            let mut gone: Vec<String> = git
                .command_from(Command::new("true"), &argv)
                .get_envs()
                .filter(|(_, v)| v.is_none())
                .map(|(k, _)| k.to_string_lossy().into_owned())
                .collect();
            gone.sort();
            gone
        };
        let mut every: Vec<String> = REPOSITORY_ENV.iter().map(|v| (*v).to_owned()).collect();
        every.sort();
        assert_eq!(removed(&GitCli::in_dir("/elsewhere"), &["cherry-pick", "x"]), every);
        assert!(removed(&GitCli::new(), &["cherry-pick", "x"]).is_empty());
    }

    /// `git` in `dir`, which must succeed.
    fn git_ok(dir: &Path, args: &[&str]) {
        let out = find_repository_from_dir(gea_testenv::git().current_dir(dir))
            .args(["-c", "user.name=t", "-c", "user.email=t@example.org"])
            .args(args)
            .output()
            .expect("git runs");
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    /// A repository on `main` whose branch `other` tracks `local.toml` and `dir/f`, while the
    /// work tree holds an ignored `local.toml` and an ignored *file* named `dir`, where `other`
    /// needs a directory. Answers its root.
    fn ignored_in_the_way_of_other() -> tempfile::TempDir {
        let repo = tempfile::tempdir().expect("a scratch directory");
        let root = repo.path();
        git_ok(root, &["init", "-q", "-b", "main"]);
        std::fs::create_dir(root.join("sub")).expect("a subdirectory");
        std::fs::write(root.join("sub/keep.txt"), "k\n").expect("a tracked file");
        git_ok(root, &["add", "."]);
        git_ok(root, &["commit", "-q", "-m", "base"]);
        git_ok(root, &["checkout", "-q", "-b", "other"]);
        std::fs::create_dir(root.join("dir")).expect("dir/");
        std::fs::write(root.join("dir/f"), "theirs\n").expect("the target's dir/f");
        std::fs::write(root.join("local.toml"), "theirs\n").expect("the target's file");
        git_ok(root, &["add", "."]);
        git_ok(root, &["commit", "-q", "-m", "track local.toml and dir/f"]);
        git_ok(root, &["checkout", "-q", "main"]);
        std::fs::write(root.join(".git/info/exclude"), "local.toml\ndir\n").expect("ignore");
        std::fs::write(root.join("local.toml"), "mine\n").expect("the ignored file");
        std::fs::write(root.join("dir"), "mine\n").expect("a file where a directory goes");
        repo
    }

    /// Bug this prevents: git replacing ignored files a checkout or a fast-forward brings in,
    /// which a guard predicting it missed from a subdirectory, under `diff.relative`, or for a
    /// file where the target needs a directory. git itself refuses now, naming every one, from
    /// wherever gea runs, and nothing is touched.
    #[test]
    fn git_refuses_to_overwrite_ignored_files_from_anywhere() {
        let repo = ignored_in_the_way_of_other();
        let root = repo.path();
        git_ok(root, &["config", "diff.relative", "true"]);
        for dir in [root.to_path_buf(), root.join("sub")] {
            let git = GitCli::in_dir(&dir);
            let e = git.checkout(&Checkout::Rev("other".into())).expect_err("in the way");
            assert_eq!(in_the_way(&e).unwrap(), ["dir", "local.toml"], "from {dir:?}");
            let e = git.merge_ff_only("other").expect_err("in the way, not diverged");
            assert_eq!(in_the_way(&e).unwrap(), ["dir", "local.toml"], "from {dir:?}");
            let reset = Checkout::new_branch("main").from_point("other").forced(true);
            let e = git.checkout(&reset).expect_err("in the way");
            assert_eq!(in_the_way(&e).unwrap(), ["dir", "local.toml"], "from {dir:?}");
        }
        assert_eq!(std::fs::read_to_string(root.join("local.toml")).unwrap(), "mine\n");
        assert_eq!(std::fs::read_to_string(root.join("dir")).unwrap(), "mine\n");
        let git = GitCli::in_dir(root);
        assert_eq!(git.current_branch().unwrap().as_deref(), Some("main"));
        // Moved aside, the same commands go through.
        std::fs::remove_file(root.join("local.toml")).expect("move it aside");
        std::fs::remove_file(root.join("dir")).expect("move it aside");
        assert!(git.merge_ff_only("other").unwrap(), "a fast-forward");
    }

    /// Bug this prevents: a fast-forward git refused because it would remove untracked files
    /// (`f`, deleted from the index and kept on disk, which the target deletes) read as a
    /// divergence, so the caller could not name them. It is git's failure, naming them.
    #[test]
    fn a_fast_forward_that_would_remove_untracked_files_is_refused_naming_them() {
        let repo = tempfile::tempdir().expect("a scratch directory");
        let root = repo.path();
        git_ok(root, &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("f"), "mine\n").expect("f");
        git_ok(root, &["add", "."]);
        git_ok(root, &["commit", "-q", "-m", "base"]);
        git_ok(root, &["checkout", "-q", "-b", "other"]);
        git_ok(root, &["rm", "-q", "f"]);
        git_ok(root, &["commit", "-q", "-m", "no f"]);
        git_ok(root, &["checkout", "-q", "main"]);
        git_ok(root, &["rm", "-q", "--cached", "f"]);
        let git = GitCli::in_dir(root);
        let e = git.merge_ff_only("other").expect_err("f would be removed");
        assert_eq!(super::super::removed_in_the_way(&e).unwrap(), ["f"]);
        assert_eq!(std::fs::read_to_string(root.join("f")).unwrap(), "mine\n");
    }

    /// A repository on `main` with a branch `src` of two commits, `one` and `two`, each adding
    /// that file; committer identity set in the repository, so a pick needs nothing from the
    /// environment (CI has no global identity, and a pick git cannot commit stops elsewhere).
    fn two_to_pick() -> tempfile::TempDir {
        let repo = tempfile::tempdir().expect("a scratch directory");
        let root = repo.path();
        git_ok(root, &["init", "-q", "-b", "main"]);
        git_ok(root, &["config", "user.name", "t"]);
        git_ok(root, &["config", "user.email", "t@example.org"]);
        std::fs::write(root.join("a"), "a\n").expect("a");
        git_ok(root, &["add", "a"]);
        git_ok(root, &["commit", "-q", "-m", "a"]);
        git_ok(root, &["checkout", "-q", "-b", "src"]);
        for name in ["one", "two"] {
            std::fs::write(root.join(name), "x\n").expect("a file");
            git_ok(root, &["add", name]);
            git_ok(root, &["commit", "-q", "-m", name]);
        }
        git_ok(root, &["checkout", "-q", "main"]);
        repo
    }

    /// A cherry-pick sequence is in progress however it stopped, whatever state files this git
    /// leaves for it: before a commit began (an untracked file in the way, where git keeps only
    /// the sequence), and on a commit (a conflict, where it keeps the commit being picked too).
    /// Either way `cherry-pick --abort` ends it.
    #[test]
    fn a_stopped_cherry_pick_sequence_is_in_progress_however_it_stopped() {
        // Stopped on an untracked file in the way of `two`.
        let repo = two_to_pick();
        let root = repo.path();
        std::fs::write(root.join("two"), "mine\n").expect("untracked, in the way");
        let git = GitCli::in_dir(root);
        assert!(!git.cherry_pick_in_progress().unwrap());
        let picked = git.try_run(&["cherry-pick", "src~1", "src"]).unwrap();
        assert!(!picked.ok, "stopped on two");
        assert!(git.cherry_pick_in_progress().unwrap(), "the sequence is in progress");
        assert!(git.run(&["cherry-pick", "--abort"]).is_ok());
        assert!(!git.cherry_pick_in_progress().unwrap());

        // Stopped on a conflict in `two`.
        let repo = two_to_pick();
        let root = repo.path();
        std::fs::write(root.join("two"), "mine\n").expect("a clashing file");
        git_ok(root, &["add", "two"]);
        git_ok(root, &["commit", "-q", "-m", "mine"]);
        let git = GitCli::in_dir(root);
        let picked = git.try_run(&["cherry-pick", "src~1", "src"]).unwrap();
        assert!(!picked.ok, "stopped on two");
        assert!(git.cherry_pick_in_progress().unwrap(), "the conflicted pick is in progress");
        assert!(git.run(&["cherry-pick", "--abort"]).is_ok());
        assert!(!git.cherry_pick_in_progress().unwrap());
    }

    /// Bug this prevents: `repo sync -f` in a fork clone moving `main` with `checkout -B main
    /// upstream/main`, which rewrites `main`'s upstream to the parent, so the next `git push`
    /// went there. `--no-track` leaves `branch.main.remote` and `.merge` as they were.
    #[test]
    fn a_no_track_reset_keeps_the_branch_upstream() {
        let repo = tempfile::tempdir().expect("a scratch directory");
        let root = repo.path();
        git_ok(root, &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("a"), "a\n").expect("a");
        git_ok(root, &["add", "a"]);
        git_ok(root, &["commit", "-q", "-m", "a"]);
        git_ok(root, &["update-ref", "refs/remotes/upstream/main", "HEAD"]);
        git_ok(root, &["config", "remote.upstream.url", "https://example.org/parent.git"]);
        git_ok(root, &["config", "remote.upstream.fetch", "+refs/heads/*:refs/remotes/upstream/*"]);
        git_ok(root, &["config", "branch.main.remote", "origin"]);
        git_ok(root, &["config", "branch.main.merge", "refs/heads/main"]);
        let git = GitCli::in_dir(root);
        let reset = Checkout::new_branch("main").from_point("upstream/main").forced(true);
        git.checkout(&reset.clone().no_track()).expect("the reset");
        assert_eq!(git.config_get("branch.main.remote").unwrap().as_deref(), Some("origin"));
        assert_eq!(
            git.config_get("branch.main.merge").unwrap().as_deref(),
            Some("refs/heads/main")
        );
        // Without it, git rewrites the upstream: the bug.
        git.checkout(&reset).expect("the reset");
        assert_eq!(git.config_get("branch.main.remote").unwrap().as_deref(), Some("upstream"));
    }

    /// A branch a rebase is stopped on in another worktree has a detached `HEAD` there, so it
    /// is checked out nowhere by `worktree list`, and yet git refuses to move or delete it:
    /// `branch_in_use` finds it as git's own check does (the rebase's `head-name`, or the
    /// branch a bisect started from), naming that worktree.
    #[test]
    fn a_branch_a_rebase_is_stopped_on_elsewhere_is_in_use() {
        let repo = tempfile::tempdir().expect("a scratch directory");
        let root = repo.path().join("main");
        std::fs::create_dir(&root).unwrap();
        git_ok(&root, &["init", "-q", "-b", "main"]);
        git_ok(&root, &["config", "user.name", "t"]);
        git_ok(&root, &["config", "user.email", "t@example.org"]);
        std::fs::write(root.join("a"), "a\n").unwrap();
        git_ok(&root, &["add", "a"]);
        git_ok(&root, &["commit", "-q", "-m", "a"]);
        git_ok(&root, &["branch", "topic"]);
        std::fs::write(root.join("a"), "main\n").unwrap();
        git_ok(&root, &["commit", "-q", "-am", "main"]);
        let other = repo.path().join("other");
        git_ok(&root, &["worktree", "add", "-q", other.to_str().unwrap(), "topic"]);
        std::fs::write(other.join("a"), "topic\n").unwrap();
        git_ok(&other, &["commit", "-q", "-am", "topic"]);
        let rebase = find_repository_from_dir(gea_testenv::git().current_dir(&other))
            .args(["-c", "user.name=t", "-c", "user.email=t@example.org", "rebase", "main"])
            .output()
            .unwrap();
        assert!(!rebase.status.success(), "stopped on the conflict");
        let git = GitCli::in_dir(&root);
        assert_eq!(git.worktree_of("topic").unwrap(), None, "HEAD is detached there");
        let at = git.branch_in_use("topic").unwrap().map(|p| p.canonicalize().unwrap());
        assert_eq!(at, Some(other.canonicalize().unwrap()));
        assert_eq!(
            git.branch_in_use("main").unwrap().map(|p| p.canonicalize().unwrap()),
            Some(root.canonicalize().unwrap())
        );
        assert_eq!(git.branch_in_use("nothing").unwrap(), None);
    }

    /// A checkout names a revision, never a path: `docs`, with no branch of that name but a
    /// directory, is refused rather than read as a pathspec that would replace the edits in it.
    #[test]
    fn a_checkout_of_a_name_that_is_only_a_path_is_refused() {
        let repo = tempfile::tempdir().expect("a scratch directory");
        let root = repo.path();
        git_ok(root, &["init", "-q", "-b", "main"]);
        std::fs::create_dir(root.join("docs")).unwrap();
        std::fs::write(root.join("docs/x"), "original\n").unwrap();
        git_ok(root, &["add", "docs/x"]);
        git_ok(root, &["commit", "-q", "-m", "a"]);
        std::fs::write(root.join("docs/x"), "my edit\n").unwrap();
        let git = GitCli::in_dir(root);
        assert!(git.checkout(&Checkout::Rev("docs".into())).is_err(), "no branch docs");
        assert!(git.checkout(&Checkout::Detach("docs".into())).is_err());
        assert_eq!(std::fs::read_to_string(root.join("docs/x")).unwrap(), "my edit\n");
    }

    /// Bug this prevents: a branch name the server supplied (a pull request's head called `-f`)
    /// reaching git where it reads a revision, so `git checkout -f --` threw away the staged and
    /// unstaged work in the checkout and exited 0. No write a [`GitCtx`] method makes hands git
    /// such a name; `branch`, `merge`, `merge-base` and `worktree add` also put it after
    /// `--end-of-options` (which `checkout` mishandles before git 2.44).
    #[test]
    fn a_name_that_reads_as_an_option_never_reaches_git_as_one() {
        let repo = tempfile::tempdir().expect("a scratch directory");
        let root = repo.path();
        git_ok(root, &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("f"), "committed\n").unwrap();
        git_ok(root, &["add", "f"]);
        git_ok(root, &["commit", "-q", "-m", "a"]);
        git_ok(root, &["update-ref", "refs/heads/-f", "HEAD"]);
        std::fs::write(root.join("f"), "my edit\n").unwrap();
        std::fs::write(root.join("g"), "staged\n").unwrap();
        git_ok(root, &["add", "g"]);
        let git = GitCli::in_dir(root);
        let work = || {
            (
                std::fs::read_to_string(root.join("f")).unwrap(),
                git.stdout_of(&["status", "--porcelain"]).unwrap_or_default(),
            )
        };
        let before = work();
        assert_eq!(before.1, "M f\nA  g", "an edit and a staged file");
        let refused = [
            git.checkout(&Checkout::Rev("-f".into())).err(),
            git.try_checkout(&Checkout::Detach("-f".into())).err(),
            git.checkout(&Checkout::new_branch("x").from_point("-f")).err(),
            git.create_branch("--force", None, false).err(),
            git.delete_branch("-f", true).err(),
            git.merge_ff_only("-f").err(),
            git.is_ancestor("-f", "main").err(),
            git.rev_exists("--all").err(),
            git.worktree_add(&root.join("wt"), "-f", true).err(),
            git.fetch(&super::super::FetchSpec::new("origin").with_refspec("--upload-pack=x"))
                .err(),
            git.remote_add("x", "--upload-pack=touch pwned").err(),
        ];
        for (i, e) in refused.into_iter().enumerate() {
            let e = e.unwrap_or_else(|| panic!("#{i} was handed to git"));
            assert_eq!(e.exit_code(), 2, "#{i}: {e}");
            assert!(e.to_string().contains("would read a word starting with '-'"), "#{i}: {e}");
        }
        assert_eq!(work(), before, "nothing was touched");
    }

    /// Bug this prevents: `log.showSignature` set in the user's configuration putting gpg's own
    /// lines among a `git log` gea parses, so a "gpg: …" line was read as a commit. Every git gea
    /// runs has it off.
    #[test]
    #[cfg(unix)]
    fn a_shown_signature_never_reaches_a_parsed_log() {
        let repo = tempfile::tempdir().expect("a scratch directory");
        let root = repo.path();
        let gpg = root.join("fake-gpg");
        gea_testenv::write_program(
            &gpg,
            "#!/bin/sh\nfor a in \"$@\"; do [ \"$a\" = --verify ] && { echo 'gpg: Signature made by nobody' >&2; echo '[GNUPG:] GOODSIG 0 t'; exit 0; }; done\ncat >/dev/null\necho '[GNUPG:] SIG_CREATED D 1 8 00 0 X' >&2\nprintf -- '-----BEGIN PGP SIGNATURE-----\\n\\nZmFrZQ==\\n-----END PGP SIGNATURE-----\\n'\n",
        );
        let tree = root.join("r");
        std::fs::create_dir(&tree).unwrap();
        git_ok(&tree, &["init", "-q", "-b", "main"]);
        git_ok(&tree, &["config", "gpg.program", gpg.to_str().unwrap()]);
        git_ok(&tree, &["config", "log.showSignature", "true"]);
        git_ok(&tree, &["commit", "-q", "-S", "--allow-empty", "-m", "signed"]);
        let git = GitCli::in_dir(&tree);
        let only = git.commits_only_in("HEAD", &["--remotes"]).unwrap();
        let subjects: Vec<&str> = only.iter().map(|(_, s)| s.as_str()).collect();
        assert_eq!(subjects, ["signed"], "{only:?}");
    }

    /// Every operation git can leave stopped half-way in a work tree is found, from the state it
    /// keeps in that work tree's git directory, and a work tree with none has none.
    #[test]
    fn an_operation_stopped_half_way_is_found() {
        use crate::context::git::InProgress;
        let repo = || {
            let repo = two_to_pick();
            let root = repo.path();
            std::fs::write(root.join("one"), "mine\n").unwrap();
            git_ok(root, &["add", "one"]);
            git_ok(root, &["commit", "-q", "-m", "mine"]);
            repo
        };
        let stopped = |args: &[&str]| {
            let repo = repo();
            let out = find_repository_from_dir(gea_testenv::git().current_dir(repo.path()))
                .args(["-c", "user.name=t", "-c", "user.email=t@example.org"])
                .args(args)
                .output()
                .unwrap();
            assert!(!out.status.success(), "{args:?} stopped on the conflict");
            let found = GitCli::in_dir(repo.path()).operation_in_progress().unwrap();
            (repo, found)
        };
        assert_eq!(GitCli::in_dir(repo().path()).operation_in_progress().unwrap(), None);
        assert_eq!(stopped(&["merge", "src"]).1, Some(InProgress::Merge));
        assert_eq!(stopped(&["cherry-pick", "src~1"]).1, Some(InProgress::CherryPick));
        assert_eq!(stopped(&["rebase", "src"]).1, Some(InProgress::Rebase));
        let reverted = two_to_pick();
        for text in ["b\n", "c\n"] {
            std::fs::write(reverted.path().join("a"), text).unwrap();
            git_ok(reverted.path(), &["commit", "-q", "-am", text.trim()]);
        }
        let out = find_repository_from_dir(gea_testenv::git().current_dir(reverted.path()))
            .args(["-c", "user.name=t", "-c", "user.email=t@example.org", "revert", "HEAD~1"])
            .output()
            .unwrap();
        assert!(!out.status.success(), "the revert stopped");
        let git = GitCli::in_dir(reverted.path());
        assert_eq!(git.operation_in_progress().unwrap(), Some(InProgress::Revert));
        let bisect = repo();
        git_ok(bisect.path(), &["bisect", "start"]);
        let git = GitCli::in_dir(bisect.path());
        assert_eq!(git.operation_in_progress().unwrap(), Some(InProgress::Bisect));
    }

    /// Bug this prevents: a revert of several commits stopped on a conflict (git keeps
    /// `REVERT_HEAD` and the `sequencer` beside it) named as a cherry-pick, with the cherry-pick's
    /// way out; and one stopped before a commit began, with only the `sequencer`, too.
    #[test]
    fn a_stopped_revert_sequence_is_a_revert() {
        use crate::context::git::InProgress;
        let repo = two_to_pick();
        let root = repo.path();
        for text in ["b\n", "c\n"] {
            std::fs::write(root.join("a"), text).unwrap();
            git_ok(root, &["commit", "-q", "-am", text.trim()]);
        }
        let out = find_repository_from_dir(gea_testenv::git().current_dir(root))
            .args(["-c", "user.name=t", "-c", "user.email=t@example.org"])
            .args(["revert", "--no-edit", "HEAD~1", "HEAD"])
            .output()
            .unwrap();
        assert!(!out.status.success(), "the revert stopped");
        assert!(root.join(".git/sequencer").is_dir(), "a sequence");
        let git = GitCli::in_dir(root);
        assert_eq!(git.operation_in_progress().unwrap(), Some(InProgress::Revert));
        // Only the sequence left, as a revert stopped before its commit began leaves it.
        std::fs::remove_file(root.join(".git/REVERT_HEAD")).unwrap();
        assert_eq!(git.operation_in_progress().unwrap(), Some(InProgress::Revert));
    }

    /// The commits only `rev` holds: what moving off a detached HEAD leaves behind, and nothing
    /// a branch, a tag or a remote-tracking branch still has.
    #[test]
    fn the_commits_only_a_revision_holds_are_listed_newest_first() {
        let repo = two_to_pick();
        let root = repo.path();
        git_ok(root, &["checkout", "-q", "--detach", "src"]);
        git_ok(root, &["commit", "-q", "--allow-empty", "-m", "loose one"]);
        git_ok(root, &["commit", "-q", "--allow-empty", "-m", "loose two"]);
        let git = GitCli::in_dir(root);
        let every = ["--branches", "--tags", "--remotes"];
        let only = git.commits_only_in("HEAD", &every).unwrap();
        let subjects: Vec<&str> = only.iter().map(|(_, s)| s.as_str()).collect();
        assert_eq!(subjects, ["loose two", "loose one"]);
        assert!(only.iter().all(|(id, _)| super::super::refname::is_object_id(id)));
        git_ok(root, &["branch", "kept"]);
        assert!(git.commits_only_in("HEAD", &every).unwrap().is_empty());
    }

    /// A ref moved only from where it was read: `update_ref` refuses one that has moved since
    /// (or, with no old id, one that exists), and `ref_id` reads where one is.
    #[test]
    fn update_ref_is_a_compare_and_swap() {
        let repo = tempfile::tempdir().expect("a scratch directory");
        let root = repo.path().to_path_buf();
        git_ok(&root, &["init", "-q", "-b", "main"]);
        git_ok(&root, &["commit", "-q", "--allow-empty", "-m", "a"]);
        git_ok(&root, &["commit", "-q", "--allow-empty", "-m", "b"]);
        let git = GitCli::in_dir(&root);
        let b = git.ref_id("refs/heads/main").unwrap().expect("main is somewhere");
        let a = git.stdout_of(&["rev-parse", "HEAD~1"]).unwrap();
        assert_eq!(git.ref_id("refs/heads/x").unwrap(), None);
        git.update_ref("refs/heads/x", &format!("{a}^{{commit}}"), None).expect("x is new");
        assert!(git.update_ref("refs/heads/x", &b, None).is_err(), "x exists now");
        assert!(git.update_ref("refs/heads/x", &b, Some(&b)).is_err(), "x is not at b");
        git.update_ref("refs/heads/x", &b, Some(&a)).expect("x is at a");
        assert_eq!(git.ref_id("refs/heads/x").unwrap().as_deref(), Some(b.as_str()));
    }

    /// Every branch checked out in any worktree of the clone, the main one included, from
    /// `git worktree list --porcelain`; a detached worktree has none.
    #[test]
    fn checked_out_branches_cover_every_worktree() {
        let repo = tempfile::tempdir().expect("a scratch directory");
        let root = repo.path().join("main");
        std::fs::create_dir(&root).unwrap();
        git_ok(&root, &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("a"), "a\n").expect("a");
        git_ok(&root, &["add", "a"]);
        git_ok(&root, &["commit", "-q", "-m", "a"]);
        let other = repo.path().join("other");
        let detached = repo.path().join("detached");
        git_ok(&root, &["worktree", "add", "-q", "-b", "feature/x", other.to_str().unwrap()]);
        git_ok(&root, &["worktree", "add", "-q", "--detach", detached.to_str().unwrap()]);
        let git = GitCli::in_dir(&root);
        assert_eq!(git.checked_out_branches().unwrap(), ["main", "feature/x"]);
        // And where each is: what a refusal names.
        let at = |b: &str| git.worktree_of(b).unwrap().map(|p| p.canonicalize().unwrap());
        assert_eq!(at("feature/x"), Some(other.canonicalize().unwrap()));
        assert_eq!(at("main"), Some(root.canonicalize().unwrap()));
        assert_eq!(at("feature"), None, "a prefix of a checked-out branch is not one");
    }

    #[test]
    fn parses_remote_v_with_split_urls() {
        // The triangular-workflow case: pushurl differs from the fetch URL, and reading the
        // wrong one sends a PR to the wrong repository.
        let out = "origin\thttps://git.example.org/me/fork.git (fetch)\n\
                   origin\tssh://git@git.example.org/me/fork.git (push)\n\
                   upstream\thttps://git.example.org/them/proj.git (fetch)\n\
                   upstream\thttps://git.example.org/them/proj.git (push)\n";
        let remotes = parse_remote_v(out);
        assert_eq!(remotes.len(), 2);
        assert_eq!(remotes[0].name, "origin");
        assert_eq!(remotes[0].fetch.as_deref(), Some("https://git.example.org/me/fork.git"));
        assert_eq!(remotes[0].push.as_deref(), Some("ssh://git@git.example.org/me/fork.git"));
        // Fetch is tried first.
        assert_eq!(
            remotes[0].urls().collect::<Vec<_>>(),
            ["https://git.example.org/me/fork.git", "ssh://git@git.example.org/me/fork.git"]
        );
    }

    /// Bug this prevents: a remote with several push URLs (`remote.<name>.pushurl` set twice,
    /// git pushes to each) read as having only the last, so a push matched by an earlier one
    /// found no remote. Every one is kept, in git's order.
    #[test]
    fn every_push_url_of_a_remote_is_kept() {
        let out = "origin\thttps://h/me/proj.git (fetch)\n\
                   origin\thttps://h/me/proj.git (push)\n\
                   origin\thttps://mirror/me/proj.git (push)\n";
        let remotes = parse_remote_v(out);
        assert_eq!(remotes[0].push_urls, ["https://h/me/proj.git", "https://mirror/me/proj.git"]);
        assert_eq!(remotes[0].push.as_deref(), Some("https://h/me/proj.git"), "the first");
    }

    #[test]
    fn remote_url_containing_a_space_survives() {
        // A local-path remote can contain spaces; splitting on whitespace truncates it.
        let out = "local\t/home/me/my repos/x.git (fetch)\n";
        let remotes = parse_remote_v(out);
        assert_eq!(remotes[0].fetch.as_deref(), Some("/home/me/my repos/x.git"));
    }
}
