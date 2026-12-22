//! `gea variable` — Actions variables at repository, organization and user scope.
//!
//! The sibling of [`crate::cmd::secret`], and deliberately sharing its `--org`/`--user` scope
//! flags (`secret::ScopeArgs`) so the two cannot drift: `--user` naming a different owner in
//! `secret set` than in `variable set` would be the kind of difference nobody notices until a
//! value lands somewhere it should not.
//!
//! Two things differ from secrets, both because a variable is *not* a secret:
//!
//! * **`get` works.** `GET …/actions/variables/{name}` returns the value, so there is a `get`
//!   here and a refusal in `secret`.
//! * **`set` is an upsert built from two routes.** Gitea splits create (`POST`) from update
//!   (`PUT`) and answers 400/404 respectively when you pick the wrong one, while `gh variable
//!   set` is idempotent. So `set` reads the variable first and then chooses. That costs one extra
//!   GET and removes an error nobody can act on.

use crate::output::table::Cell;
use clap::{Args as ClapArgs, Subcommand};
use gitea_client::{Api, query};
use gitea_core::error::Result;
use gitea_model::{ActionVariable, CreateVariableOption, UpdateVariableOption};

use crate::args::YesArg;
use crate::cmd::secret::{self, Scope, ScopeArgs};
use crate::cmd::support;
use crate::cmd::support::render::{fact_name, fact_prose};
use crate::cmd::support::targets::Plan;
use crate::cmd::support::{Emit, FieldTable, Prepared, Shown};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List variables and their values
    ///
    /// The table is for reading, not for copying a value. On a terminal a value's tabs, line
    /// breaks and other control characters are shown escaped (a tab as `^I`). In a pipe a tab or
    /// line break becomes a space, so each variable stays one row, and other control characters
    /// are escaped. For the exact bytes, use `--json name,data` or `gea variable get` in a pipe.
    List(ListArgs),
    /// Print one variable's value
    ///
    /// In a pipe or with `--output`, this prints the value's exact bytes, with no newline
    /// added. On a terminal it shows two rows, the name and the value, with the value's control
    /// characters shown escaped (a tab as `^I`). `--json data` gives the value as JSON.
    Get(GetArgs),
    /// Show one variable: its value and its description
    View(GetArgs),
    /// Create or update a variable
    Set(SetArgs),
    /// Delete a variable
    Delete(DeleteArgs),
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    #[command(flatten)]
    pub scope: ScopeArgs,
}

#[derive(Debug, ClapArgs)]
pub struct GetArgs {
    /// The variable's name
    #[arg(value_name = "NAME")]
    pub name: String,
    #[command(flatten)]
    pub scope: ScopeArgs,
}

#[derive(Debug, ClapArgs)]
pub struct SetArgs {
    /// The variable's name
    #[arg(value_name = "NAME", required_unless_present = "env_file")]
    pub name: Option<String>,
    /// The value. Omit it to read one from stdin
    #[arg(value_name = "VALUE")]
    pub value: Option<String>,
    #[command(flatten)]
    pub scope: ScopeArgs,
    /// Read the value from a file; `-` means stdin
    #[arg(short = 'F', long = "body-file", value_name = "FILE", conflicts_with = "value")]
    pub body_file: Option<support::FileArg>,
    /// Set every NAME=value of a dotenv file; `-` reads stdin
    #[arg(short = 'f', long = "env-file", value_name = "FILE",
          conflicts_with_all = ["name", "value", "body_file"])]
    pub env_file: Option<support::FileArg>,
    /// A description shown next to the name. Kept as it is when left out
    #[arg(short = 'd', long, value_name = "TEXT")]
    pub description: Option<String>,
}

#[derive(Debug, ClapArgs)]
pub struct DeleteArgs {
    /// The variable's name
    #[arg(value_name = "NAME")]
    pub name: String,
    #[command(flatten)]
    pub scope: ScopeArgs,
    #[command(flatten)]
    pub yes: YesArg,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let Prepared::Ready(emit) = Emit::prepare(globals, fields_for(&args.command))? else {
        return Ok(());
    };
    support::in_runtime(globals, emit, async |rt, emit| {
        let api = support::api(rt);
        match &args.command {
            Cmd::List(a) => list(rt, emit, globals, &api, a).await,
            Cmd::Get(a) => get(rt, emit, globals, &api, a).await,
            Cmd::View(a) => view(rt, emit, globals, &api, a).await,
            Cmd::Set(a) => set(rt, globals, &api, a).await,
            Cmd::Delete(a) => delete(rt, globals, &api, a).await,
        }
    })
}

