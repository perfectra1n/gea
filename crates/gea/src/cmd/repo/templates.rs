//! `gea repo license|gitignore|label-set list|view` — the templates `repo create` can seed a
//! repository from.
//!
//! `repo create --license MIT --gitignore Rust --label-set Default` names templates the
//! instance ships, and before these commands the only way to learn their names was
//! `gea raw misc list-license-templates`. They live under `repo` because that is where the
//! names are consumed, and none of them needs a repository: they read the instance's own
//! catalogue, so they work outside a checkout.
//!
//! The list routes are not paged: each answers the whole catalogue in one response. `-L`,
//! `--limit` and `--page` narrow that in memory through the same [`support::Window`] every other
//! list uses, and the banner's total is the catalogue's size, which is known exactly.

use clap::{Args as ClapArgs, Subcommand};
use gitea_client::fields as f;
use gitea_core::Result;
use gitea_core::error::Resource;
use gitea_model::LabelTemplate;
use serde::Serialize;

use crate::cmd::support::render::{self, YesNo};
use crate::cmd::support::{self, Emit, FieldTable, Shown};
use crate::global::GlobalOpts;
use crate::output::table::Cell;
use crate::output::table::defang_line;
use crate::output::{FieldKind, FieldSpec, Term};
use crate::runtime::Runtime;

#[derive(Debug, Subcommand)]
pub enum LicenseCmd {
    /// List the licences the instance offers
    #[command(long_about = "\
List the licence templates the instance offers, by key and name.

The key is what `gea repo create --license` takes.

  gea repo license list
  gea repo license list --json key | jq -r '.[].key'")]
    List(ListArgs),
    /// Print a licence's text
    #[command(long_about = "\
Print a licence's text, verbatim, so it can be redirected into a file.

  gea repo license view MIT > LICENSE
  gea repo license view Apache-2.0 --json name,url")]
    View(KeyArgs),
}

#[derive(Debug, Subcommand)]
pub enum GitignoreCmd {
    /// List the .gitignore templates the instance offers
    #[command(long_about = "\
List the .gitignore templates the instance offers.

The name is what `gea repo create --gitignore` takes.

  gea repo gitignore list
  gea repo gitignore list -L 500 | grep -i rust")]
    List(ListArgs),
    /// Print a .gitignore template
    #[command(long_about = "\
Print a .gitignore template, verbatim, so it can be redirected into a file.

  gea repo gitignore view Rust >> .gitignore")]
    View(NameArgs),
}

#[derive(Debug, Subcommand)]
pub enum LabelSetCmd {
    /// List the label sets the instance offers
    #[command(long_about = "\
List the label sets the instance offers.

The name is what `gea repo create --label-set` takes.

  gea repo label-set list")]
    List(ListArgs),
    /// Show the labels a label set holds
    #[command(long_about = "\
Show the labels a label set holds: name, colour, whether it is exclusive, and its description.

  gea repo label-set view Default
  gea repo label-set view Advanced --json name,color")]
    View(NameArgs),
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    /// Maximum number of entries. The long form is the global `--limit`
    #[arg(short = 'L', value_name = "N")]
    pub limit: Option<usize>,
}

#[derive(Debug, ClapArgs)]
pub struct KeyArgs {
    /// The licence key, as `gea repo license list` prints it (`MIT`, `Apache-2.0`)
    #[arg(value_name = "KEY")]
    pub key: String,
}

#[derive(Debug, ClapArgs)]
pub struct NameArgs {
    /// The template's name, as `list` prints it
    #[arg(value_name = "NAME")]
    pub name: String,
}

/// One `{"name": …}` object per entry: the gitignore and label-set routes answer bare strings,
/// and `--json`/`--csv` need named fields.
pub(crate) const NAME_FIELDS: &[FieldSpec] =
    &[FieldSpec { name: "name", kind: FieldKind::Str, doc: "the template's name" }];

/// An entry of a catalogue the API answers as bare strings.
#[derive(Debug, Serialize)]
struct Named {
    name: String,
}

