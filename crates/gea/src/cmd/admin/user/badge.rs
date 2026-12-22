//! `gea admin user badge` — the badges attached to an account.
//!
//! Gitea's API attaches and detaches badges but cannot create one: a badge is defined in the
//! site administration UI, and only then can it be attached by its slug. So `add` with a slug the
//! instance does not define is refused by the server — with a 500 and "badge does not exist" —
//! and the error points at the site-administration page where badges are made.
//!
//! Gitea's badge model carries no JSON names, so the server sends a badge's fields as Go spells
//! them (`ID`, `Slug`, `Description`, `ImageURL`) rather than as its own spec declares (`id`,
//! `slug`, …). The generated client reads the spec's names and would see every badge as blank,
//! so the account's badges are read here, accepting either spelling ([`worn`]).

use crate::output::table::Cell;
use clap::{Args as ClapArgs, Subcommand};
use gitea_client::Api;
use gitea_client::gitea_model::{Badge, UserBadgeOption};
use gitea_core::error::{Error, ErrorKind, Result};
use gitea_core::http::{Request, encode};
use serde::Deserialize;

use crate::args::{UserArg, YesArg};
use crate::cmd::support::resolve::{Matching, pick};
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
    let badges = worn(api, &args.username.resolve(api).await?).await?;
    emit.list(&badges, Shown::counted("badges"), |t| {
        t.headers(["SLUG", "DESCRIPTION", "IMAGE"]);
        for b in &badges {
            t.row([
                Cell::name(b.slug.as_str()),
                Cell::prose(b.description.as_str()),
                Cell::name(b.image_url.as_str()),
            ]);
        }
    })
}

/// Every slug in one request, as the route takes them.
fn body(slugs: &[String]) -> UserBadgeOption {
    UserBadgeOption { badge_slugs: Some(slugs.to_vec()) }
}

/// The badges `username` wears, read under either spelling of their fields (see the module
/// docs). The route and scope are the generated `Admin::list_user_badges`'s.
async fn worn(api: &Api, username: &str) -> Result<Vec<Badge>> {
    let req =
        Request::get(format!("/admin/users/{}/badges", encode::seg(username)?)).scope("read:admin");
    let sent: Option<Vec<SentBadge>> = api.client().json(req).await?;
    Ok(sent.unwrap_or_default().into_iter().map(Badge::from).collect())
}

/// A badge as the server sends it: Go's field names (Gitea 28) or the spec's.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct SentBadge {
    #[serde(alias = "ID")]
    id: Option<i64>,
    #[serde(alias = "Slug")]
    slug: Option<String>,
    #[serde(alias = "Description")]
    description: Option<String>,
    #[serde(alias = "ImageURL")]
    image_url: Option<String>,
}

impl From<SentBadge> for Badge {
    fn from(b: SentBadge) -> Self {
        Badge {
            id: b.id.unwrap_or_default(),
            slug: b.slug.unwrap_or_default(),
            description: b.description.unwrap_or_default(),
            image_url: b.image_url.unwrap_or_default(),
        }
    }
}

