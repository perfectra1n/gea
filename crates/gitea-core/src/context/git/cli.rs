//! `git` on `$PATH`.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};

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
}

/// What a git process that may not prompt runs under: no terminal prompt (`GIT_TERMINAL_PROMPT=0`)
/// and no askpass program. git takes one from `GIT_ASKPASS`, then `core.askPass`, then
/// `SSH_ASKPASS`, and an empty `GIT_ASKPASS` stops it looking further; `core.askPass` is emptied
/// and `SSH_ASKPASS` removed as well, for the ssh git runs, which reads `SSH_ASKPASS` itself.
///
/// `credential.interactive=false` (git 2.46 and later; an older git ignores it) tells git and the
/// helpers that honour it, Git Credential Manager among them, not to ask; `GCM_INTERACTIVE=never`
/// says the same to a Git Credential Manager that reads only its own variable.
const NO_PROMPT_ARGS: [&str; 4] = ["-c", "core.askPass=", "-c", "credential.interactive=false"];

/// How a git that may not prompt is cut off from the terminal: set once, by the binary that
/// runs gea ([`detach_children_with`]), because on Unix it takes `unsafe` code (a `pre_exec`)
/// that this crate does not allow itself.
static DETACH: std::sync::OnceLock<fn(&mut Command)> = std::sync::OnceLock::new();

/// Have every git that may not prompt run through `detach`, which must start it with no
/// controlling terminal (on Unix, in a session of its own) and see that it does not outlive gea.
/// The first call wins.
///
/// Why a terminal of its own matters: git is told not to prompt (`GIT_TERMINAL_PROMPT=0`, no
/// askpass, `credential.interactive=false`), but the programs it runs need not listen. ssh asks
/// for a passphrase or a host key on `/dev/tty`, and so may a credential helper. With no
/// controlling terminal there is no `/dev/tty` to open, and each fails at once instead of waiting
/// on a keyboard nobody is at. A faithful rewrite of each program's own non-interactive setting
/// (ssh's `BatchMode`) would mean re-reading git's configuration as git does, includes and all.
pub fn detach_children_with(detach: fn(&mut Command)) {
    let _ = DETACH.set(detach);
}

/// Start `cmd` with no terminal to prompt on: [`DETACH`]'s on Unix; on Windows, with no console
/// at all (`DETACHED_PROCESS`), so OpenSSH for Windows has no console to read a passphrase from.
///
/// Not `CREATE_NO_WINDOW`: that gives the child a console of its own, merely without a window,
/// which a console program still reads from. A child with no console still writes to the stdout
/// and stderr handles it inherits, since standard handles are passed apart from the console, so a
/// clone's progress still reaches the user.
fn detach(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        cmd.creation_flags(DETACHED_PROCESS);
    }
    #[cfg(not(windows))]
    if let Some(detach) = DETACH.get() {
        detach(cmd);
    }
}

/// How many git processes [`detached_children`] can name at once: far more than gea runs at a
/// time. One started when every slot is taken is simply not named.
const SLOTS: usize = 64;

/// The ids of the git processes running now, one per slot, 0 for a free slot.
static CHILDREN: [AtomicI32; SLOTS] = [const { AtomicI32::new(0) }; SLOTS];

/// The git processes gea is running now, by process id (0 is a free slot), for a signal handler
/// to end before gea exits: one started with no terminal ([`detach_children_with`]) is out of the
/// terminal's process group, so the terminal's Ctrl-C does not reach it. Plain atomics, so a
/// handler may read them.
pub fn detached_children() -> &'static [AtomicI32] {
    &CHILDREN
}

/// A running child named in [`CHILDREN`] until this is dropped.
struct Named(Option<usize>);

impl Named {
    fn new(child: &std::process::Child) -> Self {
        let Ok(pid) = i32::try_from(child.id()) else { return Self(None) };
        let slot = CHILDREN
            .iter()
            .position(|s| s.compare_exchange(0, pid, Ordering::SeqCst, Ordering::SeqCst).is_ok());
        Self(slot)
    }
}

impl Drop for Named {
    fn drop(&mut self) {
        if let Some(slot) = self.0 {
            CHILDREN[slot].store(0, Ordering::SeqCst);
        }
    }
}

/// [`Command::output`], with the child named in [`detached_children`] while it runs.
fn output(cmd: &mut Command) -> std::io::Result<std::process::Output> {
    let child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let named = Named::new(&child);
    let out = child.wait_with_output();
    drop(named);
    out
}

/// [`Command::status`], with the child named in [`detached_children`] while it runs.
fn status(cmd: &mut Command) -> std::io::Result<std::process::ExitStatus> {
    let mut child = cmd.spawn()?;
    let named = Named::new(&child);
    let status = child.wait();
    drop(named);
    status
}

impl GitCli {
    pub fn new() -> Self {
        Self::default()
    }

    /// Runs in `dir` instead of the current directory.
    pub fn in_dir(dir: impl Into<PathBuf>) -> Self {
        Self { cwd: Some(dir.into()), ..Self::default() }
    }

