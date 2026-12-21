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
    /// The batch-mode ssh command, worked out the first time a command that reaches a remote runs
    /// while prompting is refused ([`batch_ssh_command`]), and kept for this context.
    batch_ssh: std::sync::OnceLock<Option<String>>,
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

/// What git would otherwise ssh with, as read from its environment and configuration: the inputs
/// to [`batch_ssh_command`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct SshSetting {
    /// `GIT_SSH_COMMAND`, a command line.
    command_env: Option<String>,
    /// `GIT_SSH`, a program.
    program_env: Option<String>,
    /// `core.sshCommand`, a command line.
    command_config: Option<String>,
    /// `GIT_SSH_VARIANT`, else `ssh.variant`.
    variant: Option<String>,
}

/// The ssh command line a git that may not prompt runs, as `GIT_SSH_COMMAND`: the one git would
/// have run, with `-o BatchMode=yes` right after the program, so ssh never asks for a passphrase,
/// a password or a host key on `/dev/tty` and fails instead. Built on what the user configured, in
/// git's own order (`GIT_SSH_COMMAND`, `core.sshCommand`, `GIT_SSH`, `ssh`, as `connect.c` reads
/// them), never in its place.
///
/// `None`, leaving git's setting alone, when that ssh is not OpenSSH: `-o` means nothing to plink
/// or a "simple" ssh. The variant is `GIT_SSH_VARIANT` or `ssh.variant` when one is set to
/// anything but `auto`, and otherwise the program's name. git goes one step further for a program
/// it does not know by name, a wrapper script: it runs it with `-G` to see whether it takes
/// OpenSSH's options. That probe is not repeated here, as it runs the user's program outside the
/// connection git makes with it, so a wrapper is left alone unless `ssh.variant` (or
/// `GIT_SSH_VARIANT`) says `ssh`; the documentation says so.
fn batch_ssh_command(ssh: &SshSetting) -> Option<String> {
    let set = |v: &Option<String>| v.clone().filter(|v| !v.trim().is_empty());
    let command = set(&ssh.command_env)
        .or_else(|| set(&ssh.command_config))
        .or_else(|| set(&ssh.program_env).map(|p| crate::dry_run::shell_word(&p)))
        .unwrap_or_else(|| "ssh".to_owned());
    let (program, end) = first_word(&command);
    let openssh = match ssh.variant.as_deref().map(str::trim) {
        Some(v) if !v.is_empty() && !v.eq_ignore_ascii_case("auto") => {
            v.eq_ignore_ascii_case("ssh")
        }
        _ => {
            let name = program.rsplit(['/', '\\']).next().unwrap_or_default().to_ascii_lowercase();
            matches!(name.as_str(), "ssh" | "ssh.exe")
        }
    };
    openssh.then(|| format!("{} -o BatchMode=yes{}", &command[..end], &command[end..]))
}

/// The first word of a shell command line, unquoted, and the byte offset just past it: the
/// program, as the shell git runs the command through reads it. Inside single quotes every byte
/// is itself; elsewhere, on Unix, a backslash escapes the next byte (inside double quotes, only
/// the bytes a shell lets it escape there). On Windows a backslash is a path separator.
fn first_word(command: &str) -> (String, usize) {
    let start = command.len() - command.trim_start().len();
    let mut word = String::new();
    let mut quote: Option<char> = None;
    let mut chars = command[start..].char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        match (quote, c) {
            (None, c) if c.is_whitespace() => return (word, start + i),
            (None, '\'' | '"') => quote = Some(c),
            (Some(q), c) if c == q => quote = None,
            (None | Some('"'), '\\') if cfg!(unix) => {
                let escapes =
                    |next: char| quote.is_none() || matches!(next, '"' | '\\' | '$' | '`');
                match chars.peek() {
                    Some(&(_, next)) if escapes(next) => {
                        word.push(next);
                        chars.next();
                    }
                    _ => word.push(c),
                }
            }
            (_, c) => word.push(c),
        }
    }
    (word, command.len())
}

/// What git ssh-es with from here: its environment, and `core.sshCommand` and `ssh.variant` from
/// the configuration a git in `cwd` reads. A configuration that cannot be read is no setting.
fn ssh_setting(cwd: Option<&Path>) -> SshSetting {
    let mut git = Command::new("git");
    if let Some(dir) = cwd {
        git.current_dir(dir);
    }
    let read = git
        .args(["config", "--get-regexp", r"^(core\.sshcommand|ssh\.variant)$"])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let config =
        read.map(|out| String::from_utf8_lossy(&out.stdout).into_owned()).unwrap_or_default();
    ssh_setting_from(|name| std::env::var(name).ok(), &config)
}

