//! The checks that ask the selected host: whether it answers, whether the credential works, and
//! whether the repository a command here would act on is there. Nothing else is asked, and no
//! other host is.

use std::future::Future;
use std::time::Duration;

use gitea_core::error::render::{self, Command};
use gitea_core::error::{Error, ErrorKind, Phase, Result, TokenSource};
use gitea_core::http::RetryPolicy;

use super::check::{Check, CheckName, Fix, Status};
use crate::cmd::auth::{common, probe};
use crate::cmd::nodeinfo::Flavour;
use crate::global::GlobalOpts;
use crate::output::table::defang_line;
use crate::runtime::{About, CredentialState, Inspect, Runtime, Warned};

/// The longest any one request may take.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// How the doctor's runtime reaches the instance: one attempt per request, none slower than
/// [`REQUEST_TIMEOUT`].
fn how() -> Inspect {
    Inspect { request_timeout: REQUEST_TIMEOUT, retry: RetryPolicy::none() }
}

/// `instance`, `account`, `repository`, each skipped with `why`.
pub fn skipped(why: &str) -> [Check; 3] {
    [CheckName::Instance, CheckName::Account, CheckName::Repository].map(|n| Check::skipped(n, why))
}

/// What the account check leaves the repository check to work with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Usable {
    /// The credential works (or there is none to check, which the account check failed on).
    Yes,
    /// An OAuth access token past its expiry that the next command renews: the repository is
    /// still worth asking about, though the server may refuse the lapsed token.
    UntilRenewed,
    No,
}

/// The three checks, against the host a command here would use, and what the runtime would have
/// warned about (for [`absorb`]). Requests go out through a runtime that only looks
/// ([`Runtime::inspect`]): one attempt each, nothing written.
pub fn checks(globals: &GlobalOpts) -> ([Check; 3], Vec<Warned>) {
    let rt = match Runtime::inspect(globals, how()) {
        Ok(rt) => rt,
        Err(e) => return (unbuilt(globals, &e), Vec::new()),
    };
    let checks = crate::runtime::block_on_value(async {
        let instance = instance(&rt).await;
        let (account, usable) = match instance.status {
            Status::Failed => {
                (Check::skipped(CheckName::Account, "the instance did not answer"), Usable::No)
            }
            Status::Ok | Status::Warning | Status::Skipped => account(&rt).await,
        };
        let repository = match (usable, instance.status) {
            (_, Status::Failed) => {
                Check::skipped(CheckName::Repository, "the instance did not answer")
            }
            (Usable::No, _) => {
                Check::skipped(CheckName::Repository, "the account check did not pass")
            }
            (Usable::Yes | Usable::UntilRenewed, _) => repository(&rt, globals, usable).await,
        };
        [instance, account, repository]
    });
    // After the requests: the client's own warnings are among them.
    (checks, rt.take_warnings())
}

/// What a failure to build the runtime is about, and so which check reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Broke {
    /// The connection settings (a CA or client certificate that will not load): the connection
    /// check says so already, and nothing can reach the instance.
    Connection,
    /// The login or the credential (`--login` naming none, a keyring that refused): the instance
    /// can still be asked who it is, anonymously.
    Account,
    /// Anything else: reported on the instance check.
    Other,
}

impl Broke {
    fn of(e: &Error) -> Self {
        match e.kind() {
            ErrorKind::ConnectionSetting { .. } => Self::Connection,
            ErrorKind::NotAuthenticated { .. }
            | ErrorKind::UnknownLogin { .. }
            | ErrorKind::KeyringUnavailable { .. }
            | ErrorKind::CredFilePermissions { .. } => Self::Account,
            _ => Self::Other,
        }
    }
}

/// The three checks when the runtime could not be built, each failure on the check it is about.
fn unbuilt(globals: &GlobalOpts, e: &Error) -> [Check; 3] {
    match Broke::of(e) {
        Broke::Connection => skipped("the connection settings did not load"),
        Broke::Account => [
            anonymous_instance(globals),
            Check::from_error(CheckName::Account, None, e),
            Check::skipped(CheckName::Repository, "the account check did not pass"),
        ],
        Broke::Other => {
            let [_, account, repository] = skipped("the instance check failed");
            [Check::from_error(CheckName::Instance, None, e), account, repository]
        }
    }
}

