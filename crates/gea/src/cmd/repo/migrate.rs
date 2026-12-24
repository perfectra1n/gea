//! `gea repo migrate` — import a repository the server clones itself, from another forge or any
//! git address, optionally with its issues, labels, milestones, pull requests and releases.
//!
//! # Source credentials never come from the command line
//!
//! The source's password or token reaches Gitea in the request body, and from the command line it
//! would also reach shell history and the process list. So there are no `--auth-password` or
//! `--auth-token` value flags: a password comes from `--auth-password-file`, a hidden prompt or a
//! pipe; a token from `--auth-token-file` or `--with-token` (a prompt or a pipe). A file flag
//! takes `-` for stdin. Under `--dry-run` nothing is read, and the report shows the mask.
//!
//! # Refused before any request
//!
//! A mirror copies git data only, and a plain `git` source has no issues or releases, so asking
//! for metadata with either is a usage error rather than an import that silently skips it. An
//! address with credentials in it is refused by [`CloneUrl`] itself.

use clap::Args as ClapArgs;
use gitea_core::Result;
use gitea_core::types::RepoSlug;
use gitea_model::{MigrateRepoOptions, MigrateRepoOptionsService, Repository};

use crate::args::{CloneUrl, MirrorInterval, known_enum};
use crate::cmd::support::interact::{self, Ask, InDryRun, Needed, SecretAsk, SecretSource};
use crate::cmd::support::{self, Emit, FileArg, Shape, usage};
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Import a repository into Gitea. The server clones the address itself, so it
must be reachable from the server, not only from here.

With --service naming the source forge, its issues, labels, milestones, pull
requests, releases and wiki can come along. Credentials for the source are read
from a file, stdin, or a hidden prompt, never from the command line.

Choose --public or --private, or answer the visibility prompt.

  gea repo migrate https://example.com/o/r.git --private
  gea repo migrate https://github.com/o/r me/r --service github --issues --labels \\
      --auth-token-file ~/.gh-token --public
  gea repo migrate https://git.example.org/o/r.git --mirror --mirror-interval 8h --private
  gea repo migrate https://git.example.org/o/r.git --auth-user me --private
  pass show gh | gea repo migrate https://github.com/o/r --service github --with-token --private")]
pub struct Args {
    /// The address Gitea clones from: http(s) or git, without credentials or an `@` in it (write
    /// a literal @ as %40)
    #[arg(value_name = "CLONE-URL")]
    pub url: CloneUrl,

    /// `owner/name`, or a bare name in your own account. Defaults to the URL's last segment
    #[arg(value_name = "OWNER/NAME")]
    pub name: Option<String>,

    /// The forge the source lives on, so its issues and releases can be copied
    #[arg(
        long,
        value_name = "SERVICE",
        default_value = "git",
        value_parser = known_enum::<MigrateRepoOptionsService>()
    )]
    pub service: MigrateRepoOptionsService,

    /// Anyone can read it
    #[arg(long, conflicts_with = "private")]
    pub public: bool,

    /// Only you and your collaborators can read it
    #[arg(long)]
    pub private: bool,

    /// One-line description
    #[arg(long, value_name = "TEXT")]
    pub description: Option<String>,

    /// Keep it a pull mirror of the source
    #[arg(long)]
    pub mirror: bool,

    /// How often the mirror pulls, e.g. 8h or 30m; 0 means only when asked
    #[arg(long, value_name = "DURATION", requires = "mirror")]
    pub mirror_interval: Option<MirrorInterval>,

    #[command(flatten)]
    pub items: Items,

    /// Copy the LFS objects too
    #[arg(long)]
    pub lfs: bool,

    /// Where the source's LFS objects live, when not beside the repository
    #[arg(long, value_name = "URL", requires = "lfs", value_parser = lfs_endpoint)]
    pub lfs_endpoint: Option<CloneUrl>,

    #[command(flatten)]
    pub auth: AuthArgs,
}

/// What besides the git data to copy. Everything but the wiki needs a `--service` with an API.
#[derive(Debug, Clone, Copy, Default, ClapArgs)]
pub struct Items {
    /// Copy the wiki
    #[arg(long)]
    pub wiki: bool,
    /// Copy the issues
    #[arg(long)]
    pub issues: bool,
    /// Copy the labels
    #[arg(long)]
    pub labels: bool,
    /// Copy the milestones
    #[arg(long)]
    pub milestones: bool,
    /// Copy the pull requests
    #[arg(long = "pull-requests")]
    pub pull_requests: bool,
    /// Copy the releases
    #[arg(long)]
    pub releases: bool,
}