impl LicenseCmd {
    pub(crate) fn fields(&self) -> FieldTable {
        match self {
            Self::List(_) => FieldTable::Model(f::FIELDS_LICENSES_TEMPLATE_LIST_ENTRY),
            Self::View(_) => FieldTable::Model(f::FIELDS_LICENSE_TEMPLATE_INFO),
        }
    }
}

impl GitignoreCmd {
    pub(crate) fn fields(&self) -> FieldTable {
        match self {
            Self::List(_) => FieldTable::Local(NAME_FIELDS),
            Self::View(_) => FieldTable::Model(f::FIELDS_GITIGNORE_TEMPLATE_INFO),
        }
    }
}

impl LabelSetCmd {
    pub(crate) fn fields(&self) -> FieldTable {
        match self {
            Self::List(_) => FieldTable::Local(NAME_FIELDS),
            Self::View(_) => FieldTable::Model(f::FIELDS_LABEL_TEMPLATE),
        }
    }
}

/// The kinds of template, for the not-found error and the hint that names the list command.
#[derive(Debug, Clone, Copy)]
enum Kind {
    License,
    Gitignore,
    LabelSet,
}

impl Kind {
    fn resource(self) -> Resource {
        Resource::Other(match self {
            Self::License => "licence template",
            Self::Gitignore => "gitignore template",
            Self::LabelSet => "label set",
        })
    }

    /// The command that lists the names this kind takes, on `host`, the instance the command ran
    /// against.
    fn list_command(self, host: &str) -> String {
        let words = match self {
            Self::License => "repo license list",
            Self::Gitignore => "repo gitignore list",
            Self::LabelSet => "repo label-set list",
        };
        gitea_core::error::render::command(words, Some(host), None)
    }

    /// A 404 for the name the user typed, pointing at the list that holds the right names.
    fn missing(self, rt: &Runtime, err: gitea_core::Error, name: &str) -> gitea_core::Error {
        if !err.is_not_found() {
            return err;
        }
        err.retarget_not_found(self.resource(), name, None)
            .with_hint(format!("list them with `{}`", self.list_command(&rt.host().to_string())))
    }
}

pub(crate) async fn run_license(
    rt: &Runtime,
    globals: &GlobalOpts,
    cmd: &LicenseCmd,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    match cmd {
        LicenseCmd::List(a) => {
            let all = api.misc().list_license_templates().await?;
            let (items, shown) = windowed(all, a.limit, globals, "licences");
            emit.list(&items, shown, |t| {
                t.headers(["KEY", "NAME"]);
                for l in &items {
                    t.row([Cell::name(l.key.clone()), Cell::name(l.name.clone())]);
                }
            })
        }
        LicenseCmd::View(a) => {
            let info = api
                .misc()
                .get_license_template_info(&a.key)
                .await
                .map_err(|e| Kind::License.missing(rt, e, &a.key))?;
            // The file itself, as `text` writes it: exact into a pipe or `--output`'s file,
            // made inert on a terminal.
            if emit.machine() { emit.json(&info) } else { emit.text(&info.body) }
        }
    }
}

pub(crate) async fn run_gitignore(
    rt: &Runtime,
    globals: &GlobalOpts,
    cmd: &GitignoreCmd,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    match cmd {
        GitignoreCmd::List(a) => {
            names(emit, globals, api.misc().list_gitignores_templates().await?, a, "templates")
        }
        GitignoreCmd::View(a) => {
            let info = api
                .misc()
                .get_gitignore_template_info(&a.name)
                .await
                .map_err(|e| Kind::Gitignore.missing(rt, e, &a.name))?;
            // The file itself, as `text` writes it: exact into a pipe or `--output`'s file,
            // made inert on a terminal.
            if emit.machine() { emit.json(&info) } else { emit.text(&info.source) }
        }
    }
}