/// [`unbuilt`], for the command-level tests.
#[cfg(test)]
pub(super) fn unbuilt_for_test(globals: &GlobalOpts, e: &Error) -> [Check; 3] {
    unbuilt(globals, e)
}

/// The instance check with no credential, for when none could be read: `GET /version` is public
/// on a default instance.
fn anonymous_instance(globals: &GlobalOpts) -> Check {
    let (host, client) = match crate::runtime::anonymous_client(globals, REQUEST_TIMEOUT) {
        Ok(found) => found,
        Err(e) => return Check::from_error(CheckName::Instance, None, &e),
    };
    crate::runtime::block_on_value(async {
        match bounded(&host, probe::instance(&client)).await {
            Ok(found) => answered(&host, &found),
            Err(e) => Check::from_error(CheckName::Instance, None, &e),
        }
    })
}

/// Add to the report what the runtime warned about and no check already says: a keyring that
/// would not answer, an `http://` instance that redirects to `https://`. What the local checks
/// read themselves (`hosts.toml`, the connection settings) is theirs and left out. It goes on the
/// account check (the connection check when the account was skipped), which becomes a warning if
/// it was ok, with the warning's own fix.
pub fn absorb(checks: &mut [Check], warnings: &[Warned]) {
    for warning in warnings.iter().filter(|w| w.about != About::Local) {
        let headline = &warning.headline;
        // Compared as they are: two warnings may mask alike, and are still two. Masked only
        // where the report shows them (`Check::shown_detail`).
        if checks.iter().any(|c| c.detail.contains(headline.as_str())) {
            continue;
        }
        let target = match checks.iter().position(|c| c.name == CheckName::Account) {
            Some(i) if checks[i].status != Status::Skipped => Some(i),
            _ => checks.iter().position(|c| c.name == CheckName::Connection),
        };
        let Some(check) = target.and_then(|i| checks.get_mut(i)) else { continue };
        check.detail = match check.status {
            Status::Skipped => headline.clone(),
            Status::Ok | Status::Warning | Status::Failed => {
                format!("{}; {headline}", check.detail)
            }
        };
        if matches!(check.status, Status::Ok | Status::Skipped) {
            check.status = Status::Warning;
            check.fix = warning.remedy.clone().map(Fix::rendered);
        }
    }
}

/// The account check's detail for a token that cannot read its own account.
fn not_checked(from: &str, kind: &str) -> String {
    format!(
        "not checked{} · {kind}: the token cannot read the account, which needs the read:user \
         scope",
        from_part(from)
    )
}

/// ` (where the credential came from)`, or nothing when that has no label.
fn from_part(from: &str) -> String {
    if from.is_empty() { String::new() } else { format!(" ({from})") }
}

/// `fut`, or a timeout naming `host` once [`REQUEST_TIMEOUT`] has passed.
async fn bounded<T>(host: &str, fut: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(REQUEST_TIMEOUT, fut).await.unwrap_or_else(|_| {
        Err(Error::new(ErrorKind::Timeout {
            host: host.to_owned(),
            after: REQUEST_TIMEOUT,
            phase: Phase::Headers,
        }))
    })
}

/// `GET /version`. A 401 or 403 means the instance answered and refuses this credential, which
/// is the account check's to report (an instance requiring sign-in for everything answers so).
async fn instance(rt: &Runtime) -> Check {
    let host = rt.host().to_string();
    match bounded(&host, probe::instance(rt.client())).await {
        Ok(found) => answered(&host, &found),
        Err(e) if matches!(e.ctx.status, Some(401 | 403)) => Check::ok(
            CheckName::Instance,
            format!("{host} answers, and refuses this credential (see account)"),
        ),
        Err(e) => Check::from_error(CheckName::Instance, None, &e),
    }
}

/// The instance check once `/version` answered: its software and version, and a warning when
/// it is a major version behind what gea was built for.
fn answered(host: &str, found: &probe::Instance) -> Check {
    let flavour = Flavour::detect(&found.version);
    let detail = format!(
        "{host} · {} · {} ms",
        crate::output::table::defang_line(&flavour.describe(&found.version)),
        found.latency.as_millis()
    );
    match older_than_spec(&flavour, &found.version) {
        Some(spec) => Check::warning(
            CheckName::Instance,
            format!(
                "{detail}; a major version older than the Gitea API gea was built for \
                 ({spec}), so some commands may not exist there"
            ),
            Some(Fix::gea(render::command_with("nodeinfo", &[], Some(host), None))),
        ),
        None => Check::ok(CheckName::Instance, detail),
    }
}

