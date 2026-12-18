//! `gea auth git-credential` — git's credential-helper protocol.
//!
//! `git` runs this; a human never does. The protocol is documented in `gitcredentials(7)`: a
//! verb as `argv[1]`, then `key=value` lines on stdin terminated by a blank line or EOF, and for
//! `get` a `key=value` reply on stdout.
//!
//! # Every failure is silent success
//!
//! Nothing here returns an error. That is not laziness — it is the protocol:
//!
//! * On `get`, a helper that cannot answer is expected to say **nothing** and exit 0, so git moves
//!   on to the next helper or prompts. Exiting non-zero makes `git push` fail outright, so a host
//!   `gea` happens not to know about would break pushes that used to work.
//! * `store` is ignored, because git would otherwise hand us a password a *user* typed and we
//!   would silently overwrite the token `auth login` verified.
//! * `erase` is ignored, and this one matters most: git erases credentials after a 401. Honouring
//!   it would mean one expired-token push silently logged the user out of `gea` itself, and the
//!   next `gea pr list` would report "you are not logged in" with no connection to the push.
//!
//! Silent on stdout, that is. A failure worth knowing about — an OAuth session that could not be
//! renewed — is still said on stderr, which git shows the user and does not parse.

use std::io::{BufRead, Write};

use clap::Args as ClapArgs;
use gitea_core::Result;
use gitea_core::config::HostKey;
use gitea_core::context::git::{INSECURE_TLS_ENV, InsecureTlsAnnouncement, instance_root};
use gitea_core::http::TlsPolicy;

use super::common::{self, Setup};
use crate::global::GlobalOpts;

#[derive(Debug, ClapArgs)]
pub struct Args {
    /// `get`, `store` or `erase`, as git passes it
    #[arg(value_name = "OPERATION")]
    pub operation: String,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    run_with(globals, args, &mut std::io::stdin().lock(), &mut std::io::stdout().lock())
}

/// The testable core. Streams are parameters so a test never touches the process's real stdin —
/// which under `cargo test` may be a terminal, and a helper that blocks on it would hang the
/// suite.
fn run_with(
    globals: &GlobalOpts,
    args: &Args,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
) -> Result<()> {
    // Read the request even for `store` and `erase`: git writes the whole block and a helper that
    // exits without draining it makes git see EPIPE and complain.
    let request = read_request(input)?;
    if args.operation != "get" {
        return Ok(());
    }
    let Some((login, token)) = lookup(globals, &request) else { return Ok(()) };

    // Echoing protocol and host back is not required, but it lets git check that the helper
    // answered the question it was asked rather than a cached different one.
    if let Some(p) = request.get("protocol") {
        writeln!(out, "protocol={p}")?;
    }
    if let Some(h) = request.get("host") {
        writeln!(out, "host={h}")?;
    }
    writeln!(out, "username={login}")?;
    writeln!(out, "password={}", token.expose())?;
    out.flush()?;
    Ok(())
}

/// The `key=value` lines git wrote, up to the blank line or EOF.
///
/// A `Vec` rather than a map because git may legally repeat a key (`wwwauth[]` in newer versions),
/// and dropping duplicates would be a silent change of meaning. `get` looks keys up by first
/// occurrence, which is what the protocol specifies.
type Request = Vec<(String, String)>;

trait Lookup {
    fn get(&self, key: &str) -> Option<&str>;
}

impl Lookup for Request {
    fn get(&self, key: &str) -> Option<&str> {
        self.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }
}

fn read_request(input: &mut dyn BufRead) -> Result<Request> {
    let mut out = Request::new();
    for line in input.lines() {
        let line = line?;
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once('=') {
            out.push((k.to_owned(), v.to_owned()));
        }
    }
    Ok(out)
}

