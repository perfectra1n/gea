//! `gea package` — the package registry.
//!
//! `gh` has no package commands and neither does `tea`, so there is no precedent to copy. Two
//! properties of Gitea's registry shape everything below, and both are things users get wrong.
//!
//! # A package belongs to an owner, not to a repository
//!
//! The route is `/packages/{owner}/{type}/{name}/{version}`. There is no repository in it. A
//! package may be *linked* to one — `Package.repository` — and the web UI shows it on that
//! repository's page, which is where the misconception comes from, but the link is metadata. Two
//! consequences:
//!
//! * deleting the repository does not delete its packages, and they keep counting against the
//!   owner's quota (see [`crate::cmd::quota`]);
//! * `gea package list` has to decide *whose* packages to list. It infers the owner from the
//!   repository when there is one, because a checkout of `acme/thing` almost always means "the
//!   packages `acme` publishes" — and says which owner it used, so the inference is never silent.
//!
//! # Packages are immutable
//!
//! There is no PATCH. A published version cannot be edited — not its files, not its metadata, not
//! its description. The only way to change one is to delete it and publish again, usually under a
//! new version, because most registries also refuse to accept a version number they have already
//! seen.
//!
//! So this group deliberately has **no `edit` subcommand**. Offering one that could only ever
//! fail would be worse than not having it: the user would spend the round trip and then read a
//! server error instead of the explanation, which is in `--help` where they will look first.
//!
//! Publishing is likewise absent, and is *not* an oversight: each of the 23 registry types has its
//! own upload protocol (`cargo publish`, `npm publish`, `docker push`, …) and Gitea's REST API
//! deliberately does not abstract over them. `gea` has nothing better to offer than the native
//! tool, so it says so rather than wrapping one of them badly.

use clap::{Args as ClapArgs, Subcommand};
use futures::TryStreamExt;
use gitea_client::Api;
use gitea_core::error::{Error, ErrorKind, Resource, Result};
use gitea_model::Package;

use crate::args::{PackageType, UserArg, YesArg, open_enum};
use crate::cmd::support::usage;
use crate::cmd::support::{self, Emit, FieldTable, Prepared, Shown};
use crate::global::GlobalOpts;
use crate::output::{Table, Term};
use crate::runtime::Runtime;
use gitea_core::dry_run::shell_word;

const PACKAGE_FIELDS: FieldTable = FieldTable::Model(gitea_client::fields::FIELDS_PACKAGE);
const FILE_FIELDS: FieldTable = FieldTable::Model(gitea_client::fields::FIELDS_PACKAGE_FILE);

const LONG_ABOUT: &str = "\
Manage package versions.

Packages belong to a user or organization, not to a repository. Linking a package
to a repository does not change its owner. Deleting the linked repository does not
delete the package.

Published packages cannot be edited. Publish new versions with the registry's own
tools, such as cargo publish, npm publish, or docker push.

The owner defaults to the current repository's owner, or your account outside a checkout.

  gea package list
  gea package list acme --type container
  gea package list --linked            # only packages linked to this repository
  gea package view mycrate 1.2.3
  gea package files mycrate 1.2.3
  gea package delete mycrate 1.2.3";

#[derive(Debug, ClapArgs)]
#[command(long_about = LONG_ABOUT)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List an owner's packages
    List(ListArgs),
    /// Show one package version
    View(SelectArgs),
    /// A package version's files
    Files(SelectArgs),
    /// Delete a package version
    Delete(DeleteArgs),
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
List packages belonging to a user or organization.

The owner defaults to the current repository's owner, or your account outside a
checkout. The selected owner is reported on stderr.

  gea package list
  gea package list acme
  gea package list --type container
  gea package list --name mycrate
  gea package list --linked")]
pub struct ListArgs {
    /// User or organization; inferred from the repository, or you, when omitted
    #[arg(value_name = "OWNER")]
    pub owner: Option<UserArg>,

    /// Only this registry type: cargo, npm, container, generic, …
    #[arg(long, value_name = "TYPE", value_parser = open_enum::<PackageType>(), hide_possible_values = true)]
    pub r#type: Option<PackageType>,

    /// Only packages whose name contains this
    #[arg(long, value_name = "TEXT")]
    pub name: Option<String>,

    /// Only packages linked to the repository you are in
    #[arg(long)]
    pub linked: bool,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show a package version.

The type and version are selected automatically when only one matches.
If several match, specify one from the listed candidates.")]
pub struct SelectArgs {
    /// Package name
    #[arg(value_name = "NAME")]
    pub name: String,

    /// Version; inferred when the package has only one
    #[arg(value_name = "VERSION")]
    pub version: Option<String>,

    /// User or organization; inferred as for `list`
    #[arg(long, value_name = "OWNER")]
    pub owner: Option<UserArg>,