/// The spec version gea was built for, when the server's Gitea is a whole major version older:
/// the boundary at which commands gea offers may be missing there. A minor version behind (a
/// 28.2 server for a 28.4 build) is not worth a standing warning, and Forgejo is not compared at
/// all: the Gitea version its `+gitea-` suffix names has been frozen for years and says nothing
/// about what its API offers today (`gea nodeinfo` says what it is).
fn older_than_spec(flavour: &Flavour, version: &str) -> Option<String> {
    let api = match flavour {
        Flavour::Gitea => version.trim(),
        Flavour::Forgejo { .. } | Flavour::Unknown => return None,
    };
    let spec = crate::spec_version();
    let ((server, _), (built, _)) = (major_minor(api)?, major_minor(spec)?);
    (server < built).then(|| spec.to_owned())
}

/// `(major, minor)` of a version string: `1.25.0-rc1` is `(1, 25)`.
fn major_minor(v: &str) -> Option<(u64, u64)> {
    let mut parts = v.trim().trim_start_matches('v').split(['.', '-', '+']);
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// The credential, read as stored (an OAuth session is reported, never renewed), then
/// `GET /user`; and whether the credential can be used for the repository check.
async fn account(rt: &Runtime) -> (Check, Usable) {
    let host = rt.host().to_string();
    let source = match rt.credential() {
        CredentialState::None => {
            let e = Error::new(ErrorKind::NotAuthenticated { host: host.clone() });
            return (Check::from_error(CheckName::Account, None, &e), Usable::No);
        }
        CredentialState::Unusable { reason, fix, .. } => {
            let check =
                Check::failed(CheckName::Account, reason.clone(), fix.clone().map(Fix::rendered));
            return (check, Usable::No);
        }
        CredentialState::Oauth { expires_at, refreshable, .. }
            if *expires_at <= jiff::Timestamp::now() =>
        {
            let usable = if *refreshable { Usable::UntilRenewed } else { Usable::No };
            return (expired(&host, *refreshable), usable);
        }
        other => other.source().cloned(),
    };
    let kind = match rt.credential() {
        CredentialState::Oauth { .. } => "oauth2".to_owned(),
        CredentialState::Signed { key, .. } => format!("ssh key {key}"),
        CredentialState::Token { .. }
        | CredentialState::None
        | CredentialState::Unusable { .. } => "pat".to_owned(),
    };
    let from = source.as_ref().map(common::source_label).unwrap_or_default();
    match bounded(&host, probe::account(rt.client())).await {
        Ok(found) => {
            let scopes = rt.recorded_scopes();
            let mut detail = format!("{}{} · {kind}", defang_line(&found.login), from_part(&from));
            if !scopes.is_empty() {
                detail.push_str(&format!(" · scopes: {}", scopes.join(", ")));
            }
            if found.is_admin {
                detail.push_str(" · site admin");
            }
            // A token from the environment is not filed under the saved login, so a different
            // account behind it says nothing about the saved one.
            let from_env = matches!(source, Some(TokenSource::Env { .. }));
            let check = match rt.login().filter(|_| !from_env) {
                Some(saved) if !crate::cmd::support::resolve::same_name_ci(saved, &found.login) => {
                    Check::warning(
                        CheckName::Account,
                        format!(
                            "{detail}; saved as login {saved}, but the server says {}",
                            defang_line(&found.login)
                        ),
                        Some(Fix::gea(render::command_with("auth status", &[], Some(&host), None))),
                    )
                }
                Some(_) | None => Check::ok(CheckName::Account, detail),
            };
            (check, Usable::Yes)
        }
        // A token made without `read:user` cannot read its own account, and works for what it
        // was made for: the account is not checked, and the repository check still runs.
        Err(e) if matches!(e.kind(), ErrorKind::InsufficientScope { .. }) => {
            (Check::skipped(CheckName::Account, not_checked(&from, &kind)), Usable::Yes)
        }
        Err(e) => {
            let mut check = Check::from_error(CheckName::Account, Some(&from), &e);
            // A token from the environment outranks every saved one, so the way out is the
            // environment's: a valid value, or none so the saved login is used.
            if let Some(TokenSource::Env { var }) = &source {
                check.fix = Some(Fix::unset(var));
                check.detail.push_str(&format!("; export a valid token in ${var}, or unset it"));
            }
            (check, Usable::No)
        }
    }
}

/// An OAuth session past its expiry: the next command renews it when it can (D4: reported,
/// never renewed here), otherwise it needs a new login.
fn expired(host: &str, refreshable: bool) -> Check {
    if refreshable {
        return Check::warning(
            CheckName::Account,
            "the OAuth access token has expired; the next command renews it",
            None,
        );
    }
    let login = render::command_with("auth login --web", &[], Some(host), None);
    Check::failed(
        CheckName::Account,
        "the OAuth session has expired and cannot be renewed",
        Some(Fix::gea(login)),
    )
}

/// The repository a command here would act on, `GET /repos/{owner}/{repo}`. Skipped only when
/// nothing names one (no `-R`, no `$GEA_REPO`, no work tree); a checkout whose repository cannot
/// be resolved (its remote on a host gea does not know) fails with the remedy a command here
/// would print.
async fn repository(rt: &Runtime, globals: &GlobalOpts, usable: Usable) -> Check {
    let ctx = match rt.repo(globals) {
        Ok(ctx) => ctx,
        Err(_) if names_no_repository(rt, globals) => {
            return Check::skipped(
                CheckName::Repository,
                format!("none: not in a checkout of a repository on {}", rt.host()),
            );
        }
        Err(e) => return Check::from_error(CheckName::Repository, None, &e),
    };
    let slug = &ctx.slug;
    let api = crate::cmd::support::api(rt);
    match bounded(rt.host().as_str(), api.repo().get(&slug.owner, &slug.name)).await {
        Ok(repo) => {
            let permission = repo.permissions.as_ref().map_or("none", |p| {
                if p.admin {
                    "admin"
                } else if p.push {
                    "write"
                } else if p.pull {
                    "read"
                } else {
                    "none"
                }
            });
            let detail = format!(
                "{slug} (via {}) · default branch {} · permission {permission}",
                ctx.source,
                crate::output::table::defang_line(&repo.default_branch)
            );
            let state = match (repo.archived, repo.mirror) {
                (true, _) => Some("archived"),
                (false, true) => Some("a mirror"),
                (false, false) => None,
            };
            match state {
                Some(state) => Check::warning(
                    CheckName::Repository,
                    format!("{detail}; it is {state}, so writes will be refused"),
                    Some(Fix::gea(ctx.command_with("repo view", &[]))),
                ),
                None => Check::ok(CheckName::Repository, detail),
            }
        }
        // The access token has lapsed and nothing renews it here: the server's refusal says
        // nothing about the repository.
        Err(e) if usable == Usable::UntilRenewed && matches!(e.ctx.status, Some(401 | 403)) => {
            Check::warning(
                CheckName::Repository,
                format!(
                    "{slug} (via {}) not checked: the expired access token renews on the next command",
                    ctx.source
                ),
                None,
            )
        }
        // A missing repository is the client's own `RepoNotFound`, with the remedy that names it.
        Err(e) => Check::from_error(CheckName::Repository, None, &e),
    }
}

/// Whether nothing names a repository here: no `-R`, no `$GEA_REPO`/`$GITEA_REPO`, and no work
/// tree to read a remote from.
fn names_no_repository(rt: &Runtime, globals: &GlobalOpts) -> bool {
    let env_repo = ["GEA_REPO", "GITEA_REPO"].iter().any(|v| crate::env::var(v).is_some());
    globals.repo.is_none() && !env_repo && matches!(rt.git().git_dir(), Ok(None))
}

/// `gea doctor` again, with the flags that chose the host and repository.
pub fn rerun(globals: &GlobalOpts, offline: bool) -> Command {
    let mut cmd = Command::new("doctor");
    if let Some(h) = globals.host.as_deref() {
        cmd = cmd.with_host(h);
    }
    if let Some(r) = &globals.repo {
        cmd = cmd.flag_value("-R", &r.to_string());
    }
    if let Some(login) = globals.login.as_deref() {
        cmd = cmd.flag_value("--login", login);
    }
    if let Some(cwd) = &globals.cwd {
        cmd = cmd.flag_value("--cwd", &cwd.path().to_string_lossy());
    }
    if offline {
        cmd = cmd.flag("--offline");
    }
    cmd
}

#[cfg(test)]
mod tests {
    /// Bug this prevents: `()` in the detail where the credential's source has no label.
    #[test]
    fn a_credential_with_no_source_label_gets_no_parentheses() {
        let detail = super::not_checked("", "pat");
        assert!(detail.starts_with("not checked · pat:"), "{detail}");
        assert!(
            super::not_checked("$GEA_TOKEN", "pat").starts_with("not checked ($GEA_TOKEN) · pat:")
        );
    }

    use super::*;

    #[test]
    fn a_server_older_than_the_spec_is_noticed() {
        assert_eq!(major_minor("1.25.0-rc1"), Some((1, 25)));
        assert_eq!(major_minor("v1.22"), Some((1, 22)));
        let (major, minor) = major_minor(crate::spec_version()).unwrap();
        assert!(older_than_spec(&Flavour::Gitea, "1.0.0").is_some());
        assert!(older_than_spec(&Flavour::Gitea, "999.0.0").is_none());
        // A minor version behind the build is no warning.
        let behind = format!("{major}.{}.0", minor.saturating_sub(1));
        assert!(older_than_spec(&Flavour::Gitea, &behind).is_none(), "{behind}");
        // Forgejo's frozen `+gitea-1.22` says nothing about its API: never compared.
        let forgejo = Flavour::detect("11.0.1+gitea-1.22.0");
        assert!(older_than_spec(&forgejo, "11.0.1+gitea-1.22.0").is_none());
        assert!(older_than_spec(&Flavour::Unknown, "").is_none());
    }

    /// The rerun names everything that chose the host, the login and the checkout.
    #[test]
    fn the_rerun_carries_the_flags_that_chose_what_was_checked() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_string_lossy().into_owned();
        let globals = GlobalOpts {
            host: Some("forge.test".into()),
            login: Some("-odd".into()),
            cwd: cwd.parse().ok(),
            repo: "o/r".parse().ok(),
            ..GlobalOpts::default()
        };
        let printed = rerun(&globals, true).to_string();
        let shown = std::path::absolute(dir.path()).unwrap();
        let cwd = gitea_core::dry_run::shell_word(&shown.to_string_lossy());
        assert_eq!(
            printed,
            format!("gea doctor --host forge.test -R o/r --login=-odd --cwd {cwd} --offline")
        );
        assert_eq!(rerun(&GlobalOpts::default(), false).to_string(), "gea doctor");
    }

    /// A runtime that cannot be built is reported on the check its failure is about.
    #[test]
    fn a_failure_to_build_the_runtime_goes_to_the_check_it_is_about() {
        let login = Error::new(ErrorKind::UnknownLogin {
            host: "forge.test".into(),
            login: "bob".into(),
            known: vec![],
        });
        assert_eq!(Broke::of(&login), Broke::Account);
        let conn = Error::new(ErrorKind::ConnectionSetting {
            host: "forge.test".into(),
            key: gitea_core::config::InstanceKey::CaFile,
            path: None,
            reason: "unreadable".into(),
        });
        assert_eq!(Broke::of(&conn), Broke::Connection);
        let [instance, account, repository] = unbuilt(&GlobalOpts::default(), &conn);
        assert_eq!(
            [instance.status, account.status, repository.status],
            [Status::Skipped, Status::Skipped, Status::Skipped]
        );
        let other = Error::new(ErrorKind::NoHostConfigured);
        assert_eq!(Broke::of(&other), Broke::Other);
    }

    #[test]
    fn an_expired_session_that_can_renew_is_a_warning_and_one_that_cannot_fails() {
        assert_eq!(expired("forge.test", true).status, Status::Warning);
        let c = expired("forge.test", false);
        assert_eq!(c.status, Status::Failed);
        assert!(c.fix.unwrap().to_string().contains("auth login --web --host forge.test"));
    }
}