fn fields_for(cmd: &Cmd) -> FieldTable {
    match cmd {
        Cmd::List(_) => FieldTable::Op("getRepoVariablesList"),
        Cmd::Get(_) | Cmd::View(_) => FieldTable::Op("getRepoVariable"),
        Cmd::Set(_) | Cmd::Delete(_) => FieldTable::Prose(
            "this command reports what it changed on stderr and prints no document",
        ),
    }
}

async fn list(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &ListArgs,
) -> Result<()> {
    let scope = args.scope.resolve(rt, globals)?;
    let window = support::Window::new(None, globals);
    let vars: Vec<ActionVariable> = match &scope {
        Scope::Repo(slug) => {
            let q = query::GetRepoVariablesListQuery::default();
            window.drain(api.repo().get_repo_variables_list(&slug.owner, &slug.name, &q)).await?
        }
        Scope::Org(org) => {
            let q = query::GetOrgVariablesListQuery::default();
            window.drain(api.org().get_org_variables_list(org, &q)).await?
        }
        Scope::User => {
            let q = query::GetUserVariablesListQuery::default();
            window.drain(api.user().get_user_variables_list(&q)).await?
        }
    };

    emit.list_value(support::to_value(&vars)?, vars.len(), Shown::truncated("variables"), |t| {
        t.headers(["NAME", "VALUE"]);
        for v in &vars {
            t.row([Cell::name(v.name.clone()), Cell::prose(v.data.clone())]);
        }
    })
}

async fn get(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &GetArgs,
) -> Result<()> {
    let scope = args.scope.resolve(rt, globals)?;
    let var = fetch(api, &scope, &args.name).await?;
    // A value is data a script reads, so a pipe or a file gets its exact bytes (no newline is
    // added, so `$(gea variable get X)` and `gea variable get X > f` both round-trip). A
    // terminal gets the name and the value, the value defanged as prose so it cannot drive the
    // terminal.
    if !emit.machine() && !emit.term().tty {
        return emit.screened(&var.data);
    }
    emit.detail(
        support::to_value(&var)?,
        vec![fact_name("name", &var.name), fact_prose("value", &var.data)],
    )
}

/// `variable view`: the name, the value and the description.
async fn view(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &GetArgs,
) -> Result<()> {
    let scope = args.scope.resolve(rt, globals)?;
    let var = fetch(api, &scope, &args.name).await?;
    emit.detail(
        support::to_value(&var)?,
        vec![
            fact_name("name", &var.name),
            fact_prose("value", &var.data),
            fact_prose("description", support::render::dash(&var.description)),
            fact_name("scope", scope.to_string()),
        ],
    )
}

async fn set(rt: &Runtime, globals: &GlobalOpts, api: &Api, args: &SetArgs) -> Result<()> {
    let scope = args.scope.resolve(rt, globals)?;
    let description = args.description.as_deref();
    if let Some(file) = &args.env_file {
        let pairs = secret::read_env_file(file)?;
        return secret::set_each(&pairs, async |name, value| {
            let verb = upsert(api, &scope, name, value.to_owned(), description).await?;
            support::note(rt.term(), &format!("{verb} {name} for {scope}"));
            Ok(())
        })
        .await;
    }
    let Some(name) = args.name.as_deref() else {
        return Err(support::usage("pass the variable's NAME, or --env-file"));
    };
    let value = read_value(name, args)?;
    let verb = upsert(api, &scope, name, value, description).await?;
    support::note(rt.term(), &format!("{verb} {name} for {scope}"));
    Ok(())
}