impl Items {
    /// Forge metadata, everything but the wiki: what a plain git source or a mirror cannot carry.
    fn metadata(self) -> bool {
        self.issues || self.labels || self.milestones || self.pull_requests || self.releases
    }
}

/// Credentials for the *source*. Never accepted as an argument value.
#[derive(Debug, Clone, Default, ClapArgs)]
pub struct AuthArgs {
    /// User name on the source; the password is asked for, piped, or read from
    /// --auth-password-file
    #[arg(long, value_name = "USER")]
    pub auth_user: Option<String>,

    /// Read the source password from this file, or `-` for stdin (its first line)
    #[arg(long, value_name = "FILE", requires = "auth_user")]
    pub auth_password_file: Option<FileArg>,

    /// Read a source API token from this file, or `-` for stdin
    #[arg(long, value_name = "FILE", conflicts_with = "auth_user")]
    pub auth_token_file: Option<FileArg>,

    /// Ask for a source API token (a hidden prompt), or read it from stdin
    #[arg(long, conflicts_with_all = ["auth_user", "auth_token_file"])]
    pub with_token: bool,
}

/// The source credential, resolved. Its `Debug` never shows the secret.
pub(crate) enum SourceAuth {
    None,
    Password { user: String, password: String },
    Token(String),
}

impl std::fmt::Debug for SourceAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mask = gitea_core::http::redact::MASK;
        match self {
            Self::None => f.write_str("None"),
            Self::Password { user, .. } => {
                f.debug_struct("Password").field("user", user).field("password", &mask).finish()
            }
            Self::Token(_) => f.debug_tuple("Token").field(&mask).finish(),
        }
    }
}

/// Where the import lands: an owner when one was named (otherwise Gitea uses your account, so
/// no request is spent asking who you are), and the name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub owner: Option<String>,
    pub name: String,
}

impl From<&RepoSlug> for Target {
    fn from(slug: &RepoSlug) -> Self {
        Self { owner: Some(slug.owner.clone()), name: slug.name.clone() }
    }
}

/// The run-time-free checks, and the target they settle. Every refusal names the flag to change.
pub(crate) fn validate(args: &Args) -> Result<Target> {
    if args.mirror && args.items.metadata() {
        return Err(usage(
            "a mirror copies git data only; drop the metadata switches (--issues, --labels, \
             --milestones, --pull-requests, --releases) or --mirror",
        ));
    }
    // Gitea reads a token only for a forge's API; a plain git clone authenticates with a user
    // and password, and would silently drop the token.
    if args.service == MigrateRepoOptionsService::Git
        && (args.auth.auth_token_file.is_some() || args.auth.with_token)
    {
        return Err(usage(
            "a plain git source takes a user and password, not a token; pass --auth-user USER \
             --auth-password-file FILE, or name the forge with --service github|gitea|gitlab|…",
        ));
    }
    if args.service == MigrateRepoOptionsService::Git && args.items.metadata() {
        return Err(usage(
            "plain git has no issues or releases to copy; pass --service github|gitea|gitlab|…",
        ));
    }
    match &args.name {
        // A name with no `/` is a repository in your account; anything else has to be a whole
        // OWNER/NAME, rather than a typo Gitea would turn into a strange repository name.
        Some(arg) if !arg.contains('/') && !arg.trim().is_empty() => {
            Ok(Target { owner: None, name: arg.trim().to_owned() })
        }
        Some(arg) => arg.parse::<RepoSlug>().map(|slug| Target::from(&slug)).map_err(|_| {
            usage(format!(
                "{} is not a repository to import into; write OWNER/NAME, or a bare NAME in \
                 your account",
                gitea_core::types::shown_quoted(arg, gitea_core::types::masked)
            ))
        }),
        None => match (args.url.repo_name(), args.url.last_segment()) {
            (Some(name), _) => Ok(Target { owner: None, name: name.to_owned() }),
            (None, Some(segment)) => Err(usage(format!(
                "{segment} is not a name Gitea takes for a repository (letters, digits, `-`, `_` \
                 and `.`, at most 100 bytes, no `..`, not ending .git, .wiki, .rss or .atom); name the new repository as the \
                 argument after the address, OWNER/NAME or a bare NAME"
            ))),
            (None, None) => Err(usage(format!(
                "{} has no last path segment to name the repository by; name the new \
                 repository as the argument after the address, OWNER/NAME or a bare NAME",
                args.url
            ))),
        },
    }
}

