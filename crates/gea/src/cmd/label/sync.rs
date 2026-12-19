//! Make a scope's labels match a list: what `label clone` and `label import` both do, so the two
//! cannot drift apart. `label create` makes its label through [`create`] too.

use gitea_core::error::Result;
use gitea_model::Label;
use serde::Serialize;

use super::file::{LabelSpec, check_unique};
use crate::cmd::issue::shared::{self, Cx, LabelPatch};
use crate::cmd::support::resolve::{self, LabelScope};

/// What to do with a wanted label whose name the scope already has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnExisting {
    /// Leave it alone: a label in use carries meaning a file or another repository should not
    /// silently replace.
    Skip,
    /// Change it (`--update-existing`), in these fields.
    Update(Fields),
}

/// Which fields an update sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fields {
    /// Those the wanted label sets ([`LabelSpec`]'s `Some`s): `label import`, whose row may
    /// leave the description or the flags out.
    Set,
    /// Colour, description and `exclusive`, never the archived state: `label clone`, which
    /// copies what a label means onto one of the same name and leaves whether it is in use to
    /// the repository that has it.
    Copied,
}

/// What [`sync`] did.
#[derive(Debug, Default, Serialize)]
pub struct SyncReport {
    pub created: Vec<Label>,
    pub updated: Vec<Label>,
    /// Names left alone because they exist.
    pub skipped: Vec<String>,
}

impl SyncReport {
    /// The labels written, created first: the command's machine output.
    pub fn touched(&self) -> Vec<&Label> {
        self.created.iter().chain(&self.updated).collect()
    }
}

/// Create what `scope` lacks, and update or skip what it has, comparing names without regard to
/// case, as every command here does. Two wanted labels of one name are refused before anything
/// is written. Labels are written in `wanted`'s order; the first failure stops the run.
pub async fn sync(
    cx: &Cx,
    scope: &LabelScope,
    wanted: &[LabelSpec],
    on_existing: OnExisting,
) -> Result<SyncReport> {
    check_unique(wanted.iter().map(|s| (s.name.as_str(), s.name.clone())), "the list to copy")?;
    let existing = resolve::labels(&cx.api, scope).await?;
    let mut report = SyncReport::default();
    for spec in wanted {
        let hit = existing.iter().find(|l| l.name.eq_ignore_ascii_case(&spec.name));
        match (hit, on_existing) {
            (Some(_), OnExisting::Skip) => report.skipped.push(spec.name.clone()),
            (Some(target), OnExisting::Update(fields)) => {
                report.updated.push(update(cx, scope, target, spec, fields).await?);
            }
            (None, _) => report.created.push(create(cx, scope, spec).await?),
        }
    }
    Ok(report)
}

/// Create one label. A field the spec leaves unset is not sent, so Gitea's default applies.
pub async fn create(cx: &Cx, scope: &LabelScope, spec: &LabelSpec) -> Result<Label> {
    let body = gitea_model::CreateLabelOption {
        name: spec.name.clone(),
        color: spec.color.as_api().to_owned(),
        description: spec.description.clone(),
        exclusive: spec.exclusive,
        is_archived: spec.archived,
    };
    match scope {
        LabelScope::Repo(slug) => cx.api.issue().create_label(&slug.owner, &slug.name, &body).await,
        LabelScope::Org(org) => cx.api.org().create_label(org, &body).await,
    }
}

/// The sparse patch that gives a label `spec`'s `fields`. Its name is never sent, so a case-only
/// difference does not rename it.
fn patch(spec: &LabelSpec, fields: Fields) -> LabelPatch {
    LabelPatch {
        color: Some(spec.color.as_api().to_owned()),
        description: spec.description.clone(),
        exclusive: spec.exclusive,
        is_archived: match fields {
            Fields::Set => spec.archived,
            Fields::Copied => None,
        },
        ..LabelPatch::default()
    }
}

