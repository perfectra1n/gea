//! `gea admin user badge` — the badges attached to an account.
//!
//! Gitea's API attaches and detaches badges but cannot create one: a badge is defined in the
//! site administration UI, and only then can it be attached by its slug. So `add` with a slug the
//! instance does not define is refused by the server — with a 500 and "badge does not exist" —
//! and the error points at the site-administration page where badges are made.

use clap::{Args as ClapArgs, Subcommand};
use gitea_client::Api;
use gitea_client::gitea_model::UserBadgeOption;
use gitea_core::error::{Error, ErrorKind, Result};

use crate::args::{UserArg, YesArg};
use crate::cmd::support::{self, Emit, FieldTable, Shown};
use crate::output::table::defang_line;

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
    /// The account's login, or `@me`
    #[arg(value_name = "USERNAME")]
    pub username: UserArg,
}

#[derive(Debug, ClapArgs)]
pub struct ChangeArgs {
    /// The account's login, or `@me`
    #[arg(value_name = "USERNAME")]
    pub username: UserArg,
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

/// `reach` is how the commands a note names reach this instance.
pub async fn run(api: &Api, emit: &mut Emit, cmd: &Cmd, reach: support::Reach<'_>) -> Result<()> {
    match cmd {
        Cmd::List(a) => list(api, emit, a).await,
        Cmd::Add(a) => add(api, emit, a).await,
        Cmd::Remove(a) => remove(api, emit, a, reach).await,
    }
}

async fn list(api: &Api, emit: &mut Emit, args: &ListArgs) -> Result<()> {
    let badges = api.admin().list_user_badges(&args.username.resolve(api).await?).await?;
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
    let username = args.username.resolve(api).await?;
    api.admin()
        .add_user_badges(&username, &body(&args.slugs))
        .await
        .map_err(|e| where_badges_come_from(e, api.client().web_base()))?;
    emit.done(&format!("attached {} to {username}", args.slugs.join(", ")));
    Ok(())
}

/// Detach the named badges. Gitea answers a slug the account does not wear with the same success
/// as one it does, so the account's badges are read first and the report names only what was
/// attached; a slug that was not is said so, never reported as detached.
async fn remove(
    api: &Api,
    emit: &mut Emit,
    args: &RemoveArgs,
    reach: support::Reach<'_>,
) -> Result<()> {
    let ChangeArgs { username, slugs } = &args.change;
    let username = &username.resolve(api).await?;
    let worn = api.admin().list_user_badges(username).await?;
    // Matched ignoring ASCII case, and sent as the account wears it: how the server compares
    // slugs depends on its database.
    let mut attached: Vec<&String> = Vec::new();
    let mut absent: Vec<&String> = Vec::new();
    for slug in slugs {
        match worn.iter().find(|b| b.slug.eq_ignore_ascii_case(slug)) {
            Some(badge) => attached.push(&badge.slug),
            None => absent.push(slug),
        }
    }
    if !absent.is_empty() {
        support::warn(&format!(
            "note: {username} does not wear {}; list theirs with `{}`",
            join(&absent),
            reach.command("admin user badge list").operand(username)
        ));
    }
    if attached.is_empty() {
        return Ok(());
    }
    support::confirm(
        args.yes,
        support::Action::Fragment(&format!("detach {} from {username}", join(&attached))),
    )?;
    let attached_owned: Vec<String> = attached.iter().map(|s| (*s).clone()).collect();
    api.admin().delete_user_badges(username, &body(&attached_owned)).await?;
    emit.done(&format!("detached {} from {username}", join(&attached)));
    Ok(())
}

/// Slugs as a reader sees them: defanged, comma-separated.
fn join(slugs: &[&String]) -> String {
    slugs.iter().map(|s| defang_line(s)).collect::<Vec<_>>().join(", ")
}

/// A refused attach, explained: Gitea answers a slug it does not define with a 500 ("badge does
/// not exist"), which reads like an outage. The kind and the server's words are kept; the hint
/// says where badges are made. Only that answer gets the hint: a missing account (404) or any
/// other failure passes through unchanged, as does a withheld dry-run write.
fn where_badges_come_from(e: Error, web_base: &str) -> Error {
    if gitea_core::dry_run::withheld(&e) || !names_a_missing_badge(e.kind()) {
        return e;
    }
    e.with_hint(format!(
        "this instance has no badge with that slug; badges are created by a site administrator \
         at {web_base}/-/admin/badges, and only then attached here"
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
        assert!(hint.contains("https://forge.test/-/admin/badges"), "{hint}");
        assert!(!hint.contains("badge list"), "{hint}");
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

    /// Bug this prevents: `remove` reporting a slug the account never wore as detached, because
    /// Gitea answers that DELETE with success too. Only worn badges are sent and reported.
    #[test]
    fn remove_detaches_only_what_the_account_wears() {
        let worn = r#"[{"id":1,"slug":"helper","description":"","image_url":""}]"#;
        let fake =
            t::on(t::transport(), "GET", "/api/v1/admin/users/ada/badges", Canned::json(200, worn));
        let fake = Arc::new(t::on(fake, "DELETE", "/api/v1/admin/users/ada/badges", t::empty()));
        let (result, _) = t::run_captured(
            &["admin", "user", "badge", "remove", "ada", "helper", "typo", "--yes"],
            Arc::clone(&fake),
            t::checkout,
        );
        result.unwrap();
        assert_eq!(
            t::body(&fake, "DELETE", "/api/v1/admin/users/ada/badges"),
            serde_json::json!({"badge_slugs": ["helper"]})
        );

        // Nothing worn: nothing is sent.
        let fake = Arc::new(t::on(
            t::transport(),
            "GET",
            "/api/v1/admin/users/ada/badges",
            Canned::json(200, worn),
        ));
        let (result, _) = t::run_captured(
            &["admin", "user", "badge", "remove", "ada", "typo", "--yes"],
            Arc::clone(&fake),
            t::checkout,
        );
        result.unwrap();
        assert!(t::calls(&fake, "DELETE", "/api/v1/admin/users/ada/badges").is_empty());
    }
}