/// Read the source credential: a file (or `-`), else a hidden prompt, else a pipe. Under a dry
/// run of the import, nothing is read and the mask stands in for it.
pub(crate) fn source_auth(rt: &Runtime, auth: &AuthArgs) -> Result<SourceAuth> {
    let may_prompt = support::can_prompt(rt);
    if let Some(user) = &auth.auth_user {
        let given = auth.auth_password_file.as_ref().map(|file| SecretSource::File {
            flag: "--auth-password-file",
            file,
            shape: Shape::FirstLine,
        });
        let prompt = format!("Password for {user} on the source");
        let password = interact::read_secret(
            given,
            &SecretAsk {
                may_prompt,
                needed: Needed::Flag("--auth-password-file"),
                prompt: &prompt,
                missing: "no password for --auth-user: pipe it in, or pass \
                          --auth-password-file <file|->",
                piped: Shape::FirstLine,
                ask: Ask::Once,
                in_dry_run: InDryRun::Mask,
            },
        )?;
        return Ok(SourceAuth::Password { user: user.clone(), password });
    }
    let given = auth.auth_token_file.as_ref().map(|file| SecretSource::File {
        flag: "--auth-token-file",
        file,
        shape: Shape::TrimNewline,
    });
    if given.is_none() && !auth.with_token {
        return Ok(SourceAuth::None);
    }
    let token = interact::read_secret(
        given,
        &SecretAsk {
            may_prompt,
            needed: Needed::Flag("--auth-token-file"),
            prompt: "Source API token",
            missing: "no token for --with-token: pipe it in, or pass --auth-token-file <file|->",
            piped: Shape::TrimNewline,
            ask: Ask::Once,
            in_dry_run: InDryRun::Mask,
        },
    )?;
    Ok(SourceAuth::Token(token))
}

/// Everything the body carries besides where it lands and its visibility.
pub(crate) struct MigrateOpts<'a> {
    pub service: &'a MigrateRepoOptionsService,
    pub description: Option<&'a str>,
    pub mirror: bool,
    pub interval: Option<MirrorInterval>,
    pub items: Items,
    pub lfs: bool,
    pub lfs_endpoint: Option<&'a CloneUrl>,
    pub auth: &'a SourceAuth,
}

/// `POST /repos/migrate`'s body, shared with `repo create --mirror-from`. A switch that is off
/// is left out rather than sent as `false`, so the body says only what was asked for.
pub(crate) fn body(
    target: &Target,
    url: &CloneUrl,
    private: bool,
    opts: &MigrateOpts<'_>,
) -> MigrateRepoOptions {
    let on = |b: bool| b.then_some(true);
    let (auth_username, auth_password, auth_token) = match opts.auth {
        SourceAuth::None => (None, None, None),
        SourceAuth::Password { user, password } => {
            (Some(user.clone()), Some(password.clone()), None)
        }
        SourceAuth::Token(token) => (None, None, Some(token.clone())),
    };
    MigrateRepoOptions {
        clone_addr: url.as_str().to_owned(),
        repo_name: target.name.clone(),
        repo_owner: target.owner.clone(),
        service: Some(opts.service.clone()),
        description: opts.description.map(str::to_owned),
        private: Some(private),
        mirror: on(opts.mirror),
        mirror_interval: opts.interval.map(MirrorInterval::as_go),
        wiki: on(opts.items.wiki),
        issues: on(opts.items.issues),
        labels: on(opts.items.labels),
        milestones: on(opts.items.milestones),
        pull_requests: on(opts.items.pull_requests),
        releases: on(opts.items.releases),
        lfs: on(opts.lfs),
        lfs_endpoint: opts.lfs_endpoint.map(|u| u.as_str().to_owned()),
        auth_username,
        auth_password,
        auth_token,
        ..MigrateRepoOptions::default()
    }
}

/// `POST /repos/migrate`, with the server's refusal kept and a pointer added when it is about the
/// server failing to reach the source.
pub(crate) async fn post(api: &gitea_client::Api, body: &MigrateRepoOptions) -> Result<Repository> {
    api.repo().migrate(body).await.map_err(|e| {
        if gitea_core::dry_run::withheld(&e) {
            return e;
        }
        with_reachability_hint(e, &shown_target(body))
    })
}