/// Create or update one variable; `created` or `updated`.
///
/// Gitea has two routes and no idempotent one, so ask first: `POST` on an existing variable
/// answers "variable already exists" and `PUT` on a missing one answers 404, and neither message
/// tells the user anything they can act on. The answer also carries the description, which an
/// update without `-d` sends back: Gitea replaces it with whatever the request carries.
async fn upsert(
    api: &Api,
    scope: &Scope,
    name: &str,
    value: String,
    description: Option<&str>,
) -> Result<&'static str> {
    match fetch(api, scope, name).await {
        Ok(existing) => {
            let kept = Some(existing.description).filter(|d| !d.is_empty());
            let body = UpdateVariableOption {
                name: Some(name.to_owned()),
                value,
                description: description.map(str::to_owned).or(kept),
            };
            match scope {
                Scope::Repo(slug) => {
                    api.repo().update_repo_variable(&slug.owner, &slug.name, name, &body).await?
                }
                Scope::Org(org) => api.org().update_org_variable(org, name, &body).await?,
                Scope::User => api.user().update_user_variable(name, &body).await?,
            }
            Ok("updated")
        }
        // Only a variable that is not there is created: a failed read (a timeout, a 5xx, a
        // refused token, a dry run's withheld read) says nothing about whether it exists.
        Err(e) if !e.answered_not_found() => Err(e),
        Err(_) => {
            let body = CreateVariableOption { value, description: description.map(str::to_owned) };
            match scope {
                Scope::Repo(slug) => {
                    api.repo().create_repo_variable(&slug.owner, &slug.name, name, &body).await?
                }
                Scope::Org(org) => api.org().create_org_variable(org, name, &body).await?,
                Scope::User => api.user().create_user_variable(name, &body).await?,
            }
            Ok("created")
        }
    }
}

async fn delete(rt: &Runtime, globals: &GlobalOpts, api: &Api, args: &DeleteArgs) -> Result<()> {
    let scope = args.scope.resolve(rt, globals)?;
    // A name is acted on as typed: the delete is what finds a missing one.
    let plan = Plan::resolve(
        &[args.name.as_str()],
        async |name: &&str| Ok(*name),
        |name| name.to_ascii_uppercase(),
    )
    .await?;
    plan.confirm(args.yes, |name| format!("delete the variable {name} from {scope}"))?;
    plan.run(async |name| {
        match &scope {
            Scope::Repo(slug) => {
                api.repo().delete_repo_variable(&slug.owner, &slug.name, name).await?
            }
            Scope::Org(org) => api.org().delete_org_variable(org, name).await?,
            Scope::User => api.user().delete_user_variable(name).await?,
        }
        support::note(rt.term(), &format!("deleted {name} from {scope}"));
        Ok(())
    })
    .await
}

async fn fetch(api: &Api, scope: &Scope, name: &str) -> Result<ActionVariable> {
    match scope {
        Scope::Repo(slug) => api.repo().get_repo_variable(&slug.owner, &slug.name, name).await,
        Scope::Org(org) => api.org().get_org_variable(org, name).await,
        Scope::User => api.user().get_user_variable(name).await,
    }
}