pub(crate) async fn run_label_set(
    rt: &Runtime,
    globals: &GlobalOpts,
    cmd: &LabelSetCmd,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    match cmd {
        LabelSetCmd::List(a) => {
            names(emit, globals, api.misc().list_label_templates().await?, a, "label sets")
        }
        LabelSetCmd::View(a) => {
            let labels = api
                .misc()
                .get_label_template_info(&a.name)
                .await
                .map_err(|e| Kind::LabelSet.missing(rt, e, &a.name))?;
            let shown = Shown::counted("labels")
                .when_empty(format!("label set {} is empty", defang_line(&a.name)));
            let term = *emit.term();
            emit.list(&labels, shown, |t| label_rows(t, &term, &labels))
        }
    }
}

/// A catalogue of bare names, as `{"name": …}` rows under `--json` and a NAME column otherwise.
fn names(
    emit: &mut Emit,
    globals: &GlobalOpts,
    all: Vec<String>,
    a: &ListArgs,
    noun: &'static str,
) -> Result<()> {
    let all: Vec<Named> = all.into_iter().map(|name| Named { name }).collect();
    let (items, shown) = windowed(all, a.limit, globals, noun);
    emit.list(&items, shown, |t| {
        t.headers(["NAME"]);
        for n in &items {
            t.row([Cell::name(n.name.clone())]);
        }
    })
}

/// The whole catalogue narrowed by the window, with a banner whose total is its real size: these
/// routes are not paged, so the total is known without asking.
fn windowed<T>(
    mut all: Vec<T>,
    limit: Option<usize>,
    globals: &GlobalOpts,
    noun: &'static str,
) -> (Vec<T>, Shown<'static>) {
    let window = support::Window::new(limit, globals);
    let total = u64::try_from(all.len()).ok();
    window.apply_vec(&mut all);
    let shown = Shown::counted(noun)
        .total(total)
        .when_empty(window.empty_note(total, format!("no {noun}")));
    (all, shown)
}