/// The repository `body` imports into, as `gea repo view` takes it: `owner/name`, or the bare
/// name of one in the user's own account.
fn shown_target(body: &MigrateRepoOptions) -> String {
    match body.repo_owner.as_deref() {
        Some(owner) => format!("{owner}/{}", body.repo_name),
        None => body.repo_name.clone(),
    }
}

/// `--lfs-endpoint`: an http(s) address (LFS has no `git://` transport) with no credentials in it,
/// which the source's `--auth-*` flags do not cover.
fn lfs_endpoint(s: &str) -> std::result::Result<CloneUrl, crate::args::Refusal> {
    let is_http = s.trim().split_once("://").is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    });
    if !is_http {
        return Err(crate::args::Refusal::quoting(s.trim(), |shown| {
            format!(
                "LFS is served over http or https, so --lfs-endpoint is written \
                 https://host/path, not {}",
                shown.text(|raw| gitea_core::http::redact::url(raw).into_owned())
            )
        }));
    }
    CloneUrl::parse_or(s, || {
        "--lfs-endpoint's address carries credentials, which Gitea would store with it; drop them \
         (an LFS server that needs its own credentials cannot be given them here)"
            .to_owned()
    })
}

/// The server failing on, or timing out over, the clone it makes itself: the address may be
/// reachable from here and not from there. Decided by the error's kind, never its wording.
///
/// A timeout once the request was sent is only this end giving up: the import into `target` may
/// still be running on the server, and a retry would collide with it, so that is said too. A
/// connect that timed out, or a request cut off while it was sent, reached Gitea as no whole
/// request, and is left as it is.
fn with_reachability_hint(e: gitea_core::Error, target: &str) -> gitea_core::Error {
    use gitea_core::ErrorKind as K;
    const REACH: &str = "Gitea clones the URL itself, so it must be reachable from the server";
    match e.kind() {
        // A connect that timed out sent nothing, and one cut off while sending sent no whole
        // request: there is no import, and Gitea cloned nothing.
        K::Timeout {
            phase: gitea_core::error::Phase::Connect | gitea_core::error::Phase::Send,
            ..
        } => e,
        K::Timeout { .. } => e.with_hint(format!(
            "{REACH}; the import may still be running, so check `gea repo view {target}` before \
             retrying"
        )),
        K::ServerError { .. } => e.with_hint(REACH),
        _ => e,
    }
}

/// Import `args.url`; `target` is what [`validate`] settled before the runtime existed.
pub async fn run(
    rt: &Runtime,
    globals: &crate::global::GlobalOpts,
    args: &Args,
    target: &Target,
    emit: &mut Emit,
) -> Result<()> {
    // The repository made is named without a host: in a checkout whose remote could be on
    // either of two saved instances, the active one is a guess.
    rt.certain_host(globals, None)?;
    let private = super::create::visibility(rt, args.public, args.private)?;
    let auth = source_auth(rt, &args.auth)?;
    let opts = MigrateOpts {
        service: &args.service,
        description: args.description.as_deref(),
        mirror: args.mirror,
        interval: args.mirror_interval,
        items: args.items,
        lfs: args.lfs,
        lfs_endpoint: args.lfs_endpoint.as_ref(),
        auth: &auth,
    };
    let repo = post(&support::api(rt), &body(target, &args.url, private, &opts)).await?;
    support::note(rt.term(), &imported(&args.url, &repo.full_name, args));
    super::create::report(emit, &repo)
}