    /// Ask `may_prompt` as each git process starts, and when it says no, run git so that it
    /// cannot prompt either: `GIT_TERMINAL_PROMPT=0`, an empty `GIT_ASKPASS` and `core.askPass`,
    /// no `SSH_ASKPASS` (and `SSH_ASKPASS_REQUIRE=never`), no `DISPLAY` or `WAYLAND_DISPLAY`,
    /// `credential.interactive=false`, `GCM_INTERACTIVE=never`, and no controlling terminal for it or anything it runs ([`detach_children_with`]). git asks on `/dev/tty` whatever its stdin is, so without this a
    /// command told not to prompt (`--no-input`) still hangs on a password git wants. Asked late
    /// rather than read once, so a setting learned after this context was made (a host's
    /// `prompt = "disabled"`) holds too.
    pub fn prompting_when(mut self, may_prompt: fn() -> bool) -> Self {
        self.may_prompt = Some(may_prompt);
        self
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
        let out = output(self.command(&argv).env("LC_ALL", "C")).ok()?;
        let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        (out.status.success() && !text.is_empty()).then_some(text)
    }

    fn command(&self, argv: &[OsString]) -> Command {
        let mut cmd = Command::new("git");
        if let Some(dir) = &self.cwd {
            cmd.current_dir(dir);
        }
        cmd.args(self.trusted.git_args());
        if self.may_prompt.is_some_and(|may| !may()) {
            cmd.args(NO_PROMPT_ARGS)
                .env("GIT_TERMINAL_PROMPT", "0")
                .env("GIT_ASKPASS", "")
                .env("GCM_INTERACTIVE", "never")
                .env_remove("SSH_ASKPASS")
                // OpenSSH 8.4 and later: never run an askpass program, whatever is set.
                .env("SSH_ASKPASS_REQUIRE", "never")
                // An older ssh runs `SSH_ASKPASS` only with a display to show it on, and so may a
                // graphical credential helper: with neither display, neither can ask. git and a
                // helper that only reads a store need no display.
                .env_remove("DISPLAY")
                .env_remove("WAYLAND_DISPLAY");
            detach(&mut cmd);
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
                let out = output(&mut cmd).map_err(spawn_error)?;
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
                let status = status(cmd.stdout(Stdio::inherit()).stderr(Stdio::inherit()))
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
        let out = self.try_run(&["branch", "--show-current"])?;
        let name = out.stdout.trim();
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
        });
        match kind {
            "(fetch)" => entry.fetch = Some(url.to_owned()),
            "(push)" => entry.push = Some(url.to_owned()),
            // No marker at all: treat it as both, so a future git format change degrades
            // into something usable rather than into "no remotes".
            _ => {
                let whole = rest.to_owned();
                entry.fetch.get_or_insert_with(|| whole.clone());
                entry.push.get_or_insert(whole);
            }
        }
    }
    by_name.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::git::{Checkout, in_the_way};

    fn args_of(git: &GitCli) -> Vec<String> {
        git.command(&[OsString::from("fetch"), OsString::from("origin")])
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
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

    /// Bug this prevents: `gea repo clone --no-input` hanging, because git asks for a password
    /// on `/dev/tty` or through an askpass program whatever gea was told. A context whose gate
    /// says no runs every git with neither; one whose gate says yes, or that has none, is git's
    /// own.
    #[test]
    fn a_git_that_may_not_prompt_has_no_terminal_prompt_and_no_askpass() {
        let argv = [OsString::from("fetch"), OsString::from("origin")];
        let env_of = |git: &GitCli| -> Vec<(String, Option<String>)> {
            git.command(&argv)
                .get_envs()
                .map(|(k, v)| {
                    (k.to_string_lossy().into_owned(), v.map(|v| v.to_string_lossy().into_owned()))
                })
                .filter(|(k, _)| {
                    k.contains("ASKPASS")
                        || k.ends_with("DISPLAY")
                        || k == "GIT_TERMINAL_PROMPT"
                        || k == "GCM_INTERACTIVE"
                })
                .collect()
        };
        let quiet = GitCli::new().prompting_when(|| false);
        assert_eq!(
            args_of(&quiet),
            ["-c", "core.askPass=", "-c", "credential.interactive=false", "fetch", "origin"]
        );
        let mut env = env_of(&quiet);
        env.sort();
        assert_eq!(
            env,
            [
                ("DISPLAY".to_owned(), None),
                ("GCM_INTERACTIVE".to_owned(), Some("never".to_owned())),
                ("GIT_ASKPASS".to_owned(), Some(String::new())),
                ("GIT_TERMINAL_PROMPT".to_owned(), Some("0".to_owned())),
                ("SSH_ASKPASS".to_owned(), None),
                ("SSH_ASKPASS_REQUIRE".to_owned(), Some("never".to_owned())),
                ("WAYLAND_DISPLAY".to_owned(), None),
            ]
        );
        for git in [GitCli::new(), GitCli::new().prompting_when(|| true)] {
            assert_eq!(args_of(&git), ["fetch", "origin"]);
            assert!(env_of(&git).is_empty());
        }
    }

    /// `git` in `dir`, which must succeed.
    fn git_ok(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .current_dir(dir)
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
        let rebase = std::process::Command::new("git")
            .current_dir(&other)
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

    #[test]
    fn remote_url_containing_a_space_survives() {
        // A local-path remote can contain spaces; splitting on whitespace truncates it.
        let out = "local\t/home/me/my repos/x.git (fetch)\n";
        let remotes = parse_remote_v(out);
        assert_eq!(remotes[0].fetch.as_deref(), Some("/home/me/my repos/x.git"));
    }
}