/// The credential for the host git is asking about, or `None`.
///
/// Longest-prefix matching through [`gitea_core::config::Hosts::match_prefix`] rather than a
/// bare hostname lookup, because two Gitea instances can sit behind one authority at different
/// path prefixes — the case `setup-git` enables `credential.useHttpPath` for. Matching on the
/// authority alone would hand instance A's token to instance B.
/// Resolve a credential for the host git is asking about, renewing an OAuth session first.
///
/// # Why the refresh belongs here and not only in `Runtime`
///
/// `git` invokes this helper whenever it needs a password, which is typically hours after
/// `auth login` and never through `Runtime`. An OAuth access token lives an hour, so without
/// this every `git push` after the first would hand git a token the server has already stopped
/// accepting.
///
/// # Why a failed refresh is a warning, not an error
///
/// The module contract above: on `get`, a helper that cannot answer says nothing on stdout and
/// exits 0. Returning an error here would make one lapsed session break `git push` outright
/// instead of letting git fall through to the next helper or prompt. So the old token is
/// answered — it may have minutes left — and the failure goes to stderr, where the user sees why
/// a push is about to be refused.
fn lookup(globals: &GlobalOpts, request: &Request) -> Option<(String, common::Credential)> {
    let host = request.get("host")?;
    let path = request.get("path").unwrap_or("");
    let mut setup = Setup::load().ok()?;

    let key = match setup.hosts.match_prefix(host, path) {
        Some((entry, _)) => entry.name.clone(),
        None => {
            let parsed = HostKey::parse(host).ok()?;
            setup.hosts.get(&parsed).map(|e| e.name.clone())?
        }
    };
    let url = setup.hosts.get(&key).map(|e| e.url.clone())?;

    let login = setup.hosts.resolve_login(&key, globals.login.as_deref()).ok()?;
    let mut creds = setup.credentials(Some(&key));
    let token = creds.token(&mut setup.hosts, &key, &login).ok()??;
    let credential = common::Credential::new(token);

    // Renew before answering, if it is an OAuth session that is about to lapse. A failure is
    // swallowed on purpose (see above): the old access token may still have minutes left, and
    // if it does not, git's own 401 handling is a better outcome than a failed push.
    let credential = match credential.session() {
        Some(s)
            if s.can_refresh()
                && s.is_expiring(crate::oauth_refresh::SKEW, jiff::Timestamp::now()) =>
        {
            let announced = std::env::var(INSECURE_TLS_ENV).ok();
            let tls = helper_tls(globals, announced.as_deref(), &url, vouched_for_by);
            match crate::oauth_refresh::refresh_blocking(
                s,
                &mut setup.hosts,
                &key,
                &login,
                &mut creds,
                &url,
                tls,
            ) {
                Ok(fresh) => common::Credential::Oauth(Box::new(fresh)),
                Err(e) => {
                    common::warn(&e.kind);
                    credential
                }
            }
        }
        _ => credential,
    };

    // Deliberately not saving `hosts.toml` here: git can invoke a helper many times during one
    // fetch, and rewriting the file under a `git` process's feet buys nothing. A refresh is the
    // exception and saves itself, because a rotated refresh token that is not recorded is a
    // session that cannot be renewed again.
    Some((login, credential))
}

/// The TLS policy for a refresh against `instance_url`.
///
/// The helper's own `--insecure-skip-tls-verify` if given — nobody passes it, git runs the
/// helper — or else the relaxation announced through [`INSECURE_TLS_ENV`] by the gea invocation
/// behind this git process. The variable alone is worth nothing: a shell profile, an `.envrc` or
/// an inherited environment can set it. So it is honoured only when it names this very instance
/// **and** `vouch` confirms the process it names (see [`vouched_for_by`]). When it is honoured,
/// the usual warning is printed; when it is set but not honoured, that is said too.
fn helper_tls(
    globals: &GlobalOpts,
    announced: Option<&str>,
    instance_url: &str,
    vouch: impl Fn(u32) -> bool,
) -> TlsPolicy {
    let Some(raw) = announced else { return crate::runtime::tls_policy(globals) };
    match InsecureTlsAnnouncement::parse(raw) {
        Some(a) if a.instance == instance_root(instance_url) && vouch(a.pid) => {
            common::warn(&gitea_core::ErrorKind::TlsVerificationDisabled);
            TlsPolicy::AcceptInvalidCerts
        }
        Some(a) if a.instance != instance_root(instance_url) => crate::runtime::tls_policy(globals),
        _ => {
            crate::cmd::support::warn(&format!(
                "note: ignoring {INSECURE_TLS_ENV}: it was not set by a running \
                 `gea --insecure-skip-tls-verify` above this git process; certificates are verified"
            ));
            crate::runtime::tls_policy(globals)
        }
    }
}

/// Whether `pid` is a running `gea --insecure-skip-tls-verify` that this helper descends from:
/// an ancestor of this process (git's parent, normally), running this same gea binary, with the
/// flag on its own command line. Only a gea the user ran with the flag can pass all three —
/// an exported variable cannot make a process exist.
///
/// Linux only, through `/proc`. Elsewhere nothing vouches and certificates stay verified: the
/// safe direction for a check that cannot be made.
#[cfg(target_os = "linux")]
fn vouched_for_by(pid: u32) -> bool {
    let same_binary = || {
        let theirs = std::fs::read_link(format!("/proc/{pid}/exe")).ok();
        theirs.is_some() && theirs == std::env::current_exe().ok()
    };
    let with_flag = || {
        std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|cmdline| carries_flag(&cmdline))
    };
    is_ancestor(pid, std::process::id(), proc_parent) && same_binary() && with_flag()
}

#[cfg(not(target_os = "linux"))]
fn vouched_for_by(_pid: u32) -> bool {
    false
}

/// The parent of `pid`, from `/proc/<pid>/stat`.
#[cfg(target_os = "linux")]
fn proc_parent(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // `pid (comm) state ppid …`; `comm` may itself contain spaces and parentheses, so the fields
    // are counted from the last `)`.
    stat.rsplit_once(')')?.1.split_whitespace().nth(1)?.parse().ok()
}

