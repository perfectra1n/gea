//! `gea run artifacts`.

use crate::output::table::Cell;
use gitea_client::{Api, query};
use gitea_core::error::Result;
use gitea_core::http::{Request, encode};
use gitea_core::types::RepoSlug;
use gitea_core::types::ids::RunId;
use gitea_model::{ActionArtifact, ActionArtifactsResponse};

use super::run_ref::{Fallback, resolve_run};
use super::runners::paged;
use super::*;
use crate::cmd::support;
use crate::cmd::support::render::{Blank, YesNo};
use crate::cmd::support::size;
use crate::cmd::support::{Emit, Scan, Scanned, Shown, Window};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

pub(super) async fn artifacts(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &ArtifactsArgs,
) -> Result<()> {
    let here = &here_for(rt, globals, args.run.as_ref())?;
    let slug = &here.slug;
    let window = Window::new(None, globals);
    let of = match &args.run {
        Some(r) => Some(resolve_run(api, here, r, Fallback::ToNumber).await?.id),
        None => None,
    };
    let found = list_artifacts(api, slug, of, args.name.as_deref(), window).await?;
    let items = &found.items;
    let total = found.total.and_then(|t| u64::try_from(t).ok());
    emit.list_value(
        support::to_value(items)?,
        items.len(),
        Shown::truncated("artifacts").total(total),
        |t| {
            t.headers(["ID", "NAME", "SIZE", "RUN", "EXPIRED", "AGE"]);
            for a in items {
                t.row([
                    Cell::name(a.id.to_string()),
                    Cell::name(a.name.clone()),
                    Cell::name(size::human(a.size_in_bytes)),
                    Cell::name(
                        a.workflow_run.as_ref().map(|r| r.id.to_string()).unwrap_or_default(),
                    ),
                    Cell::name(support::render::yes_no(a.expired, YesNo::YesBlank).to_owned()),
                    Cell::name(support::render::ago(a.created_at.as_ref(), Blank::Empty)),
                ]);
            }
        },
    )
}

/// The artifacts of run `of` (or of the whole repository), named `name` when given, through
/// `window`, walked page by page (see [`paged`]) until `total_count`.
pub(super) async fn list_artifacts(
    api: &Api,
    slug: &RepoSlug,
    of: Option<RunId>,
    name: Option<&str>,
    window: Window,
) -> Result<Scanned<ActionArtifact>> {
    let (owner, repo) = (encode::seg(&slug.owner)?, encode::seg(&slug.name)?);
    let name = name.map(str::to_owned);
    let route = match of {
        Some(run) => {
            let path = format!("/repos/{owner}/{repo}/actions/runs/{}/artifacts", run.get());
            query::GetArtifactsOfRunQuery { name }
                .apply(Request::get(path).scope("read:repository"))
        }
        None => {
            let path = format!("/repos/{owner}/{repo}/actions/artifacts");
            query::GetArtifactsQuery { name }.apply(Request::get(path).scope("read:repository"))
        }
    };
    support::scan(
        window,
        usize::MAX,
        |_| Scan::Keep,
        async |page, size| {
            let got: ActionArtifactsResponse =
                api.client().json(paged(route.clone(), page, size)).await?;
            Ok((got.artifacts, Some(got.total_count)))
        },
    )
    .await
}