/// The human note: what was imported where, and how a mirror keeps up.
fn imported(url: &CloneUrl, full_name: &str, args: &Args) -> String {
    let mirror = match (args.mirror, &args.mirror_interval) {
        (false, _) => String::new(),
        (true, None) => " (pull mirror)".to_owned(),
        (true, Some(i)) if i.is_never() => " (pull mirror, synced manually)".to_owned(),
        (true, Some(i)) => format!(" (pull mirror, every {i})"),
    };
    format!("Imported {url} into {full_name}{mirror}")
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gitea_core::http::transport::Canned;

    use super::*;
    use crate::cmd::support::testing as t;

    const NEW: &str = r#"{"id":2,"name":"b","full_name":"o/b","owner":{"login":"o"},"private":true,"mirror":false,"html_url":"https://forge.test/o/b","clone_url":"https://forge.test/o/b.git"}"#;

    #[derive(clap::Parser)]
    struct Harness {
        #[command(flatten)]
        args: Args,
    }

    fn parse(words: &[&str]) -> std::result::Result<Args, clap::Error> {
        let mut argv = vec!["gea"];
        argv.extend(words);
        <Harness as clap::Parser>::try_parse_from(argv).map(|h| h.args)
    }

    fn fake() -> Arc<gitea_core::http::FakeTransport> {
        Arc::new(t::on(t::transport(), "POST", "/api/v1/repos/migrate", Canned::json(201, NEW)))
    }

    /// The body `gea repo migrate <argv>` sends, and what it printed.
    fn sent(argv: &[&str]) -> (serde_json::Value, String) {
        let fake = fake();
        let mut words = vec!["repo", "migrate"];
        words.extend(argv);
        let (result, out) = t::run_captured(&words, Arc::clone(&fake), t::checkout);
        result.unwrap_or_else(|e| panic!("{argv:?}: {e}"));
        (t::body(&fake, "POST", "/api/v1/repos/migrate"), out)
    }

    /// The command line refused, with how many requests it made first.
    fn refused(argv: &[&str]) -> (gitea_core::Error, usize) {
        let fake = fake();
        let mut words = vec!["repo", "migrate"];
        words.extend(argv);
        let (result, _) = t::run_captured(&words, Arc::clone(&fake), t::checkout);
        (result.expect_err("refused"), t::requests(&fake).len())
    }

    #[test]
    fn a_git_import_sends_the_url_name_and_visibility() {
        let (body, out) = sent(&["https://example.com/a/b.git", "o/b", "--private"]);
        assert_eq!(
            body,
            serde_json::json!({
                "clone_addr": "https://example.com/a/b.git",
                "repo_name": "b",
                "repo_owner": "o",
                "service": "git",
                "private": true,
            })
        );
        assert_eq!(out, "https://forge.test/o/b\n");
    }

    #[test]
    fn service_and_items_reach_the_body() {
        let (body, _) = sent(&[
            "https://github.com/a/b",
            "--service",
            "github",
            "--issues",
            "--labels",
            "--milestones",
            "--pull-requests",
            "--releases",
            "--wiki",
            "--lfs",
            "--lfs-endpoint",
            "https://lfs.example.com/a/b",
            "--description",
            "copied",
            "--public",
        ]);
        assert_eq!(body["service"], "github");
        for item in ["issues", "labels", "milestones", "pull_requests", "releases", "wiki", "lfs"] {
            assert_eq!(body[item], true, "{item}: {body}");
        }
        assert_eq!(body["lfs_endpoint"], "https://lfs.example.com/a/b");
        assert_eq!(body["description"], "copied");
        assert_eq!(body["private"], false);
        assert!(body.get("repo_owner").is_none(), "a bare name lands in your account: {body}");
        assert_eq!(body["repo_name"], "b");
    }

    #[test]
    fn a_mirror_carries_its_interval_in_gos_form() {
        let (body, _) = sent(&[
            "https://example.com/a/b.git",
            "--mirror",
            "--mirror-interval",
            "8h",
            "--private",
        ]);
        assert_eq!(body["mirror"], true);
        assert_eq!(body["mirror_interval"], "8h0m0s");
    }

    /// Bug this prevents: a mirror or plain-git import accepting metadata switches it cannot
    /// honour, and producing a repository without the issues the user asked for.
    #[test]
    fn mirror_with_metadata_is_refused_before_any_request() {
        let (e, calls) =
            refused(&["https://example.com/a/b.git", "--mirror", "--issues", "--private"]);
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("a mirror copies git data only"), "{e}");
        assert_eq!(calls, 0);
    }

    #[test]
    fn git_service_with_metadata_is_refused() {
        let (e, calls) = refused(&["https://example.com/a/b.git", "--releases", "--private"]);
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("plain git has no issues"), "{e}");
        assert_eq!(calls, 0);
        // The wiki is git data, so a plain git source may bring it.
        assert!(sent(&["https://example.com/a/b.git", "--wiki", "--private"]).0["wiki"] == true);
    }

    #[test]
    fn lfs_endpoint_needs_lfs() {
        assert!(parse(&["https://h/a/b", "--lfs-endpoint", "https://h/lfs"]).is_err());
        assert!(parse(&["https://h/a/b", "--lfs", "--lfs-endpoint", "https://h/lfs"]).is_ok());
    }

    /// The LFS endpoint is its own address: http(s) only, and refused credentials are not
    /// pointed at the source's `--auth-*` flags, which do not reach it.
    #[test]
    fn the_lfs_endpoint_is_an_http_address_without_credentials() {
        let lfs = |endpoint: &str| {
            parse(&["https://h/a/b", "--lfs", "--lfs-endpoint", endpoint])
                .map(|_| ())
                .map_err(|e| e.to_string())
        };
        assert!(lfs("https://lfs.h/a/b").is_ok());
        assert!(lfs("git://h/a/b").unwrap_err().contains("http or https"));
        let said = lfs("lfs.h/a/b").unwrap_err();
        assert!(said.contains("http or https") && !said.contains("gea raw"), "{said}");
        let said = lfs("https://u:p@lfs.h/a/b").unwrap_err();
        assert!(said.contains("--lfs-endpoint") && !said.contains("--auth-user"), "{said}");
        // Its refusal prints the address masked, whichever credential name the query uses.
        for endpoint in ["git://h/a/b?password=s3cret", "lfs.h/a/b?api_key=s3cret"] {
            // As the user reads it: clap's own frame, which quotes the raw value, is replaced by
            // the refusal (`Refusal::of_clap`) before anything is printed.
            let e = parse(&["https://h/a/b", "--lfs", "--lfs-endpoint", endpoint]).unwrap_err();
            let said = crate::args::Refusal::of_clap(&e).expect("a refusal").to_string();
            assert!(!said.contains("s3cret"), "{endpoint}: {said}");
        }
    }

    #[test]
    fn mirror_interval_needs_mirror() {
        assert!(parse(&["https://h/a/b", "--mirror-interval", "8h"]).is_err());
    }

    /// Bug this prevents: a credential typed into the address, stored by Gitea with it.
    #[test]
    fn an_address_with_credentials_is_refused() {
        assert!(parse(&["https://me:pw@h/a/b"]).is_err());
    }

    #[test]
    fn a_token_file_is_read_and_sent_as_auth_token() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        std::fs::write(&path, "s3cret\n").unwrap();
        let file = path.display().to_string();
        let (body, _) =
            sent(&["https://h/a/b", "--private", "--service", "gitea", "--auth-token-file", &file]);
        assert_eq!(body["auth_token"], "s3cret", "one trailing newline is not the token");
        assert!(body.get("auth_username").is_none());
    }

    /// The reachability hint follows the error's kind: a server failure or a timeout on the
    /// import, not a refusal that happens to mention a clone.
    #[test]
    fn the_reachability_hint_is_for_a_failing_server_only() {
        use gitea_core::http::transport::Canned;
        let hint_for = |status: u16, msg: &str| {
            let fake = Arc::new(t::on(
                t::transport(),
                "POST",
                "/api/v1/repos/migrate",
                Canned::json(status, format!(r#"{{"message":"{msg}"}}"#)),
            ));
            let (r, _) = t::run_captured(
                &["repo", "migrate", "https://h/a/b", "o/b", "--private"],
                fake,
                t::checkout,
            );
            format!("{:?}", r.unwrap_err()).contains("reachable from the server")
        };
        assert!(hint_for(500, "migration failed"));
        assert!(!hint_for(422, "cannot clone into an existing repository"));
    }

    /// Bug this prevents: a migration retried after a timeout, when the first import is still
    /// running on the server and the retry can only collide with it.
    #[test]
    fn a_timed_out_import_may_still_be_running() {
        use gitea_core::ErrorKind as K;
        let timeout = gitea_core::Error::new(K::Timeout {
            host: "h".into(),
            after: std::time::Duration::from_secs(30),
            phase: gitea_core::error::Phase::Headers,
        });
        let e = with_reachability_hint(timeout, "o/b");
        let hint = e.ctx.hint.clone().unwrap_or_default();
        assert!(hint.contains("reachable from the server"), "{hint}");
        assert!(hint.contains("may still be running"), "{hint}");
        // Bug this prevents: a connect that timed out, which sent nothing, said to have left an
        // import running.
        let unsent = gitea_core::Error::new(K::Timeout {
            host: "h".into(),
            after: std::time::Duration::from_secs(10),
            phase: gitea_core::error::Phase::Connect,
        });
        let e = with_reachability_hint(unsent, "o/b");
        assert_eq!(e.ctx.hint, None, "nothing reached the server");
        // Nor one cut off while the request was being sent: Gitea had no whole request to act on.
        let cut = gitea_core::Error::new(K::Timeout {
            host: "h".into(),
            after: std::time::Duration::from_secs(10),
            phase: gitea_core::error::Phase::Send,
        });
        let e = with_reachability_hint(cut, "o/b");
        assert_eq!(e.ctx.hint, None, "no whole request reached the server");
        assert!(hint.contains("gea repo view o/b"), "{hint}");
        // No owner given: the repository is the user's own, which a bare name names.
        let mine = MigrateRepoOptions { repo_name: "b".into(), ..MigrateRepoOptions::default() };
        assert_eq!(shown_target(&mine), "b");
        let theirs = MigrateRepoOptions { repo_owner: Some("o".into()), ..mine };
        assert_eq!(shown_target(&theirs), "o/b");
        let failed =
            gitea_core::Error::new(K::ServerError { status: 500, server_message: "x".into() });
        let hint = with_reachability_hint(failed, "o/b").ctx.hint.unwrap_or_default();
        assert!(!hint.contains("may still be running"), "{hint}");
    }

    /// Gitea drops a token on a plain git clone, so it is refused before anything is read,
    /// pointing at the user and password a git source does take.
    #[test]
    fn a_token_for_a_plain_git_source_is_refused() {
        for auth in [&["--auth-token-file", "/nonexistent"][..], &["--with-token"]] {
            let mut argv = vec!["https://h/a/b", "--private"];
            argv.extend_from_slice(auth);
            let (e, requests) = refused(&argv);
            assert_eq!((e.exit_code(), requests), (2, 0), "{auth:?}: {e}");
            assert!(e.to_string().contains("--auth-user USER --auth-password-file FILE"), "{e}");
        }
    }

    #[test]
    fn a_password_file_is_read_up_to_its_first_line_and_sent_with_the_user() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pw");
        std::fs::write(&path, "hunter2\n").unwrap();
        let file = path.display().to_string();
        let (body, _) = sent(&[
            "https://h/a/b",
            "--private",
            "--auth-user",
            "me",
            "--auth-password-file",
            &file,
        ]);
        assert_eq!(body["auth_username"], "me");
        assert_eq!(body["auth_password"], "hunter2");
        assert!(body.get("auth_token").is_none());
    }

    /// Stdin carries one secret, so the two file flags can never both be `-`: a password belongs
    /// to `--auth-user`, which a token conflicts with.
    #[test]
    fn with_token_and_auth_user_conflict() {
        assert!(parse(&["https://h/a/b", "--with-token", "--auth-user", "me"]).is_err());
        assert!(
            parse(&[
                "https://h/a/b",
                "--auth-user",
                "me",
                "--auth-password-file",
                "-",
                "--auth-token-file",
                "-"
            ])
            .is_err()
        );
        assert!(parse(&["https://h/a/b", "--with-token", "--auth-token-file", "t"]).is_err());
        assert!(parse(&["https://h/a/b", "--auth-password-file", "p"]).is_err(), "needs a user");
    }

    #[test]
    fn the_name_defaults_to_the_urls_last_segment() {
        let target = validate(&parse(&["https://h/o/proj.git"]).unwrap()).unwrap();
        assert_eq!(target, Target { owner: None, name: "proj".to_owned() });
        let target = validate(&parse(&["https://h/o/proj.git", "acme/p2"]).unwrap()).unwrap();
        assert_eq!(target, Target { owner: Some("acme".to_owned()), name: "p2".to_owned() });
        let e = validate(&parse(&["https://h"]).unwrap()).unwrap_err();
        assert!(e.to_string().contains("name the new repository"), "{e}");
        // A last segment Gitea refuses as a name is refused here, asking for one.
        for (address, segment) in [
            ("https://h/team/lib%40v2.git", "lib%40v2"),
            ("https://h/o/proj.wiki.git", "proj.wiki"),
        ] {
            let e = validate(&parse(&[address]).unwrap()).unwrap_err();
            assert_eq!(e.exit_code(), 2, "{e}");
            assert!(e.to_string().contains(&format!("{segment} is not a name Gitea takes")), "{e}");
            assert!(e.to_string().contains("NAME"), "{e}");
        }
    }

    /// Bug this prevents: the placeholder for a name holding an address that may hide a
    /// password quoted, as though it were the name typed.
    #[test]
    fn a_withheld_name_is_not_quoted() {
        let e = validate(&parse(&["https://h/o/p", "x//u:s3cret@h/o"]).unwrap()).unwrap_err();
        let said = e.to_string();
        assert!(
            said.starts_with(gitea_core::types::WITHHELD_VALUE) && !said.contains("s3cret"),
            "{said}"
        );
    }

    /// Only a name with no `/` is a bare repository name; anything else must be OWNER/NAME, and
    /// is refused before any prompt or request.
    #[test]
    fn a_name_with_a_slash_must_be_owner_slash_name() {
        let bare = validate(&parse(&["https://h/o/p", "p2"]).unwrap()).unwrap();
        assert_eq!(bare, Target { owner: None, name: "p2".to_owned() });
        for bad in ["acme/", "/p", "a/b/c", " ", "acme//p"] {
            let e = validate(&parse(&["https://h/o/p", bad]).unwrap()).unwrap_err();
            assert_eq!(e.exit_code(), 2, "{bad:?}");
            assert!(e.to_string().contains("OWNER/NAME"), "{bad:?}: {e}");
        }
        let (e, requests) = refused(&["https://h/o/p", "a/b/c", "--auth-user", "me"]);
        assert_eq!((e.exit_code(), requests), (2, 0), "{e}");
        // Bug this prevents: an address given as the target named back, password and all.
        for target in ["https://ada:s3cret@forge.test/o/r", "ada:s3cret@forge.test/o/r"] {
            let e = validate(&parse(&["https://h/o/p", target]).unwrap()).unwrap_err().to_string();
            assert!(!e.contains("s3cret"), "{e}");
        }
    }

    #[test]
    fn the_source_credential_never_shows_in_debug() {
        let auth = SourceAuth::Password { user: "me".to_owned(), password: "hunter2".to_owned() };
        assert!(!format!("{auth:?}").contains("hunter2"));
        assert!(!format!("{:?}", SourceAuth::Token("t0k".to_owned())).contains("t0k"));
    }

    #[test]
    fn the_note_says_how_a_mirror_keeps_up() {
        let note = |words: &[&str]| {
            let args = parse(words).unwrap();
            imported(&args.url, "o/b", &args)
        };
        assert_eq!(note(&["https://h/a/b"]), "Imported https://h/a/b into o/b");
        assert_eq!(
            note(&["https://h/a/b", "--mirror"]),
            "Imported https://h/a/b into o/b (pull mirror)"
        );
        assert_eq!(
            note(&["https://h/a/b", "--mirror", "--mirror-interval", "8h"]),
            "Imported https://h/a/b into o/b (pull mirror, every 8h)"
        );
        assert_eq!(
            note(&["https://h/a/b", "--mirror", "--mirror-interval", "0"]),
            "Imported https://h/a/b into o/b (pull mirror, synced manually)"
        );
    }

    /// `repo create --mirror-from` and `repo migrate --mirror` are the same import.
    #[test]
    fn create_mirror_from_and_migrate_build_the_same_body() {
        let fake = fake();
        let (result, _) = t::run_captured(
            &["repo", "create", "o/b", "--private", "--mirror-from", "https://example.com/a/b.git"],
            Arc::clone(&fake),
            t::checkout,
        );
        result.expect("create --mirror-from");
        let created = t::body(&fake, "POST", "/api/v1/repos/migrate");
        let (migrated, _) = sent(&["https://example.com/a/b.git", "o/b", "--private", "--mirror"]);
        assert_eq!(created, migrated);
    }

    #[test]
    fn the_human_report_and_the_json() {
        let runs: &[&[&str]] = &[
            &["repo", "migrate", "https://example.com/a/b.git", "o/b", "--private"],
            &[
                "repo",
                "migrate",
                "https://example.com/a/b.git",
                "o/b",
                "--private",
                "--json",
                "full_name,private",
            ],
            &["repo", "migrate", "https://example.com/a/b.git", "o/b", "--json"],
        ];
        insta::assert_snapshot!(t::output_report(runs, &fake(), t::checkout));
    }
}