async fn update(
    cx: &Cx,
    scope: &LabelScope,
    target: &Label,
    spec: &LabelSpec,
    fields: Fields,
) -> Result<Label> {
    shared::patch_label(cx, scope, target.id, &patch(spec, fields)).await
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gitea_core::http::FakeTransport;
    use gitea_core::http::transport::Canned;
    use gitea_core::types::RepoSlug;

    use super::*;
    use crate::cmd::support::testing as t;
    use crate::global::GlobalOpts;
    use crate::output::Term;
    use crate::output::capture::Buffer;

    const PATH: &str = "/api/v1/repos/o/r/labels";

    fn cx(fake: Arc<FakeTransport>, buf: &Buffer) -> Cx {
        Cx::for_test(
            t::api(fake),
            Some(RepoSlug::new("o", "r")),
            Term::piped(),
            &GlobalOpts::default(),
            gitea_client::fields::FIELDS_LABEL,
            buf,
        )
    }

    fn forge() -> Arc<FakeTransport> {
        let fake = t::on(
            t::transport(),
            "GET",
            PATH,
            t::one_page(r#"[{"id":4,"name":"Bug","color":"000000","description":""}]"#),
        );
        let fake = t::on(fake, "POST", PATH, Canned::json(201, r#"{"id":5,"name":"docs"}"#));
        Arc::new(t::on(fake, "PATCH", &format!("{PATH}/4"), Canned::json(200, r#"{"id":4}"#)))
    }

    fn wanted() -> Vec<LabelSpec> {
        let file: super::super::file::LabelFile =
            "#e11d21 bug ;Broken ;exclusive\n#0075ca docs\n".parse().unwrap();
        file.specs().to_vec()
    }

    #[tokio::test]
    async fn existing_labels_are_skipped_unless_updating() {
        let (fake, buf) = (forge(), Buffer::default());
        let report = sync(
            &cx(fake.clone(), &buf),
            &LabelScope::Repo(RepoSlug::new("o", "r")),
            &wanted(),
            OnExisting::Skip,
        )
        .await
        .unwrap();
        assert_eq!(report.skipped, ["bug"]);
        assert_eq!(report.created.len(), 1);
        assert!(t::calls(&fake, "PATCH", &format!("{PATH}/4")).is_empty());
        assert_eq!(t::body(&fake, "POST", PATH)["name"], "docs");

        let (fake, buf) = (forge(), Buffer::default());
        let report = sync(
            &cx(fake.clone(), &buf),
            &LabelScope::Repo(RepoSlug::new("o", "r")),
            &wanted(),
            OnExisting::Update(Fields::Set),
        )
        .await
        .unwrap();
        assert_eq!((report.updated.len(), report.created.len()), (1, 1));
        assert_eq!(
            t::body(&fake, "PATCH", &format!("{PATH}/4")),
            serde_json::json!({"color": "#e11d21", "description": "Broken", "exclusive": true,
                "is_archived": false})
        );
    }

    /// Bug this prevents: `import --update-existing` of a bare `#rrggbb name` row clearing the
    /// label's description and flags.
    #[test]
    fn an_update_sends_only_what_the_row_sets() {
        let file: super::super::file::LabelFile = "#e11d21 bug\n".parse().unwrap();
        let sent = serde_json::to_value(patch(&file.specs()[0], Fields::Set)).unwrap();
        assert_eq!(sent, serde_json::json!({"color": "#e11d21"}));
    }

    /// `clone` sends what it always sent onto an existing label: never the archived state.
    #[test]
    fn a_clone_update_leaves_the_archived_state_alone() {
        let label: Label = serde_json::from_value(serde_json::json!({
            "id": 1, "name": "bug", "color": "e11d21", "description": "d",
            "exclusive": true, "is_archived": true
        }))
        .unwrap();
        let sent = serde_json::to_value(patch(&LabelSpec::from(&label), Fields::Copied)).unwrap();
        assert_eq!(
            sent,
            serde_json::json!({"color": "#e11d21", "description": "d", "exclusive": true})
        );
    }

    /// Two wanted labels that differ only in case are refused before any request.
    #[tokio::test]
    async fn a_name_twice_in_the_source_writes_nothing() {
        let (fake, buf) = (forge(), Buffer::default());
        let mut twice = wanted();
        twice.push(LabelSpec { name: "BUG".to_owned(), ..twice[0].clone() });
        let scope = LabelScope::Repo(RepoSlug::new("o", "r"));
        let e = sync(&cx(fake.clone(), &buf), &scope, &twice, OnExisting::Skip).await.unwrap_err();
        assert!(e.to_string().contains("names a label twice"), "{e}");
        assert_eq!(fake.call_count(), 0);
    }
}