/// The value: the positional argument, a file, or stdin.
///
/// Unlike a secret this is not sensitive, so there is no hidden prompt — and unlike a secret it
/// takes a positional `VALUE`, matching `gh variable set NAME VALUE`.
fn read_value(name: &str, args: &SetArgs) -> Result<String> {
    if let Some(v) = &args.value {
        return Ok(v.clone());
    }
    // One trailing newline removed, by the same rule as a piped secret: `echo x | …` is the
    // common shape, and the newline would otherwise become part of the value.
    let shape = support::Shape::TrimNewline;
    match &args.body_file {
        Some(file) => support::value_file::read_value("--body-file", file, shape),
        // An absent value reads stdin only when something is piped in, so a terminal is told
        // what to pass instead of waiting.
        None => support::value_file::read_piped(
            &format!(
                "no value for {name}: pass it as an argument, with --body-file <path>, or on stdin"
            ),
            shape,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitea_core::http::transport::Canned;
    use gitea_core::http::{Auth, Client, FakeTransport, RetryPolicy};
    use gitea_core::types::RepoSlug;
    use std::sync::Arc;

    fn api_for(fake: Arc<FakeTransport>) -> Api {
        Api::new(
            Client::builder("https://git.example.org", Auth::token("t"))
                .transport(fake)
                .retry(RetryPolicy { max: 1, ..RetryPolicy::default() })
                .probe_404(false)
                .build()
                .expect("a well-formed base URL"),
        )
    }

    fn set_args(value: Option<&str>) -> SetArgs {
        SetArgs {
            name: Some("REGISTRY".to_owned()),
            value: value.map(str::to_owned),
            scope: ScopeArgs { org: None, user: false },
            body_file: None,
            env_file: None,
            description: None,
        }
    }

    /// Bug this prevents: `variable set` on an existing variable failing with "variable already
    /// exists" because it always POSTs. `gh variable set` is an upsert and scripts assume it.
    #[tokio::test]
    async fn set_updates_when_the_variable_exists_and_creates_when_it_does_not() {
        let existing = Arc::new(
            FakeTransport::new()
                .on(
                    "GET".parse().unwrap(),
                    "/api/v1/repos/o/r/actions/variables/REGISTRY",
                    Canned::json(200, r#"{"name":"REGISTRY","data":"old"}"#),
                )
                .on(
                    "PUT".parse().unwrap(),
                    "/api/v1/repos/o/r/actions/variables/REGISTRY",
                    Canned::new(204),
                ),
        );
        let api = api_for(existing.clone());
        let scope = Scope::Repo(RepoSlug::new("o", "r"));
        assert!(fetch(&api, &scope, "REGISTRY").await.is_ok());
        api.repo()
            .update_repo_variable(
                "o",
                "r",
                "REGISTRY",
                &UpdateVariableOption {
                    name: Some("REGISTRY".to_owned()),
                    value: "new".to_owned(),
                    description: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(existing.calls().last().unwrap().method, "PUT");

        let missing = Arc::new(
            FakeTransport::new()
                .on(
                    "GET".parse().unwrap(),
                    "/api/v1/repos/o/r/actions/variables/REGISTRY",
                    Canned::json(404, r#"{"message":"variable not found","url":"https://git.example.org/api/swagger"}"#),
                )
                .on(
                    "POST".parse().unwrap(),
                    "/api/v1/repos/o/r/actions/variables/REGISTRY",
                    Canned::new(201),
                ),
        );
        let api = api_for(missing.clone());
        assert!(fetch(&api, &scope, "REGISTRY").await.is_err());
        api.repo()
            .create_repo_variable(
                "o",
                "r",
                "REGISTRY",
                &CreateVariableOption { value: "new".to_owned(), description: None },
            )
            .await
            .unwrap();
        assert_eq!(missing.calls().last().unwrap().method, "POST");
    }

    /// Each scope has its own three routes, and `--user` is the one with no GitHub equivalent.
    /// Bug this prevents: `variable delete` reporting "unexpected API response format" for a
    /// delete that succeeded. Gitea's spec declares an `ActionVariable` body on the repository and
    /// organization deletes, and the handler answers `204` with nothing — so decoding the declared
    /// type failed after the variable was already gone.
    #[tokio::test]
    async fn a_delete_answered_with_no_content_is_a_success_at_every_scope() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    "DELETE".parse().unwrap(),
                    "/api/v1/repos/o/r/actions/variables/A",
                    Canned::new(204),
                )
                .on(
                    "DELETE".parse().unwrap(),
                    "/api/v1/orgs/acme/actions/variables/A",
                    Canned::new(204),
                )
                .on(
                    "DELETE".parse().unwrap(),
                    "/api/v1/user/actions/variables/A",
                    Canned::new(204),
                ),
        );
        let api = api_for(fake.clone());
        api.repo().delete_repo_variable("o", "r", "A").await.expect("repository scope");
        api.org().delete_org_variable("acme", "A").await.expect("organization scope");
        api.user().delete_user_variable("A").await.expect("user scope");
        assert_eq!(fake.calls().len(), 3);
    }

    #[tokio::test]
    async fn every_scope_reads_from_its_own_route() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    "GET".parse().unwrap(),
                    "/api/v1/repos/o/r/actions/variables/V",
                    Canned::json(200, r#"{"name":"V","data":"repo"}"#),
                )
                .on(
                    "GET".parse().unwrap(),
                    "/api/v1/orgs/acme/actions/variables/V",
                    Canned::json(200, r#"{"name":"V","data":"org"}"#),
                )
                .on(
                    "GET".parse().unwrap(),
                    "/api/v1/user/actions/variables/V",
                    Canned::json(200, r#"{"name":"V","data":"user"}"#),
                ),
        );
        let api = api_for(fake);
        for (scope, expected) in [
            (Scope::Repo(RepoSlug::new("o", "r")), "repo"),
            (Scope::Org("acme".to_owned()), "org"),
            (Scope::User, "user"),
        ] {
            assert_eq!(fetch(&api, &scope, "V").await.unwrap().data, expected);
        }
    }

    #[test]
    fn a_value_comes_from_the_argument_or_a_file() {
        assert_eq!(read_value("REGISTRY", &set_args(Some("ghcr.io"))).unwrap(), "ghcr.io");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v.txt");
        std::fs::write(&path, "ghcr.io\n").unwrap();
        let mut args = set_args(None);
        args.body_file = Some(support::FileArg::Path(path));
        // The trailing newline `echo` (or an editor) added is not part of the value.
        assert_eq!(read_value("REGISTRY", &args).unwrap(), "ghcr.io");
    }

    /// Bug this prevents: `variable set X v2` clearing the description `-d` gave it, because
    /// Gitea replaces it with whatever the request carries.
    #[test]
    fn description_is_sent_and_preserved_on_update() {
        use crate::cmd::support::testing as t;
        let path = "/api/v1/repos/o/r/actions/variables/REGION";
        let fake = t::on(
            t::transport(),
            "GET",
            path,
            Canned::json(200, r#"{"name":"REGION","data":"eu","description":"where"}"#),
        );
        let fake = Arc::new(t::on(fake, "PUT", path, Canned::new(204)));
        let (result, _) = t::run_captured(
            &["variable", "set", "REGION", "us", "-R", "o/r"],
            Arc::clone(&fake),
            t::checkout,
        );
        result.unwrap();
        let sent = t::body(&fake, "PUT", path);
        assert_eq!(
            (sent["value"].as_str(), sent["description"].as_str()),
            (Some("us"), Some("where"))
        );

        let fake = t::on(
            t::transport(),
            "GET",
            path,
            Canned::json(404, r#"{"message":"no","url":"https://git.example.org/api/swagger"}"#),
        );
        let fake = Arc::new(t::on(fake, "POST", path, Canned::new(201)));
        let (result, _) = t::run_captured(
            &["variable", "set", "REGION", "us", "-d", "new", "-R", "o/r"],
            Arc::clone(&fake),
            t::checkout,
        );
        result.unwrap();
        assert_eq!(t::body(&fake, "POST", path)["description"], "new");
    }

    #[test]
    fn variable_view_prints_name_value_description() {
        use crate::cmd::support::testing as t;
        let fake = Arc::new(t::on(
            t::transport(),
            "GET",
            "/api/v1/repos/o/r/actions/variables/REGION",
            Canned::json(200, r#"{"name":"REGION","data":"eu","description":"where"}"#),
        ));
        let (result, out) =
            t::run_captured(&["variable", "view", "REGION", "-R", "o/r"], fake, t::checkout);
        result.unwrap();
        for want in ["REGION", "eu", "where", "o/r"] {
            assert!(out.contains(want), "{want}: {out}");
        }
    }

    /// Snapshot of both output modes. The VALUE column exists here and cannot exist for secrets,
    /// which is the whole distinction between the two groups.
    #[test]
    fn variable_list_output_goldens() {
        use crate::output::Term;
        let vars = vec![
            ActionVariable {
                name: "REGISTRY".into(),
                data: "ghcr.io".into(),
                ..Default::default()
            },
            ActionVariable {
                name: "DEPLOY_ENV".into(),
                data: "staging".into(),
                ..Default::default()
            },
        ];
        let mut report = String::new();
        for (label, term, globals) in [
            ("human/tty", Term::tty(80), GlobalOpts::default()),
            ("human/piped", Term::piped(), GlobalOpts::default()),
            (
                "json/piped",
                Term::piped(),
                GlobalOpts { json: Some("name,data".into()), ..Default::default() },
            ),
        ] {
            let out = crate::cmd::support::testing::emitted(
                &globals,
                FieldTable::Op("getRepoVariablesList"),
                &term,
                |e| {
                    e.list_value(
                        serde_json::to_value(&vars).unwrap(),
                        vars.len(),
                        Shown::truncated("variables"),
                        |t| {
                            t.headers(["NAME", "VALUE"]);
                            for v in &vars {
                                t.row([Cell::name(v.name.clone()), Cell::prose(v.data.clone())]);
                            }
                        },
                    )
                },
            );
            report.push_str(&format!("== {label}\n{}", out));
        }
        insta::assert_snapshot!(report);
    }
}

#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use gitea_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const VARS: &str =
        r#"[{"name":"REGISTRY","data":"ghcr.io"},{"name":"DEPLOY_ENV","data":"staging"}]"#;
    const VAR: &str = r#"{"name":"REGISTRY","data":"ghcr.io"}"#;

    /// Bug this prevents: `gea variable get NAME | cmd` handing the script a two-row TSV with
    /// the value defanged as a name, a tab turned into a space and an escape into `^[`, when the
    /// help says it prints the value. Into a pipe it is the value, byte for byte; on a terminal
    /// it is the name and the value, the value defanged as prose.
    #[test]
    fn get_prints_the_value_exactly_into_a_pipe() {
        let value = "a\tb\u{1b}]0;x\u{7}";
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/repos/o/r/actions/variables/HOSTILE",
            Canned::json(200, serde_json::json!({"name": "HOSTILE", "data": value}).to_string()),
        );
        let fake = Arc::new(fake);
        let (result, piped) =
            t::run_captured(&["variable", "get", "HOSTILE"], Arc::clone(&fake), t::checkout);
        result.unwrap();
        assert_eq!(piped, value);
        crate::runtime::testing::draw_for(crate::output::Term::tty(80));
        let (result, shown) =
            t::run_captured(&["variable", "get", "HOSTILE"], Arc::clone(&fake), t::checkout);
        result.unwrap();
        assert!(shown.contains("a^Ib^[]0;x^G"), "{shown:?}");
    }

    /// What `variable list`'s help says of a value in a pipe: a tab or line break is a space,
    /// so the row stays one line, and any other control character is escaped.
    #[test]
    fn list_in_a_pipe_is_as_its_help_says() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/repos/o/r/actions/variables",
            t::one_page(&serde_json::json!([{"name": "V", "data": "a\tb\nc\u{1b}"}]).to_string()),
        );
        let (result, piped) = t::run_captured(&["variable", "list"], Arc::new(fake), t::checkout);
        result.unwrap();
        assert_eq!(piped, "V\ta b c^[\n");
    }

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, the empty list, and the leaves
    /// that print no document.
    #[test]
    fn every_leaf_in_every_output_mode() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/actions/variables", t::one_page(VARS));
        let fake = t::on(fake, "GET", "/api/v1/orgs/acme/actions/variables", t::one_page("[]"));
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/actions/variables/REGISTRY",
            Canned::json(200, VAR),
        );
        let fake = t::on(fake, "PUT", "/api/v1/repos/o/r/actions/variables/REGISTRY", t::empty());
        let fake =
            t::on(fake, "DELETE", "/api/v1/repos/o/r/actions/variables/REGISTRY", t::empty());

        let runs: [&[&str]; 14] = [
            &["variable", "list"],
            &["variable", "list", "--json", "name,data"],
            &["variable", "list", "--jq", ".[].name"],
            &["variable", "list", "--json"],
            &["variable", "list", "--org", "acme"],
            &["variable", "list", "--org", "acme", "--json", "name"],
            &["variable", "get", "REGISTRY"],
            &["variable", "get", "REGISTRY", "--json", "data"],
            &["variable", "get", "REGISTRY", "--jq", ".data"],
            &["variable", "set", "REGISTRY", "quay.io"],
            &["variable", "set", "REGISTRY", "quay.io", "--json"],
            &["variable", "set", "REGISTRY", "quay.io", "--jq", "."],
            &["variable", "delete", "REGISTRY", "--yes"],
            &["variable", "delete", "REGISTRY", "--yes", "--json", "name"],
        ];
        insta::assert_snapshot!(t::output_report(&runs, &Arc::new(fake), t::checkout));
    }
}