/// Whether `target` is reached by walking parents up from `start`, within a few generations.
#[cfg_attr(not(target_os = "linux"), allow(dead_code, reason = "used by the /proc check only"))]
fn is_ancestor(target: u32, start: u32, parent_of: impl Fn(u32) -> Option<u32>) -> bool {
    const GENERATIONS: usize = 8;
    let mut current = start;
    for _ in 0..GENERATIONS {
        match parent_of(current) {
            Some(parent) if parent == target => return true,
            Some(parent) if parent > 1 => current = parent,
            _ => return false,
        }
    }
    false
}

/// Whether a NUL-separated command line carries `--insecure-skip-tls-verify` as an argument.
#[cfg_attr(not(target_os = "linux"), allow(dead_code, reason = "used by the /proc check only"))]
fn carries_flag(cmdline: &[u8]) -> bool {
    cmdline.split(|b| *b == 0).any(|arg| arg == b"--insecure-skip-tls-verify")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: the credential helper's OAuth refresh verifying a certificate the gea
    /// command that ran git had been told to accept — or accepting one because somebody exported
    /// the variable, or for a host it was not told about.
    #[test]
    fn the_announced_relaxation_needs_its_own_instance_and_a_vouching_gea() {
        let g = GlobalOpts::default();
        let url = "https://git.example.org/";
        let yes = |_| true;
        let no = |_| false;
        let ours = Some("42 https://git.example.org");
        assert_eq!(helper_tls(&g, ours, url, yes), TlsPolicy::AcceptInvalidCerts);
        assert_eq!(helper_tls(&g, ours, url, no), TlsPolicy::Verify, "exported by hand");
        assert_eq!(helper_tls(&g, Some("42 https://evil.example"), url, yes), TlsPolicy::Verify);
        assert_eq!(
            helper_tls(&g, Some("42 https://git.example.org/other"), url, yes),
            TlsPolicy::Verify
        );
        assert_eq!(helper_tls(&g, Some("https://git.example.org"), url, yes), TlsPolicy::Verify);
        assert_eq!(helper_tls(&g, None, url, yes), TlsPolicy::Verify);
    }

    #[test]
    fn an_ancestor_is_found_by_walking_parents_and_nothing_else_is() {
        let parent_of = |pid| match pid {
            30 => Some(20),
            20 => Some(10),
            10 => Some(1),
            _ => None,
        };
        assert!(is_ancestor(10, 30, parent_of));
        assert!(is_ancestor(20, 30, parent_of));
        assert!(!is_ancestor(30, 30, parent_of), "itself is not its own ancestor");
        assert!(!is_ancestor(99, 30, parent_of));
    }

    #[test]
    fn the_flag_must_be_a_whole_argument_on_the_command_line() {
        assert!(carries_flag(b"gea\0--insecure-skip-tls-verify\0pr\0checkout\0"));
        assert!(!carries_flag(b"gea\0pr\0checkout\0"));
        assert!(!carries_flag(b"gea\0--insecure-skip-tls-verify-not\0"));
    }

    /// The real `/proc` walk: this test's own parent is an ancestor, a made-up pid is not, and
    /// a process that is not gea with the flag (this test binary) vouches for nothing.
    #[cfg(target_os = "linux")]
    #[test]
    fn proc_walk_finds_the_real_parent() {
        let parent = std::os::unix::process::parent_id();
        assert!(is_ancestor(parent, std::process::id(), proc_parent));
        assert!(!is_ancestor(u32::MAX, std::process::id(), proc_parent));
        assert!(!vouched_for_by(parent));
    }

    #[test]
    fn a_request_is_read_up_to_the_blank_line() {
        let mut input = "protocol=https\nhost=git.example.org\n\nignored=yes\n".as_bytes();
        let req = read_request(&mut input).unwrap();
        assert_eq!(req.get("protocol"), Some("https"));
        assert_eq!(req.get("host"), Some("git.example.org"));
        assert_eq!(req.get("ignored"), None);
    }

    /// Bug this prevents: splitting on the last `=` (or on every `=`), which mangles a value that
    /// legitimately contains one — git sends `wwwauth[]=Basic realm="x=y"` on a 401.
    #[test]
    fn a_value_may_contain_an_equals_sign() {
        let mut input = "wwwauth[]=Basic realm=\"a=b\"\n".as_bytes();
        let req = read_request(&mut input).unwrap();
        assert_eq!(req.get("wwwauth[]"), Some("Basic realm=\"a=b\""));
    }

    /// Bug this prevents: honouring `erase`. git erases credentials after a 401, so one expired
    /// token during `git push` would silently log the user out of gea, and the next `gea`
    /// command would report "you are not logged in" with nothing linking it to the push.
    #[test]
    fn store_and_erase_do_nothing_at_all() {
        for op in ["store", "erase"] {
            let args = Args { operation: op.to_owned() };
            let mut input =
                "protocol=https\nhost=git.example.org\npassword=typed-by-a-human\n".as_bytes();
            let mut out = Vec::new();
            run_with(&GlobalOpts::default(), &args, &mut input, &mut out).unwrap();
            assert!(out.is_empty(), "{op} answered with {:?}", String::from_utf8_lossy(&out));
        }
    }
}
