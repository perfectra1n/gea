//! `gea admin user badge` — the badges attached to an account.
//!
//! Gitea's API attaches and detaches badges but cannot create one: a badge is defined in the
//! site administration UI, and only then can it be attached by its slug. So `add` with a slug the
//! instance does not define is refused by the server — with a 500 and "badge does not exist" —
//! and the error says where badges come from.

use clap::{Args as ClapArgs, Subcommand};
use gitea_client::Api;
use gitea_client::gitea_model::UserBadgeOption;
use gitea_core::dry_run::shell_word;
use gitea_core::error::{Error, ErrorKind, Result};

use crate::args::YesArg;
use crate::cmd::support::{self, Emit, FieldTable, Shown};

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List the badges attached to an account
    List(ListArgs),
    /// Attach badges to an account, by slug
    Add(ChangeArgs),
    /// Detach badges from an account, by slug
    Remove(RemoveArgs),
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    /// The account's login
    #[arg(value_name = "USERNAME")]
    pub username: String,
}

#[derive(Debug, ClapArgs)]
pub struct ChangeArgs {
    /// The account's login
    #[arg(value_name = "USERNAME")]
    pub username: String,
    /// The badges' slugs, as the site administration UI shows them
    #[arg(value_name = "SLUG", required = true, num_args = 1..)]
    pub slugs: Vec<String>,
}

#[derive(Debug, ClapArgs)]
pub struct RemoveArgs {
    #[command(flatten)]
    pub change: ChangeArgs,
    #[command(flatten)]
    pub yes: YesArg,
}

pub fn fields(cmd: &Cmd) -> FieldTable {
    match cmd {
        Cmd::List(_) => FieldTable::Model(gitea_client::fields::FIELDS_BADGE),
        Cmd::Add(_) | Cmd::Remove(_) => FieldTable::Ignored,
    }
}

pub fn writes(cmd: &Cmd) -> bool {
    match cmd {
        Cmd::List(_) => false,
        Cmd::Add(_) | Cmd::Remove(_) => true,
    }
}

pub async fn run(api: &Api, emit: &mut Emit, cmd: &Cmd) -> Result<()> {
    match cmd {
        Cmd::List(a) => list(api, emit, a).await,
        Cmd::Add(a) => add(api, emit, a).await,
        Cmd::Remove(a) => remove(api, emit, a).await,
    }
}

async fn list(api: &Api, emit: &mut Emit, args: &ListArgs) -> Result<()> {
    let badges = api.admin().list_user_badges(&args.username).await?;
    emit.list(&badges, Shown::counted("badges"), |t| {
        t.headers(["SLUG", "DESCRIPTION", "IMAGE"]);
        for b in &badges {
            t.text_row([&b.slug, &b.description, &b.image_url]);
        }
    })
}

/// Every slug in one request, as the route takes them.
fn body(slugs: &[String]) -> UserBadgeOption {
    UserBadgeOption { badge_slugs: Some(slugs.to_vec()) }
}

async fn add(api: &Api, emit: &mut Emit, args: &ChangeArgs) -> Result<()> {
    api.admin()
        .add_user_badges(&args.username, &body(&args.slugs))
        .await
        .map_err(|e| where_badges_come_from(e, &args.username))?;
    emit.done(&format!("attached {} to {}", args.slugs.join(", "), args.username));
    Ok(())
}

async fn remove(api: &Api, emit: &mut Emit, args: &RemoveArgs) -> Result<()> {
    let ChangeArgs { username, slugs } = &args.change;
    support::confirm(
        args.yes,
        support::Action::Fragment(&format!("detach {} from {username}", slugs.join(", "))),
    )?;
    api.admin().delete_user_badges(username, &body(slugs)).await?;
    emit.done(&format!("detached {} from {username}", slugs.join(", ")));
    Ok(())
}

/// A refused attach, explained: Gitea answers a slug it does not define with a 500 ("badge does
/// not exist"), which reads like an outage. The kind and the server's words are kept; the hint
/// says where badges are made. Only that answer gets the hint: a missing account (404) or any
/// other failure passes through unchanged, as does a withheld dry-run write.
fn where_badges_come_from(e: Error, username: &str) -> Error {
    if gitea_core::dry_run::withheld(&e) || !names_a_missing_badge(e.kind()) {
        return e;
    }
    e.with_hint(format!(
        "a badge must exist before it can be attached, and badges are created in the site \
         administration UI; see this account's with `gea admin user badge list {}`",
        shell_word(username)
    ))
}

/// Whether the server's answer says a badge is missing, in the words Gitea uses for it.
fn names_a_missing_badge(kind: &ErrorKind) -> bool {
    let said = match kind {
        ErrorKind::ServerError { server_message, .. } => Some(server_message.as_str()),
        ErrorKind::Validation { server_message, .. } => server_message.as_deref(),
        _ => None,
    };
    said.is_some_and(|m| m.to_lowercase().contains("badge does not exist"))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gitea_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    /// One request carries every slug: the route takes a list, and one request per slug would
    /// leave half of them attached when a later one fails.
    #[test]
    fn add_sends_every_slug_in_one_request() {
        let fake =
            Arc::new(t::on(t::transport(), "POST", "/api/v1/admin/users/ada/badges", t::empty()));
        let (result, _) = t::run_captured(
            &["admin", "user", "badge", "add", "ada", "early", "helper"],
            Arc::clone(&fake),
            t::checkout,
        );
        result.unwrap();
        assert_eq!(
            t::body(&fake, "POST", "/api/v1/admin/users/ada/badges"),
            serde_json::json!({"badge_slugs": ["early", "helper"]})
        );
        assert_eq!(t::calls(&fake, "POST", "/api/v1/admin/users/ada/badges").len(), 1);
    }

    /// Bug this prevents: Gitea's 500 for a badge it does not define reading as an outage, with
    /// nothing to say that badges are made elsewhere.
    #[test]
    fn an_unknown_badge_is_reported_with_where_badges_come_from() {
        let refused = Canned::json(500, r#"{"message":"badge does not exist [slug: nope]"}"#);
        let fake =
            Arc::new(t::on(t::transport(), "POST", "/api/v1/admin/users/ada/badges", refused));
        let (result, _) =
            t::run_captured(&["admin", "user", "badge", "add", "ada", "nope"], fake, t::checkout);
        let e = result.unwrap_err();
        let shown = gitea_core::error::render::render(&e, gitea_core::error::render::Color::Never);
        assert!(shown.contains("badge does not exist"), "{shown}");
        let hint = e.ctx.hint.as_deref().unwrap_or_default();
        assert!(hint.contains("site administration"), "{hint}");
        assert!(hint.contains("`gea admin user badge list ada`"), "{hint}");
    }

    /// A missing account is not a missing badge: the 404 is left as it is.
    #[test]
    fn a_missing_account_gets_no_badge_hint() {
        let gone = Canned::json(404, r#"{"message":"user does not exist [uid: 0, name: nobody]"}"#);
        let fake =
            Arc::new(t::on(t::transport(), "POST", "/api/v1/admin/users/nobody/badges", gone));
        let (result, _) = t::run_captured(
            &["admin", "user", "badge", "add", "nobody", "early"],
            fake,
            t::checkout,
        );
        let e = result.unwrap_err();
        assert_eq!(e.exit_code(), 5, "{e}");
        assert!(e.ctx.hint.is_none(), "{:?}", e.ctx.hint);
    }
}