fn label_rows(t: &mut crate::output::Table, term: &Term, labels: &[LabelTemplate]) {
    t.headers(["NAME", "COLOR", "EXCLUSIVE", "DESCRIPTION"]);
    for l in labels {
        t.row([
            Cell::drawn(render::chip(term, &l.name, &l.color)),
            Cell::name(l.color.clone()),
            Cell::name(render::yes_no(l.exclusive, YesNo::YesBlank)),
            Cell::prose(l.description.clone()),
        ]);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gitea_core::context::git::FakeGit;
    use gitea_core::http::FakeTransport;
    use gitea_core::http::transport::Canned;

    use super::*;
    use crate::cmd::support::testing as t;

    const LICENSES: &str = r#"[{"key":"MIT","name":"MIT License","url":"https://forge.test/api/v1/licenses/MIT"},{"key":"Apache-2.0","name":"Apache License 2.0","url":"u"},{"key":"0BSD","name":"BSD Zero Clause License","url":"u"}]"#;
    const MIT: &str = r#"{"key":"MIT","name":"MIT License","url":"u","implementation":"","body":"MIT License\n\nPermission is hereby granted, free of charge…\n"}"#;
    const DEFAULT_SET: &str = r##"[{"name":"Kind/Bug","color":"ee0701","exclusive":true,"description":"Something is not working"},{"name":"Priority/Low","color":"#00ff00","exclusive":false,"description":""}]"##;

    fn fake() -> Arc<FakeTransport> {
        let fake = t::on(t::transport(), "GET", "/api/v1/licenses", Canned::json(200, LICENSES));
        let fake = t::on(fake, "GET", "/api/v1/licenses/MIT", Canned::json(200, MIT));
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/licenses/nope",
            Canned::json(
                404,
                r#"{"message":"license not found","url":"https://git.example.org/api/swagger"}"#,
            ),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/gitignore/templates",
            Canned::json(200, r#"["Go","Rust"]"#),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/gitignore/templates/Rust",
            Canned::json(200, r#"{"name":"Rust","source":"/target\n"}"#),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/label/templates",
            Canned::json(200, r#"["Advanced","Default"]"#),
        );
        let fake =
            t::on(fake, "GET", "/api/v1/label/templates/Default", Canned::json(200, DEFAULT_SET));
        Arc::new(fake)
    }

    fn run(argv: &[&str]) -> (gitea_core::Result<()>, String) {
        t::run_captured(argv, fake(), FakeGit::not_a_repo)
    }

    /// The catalogue arrives whole; `-L` and `--page` slice it, and the banner's total is its
    /// real size.
    #[test]
    fn license_list_is_windowed_and_counted() {
        let (r, out) = run(&["repo", "license", "list", "-L", "2"]);
        r.unwrap();
        assert_eq!(out, "MIT\tMIT License\nApache-2.0\tApache License 2.0\n");
        let (r, out) = run(&["repo", "license", "list", "-L", "2", "--page", "2"]);
        r.unwrap();
        assert_eq!(out, "0BSD\tBSD Zero Clause License\n");

        let g = GlobalOpts::default();
        let (items, shown) = windowed(vec![1, 2, 3], Some(2), &g, "licences");
        let shown_on_tty = t::listed(&Term::tty(80), &items, shown, |t| {
            for i in &items {
                t.row([Cell::name(i.to_string())]);
            }
        });
        assert!(shown_on_tty.contains("Showing 2 of 3 licences"), "{shown_on_tty}");
    }

    /// `gea repo license view MIT > LICENSE` writes the licence and nothing else.
    #[test]
    fn license_view_prints_the_body_verbatim() {
        let (r, out) = run(&["repo", "license", "view", "MIT"]);
        r.unwrap();
        assert_eq!(out, "MIT License\n\nPermission is hereby granted, free of charge…\n");
    }

    #[test]
    fn gitignore_list_json_names_each_entry() {
        let (r, out) = run(&["repo", "gitignore", "list", "--json", "name"]);
        r.unwrap();
        assert_eq!(out.trim(), r#"[{"name":"Go"},{"name":"Rust"}]"#);
    }

    #[test]
    fn gitignore_view_prints_the_source() {
        let (r, out) = run(&["repo", "gitignore", "view", "Rust"]);
        r.unwrap();
        assert_eq!(out, "/target\n");
    }

    #[test]
    fn label_set_view_renders_chips() {
        let mut term = Term::tty(100);
        term.color = true;
        let labels: Vec<LabelTemplate> = serde_json::from_str(DEFAULT_SET).unwrap();
        let mut table = crate::output::Table::new(&term);
        label_rows(&mut table, &term, &labels);
        let shown = table.render_to_string();
        assert!(shown.contains("\u{1b}[38;2;238;7;1mKind/Bug"), "{shown:?}");
        assert!(shown.contains("yes"), "{shown}");

        let (r, out) = run(&["repo", "label-set", "view", "Default"]);
        r.unwrap();
        insta::assert_snapshot!(out, @r"
        Kind/Bug	ee0701	yes	Something is not working
        Priority/Low	#00ff00		
        ");
    }

    /// None of these reads a repository, so a directory that is not a checkout is no obstacle.
    #[test]
    fn templates_need_no_checkout() {
        for argv in [
            &["repo", "license", "list"][..],
            &["repo", "gitignore", "list"],
            &["repo", "label-set", "list"],
            &["repo", "label-set", "view", "Default", "--json", "name"],
        ] {
            let (r, out) = run(argv);
            r.unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            assert!(!out.is_empty(), "{argv:?}");
        }
    }

    #[test]
    fn an_unknown_licence_names_the_list_command() {
        let (r, _) = run(&["repo", "license", "view", "nope"]);
        let err = r.unwrap_err();
        assert_eq!(err.exit_code(), 5, "{err}");
        let text = format!("{err:?} {err}");
        assert!(text.contains("nope"), "{text}");
        // On the instance it ran against, as every printed command is.
        assert!(text.contains("gea repo license list --host "), "{text}");
    }
}
