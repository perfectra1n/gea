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
use crate::runtime::{CredentialState, Inspect, Runtime};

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

/// The three checks, against the host a command here would use. Requests go out through a
/// runtime that only looks ([`Runtime::inspect`]): one attempt each, nothing written.
pub fn checks(globals: &GlobalOpts) -> [Check; 3] {
    let rt = match Runtime::inspect(globals, how()) {
        Ok(rt) => rt,
        Err(e) => {
            let [_, account, repository] = skipped("the instance check failed");
            return [Check::from_error(CheckName::Instance, None, &e), account, repository];
        }
    };
    crate::runtime::block_on_value(async {
        let instance = instance(&rt).await;
        let (account, usable) = match instance.status {
            Status::Failed => {
                (Check::skipped(CheckName::Account, "the instance did not answer"), false)
            }
            Status::Ok | Status::Warning | Status::Skipped => account(&rt).await,
        };
        let repository = match (usable, instance.status) {
            (_, Status::Failed) => {
                Check::skipped(CheckName::Repository, "the instance did not answer")
            }
            (false, _) => Check::skipped(CheckName::Repository, "the account check did not pass"),
            (true, _) => repository(&rt, globals).await,
        };
        [instance, account, repository]
    })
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
        Ok(found) => {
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
                        "{detail}; older than the Gitea API gea was built for ({spec}), so some \
                         commands may not exist there"
                    ),
                    Some(Fix::gea(render::command_with("nodeinfo", &[], Some(&host), None))),
                ),
                None => Check::ok(CheckName::Instance, detail),
            }
        }
        Err(e) if matches!(e.ctx.status, Some(401 | 403)) => Check::ok(
            CheckName::Instance,
            format!("{host} answers, and refuses this credential (see account)"),
        ),
        Err(e) => Check::from_error(CheckName::Instance, None, &e),
    }
}

/// The spec version gea was built for, when the server's Gitea API is older than it.
fn older_than_spec(flavour: &Flavour, version: &str) -> Option<String> {
    let api = match flavour {
        Flavour::Gitea => version.trim(),
        Flavour::Forgejo { gitea } => gitea.as_str(),
        Flavour::Unknown => return None,
    };
    let spec = crate::spec_version();
    let (server, built) = (major_minor(api)?, major_minor(spec)?);
    (server < built).then(|| spec.to_owned())
}

/// `(major, minor)` of a version string: `1.25.0-rc1` is `(1, 25)`.
fn major_minor(v: &str) -> Option<(u64, u64)> {
    let mut parts = v.trim().trim_start_matches('v').split(['.', '-', '+']);
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// The credential, read as stored (an OAuth session is reported, never renewed), then
/// `GET /user`; and whether the credential can be used for the repository check.
async fn account(rt: &Runtime) -> (Check, bool) {
    let host = rt.host().to_string();
    let source = match rt.credential() {
        CredentialState::None => {
            let e = Error::new(ErrorKind::NotAuthenticated { host: host.clone() });
            return (Check::from_error(CheckName::Account, None, &e), false);
        }
        CredentialState::Unusable { reason, fix, .. } => {
            let check =
                Check::failed(CheckName::Account, reason.clone(), fix.clone().map(Fix::rendered));
            return (check, false);
        }
        CredentialState::Oauth { expires_at, refreshable, .. }
            if *expires_at <= jiff::Timestamp::now() =>
        {
            return (expired(&host, *refreshable), false);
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
            let mut detail = format!("{} ({from}) · {kind}", found.login);
            if !scopes.is_empty() {
                detail.push_str(&format!(" · scopes: {}", scopes.join(", ")));
            }
            if found.is_admin {
                detail.push_str(" · site admin");
            }
            let check = match rt.login() {
                Some(saved) if !crate::cmd::support::resolve::same_name_ci(saved, &found.login) => {
                    Check::warning(
                        CheckName::Account,
                        format!(
                            "{detail}; saved as login {saved}, but the server says {}",
                            found.login
                        ),
                        Some(Fix::gea(render::command_with("auth status", &[], Some(&host), None))),
                    )
                }
                Some(_) | None => Check::ok(CheckName::Account, detail),
            };
            (check, true)
        }
        Err(e) => {
            let mut check = Check::from_error(CheckName::Account, Some(&from), &e);
            // A token from the environment outranks every saved one, so the way out is the
            // environment's: a valid value, or none so the saved login is used.
            if let Some(TokenSource::Env { var }) = &source {
                check.fix = Some(Fix::shell(&["unset", var]));
                check.detail.push_str(&format!("; export a valid token in ${var}, or unset it"));
            }
            (check, false)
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

/// The repository a command here would act on, `GET /repos/{owner}/{repo}`.
async fn repository(rt: &Runtime, globals: &GlobalOpts) -> Check {
    let ctx = match rt.repo(globals) {
        Ok(ctx) => ctx,
        Err(_) => {
            return Check::skipped(
                CheckName::Repository,
                format!("none: not in a checkout of a repository on {}", rt.host()),
            );
        }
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
        // A missing repository is the client's own `RepoNotFound`, with the remedy that names it.
        Err(e) => Check::from_error(CheckName::Repository, None, &e),
    }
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
    if offline {
        cmd = cmd.flag("--offline");
    }
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_older_than_the_spec_is_noticed() {
        assert_eq!(major_minor("1.25.0-rc1"), Some((1, 25)));
        assert_eq!(major_minor("v1.22"), Some((1, 22)));
        assert!(older_than_spec(&Flavour::Gitea, "1.0.0").is_some());
        assert!(older_than_spec(&Flavour::Gitea, "999.0.0").is_none());
        let forgejo = Flavour::detect("11.0.1+gitea-1.0.0");
        assert!(older_than_spec(&forgejo, "11.0.1+gitea-1.0.0").is_some());
        assert!(older_than_spec(&Flavour::Unknown, "").is_none());
    }

    #[test]
    fn an_expired_session_that_can_renew_is_a_warning_and_one_that_cannot_fails() {
        assert_eq!(expired("forge.test", true).status, Status::Warning);
        let c = expired("forge.test", false);
        assert_eq!(c.status, Status::Failed);
        assert!(c.fix.unwrap().to_string().contains("auth login --web --host forge.test"));
    }
}