/// Attach the named badges. Gitea refuses a badge the account already wears with a 500 ("user
/// badge already exists"), which reads like an outage and stops the rest; so the account's
/// badges are read first, a slug it wears (ignoring ASCII case) is skipped with a note, and only
/// the others are sent.
async fn add(api: &Api, emit: &mut Emit, args: &ChangeArgs) -> Result<()> {
    let username = args.username.resolve(api).await?;
    let worn = worn(api, &username).await?;
    let (already, new): (Vec<&String>, Vec<&String>) =
        once_each(&args.slugs).into_iter().partition(|slug| wearing(&worn, slug).is_some());
    if !already.is_empty() {
        support::warn(&format!("note: {username} already wears {}", join(&already)));
    }
    if new.is_empty() {
        return Ok(());
    }
    let new: Vec<String> = new.into_iter().cloned().collect();
    api.admin()
        .add_user_badges(&username, &body(&new))
        .await
        .map_err(|e| where_badges_come_from(e, api.client().web_base()))?;
    emit.done(&format!("attached {} to {username}", join(&new.iter().collect::<Vec<_>>())));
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
    let worn = worn(api, username).await?;
    // Matched ignoring ASCII case, and sent as the account wears it: how the server compares
    // slugs depends on its database.
    let mut attached: Vec<&String> = Vec::new();
    let mut absent: Vec<&String> = Vec::new();
    for slug in slugs {
        match wearing(&worn, slug) {
            Some(badge) if !attached.contains(&&badge.slug) => attached.push(&badge.slug),
            Some(_) => {}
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

/// The worn badge `slug` names: the one spelled exactly so, else the one equal ignoring case.
/// Slugs are case-sensitive on SQLite and PostgreSQL, so `helper` and `Helper` may be two badges,
/// and case is ignored only when nothing matches exactly (several such matches name none).
fn wearing<'a>(worn: &'a [Badge], slug: &str) -> Option<&'a Badge> {
    pick(worn, slug, |b| b.slug.as_str(), Matching::IgnoreCase).ok()
}

/// `slugs` with each named once, in order: a repeat, exact or in other ASCII case, is dropped
/// (Gitea refuses a second attach of one badge in the same request).
fn once_each(slugs: &[String]) -> Vec<&String> {
    let mut out: Vec<&String> = Vec::new();
    for slug in slugs {
        if !out.iter().any(|s| s.eq_ignore_ascii_case(slug)) {
            out.push(slug);
        }
    }
    out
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
         in the site administration UI ({web_base}/-/admin/badges, if the instance has that \
         page), and only then attached here"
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

    /// The account's badges as Gitea 28 sends them: its badge model has no JSON names, so the
    /// fields arrive as Go spells them (`ID`, `Slug`, …), not as the spec's `id`, `slug`.
    const WORN_AS_SENT: &str =
        r#"[{"ID":1,"Slug":"helper","Description":"Helps","ImageURL":"https://x/h.png"}]"#;

    fn wearing(json: &'static str) -> gitea_core::http::transport::FakeTransport {
        t::on(t::transport(), "GET", "/api/v1/admin/users/ada/badges", Canned::json(200, json))
    }

    /// One request carries every slug: the route takes a list, and one request per slug would
    /// leave half of them attached when a later one fails.
    #[test]
    fn add_sends_every_slug_in_one_request() {
        let fake =
            Arc::new(t::on(wearing("[]"), "POST", "/api/v1/admin/users/ada/badges", t::empty()));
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

    /// Bug this prevents: attaching a badge the account already wears, which Gitea refuses with
    /// a 500 ("user badge already exists") that reads like an outage. A worn slug (ignoring
    /// case) is skipped with a note; when every slug is worn, nothing is sent.
    #[test]
    fn add_skips_badges_already_worn() {
        let fake = Arc::new(t::on(
            wearing(WORN_AS_SENT),
            "POST",
            "/api/v1/admin/users/ada/badges",
            t::empty(),
        ));
        let (result, out) = t::run_captured(
            &["admin", "user", "badge", "add", "ada", "HELPER", "early"],
            Arc::clone(&fake),
            t::checkout,
        );
        result.unwrap();
        assert_eq!(
            t::body(&fake, "POST", "/api/v1/admin/users/ada/badges"),
            serde_json::json!({"badge_slugs": ["early"]})
        );
        assert!(!out.contains("attached HELPER"), "{out}");

        let (result, _) = t::run_captured(
            &["admin", "user", "badge", "add", "ada", "helper"],
            Arc::clone(&fake),
            t::checkout,
        );
        result.unwrap();
        assert_eq!(t::calls(&fake, "POST", "/api/v1/admin/users/ada/badges").len(), 1);
    }

    /// Bug this prevents: a slug typed twice (or twice in different case) sent twice in one
    /// request, which Gitea refuses with a 500 once the first copy is attached.
    #[test]
    fn add_sends_each_slug_once() {
        for argv in [["early", "early"], ["early", "EARLY"]] {
            let fake = Arc::new(t::on(
                wearing("[]"),
                "POST",
                "/api/v1/admin/users/ada/badges",
                t::empty(),
            ));
            let mut full = vec!["admin", "user", "badge", "add", "ada"];
            full.extend(argv);
            let (result, _) = t::run_captured(&full, Arc::clone(&fake), t::checkout);
            result.unwrap();
            assert_eq!(
                t::body(&fake, "POST", "/api/v1/admin/users/ada/badges"),
                serde_json::json!({"badge_slugs": ["early"]}),
                "{argv:?}"
            );
        }
    }

    /// Slugs are case-sensitive on SQLite and PostgreSQL, so `helper` and `Helper` can be two
    /// badges: an exact match wins, and case is ignored only when nothing matches exactly.
    #[test]
    fn an_exact_slug_wins_over_one_in_other_case() {
        let both = r#"[{"ID":1,"Slug":"helper"},{"ID":2,"Slug":"Helper"}]"#;
        let fake =
            Arc::new(t::on(wearing(both), "DELETE", "/api/v1/admin/users/ada/badges", t::empty()));
        let (result, _) = t::run_captured(
            &["admin", "user", "badge", "remove", "ada", "Helper", "--yes"],
            Arc::clone(&fake),
            t::checkout,
        );
        result.unwrap();
        assert_eq!(
            t::body(&fake, "DELETE", "/api/v1/admin/users/ada/badges"),
            serde_json::json!({"badge_slugs": ["Helper"]})
        );
    }

    /// Bug this prevents: `badge list` printing empty rows, and `remove` never finding a worn
    /// badge, because the server's Go-cased field names did not match the spec's.
    #[test]
    fn badges_are_read_as_the_server_sends_them() {
        let fake = Arc::new(wearing(WORN_AS_SENT));
        let (result, out) = t::run_captured(
            &["admin", "user", "badge", "list", "ada", "--json", "slug,description"],
            Arc::clone(&fake),
            t::checkout,
        );
        result.unwrap();
        let listed: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(listed, serde_json::json!([{"slug": "helper", "description": "Helps"}]));

        let fake = Arc::new(t::on(
            wearing(WORN_AS_SENT),
            "DELETE",
            "/api/v1/admin/users/ada/badges",
            t::empty(),
        ));
        let (result, _) = t::run_captured(
            &["admin", "user", "badge", "remove", "ada", "Helper", "--yes"],
            Arc::clone(&fake),
            t::checkout,
        );
        result.unwrap();
        assert_eq!(
            t::body(&fake, "DELETE", "/api/v1/admin/users/ada/badges"),
            serde_json::json!({"badge_slugs": ["helper"]})
        );
    }

    /// Bug this prevents: Gitea's 500 for a badge it does not define reading as an outage, with
    /// nothing to say that badges are made elsewhere.
    #[test]
    fn an_unknown_badge_is_reported_with_where_badges_come_from() {
        let refused = Canned::json(500, r#"{"message":"badge does not exist [slug: nope]"}"#);
        let fake =
            Arc::new(t::on(wearing("[]"), "POST", "/api/v1/admin/users/ada/badges", refused));
        let (result, _) =
            t::run_captured(&["admin", "user", "badge", "add", "ada", "nope"], fake, t::checkout);
        let e = result.unwrap_err();
        let shown = gitea_core::error::render::render(&e, gitea_core::error::render::Color::Never);
        assert!(shown.contains("badge does not exist"), "{shown}");
        let hint = e.ctx.hint.as_deref().unwrap_or_default();
        assert!(hint.contains("https://forge.test/-/admin/badges"), "{hint}");
        // The page is recent: an older Gitea may lack it, so the hint does not promise it.
        assert!(hint.contains("if the instance has that page"), "{hint}");
        assert!(!hint.contains("badge list"), "{hint}");
    }

    /// A missing account is not a missing badge: the 404 is left as it is.
    #[test]
    fn a_missing_account_gets_no_badge_hint() {
        let gone = Canned::json(
            404,
            r#"{"message":"user does not exist [uid: 0, name: nobody]","url":"https://git.example.org/api/swagger"}"#,
        );
        let fake =
            Arc::new(t::on(t::transport(), "GET", "/api/v1/admin/users/nobody/badges", gone));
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