    /// Registry type; inferred when unambiguous
    #[arg(long, value_name = "TYPE", value_parser = open_enum::<PackageType>(), hide_possible_values = true)]
    pub r#type: Option<PackageType>,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Delete a package version. This cannot be undone.

Some registries refuse to reuse deleted version numbers. Check before deleting
if you intend to publish a replacement. Deletion reduces the owner's storage usage.")]
pub struct DeleteArgs {
    /// Package name
    #[arg(value_name = "NAME")]
    pub name: String,

    /// Version; inferred when the package has only one
    #[arg(value_name = "VERSION")]
    pub version: Option<String>,

    /// User or organization; inferred as for `list`
    #[arg(long, value_name = "OWNER")]
    pub owner: Option<UserArg>,

    /// Registry type; inferred when unambiguous
    #[arg(long, value_name = "TYPE", value_parser = open_enum::<PackageType>(), hide_possible_values = true)]
    pub r#type: Option<PackageType>,

    #[command(flatten)]
    pub yes: YesArg,
}

impl Cmd {
    fn fields(&self) -> FieldTable {
        match self {
            Self::List(_) | Self::View(_) => PACKAGE_FIELDS,
            Self::Files(_) => FILE_FIELDS,
            Self::Delete(_) => FieldTable::Ignored,
        }
    }
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let Prepared::Ready(emit) = Emit::prepare(globals, args.command.fields())? else {
        return Ok(());
    };
    crate::runtime::block_on(async move {
        let rt = Runtime::new(globals)?;
        let api = Api::new(rt.client().clone());
        let mut emit = emit.bind(rt.term());
        match &args.command {
            Cmd::List(a) => list(&rt, &api, globals, a, &mut emit).await,
            Cmd::View(a) => view(&rt, &api, globals, a, &mut emit).await,
            Cmd::Files(a) => files(&rt, &api, globals, a, &mut emit).await,
            Cmd::Delete(a) => delete(&rt, &api, globals, a).await,
        }
    })
}

// -------------------------------------------------------------------------------------- list

async fn list(
    rt: &Runtime,
    api: &Api,
    globals: &GlobalOpts,
    args: &ListArgs,
    emit: &mut Emit,
) -> Result<()> {
    let owner = owner_for(rt, api, globals, args.owner.as_ref()).await?;
    if let Some(t) = &args.r#type {
        warn_unknown_type(rt, t);
    }
    let mut packages = fetch(
        api,
        globals,
        &owner,
        args.r#type.as_ref().map(PackageType::as_str),
        args.name.as_deref(),
    )
    .await
    .map_err(|e| explain(e, &owner))?;

    if args.linked {
        // The API has no "linked to this repository" filter, so it is applied here. Named
        // `--linked` rather than `--repo` because `-R/--repo` is a global with a different job.
        let slug = &rt.repo(globals)?.slug;
        packages.retain(|p| p.repository.as_ref().is_some_and(|r| slug.is_full_name(&r.full_name)));
    }