/// [`ssh_setting`] from the environment `var` reads and `git config --get-regexp`'s `config`,
/// which lists every value in the order git reads the files (system, global, local, …): the last
/// of each key wins, as it does for git, and `GIT_SSH_VARIANT` wins over `ssh.variant`.
fn ssh_setting_from(var: impl Fn(&str) -> Option<String>, config: &str) -> SshSetting {
    let (mut command_config, mut config_variant) = (None, None);
    for line in config.lines() {
        let (key, value) = line.split_once(' ').unwrap_or((line, ""));
        match key {
            "core.sshcommand" => command_config = Some(value.to_owned()),
            "ssh.variant" => config_variant = Some(value.to_owned()),
            _ => {}
        }
    }
    SshSetting {
        command_env: var("GIT_SSH_COMMAND"),
        program_env: var("GIT_SSH"),
        command_config,
        variant: var("GIT_SSH_VARIANT").or(config_variant),
    }
}

/// Whether `argv` runs a git command that may reach a remote, and so ssh: [`is_network`]'s, read
/// by [`subcommand`].
fn reaches_a_remote(argv: &[OsString]) -> bool {
    subcommand(argv).is_some_and(is_network)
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
    /// no `SSH_ASKPASS`, and an OpenSSH that runs with `-o BatchMode=yes`, added to the ssh
    /// command the user configured. git asks on `/dev/tty` whatever its stdin is, so without this a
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
        let out = self.command(&argv).env("LC_ALL", "C").output().ok()?;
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
                .env_remove("SSH_ASKPASS");
            if reaches_a_remote(argv)
                && let Some(ssh) = self
                    .batch_ssh
                    .get_or_init(|| batch_ssh_command(&ssh_setting(self.cwd.as_deref())))
            {
                cmd.env("GIT_SSH_COMMAND", ssh);
            }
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
                let out = cmd.output().map_err(spawn_error)?;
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
                    k.contains("ASKPASS") || k == "GIT_TERMINAL_PROMPT" || k == "GCM_INTERACTIVE"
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
                ("GCM_INTERACTIVE".to_owned(), Some("never".to_owned())),
                ("GIT_ASKPASS".to_owned(), Some(String::new())),
                ("GIT_TERMINAL_PROMPT".to_owned(), Some("0".to_owned())),
                ("SSH_ASKPASS".to_owned(), None),
            ]
        );
        for git in [GitCli::new(), GitCli::new().prompting_when(|| true)] {
            assert_eq!(args_of(&git), ["fetch", "origin"]);
            assert!(env_of(&git).is_empty());
        }
    }

    /// Bug this prevents: `--no-input` stopping git's prompts but not ssh's passphrase or
    /// host-key prompt on `/dev/tty`. OpenSSH gets `-o BatchMode=yes` right after the program, on
    /// the command the user configured in git's order of precedence; an ssh that is not OpenSSH is
    /// left alone, since `-o` means nothing to it.
    #[test]
    fn a_git_that_may_not_prompt_runs_its_own_ssh_in_batch_mode() {
        let s = |command_env: Option<&str>,
                 program_env: Option<&str>,
                 command_config: Option<&str>,
                 variant: Option<&str>| SshSetting {
            command_env: command_env.map(str::to_owned),
            program_env: program_env.map(str::to_owned),
            command_config: command_config.map(str::to_owned),
            variant: variant.map(str::to_owned),
        };
        for (setting, want) in [
            (s(None, None, None, None), Some("ssh -o BatchMode=yes")),
            (s(Some(""), None, None, None), Some("ssh -o BatchMode=yes")),
            (
                s(Some("ssh -i ~/.ssh/k"), None, None, None),
                Some("ssh -o BatchMode=yes -i ~/.ssh/k"),
            ),
            (
                s(Some("'/my bin/ssh' -o User=x"), None, Some("ssh -p 2"), None),
                Some("'/my bin/ssh' -o BatchMode=yes -o User=x"),
            ),
            // git's order: GIT_SSH_COMMAND, then core.sshCommand, then GIT_SSH.
            (
                s(None, Some("/usr/bin/ssh"), Some("ssh -p 2"), None),
                Some("ssh -o BatchMode=yes -p 2"),
            ),
            (s(None, Some("/usr/bin/ssh"), None, None), Some("/usr/bin/ssh -o BatchMode=yes")),
            (s(None, None, Some("ssh -p 2"), None), Some("ssh -o BatchMode=yes -p 2")),
            // A Windows path, quoted so that its backslashes are separators on every platform.
            (
                s(None, None, Some("'C:\\bin\\ssh.exe' -v"), None),
                Some("'C:\\bin\\ssh.exe' -o BatchMode=yes -v"),
            ),
            (
                s(Some("my-wrapper --x"), None, None, Some("ssh")),
                Some("my-wrapper -o BatchMode=yes --x"),
            ),
            (s(Some("my-wrapper --x"), None, None, None), None),
            (s(None, Some("plink"), None, None), None),
            (s(Some("ssh"), None, None, Some("plink")), None),
            (s(Some("ssh"), None, None, Some("simple")), None),
            (s(Some("ssh"), None, None, Some("auto")), Some("ssh -o BatchMode=yes")),
        ] {
            assert_eq!(batch_ssh_command(&setting).as_deref(), want, "{setting:?}");
        }
    }

    /// Bug this prevents: `ssh.variant` read first-wins, so a repository's own `ssh.variant` lost
    /// to the global one it overrides. git reads every configuration file in order and the last
    /// value wins; `GIT_SSH_VARIANT` wins over all of them. `core.sshCommand` the same.
    #[test]
    fn the_last_configured_ssh_variant_wins_and_the_environment_over_it() {
        let none = |_: &str| None;
        for (config, variant, command) in [
            ("ssh.variant plink\nssh.variant ssh\n", "ssh", None),
            ("ssh.variant ssh\nssh.variant plink\n", "plink", None),
            (
                "core.sshcommand ssh -p 1\nssh.variant ssh\ncore.sshcommand ssh -p 2\n",
                "ssh",
                Some("ssh -p 2"),
            ),
        ] {
            let got = ssh_setting_from(none, config);
            assert_eq!(got.variant.as_deref(), Some(variant), "{config:?}");
            assert_eq!(got.command_config.as_deref(), command, "{config:?}");
        }
        let env = |name: &str| (name == "GIT_SSH_VARIANT").then(|| "simple".to_owned());
        let got = ssh_setting_from(env, "ssh.variant plink\nssh.variant ssh\n");
        assert_eq!(got.variant.as_deref(), Some("simple"));
    }

    /// Bug this prevents: every git a no-prompt command ran, `status` and `rev-parse` included,
    /// paying for one more git process to read the ssh configuration. Only a command that talks
    /// to a remote reads it, once per context.
    #[test]
    fn only_a_network_command_reads_the_ssh_configuration_and_only_once() {
        let git = GitCli::new().prompting_when(|| false);
        let ssh_of = |argv: &[&str]| {
            let argv: Vec<OsString> = argv.iter().map(OsString::from).collect();
            git.command(&argv)
                .get_envs()
                .find(|(k, _)| *k == "GIT_SSH_COMMAND")
                .and_then(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()))
        };
        for local in [&["status"][..], &["rev-parse", "--git-dir"], &["-c", "a.b=c", "config", "x"]]
        {
            assert_eq!(ssh_of(local), None, "{local:?}");
        }
        assert!(git.batch_ssh.get().is_none(), "no local command read it");
        for network in [&["fetch", "origin"][..], &["-c", "a.b=c", "push"], &["ls-remote", "x"]] {
            assert!(ssh_of(network).is_some(), "{network:?}");
        }
        // Read on the first, kept for the rest: a `OnceLock` per context.
        assert!(git.batch_ssh.get().is_some_and(Option::is_some), "read once and kept");
    }

    /// Bug this prevents: a configured ssh command whose program path is written with a
    /// backslash-escaped space (`/my\ bin/ssh`) read as the program `/my\`, which is no ssh, so
    /// it was left without batch mode. Outside single quotes a backslash escapes the next byte.
    #[cfg(unix)]
    #[test]
    fn a_backslash_escape_in_the_ssh_program_is_honoured() {
        assert_eq!(first_word(r"/my\ bin/ssh -v"), ("/my bin/ssh".to_owned(), 12));
        assert_eq!(first_word(r#""/a\"b/ssh" -v"#), ("/a\"b/ssh".to_owned(), 11));
        assert_eq!(first_word(r"'/a\b/ssh' -v"), (r"/a\b/ssh".to_owned(), 10));
        let setting =
            SshSetting { command_env: Some(r"/my\ bin/ssh -v".to_owned()), ..Default::default() };
        assert_eq!(
            batch_ssh_command(&setting).as_deref(),
            Some(r"/my\ bin/ssh -o BatchMode=yes -v")
        );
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
