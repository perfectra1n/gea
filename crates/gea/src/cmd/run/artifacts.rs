//! `gea run artifacts`.

use gitea_client::{Api, query};
use gitea_core::error::Result;

use super::run_ref::{Fallback, resolve_run};
use super::*;
use crate::cmd::support;
use crate::cmd::support::render::{Blank, YesNo};
use crate::cmd::support::size;
use crate::cmd::support::{Emit, Shown};
use crate::global::GlobalOpts;
use crate::output::table::defang_line;
use crate::runtime::Runtime;

pub(super) async fn artifacts(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &ArtifactsArgs,
) -> Result<()> {
    let slug = slug(rt, globals)?;
    let limit = support::Window::new(None, globals).cap();
    let mut items: Vec<gitea_model::ActionArtifact> = match &args.run {
        Some(r) => {
            let run = resolve_run(api, slug, r, Fallback::ToNumber).await?;
            let q = query::GetArtifactsOfRunQuery { name: args.name.clone() };
            api.run().artifacts(&slug.owner, &slug.name, int(run.id.get())?, &q).await?.artifacts
        }
        None => {
            let q = query::GetArtifactsQuery { name: args.name.clone() };
            api.artifact().list(&slug.owner, &slug.name, &q).await?.artifacts
        }
    };
    items.truncate(limit);

    emit.list_value(support::to_value(&items)?, items.len(), Shown::truncated("artifacts"), |t| {
        t.headers(["ID", "NAME", "SIZE", "RUN", "EXPIRED", "AGE"]);
        for a in &items {
            t.row([
                a.id.to_string(),
                defang_line(&a.name),
                size::human(a.size_in_bytes),
                a.workflow_run.as_ref().map(|r| r.id.to_string()).unwrap_or_default(),
                support::render::yes_no(a.expired, YesNo::YesBlank).to_owned(),
                support::render::ago(a.created_at.as_ref(), Blank::Empty),
            ]);
        }
    })
}