    let shown = Shown::counted("packages").when_empty(nothing(&owner, args));
    emit.list(&packages, shown, |t| fill_list(t, &packages))
}

/// The `list` table.
pub(crate) fn fill_list(t: &mut Table, packages: &[Package]) {
    t.headers(["NAME", "VERSION", "TYPE", "LINKED REPO", "CREATED"]);
    for p in packages {
        t.row([
            p.name.clone(),
            support::render::dash(&p.version),
            support::render::dash(&p.r#type),
            support::render::dash(
                &p.repository.as_ref().map(|r| r.full_name.clone()).unwrap_or_default(),
            ),
            support::render::when(p.created_at),
        ]);
    }
}

fn nothing(owner: &str, args: &ListArgs) -> String {
    let mut filters: Vec<String> = Vec::new();
    if let Some(t) = &args.r#type {
        filters.push(format!("type {t}"));
    }
    if let Some(n) = &args.name {
        filters.push(format!("name containing {n:?}"));
    }
    if args.linked {
        filters.push("linked to this repository".to_owned());
    }
    let suffix = if filters.is_empty() {
        String::new()
    } else {
        format!(" matching {}", filters.join(" and "))
    };
    format!(
        "{owner} has no packages{suffix}. Publish with the registry tool, such as cargo publish, npm publish, or docker push."
    )
}

// ---------------------------------------------------------------------------- view / files

async fn view(
    rt: &Runtime,
    api: &Api,
    globals: &GlobalOpts,
    args: &SelectArgs,
    emit: &mut Emit,
) -> Result<()> {
    let owner = owner_for(rt, api, globals, args.owner.as_ref()).await?;
    let found = resolve(
        api,
        &owner,
        &args.name,
        args.version.as_deref(),
        args.r#type.as_ref().map(PackageType::as_str),
    )
    .await?;

    emit.one_text(&found, |term| render_view(term, &found))
}

/// The `view` detail.
///
/// The immutability note is printed every time rather than only on an attempted change, because
/// "how do I edit this" is the next question and the answer — you cannot — is not the one people
/// expect from a registry.
pub(crate) fn render_view(term: &Term, p: &Package) -> String {
    // `let _ =` throughout: `fmt::Write` on a `String` cannot fail.
    use std::fmt::Write as _;
    let mut o = String::new();
    let repo = p.repository.as_ref().map(|r| r.full_name.as_str()).unwrap_or("");
    if !term.tty {
        let _ = writeln!(o, "{}\t{}\t{}\t{}\t{}", p.name, p.version, p.r#type, repo, p.html_url);
        return o;
    }
    let _ = writeln!(o, "{} {}", p.name, p.version);
    let _ = writeln!(o);
    let _ = writeln!(o, "type      {}", support::render::dash(&p.r#type));
    let _ = writeln!(
        o,
        "owner     {}",
        support::render::dash(p.owner.as_ref().map(|u| u.login.as_str()).unwrap_or(""))
    );
    let _ = writeln!(
        o,
        "creator   {}",
        support::render::dash(p.creator.as_ref().map(|u| u.login.as_str()).unwrap_or(""))
    );
    let _ = writeln!(o, "linked to {}", support::render::dash(repo));
    let _ = writeln!(o, "created   {}", support::render::when(p.created_at));
    let _ = writeln!(o, "url       {}", support::render::dash(&p.html_url));
    let _ = writeln!(o);
    let owner = p.owner.as_ref().map(|u| u.login.as_str());
    let _ = writeln!(
        o,
        "This version cannot be edited. Publish a new version to make changes.\n\
         List its files with `{}`.",
        package_command("files", owner, p)
    );
    o
}

/// `gea package <verb> [--owner O] --type T NAME VERSION` for `p`, through the shared builder:
/// on the instance this command ran against, and with `--` before a name that starts with `-`.
fn package_command(verb: &str, owner: Option<&str>, p: &Package) -> String {
    let mut words = format!("package {verb}");
    if let Some(owner) = owner.filter(|o| !o.is_empty()) {
        words.push_str(&format!(" --owner {}", shell_word(owner)));
    }
    words.push_str(&format!(" --type {}", shell_word(&p.r#type)));
    gitea_core::error::render::command_with(
        &words,
        &[&p.name, &p.version],
        crate::session::instance().as_deref(),
        None,
    )
    .to_string()
}

async fn files(
    rt: &Runtime,
    api: &Api,
    globals: &GlobalOpts,
    args: &SelectArgs,
    emit: &mut Emit,
) -> Result<()> {
    let owner = owner_for(rt, api, globals, args.owner.as_ref()).await?;
    let found = resolve(
        api,
        &owner,
        &args.name,
        args.version.as_deref(),
        args.r#type.as_ref().map(PackageType::as_str),
    )
    .await?;
    let files = api
        .package()
        .list_package_files(&owner, &found.r#type, &found.name, &found.version)
        .await
        .map_err(|e| explain(e, &owner))?;

    let shown = Shown::counted("files")
        .when_empty(format!("{} {} has no files recorded", found.name, found.version));
    emit.list(&files, shown, |t| fill_files(t, &files))?;
    if emit.machine() || files.is_empty() {
        return Ok(());
    }
    let total: i64 = files.iter().map(|f| f.size).sum();
    emit.done(&format!(
        "{} of quota usage. Check `gea quota status`.",
        crate::cmd::support::size::human(total)
    ));
    Ok(())
}

/// The `files` table.
pub(crate) fn fill_files(t: &mut Table, files: &[gitea_model::PackageFile]) {
    t.headers(["NAME", "SIZE", "SHA256"]);
    for f in files {
        t.row([
            f.name.clone(),
            crate::cmd::support::size::human(f.size),
            // Twelve characters: enough to recognise, short enough not to eat the terminal. The
            // full digest is one `--json sha256` away.
            f.sha256.chars().take(12).collect::<String>(),
        ]);
    }
}

// ------------------------------------------------------------------------------------ delete

async fn delete(rt: &Runtime, api: &Api, globals: &GlobalOpts, args: &DeleteArgs) -> Result<()> {
    let owner = owner_for(rt, api, globals, args.owner.as_ref()).await?;
    let found = resolve(
        api,
        &owner,
        &args.name,
        args.version.as_deref(),
        args.r#type.as_ref().map(PackageType::as_str),
    )
    .await?;
    support::confirm(
        args.yes,
        support::Action::Question(&format!(
            "Delete {} {} ({}) from {owner}? Most registries will refuse to accept that version \
             number again.",
            found.name, found.version, found.r#type
        )),
    )?;
    api.package()
        .delete_package_version(&owner, &found.r#type, &found.name, &found.version)
        .await
        .map_err(|e| explain(e, &owner))?;
    support::note(rt.term(), &format!("Deleted {} {} from {owner}", found.name, found.version));
    Ok(())
}

// ------------------------------------------------------------------------------------ shared

/// Whose packages to act on.
///
/// Explicit wins; then the repository's owner, because a checkout of `acme/thing` almost always
/// means "what `acme` publishes"; then the authenticated user, so the command still works outside
/// a checkout. Which one was used goes to stderr on a terminal — an inference nobody can see is
/// indistinguishable from a bug.
async fn owner_for(
    rt: &Runtime,
    api: &Api,
    globals: &GlobalOpts,
    explicit: Option<&UserArg>,
) -> Result<String> {
    if let Some(o) = explicit {
        return o.resolve(api).await;
    }
    if let Ok(ctx) = rt.repo(globals) {
        let owner = ctx.slug.owner.clone();
        support::note(
            rt.term(),
            &format!(
                "Showing packages for {owner} (owner of {}). Pass an owner to select another.",
                ctx.slug
            ),
        );
        return Ok(owner);
    }
    let me = api.user().get_current().await?.login;
    support::note(
        rt.term(),
        &format!("Showing packages for {me}. Pass an owner to select another."),
    );
    Ok(me)
}

async fn fetch(
    api: &Api,
    globals: &GlobalOpts,
    owner: &str,
    r#type: Option<&str>,
    name: Option<&str>,
) -> Result<Vec<Package>> {
    support::Window::new(None, globals).drain(listing(api, owner, r#type, name)).await
}

/// `owner`'s packages, filtered on the server by type and by `name` as a substring, as a stream
/// that follows the collection to its end.
fn listing(
    api: &Api,
    owner: &str,
    r#type: Option<&str>,
    name: Option<&str>,
) -> gitea_core::http::ItemStream<Package> {
    let query = gitea_client::query::ListPackagesQuery {
        r#type: r#type.map(str::to_owned),
        q: name.map(str::to_owned),
        ..Default::default()
    };
    api.package().list_packages(owner, &query)
}

/// Find the one package version the user meant.
///
/// The API's path needs `{type}` and `{version}` as well as the name, and a user reading
/// `gea package list` knows the name. So an omitted type or version is resolved by listing and
/// insisting the answer is unique — never by picking the first, which would silently delete the
/// wrong version the one time it mattered. The listing is the whole collection, never `-L`'s
/// window of it: a second version past the window is exactly the one that makes the name
/// ambiguous.
async fn resolve(
    api: &Api,
    owner: &str,
    name: &str,
    version: Option<&str>,
    r#type: Option<&str>,
) -> Result<Package> {
    // Fully specified: one request, no listing. This is the scripted path and it must not pay for
    // the convenience the interactive path wants.
    if let (Some(v), Some(t)) = (version, r#type) {
        return api
            .package()
            .get_package(owner, t, name, v)
            .await
            .map_err(|e| explain_missing(e, owner, name, Some(v), Some(t)));
    }

    let candidates: Vec<Package> = listing(api, owner, r#type, Some(name))
        .try_collect::<Vec<_>>()
        .await
        .map_err(|e| explain(e, owner))?
        .into_iter()
        // `q` is a substring match, so `mycrate` also returns `mycrate-macros`; the exact name is
        // what was asked for.
        .filter(|p| p.name == name)
        .filter(|p| version.is_none_or(|v| p.version == v))
        .collect();

    match candidates.len() {
        0 => Err(explain_missing(
            Error::new(ErrorKind::ResourceNotFound {
                kind: Resource::Package,
                id: name.to_owned(),
                slug: None,
                org: None,
                // Discovered locally: there was no server reply to quote.
                server_message: None,
            }),
            owner,
            name,
            version,
            r#type,
        )),
        1 => Ok(candidates.into_iter().next().expect("length checked")),
        _ => Err(ambiguous(owner, name, &candidates)),
    }
}

/// The refusal when a name matches several versions or types.
///
/// Lists them, because the user's next command is one of these lines and retyping the whole
/// invocation from `--help` is friction they do not need.
fn ambiguous(owner: &str, name: &str, candidates: &[Package]) -> Error {
    let mut lines = String::new();
    for p in candidates.iter().take(20) {
        lines.push_str(&format!("\n  {}", package_command("view", Some(owner), p)));
    }
    if candidates.len() > 20 {
        lines.push_str(&format!("\n  … and {} more", candidates.len() - 20));
    }
    usage(format!(
        "{name:?} matches {} package versions, so it is not clear which one you mean. Name the \
         version (and --type if the name exists in more than one registry):{lines}",
        candidates.len()
    ))
}

fn explain_missing(
    e: Error,
    owner: &str,
    name: &str,
    version: Option<&str>,
    r#type: Option<&str>,
) -> Error {
    if !e.is_not_found() {
        return e;
    }
    let what = match (version, r#type) {
        (Some(v), Some(t)) => format!("{name} {v} ({t})"),
        (Some(v), None) => format!("{name} {v}"),
        _ => name.to_owned(),
    };
    let list = gitea_core::error::render::command_with(
        "package list",
        &[owner],
        crate::session::instance().as_deref(),
        None,
    );
    e.with_hint(format!(
        "{owner} has no package {what}. Check the user or organization name, then run `{list}`."
    ))
}

fn explain(e: Error, owner: &str) -> Error {
    match &*e.kind {
        ErrorKind::RouteNotFound { .. } => e.with_hint(
            "this instance did not answer the package endpoint; the registry can be switched off \
             with [packages] ENABLED = false in app.ini. `gea nodeinfo` shows what the instance \
             is running.",
        ),
        ErrorKind::ResourceNotFound { .. } => e.with_hint(format!(
            "no such owner {owner:?}, or they have no package registry. Packages belong to a user \
             or an organization, never to a repository."
        )),
        _ => e,
    }
}

/// Warn about a `--type` this build does not know, without refusing it.
fn warn_unknown_type(rt: &Runtime, given: &PackageType) {
    let given = given.as_str();
    if !PackageType::from(given.trim().to_ascii_lowercase().as_str()).is_known() {
        support::note(
            rt.term(),
            &format!(
                "note: {given:?} is not a registry type this build knows; sending it anyway. \
                 Known: {}.",
                PackageType::KNOWN.join(", ")
            ),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing::example as testing;
    use clap::{CommandFactory, Parser};
    use gitea_core::http::transport::{Canned, FakeTransport};
    use std::sync::Arc;

    #[derive(Parser)]
    struct Harness {
        #[command(subcommand)]
        _cmd: Cmd,
    }

    /// Bug this prevents — and the property the task asks for: an `edit` subcommand existing.
    /// Packages are immutable, so an `edit` could only ever spend a round trip and return a
    /// server error; the explanation belongs in `--help`, where someone looks first.
    #[test]
    fn there_is_no_edit_subcommand_and_the_help_says_why() {
        let cmd = Harness::command();
        let names: Vec<&str> = cmd.get_subcommands().map(|s| s.get_name()).collect();
        assert_eq!(names, vec!["list", "view", "files", "delete"]);
        for forbidden in ["edit", "update", "publish", "upload", "create"] {
            assert!(!names.contains(&forbidden), "`package {forbidden}` must not exist: {names:?}");
        }
        // And the group's own help has to explain it, or the absence is just a gap.
        assert!(LONG_ABOUT.contains("cannot be edited"), "{LONG_ABOUT}");
        assert!(LONG_ABOUT.contains("Publish new versions"), "{LONG_ABOUT}");
        // Publishing is absent for a different reason, and that one is stated too.
        assert!(LONG_ABOUT.contains("cargo publish"), "{LONG_ABOUT}");
    }

    /// The other misconception, asserted on the help text so it cannot be edited away silently:
    /// packages belong to an owner, not a repository.
    #[test]
    fn the_help_states_that_packages_belong_to_an_owner_not_a_repository() {
        assert!(LONG_ABOUT.contains("not to a repository"), "{LONG_ABOUT}");
        assert!(LONG_ABOUT.contains("linked"), "{LONG_ABOUT}");
    }

    const PACKAGES: &str = r#"[
      {"id":1,"name":"mycrate","version":"1.2.3","type":"cargo","created_at":null,
       "html_url":"https://git.example.org/acme/-/packages/cargo/mycrate/1.2.3",
       "repository":{"full_name":"acme/thing","name":"thing","id":9,"owner":{"login":"acme"}}},
      {"id":2,"name":"web","version":"sha-abc","type":"container","created_at":null,
       "html_url":"https://git.example.org/acme/-/packages/container/web/sha-abc",
       "repository":null}
    ]"#;

    fn packages() -> Vec<Package> {
        serde_json::from_str(PACKAGES).expect("the fixture is valid Package JSON")
    }

    /// Bug this prevents: `--type` and `--name` reaching the wire under the wrong parameter names.
    /// The name filter is `q`, not `name`, and a request that sends `name=` is silently unfiltered
    /// — so `gea package list --name mycrate` would list everything and look like it worked.
    #[tokio::test]
    async fn the_filters_reach_the_wire_as_type_and_q() {
        let fake = Arc::new(FakeTransport::new().on(
            testing::method("GET"),
            "/api/v1/packages/acme",
            testing::one_page(PACKAGES),
        ));
        let api = testing::api(fake.clone());
        let out = fetch(&api, &GlobalOpts::default(), "acme", Some("cargo"), Some("mycrate"))
            .await
            .unwrap();
        assert_eq!(out.len(), 2, "the fake answers with the whole fixture");
        let call = &fake.calls_to(&testing::method("GET"), "/api/v1/packages/acme")[0];
        assert_eq!(call.query_param("type"), Some("cargo"));
        assert_eq!(call.query_param("q"), Some("mycrate"));
        // Owner-scoped, with no repository anywhere in the path — the group's central point.
        assert!(!call.path.contains("/repos/"), "{}", call.path);
    }

    /// Bug this prevents: `q` being a substring match, so `gea package view mycrate` would find
    /// `mycrate-macros` too and either show the wrong package or refuse as ambiguous when it is
    /// not. The exact name is what was asked for.
    #[tokio::test]
    async fn a_substring_match_from_the_server_is_narrowed_to_the_exact_name() {
        let body = r#"[
          {"id":1,"name":"mycrate","version":"1.2.3","type":"cargo","created_at":null},
          {"id":2,"name":"mycrate-macros","version":"1.2.3","type":"cargo","created_at":null}
        ]"#;
        let fake = Arc::new(FakeTransport::new().on(
            testing::method("GET"),
            "/api/v1/packages/acme",
            testing::one_page(body),
        ));
        let api = testing::api(fake);
        let found = resolve(&api, "acme", "mycrate", None, None).await.unwrap();
        assert_eq!(found.name, "mycrate");
        assert_eq!(found.version, "1.2.3");
    }

    /// Bug this prevents: the uniqueness check reading only the first `-L` (30 by default)
    /// packages, so a second version further down the collection went unseen and `package delete
    /// mycrate` deleted the first one it saw instead of refusing as ambiguous.
    #[tokio::test]
    async fn resolution_reads_every_match_past_the_list_window() {
        let item = |id: usize, name: &str, version: &str| {
            format!(r#"{{"id":{id},"name":"{name}","version":"{version}","type":"cargo"}}"#)
        };
        let mut items = vec![item(1, "mycrate", "1.0.0")];
        items.extend((2..=34).map(|id| item(id, "mycrate-macros", &format!("0.{id}.0"))));
        items.push(item(35, "mycrate", "2.0.0"));
        let fake = Arc::new(FakeTransport::new().on(
            testing::method("GET"),
            "/api/v1/packages/acme",
            testing::one_page(&format!("[{}]", items.join(","))),
        ));
        let api = testing::api(fake);
        let e = resolve(&api, "acme", "mycrate", None, None).await.unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("matches 2 package versions"), "{e}");
    }

    /// Fully specified: one request to the versioned path, and no listing at all. This is the
    /// scripted path and it must not pay for the interactive path's convenience.
    #[tokio::test]
    async fn a_fully_named_package_is_fetched_directly() {
        let fake = Arc::new(FakeTransport::new().on(
            testing::method("GET"),
            "/api/v1/packages/acme/cargo/mycrate/1.2.3",
            Canned::json(200, r#"{"id":1,"name":"mycrate","version":"1.2.3","type":"cargo"}"#),
        ));
        let api = testing::api(fake.clone());
        let found = resolve(&api, "acme", "mycrate", Some("1.2.3"), Some("cargo")).await.unwrap();
        assert_eq!(found.version, "1.2.3");
        assert_eq!(fake.call_count(), 1, "no listing request should have been made");
    }

    fn render_list(term: &Term, packages: &[Package]) -> String {
        testing::listed(term, packages, Shown::counted("packages"), |t| fill_list(t, packages))
    }

    #[test]
    fn the_list_table_renders_the_same_data_two_ways() {
        insta::assert_snapshot!("package_list_human", render_list(&testing::term(), &packages()));
        insta::assert_snapshot!("package_list_piped", render_list(&Term::piped(), &packages()));
    }

    #[test]
    fn the_json_output_uses_the_apis_own_field_names() {
        insta::assert_snapshot!(
            "package_list_json",
            testing::as_json(PACKAGE_FIELDS, "id,name,version,type,html_url", &packages())
        );
    }

    /// The detail view, which says out loud that the version cannot be edited.
    #[test]
    fn the_view_states_immutability_every_time() {
        let out = render_view(&testing::term(), &packages()[0]);
        assert!(out.contains("cannot be edited"), "{out}");
        insta::assert_snapshot!("package_view_human", out);
    }

    fn pkg(name: &str, version: &str, r#type: &str) -> Package {
        Package {
            name: name.to_owned(),
            version: version.to_owned(),
            r#type: r#type.to_owned(),
            ..Default::default()
        }
    }

    /// Bug this prevents: picking the first match when a name is ambiguous. On `view` that shows
    /// the wrong package; on `delete` it destroys the wrong one, unrecoverably.
    #[test]
    fn an_ambiguous_name_refuses_and_lists_the_candidates() {
        let e = ambiguous(
            "acme",
            "mycrate",
            &[pkg("mycrate", "1.2.3", "cargo"), pkg("mycrate", "1.3.0", "cargo")],
        );
        assert_eq!(e.exit_code(), 2);
        let msg = e.to_string();
        assert!(msg.contains("1.2.3"), "{msg}");
        assert!(msg.contains("1.3.0"), "{msg}");
        assert!(msg.contains("--type cargo"), "{msg}");
    }

    /// A 404 the server answered, with the request it answered.
    fn served_404(kind: ErrorKind) -> Error {
        Error::new(kind).with_ctx(gitea_core::error::RequestCtx {
            host: Some("forge.test".to_owned()),
            status: Some(404),
            ..Default::default()
        })
    }

    fn rendered(e: &Error) -> String {
        gitea_core::error::render::render(e, gitea_core::error::render::Color::Never)
    }

    /// Bug this prevents: a missing package turning into a usage error (exit 2) that has lost
    /// the request, so a script testing for "not found" (exit 5) takes the wrong branch.
    #[test]
    fn a_missing_package_says_where_packages_live() {
        let e = explain_missing(
            served_404(ErrorKind::ResourceNotFound {
                kind: Resource::Package,
                id: "x".to_owned(),
                slug: None,
                org: None,
                server_message: None,
            }),
            "acme",
            "mycrate",
            Some("1.0.0"),
            Some("cargo"),
        );
        assert_eq!(e.exit_code(), 5);
        assert!(matches!(*e.kind, ErrorKind::ResourceNotFound { .. }), "{:?}", e.kind);
        assert_eq!(e.ctx.status, Some(404));
        let msg = rendered(&e);
        assert!(msg.contains("gea package list acme"), "{msg}");
        assert!(msg.contains("organization name"), "{msg}");
    }

    /// The same bug, for the owner-wide listing: a missing owner and a disabled registry are both
    /// still a not-found, and still name their likely cause.
    #[test]
    fn a_missing_owner_or_registry_stays_a_not_found() {
        let owner = explain(
            served_404(ErrorKind::ResourceNotFound {
                kind: Resource::User,
                id: "acme".to_owned(),
                slug: None,
                org: None,
                server_message: None,
            }),
            "acme",
        );
        assert_eq!(owner.exit_code(), 5);
        assert_eq!(owner.ctx.status, Some(404));
        assert!(rendered(&owner).contains("never to a repository"), "{}", rendered(&owner));

        let route = explain(
            served_404(ErrorKind::RouteNotFound {
                method: "GET".to_owned(),
                path: "/packages/acme".to_owned(),
                instance: None,
            }),
            "acme",
        );
        assert_eq!(route.exit_code(), 5);
        assert!(matches!(*route.kind, ErrorKind::RouteNotFound { .. }), "{:?}", route.kind);
        assert_eq!(route.ctx.host.as_deref(), Some("forge.test"));
        assert!(rendered(&route).contains("[packages] ENABLED"), "{}", rendered(&route));
    }

    #[test]
    fn a_version_with_shell_metacharacters_is_quoted_in_the_hint() {
        let hint = |version: &str| package_command("view", None, &pkg("mycrate", version, "cargo"));
        assert_eq!(
            hint("v1.0.0-rc.1+build"),
            "gea package view --type cargo mycrate v1.0.0-rc.1+build"
        );
        assert_eq!(hint("1.0 beta"), "gea package view --type cargo mycrate '1.0 beta'");
        assert_eq!(hint(""), "gea package view --type cargo mycrate ''");
    }
}

/// The whole output contract of every leaf, as the binary runs it.
#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use crate::cmd::support::testing as t;

    const PACKAGES: &str = r#"[
      {"id":1,"name":"mycrate","version":"1.2.3","type":"cargo","created_at":null,
       "html_url":"https://git.example.org/acme/-/packages/cargo/mycrate/1.2.3",
       "repository":{"full_name":"acme/thing","name":"thing","id":9,"owner":{"login":"acme"}}},
      {"id":2,"name":"web","version":"sha-abc","type":"container","created_at":null,
       "html_url":"https://git.example.org/acme/-/packages/container/web/sha-abc",
       "repository":null}
    ]"#;
    const ONE: &str = r#"{"id":1,"name":"mycrate","version":"1.2.3","type":"cargo",
       "created_at":null,"html_url":"https://git.example.org/acme/-/packages/cargo/mycrate/1.2.3",
       "owner":{"login":"acme"},"creator":{"login":"alice"},
       "repository":{"full_name":"acme/thing","name":"thing","id":9,"owner":{"login":"acme"}}}"#;
    const FILES: &str = r#"[{"id":1,"name":"mycrate-1.2.3.crate","size":20480,
       "sha256":"0123456789abcdef0123456789abcdef","md5":"","sha1":"","sha512":""}]"#;

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, and the empty lists, per leaf.
    #[test]
    fn every_leaf_in_every_output_mode() {
        use gitea_core::http::transport::Canned;
        let fake = t::on(t::transport(), "GET", "/api/v1/packages/acme", t::one_page(PACKAGES));
        let fake = t::on(fake, "GET", "/api/v1/packages/nobody", t::one_page("[]"));
        let fake =
            t::on(fake, "GET", "/api/v1/packages/acme/cargo/mycrate/1.2.3", Canned::json(200, ONE));
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/packages/acme/cargo/mycrate/1.2.3/files",
            Canned::json(200, FILES),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/packages/acme/cargo/empty/0.1.0",
            Canned::json(200, r#"{"id":3,"name":"empty","version":"0.1.0","type":"cargo"}"#),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/packages/acme/cargo/empty/0.1.0/files",
            Canned::json(200, "[]"),
        );
        let view: &[&str] = &["mycrate", "1.2.3", "--owner", "acme", "--type", "cargo"];
        let with = |verb: &'static str, extra: &[&'static str]| -> Vec<&'static str> {
            let mut v = vec!["package", verb];
            v.extend_from_slice(view);
            v.extend_from_slice(extra);
            v
        };
        let runs = [
            vec!["package", "list", "acme"],
            vec!["package", "list", "acme", "--json", "name,version"],
            vec!["package", "list", "acme", "--jq", ".[].name"],
            vec!["package", "list", "acme", "--json"],
            vec!["package", "list", "nobody"],
            vec!["package", "list", "nobody", "--json", "name"],
            with("view", &[]),
            with("view", &["--json", "name,type"]),
            with("view", &["--jq", ".html_url"]),
            with("view", &["--json"]),
            with("files", &[]),
            with("files", &["--json", "name,size"]),
            with("files", &["--jq", ".[].sha256"]),
            with("files", &["--json"]),
            vec!["package", "files", "empty", "0.1.0", "--owner", "acme", "--type", "cargo"],
            vec![
                "package", "files", "empty", "0.1.0", "--owner", "acme", "--type", "cargo",
                "--json", "name",
            ],
        ];
        let runs: Vec<&[&str]> = runs.iter().map(Vec::as_slice).collect();
        insta::assert_snapshot!(t::output_report(
            &runs,
            &Arc::new(fake),
            gitea_core::context::git::FakeGit::not_a_repo
        ));
    }

    /// Bug this prevents: the next commands `package view`, an ambiguous name and a missing
    /// package print being hand-built without `--host` (or the owner and type), so pasted
    /// elsewhere they reach another instance, or another owner's package.
    #[test]
    fn the_hints_name_the_package_on_this_instance() {
        use gitea_core::http::transport::Canned;
        let two = r#"[{"id":1,"name":"-rc","version":"1.0","type":"cargo"},
                      {"id":2,"name":"-rc","version":"2.0","type":"cargo"}]"#;
        let fake = t::on(t::transport(), "GET", "/api/v1/packages/acme", t::one_page(two));
        let fake =
            t::on(fake, "GET", "/api/v1/packages/acme/cargo/mycrate/1.2.3", Canned::json(200, ONE));
        let fake = Arc::new(t::on(
            fake,
            "GET",
            "/api/v1/packages/acme/cargo/gone/1.0",
            Canned::json(404, r#"{"message":"not found"}"#),
        ));
        let git = gitea_core::context::git::FakeGit::not_a_repo;

        crate::runtime::testing::draw_for(crate::output::Term::tty(100));
        let argv = ["package", "view", "mycrate", "1.2.3", "--owner", "acme", "--type", "cargo"];
        let (result, out) = t::run_captured(&argv, Arc::clone(&fake), git);
        result.unwrap();
        assert!(
            out.contains(
                "`gea package files --owner acme --type cargo mycrate 1.2.3 --host forge.test`"
            ),
            "{out}"
        );

        let ambiguous = t::run_argv(
            &["package", "view", "--owner", "acme", "--", "-rc"],
            Arc::clone(&fake),
            git,
        )
        .unwrap_err()
        .to_string();
        assert!(
            ambiguous.contains(
                "gea package view --owner acme --type cargo --host forge.test -- -rc 1.0"
            ),
            "{ambiguous}"
        );

        let argv = ["package", "view", "gone", "1.0", "--owner", "acme", "--type", "cargo"];
        let missing = t::run_argv(&argv, Arc::clone(&fake), git).unwrap_err();
        let missing =
            gitea_core::error::render::render(&missing, gitea_core::error::render::Color::Never);
        assert!(missing.contains("`gea package list acme --host forge.test`"), "{missing}");
    }
}
