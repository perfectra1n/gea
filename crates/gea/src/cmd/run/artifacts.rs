//! `gea run artifacts`.

use gitea_client::{Api, query};
use gitea_core::error::Result;
use gitea_core::http::{Request, encode};

use super::run_ref::{Fallback, resolve_run};
use super::runners::paged;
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
    let here = here(rt, globals)?;
    let slug = &here.slug;
    let (owner, name) = (encode::seg(&slug.owner)?, encode::seg(&slug.name)?);
    let route = match &args.run {
        Some(r) => {
            let run = resolve_run(api, here, r, Fallback::ToNumber).await?;
            let path = format!("/repos/{owner}/{name}/actions/runs/{}/artifacts", run.id.get());
            query::GetArtifactsOfRunQuery { name: args.name.clone() }
                .apply(Request::get(path).scope("read:repository"))
        }
        None => {
            let path = format!("/repos/{owner}/{name}/actions/artifacts");
            query::GetArtifactsQuery { name: args.name.clone() }
                .apply(Request::get(path).scope("read:repository"))
        }
    };
    let (items, _) = support::pages(globals, async |page, size| {
        let response: gitea_model::ActionArtifactsResponse =
            api.client().json(paged(route.clone(), page, size)).await?;
        Ok((response.artifacts, Some(response.total_count)))
    })
    .await?;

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
