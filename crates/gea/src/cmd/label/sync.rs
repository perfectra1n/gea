//! Make a scope's labels match a list: what `label clone` and `label import` both do, so the two
//! cannot drift apart. `label create` makes its label through [`create`] too.

use gitea_core::error::Result;
use gitea_model::Label;
use serde::Serialize;

use super::file::LabelSpec;
use crate::cmd::issue::shared::{self, Cx, LabelPatch};
use crate::cmd::support::resolve::{self, LabelScope};

/// What to do with a wanted label whose name the scope already has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnExisting {
    /// Leave it alone: a label in use carries meaning a file or another repository should not
    /// silently replace.
    Skip,
    /// Set its colour, description and flags to the wanted ones (`--update-existing`).
    Update,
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
/// case (Gitea's own uniqueness rule). Labels are written in `wanted`'s order; the first failure
/// stops the run.
pub async fn sync(
    cx: &Cx,
    scope: &LabelScope,
    wanted: &[LabelSpec],
    on_existing: OnExisting,
) -> Result<SyncReport> {
    let existing = resolve::labels(&cx.api, scope).await?;
    let mut report = SyncReport::default();
    for spec in wanted {
        let hit = existing.iter().find(|l| l.name.eq_ignore_ascii_case(&spec.name));
        match (hit, on_existing) {
            (Some(_), OnExisting::Skip) => report.skipped.push(spec.name.clone()),
            (Some(target), OnExisting::Update) => {
                report.updated.push(update(cx, scope, target, spec).await?);
            }
            (None, _) => report.created.push(create(cx, scope, spec).await?),
        }
    }
    Ok(report)
}

/// Create one label.
pub async fn create(cx: &Cx, scope: &LabelScope, spec: &LabelSpec) -> Result<Label> {
    let body = gitea_model::CreateLabelOption {
        name: spec.name.clone(),
        color: spec.color.to_string(),
        description: Some(spec.description.clone()),
        exclusive: Some(spec.exclusive),
        is_archived: Some(spec.archived),
    };
    match scope {
        LabelScope::Repo(slug) => cx.api.issue().create_label(&slug.owner, &slug.name, &body).await,
        LabelScope::Org(org) => cx.api.org().create_label(org, &body).await,
    }
}

/// Give an existing label the wanted colour, description and flags. Its name is the one it has,
/// so a case-only difference does not rename it.
async fn update(cx: &Cx, scope: &LabelScope, target: &Label, spec: &LabelSpec) -> Result<Label> {
    let patch = LabelPatch {
        color: Some(spec.color.to_string()),
        description: Some(spec.description.clone()),
        exclusive: Some(spec.exclusive),
        is_archived: Some(spec.archived),
        ..LabelPatch::default()
    };
    shared::patch_label(cx, scope, target.id, &patch).await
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
            OnExisting::Update,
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
}
