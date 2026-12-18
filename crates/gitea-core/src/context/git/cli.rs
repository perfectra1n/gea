//! `git` on `$PATH`.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::error::{Error, ErrorKind, Result};
use crate::http::TlsPolicy;

use super::spec::{GitIo, GitOutput};
use super::{GitCtx, Remote};

/// Set on every git process run with TLS verification relaxed, to an [`InsecureTlsAnnouncement`].
///
/// git does not pass `-c` settings to a credential helper, but the helper inherits the
/// environment, so this is how `gea auth git-credential` — run by that git, not by gea — learns
/// that the gea invocation behind it was given `--insecure-skip-tls-verify`, and for which
/// instance. The variable alone proves nothing (anyone can export it), so it names the gea
/// process that set it, and the helper trusts it only after checking that process: see the
/// helper for how.
pub const INSECURE_TLS_ENV: &str = "GEA_INSECURE_SKIP_TLS_VERIFY";

/// What [`INSECURE_TLS_ENV`] carries: the gea process that relaxed verification, and the roots
/// it relaxed it for (see [`GitCli::with_tls`] and [`GitCli::relaxing_also`]). Written as
/// `<pid> <root> [<root>…]`; a root contains no space.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InsecureTlsAnnouncement {
    pub pid: u32,
    pub roots: Vec<String>,
}

impl InsecureTlsAnnouncement {
    pub fn to_env_value(&self) -> String {
        std::iter::once(self.pid.to_string())
            .chain(self.roots.iter().cloned())
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// `None` for anything not written by [`InsecureTlsAnnouncement::to_env_value`].
    pub fn parse(value: &str) -> Option<Self> {
        let mut words = value.split(' ');
        let pid = words.next()?.parse().ok()?;
        let roots: Vec<String> = words.map(str::to_owned).collect();
        (!roots.is_empty()).then_some(Self { pid, roots })
    }

    /// Whether `url`'s instance root is one of the announced roots.
    pub fn covers(&self, url: &str) -> bool {
        self.roots.iter().any(|root| root == instance_root(url))
    }
}

/// The instance root of a Gitea URL: no trailing slash, no `/api/v1`. The form both
/// [`GitCli::with_tls`] scopes git to and [`INSECURE_TLS_ENV`] carries, so the two compare.
pub fn instance_root(url: &str) -> &str {
    url.trim_end_matches('/').trim_end_matches("/api/v1")
}

/// `scheme://host[:port]` of an `http(s)` URL; `None` for anything else (an SSH remote, say).
fn http_origin(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"))?;
    let authority_len = rest.find('/').unwrap_or(rest.len());
    let end = url.len() - rest.len() + authority_len;
    (authority_len > 0).then(|| &url[..end])
}

/// The real thing: `git` on `$PATH`.
#[derive(Debug, Clone, Default)]
pub struct GitCli {
    /// Directory to run in. `None` means the process's current directory.
    cwd: Option<PathBuf>,
    /// The roots whose certificates git's own HTTPS traffic — `clone`, `fetch`, `push` — does
    /// not verify, when `--insecure-skip-tls-verify` is in effect. Empty verifies everything.
    /// See [`GitCli::with_tls`] and [`GitCli::relaxing_also`].
    insecure_for: Vec<String>,
}

impl GitCli {
    pub fn new() -> Self {
        Self::default()
    }

    /// Runs in `dir` instead of the current directory.
    pub fn in_dir(dir: impl Into<PathBuf>) -> Self {
        Self { cwd: Some(dir.into()), insecure_for: Vec::new() }
    }

    /// Applies `tls` to git's traffic with the instance at `instance_url`, and to nothing else.
    ///
    /// With [`TlsPolicy::AcceptInvalidCerts`] each invocation carries
    /// `-c http.<instance_url>.sslVerify=false`: git's per-URL configuration, which matches by
    /// scheme, host, port and path prefix. So a `github.com` upstream or a submodule hosted
    /// elsewhere is still verified — the flag is about one instance's certificate, not about
    /// trusting the whole network. The setting lives on that one git process's command line and
    /// is never written to a configuration file.
    pub fn with_tls(mut self, tls: TlsPolicy, instance_url: &str) -> Self {
        self.insecure_for = match tls {
            TlsPolicy::Verify => Vec::new(),
            TlsPolicy::AcceptInvalidCerts => vec![instance_root(instance_url).to_owned()],
        };
        self
    }

    /// Also relax for the origin of `remote_url`, a URL the instance itself handed out — a
    /// repository's `clone_url`. Gitea builds those from its `ROOT_URL`, whose host can differ from
    /// the address gea was configured with (an internal name, a different port), and a clone of
    /// the instance's own repository should not fail on the certificate the user just accepted.
    ///
    /// Only widens a relaxation already in effect, and only to an `http(s)` origin; with
    /// verification on, or for an SSH remote, it changes nothing.
    pub fn relaxing_also(mut self, remote_url: &str) -> Self {
        let widen = http_origin(remote_url)
            .filter(|_| !self.insecure_for.is_empty())
            .filter(|origin| !self.insecure_for.iter().any(|root| root == origin));
        if let Some(origin) = widen {
            self.insecure_for.push(origin.to_owned());
        }
        self
    }

    /// Where this will run. `None` is the process's current directory.
    pub fn dir(&self) -> Option<&Path> {
        self.cwd.as_deref()
    }

    fn command(&self, argv: &[OsString]) -> Command {
        let mut cmd = Command::new("git");
        if let Some(dir) = &self.cwd {
            cmd.current_dir(dir);
        }
        for root in &self.insecure_for {
            cmd.arg("-c").arg(format!("http.{root}/.sslVerify=false"));
        }
        if !self.insecure_for.is_empty() {
            let announcement = InsecureTlsAnnouncement {
                pid: std::process::id(),
                roots: self.insecure_for.clone(),
            };
            cmd.env(INSECURE_TLS_ENV, announcement.to_env_value());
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

impl GitCtx for GitCli {
    fn exec(&self, argv: &[OsString], io: GitIo) -> Result<GitOutput> {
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
                Ok(GitOutput {
                    ok: out.status.success(),
                    code: out.status.code(),
                    stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                    stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
                })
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
                Ok(GitOutput {
                    ok: status.success(),
                    code: status.code(),
                    // Nothing was captured; git already printed it.
                    stdout: String::new(),
                    stderr: String::new(),
                })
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
        return Error::new(ErrorKind::Usage(
            "`git` was not found on PATH; install git, or pass -R owner/name to skip repository \
             detection"
                .to_owned(),
        ));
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

    /// The credential helper git runs inherits the environment, not the `-c` settings, so the
    /// relaxation travels in [`INSECURE_TLS_ENV`] too — and only when it is in effect.
    #[test]
    fn the_credential_helper_is_told_through_the_environment_for_the_instance_only() {
        let env_of = |git: &GitCli| {
            git.command(&[OsString::from("push")])
                .get_envs()
                .find(|(k, _)| *k == INSECURE_TLS_ENV)
                .and_then(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()))
        };
        assert_eq!(
            env_of(
                &GitCli::new().with_tls(TlsPolicy::AcceptInvalidCerts, "https://git.example.org/")
            ),
            Some(format!("{} https://git.example.org", std::process::id()))
        );
        let parsed =
            InsecureTlsAnnouncement::parse("42 https://git.example.org/x https://int:3000")
                .expect("well formed");
        assert_eq!(parsed.pid, 42);
        assert!(parsed.covers("https://int:3000/"));
        assert!(parsed.covers("https://git.example.org/x/api/v1"));
        assert!(!parsed.covers("https://git.example.org"));
        assert_eq!(InsecureTlsAnnouncement::parse("https://git.example.org"), None);
        assert_eq!(InsecureTlsAnnouncement::parse("42"), None);
        assert_eq!(
            env_of(&GitCli::new().with_tls(TlsPolicy::Verify, "https://git.example.org")),
            None
        );
    }

    /// Bug this prevents: `repo clone` failing on the certificate the user accepted, because the
    /// clone URL comes from Gitea's ROOT_URL (`https://gitea.internal:3000/…`) rather than the
    /// configured address. The clone URL's origin is relaxed too — when, and only when, the
    /// instance's is.
    #[test]
    fn a_clone_url_on_another_origin_is_relaxed_alongside_the_instance() {
        let clone = "https://gitea.internal:3000/them/proj.git";
        let git = GitCli::new()
            .with_tls(TlsPolicy::AcceptInvalidCerts, "https://git.example.org")
            .relaxing_also(clone)
            .relaxing_also("https://git.example.org/them/other.git")
            .relaxing_also("git@gitea.internal:them/proj.git");
        assert_eq!(
            args_of(&git),
            [
                "-c",
                "http.https://git.example.org/.sslVerify=false",
                "-c",
                "http.https://gitea.internal:3000/.sslVerify=false",
                "fetch",
                "origin"
            ],
            "once each, and nothing for an SSH remote"
        );
        let env = git
            .command(&[OsString::from("fetch")])
            .get_envs()
            .find(|(k, _)| *k == INSECURE_TLS_ENV)
            .and_then(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()));
        assert_eq!(
            env,
            Some(format!(
                "{} https://git.example.org https://gitea.internal:3000",
                std::process::id()
            )),
            "the helper is told the same set"
        );
        assert_eq!(
            args_of(
                &GitCli::new()
                    .with_tls(TlsPolicy::Verify, "https://git.example.org")
                    .relaxing_also(clone)
            ),
            ["fetch", "origin"],
            "nothing to widen when verification is on"
        );
    }

    fn args_of(git: &GitCli) -> Vec<String> {
        git.command(&[OsString::from("fetch"), OsString::from("origin")])
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    /// Bug this prevents: `--insecure-skip-tls-verify` reaching the API client but not the
    /// `git clone`/`fetch`/`push` the same command runs, which then fails on the certificate the
    /// user had just told gea to accept.
    #[test]
    fn skipping_tls_verification_reaches_every_git_invocation_and_only_when_asked() {
        assert_eq!(args_of(&GitCli::new()), ["fetch", "origin"]);
        assert_eq!(
            args_of(
                &GitCli::in_dir("/tmp").with_tls(
                    TlsPolicy::AcceptInvalidCerts,
                    "https://git.example.org/gitea/api/v1"
                )
            ),
            ["-c", "http.https://git.example.org/gitea/.sslVerify=false", "fetch", "origin"],
            "scoped to the instance, and before the subcommand, or git reads it as the \
             subcommand's own"
        );
        assert_eq!(
            args_of(&GitCli::new().with_tls(TlsPolicy::Verify, "https://git.example.org")),
            ["fetch", "origin"]
        );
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
