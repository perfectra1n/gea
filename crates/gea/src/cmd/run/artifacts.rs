//! `gea run artifacts`.

use gitea_client::Api;
use gitea_core::error::Result;
use gitea_core::http::{Request, encode};
use gitea_core::types::RepoSlug;
use gitea_core::types::ids::RunId;
use gitea_model::{ActionArtifact, ActionArtifactsResponse};

use super::run_ref::{Fallback, resolve_run};
use super::*;
use crate::cmd::support;
use crate::cmd::support::render::{Blank, YesNo};
use crate::cmd::support::size;
use crate::cmd::support::{Emit, Scan, Scanned, Shown, Window};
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
    let window = Window::new(None, globals);
    let of = match &args.run {
        Some(r) => Some(resolve_run(api, slug, r, Fallback::ToNumber).await?.id),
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
                    a.id.to_string(),
                    defang_line(&a.name),
                    size::human(a.size_in_bytes),
                    a.workflow_run.as_ref().map(|r| r.id.to_string()).unwrap_or_default(),
                    support::render::yes_no(a.expired, YesNo::YesBlank).to_owned(),
                    support::render::ago(a.created_at.as_ref(), Blank::Empty),
                ]);
            }
        },
    )
}

/// The artifacts of run `of` (or of the whole repository), named `name` when given, through
/// `window`.
///
/// Both routes page — Gitea reads `page` and `limit` on them (`utils.GetListOptions`, 30 by
/// default) — though the specification declares neither parameter, so the generated operations
/// cannot send them and a run with more than one page of artifacts would lose the rest. The
/// request is built here, with the scope the generated ones carry, and walked by
/// [`support::scan`] until `total_count`.
pub(super) async fn list_artifacts(
    api: &Api,
    slug: &RepoSlug,
    of: Option<RunId>,
    name: Option<&str>,
    window: Window,
) -> Result<Scanned<ActionArtifact>> {
    let base = format!("/repos/{}/{}/actions", encode::seg(&slug.owner), encode::seg(&slug.name));
    let path = match of {
        Some(run) => format!("{base}/runs/{}/artifacts", int(run.get())?),
        None => format!("{base}/artifacts"),
    };
    support::scan(
        window,
        usize::MAX,
        |_| Scan::Keep,
        async |page, size| {
            let mut req = Request::get(path.clone())
                .scope("read:repository")
                .query("page", page)
                .query("limit", size);
            if let Some(name) = name {
                req = req.query("name", name.to_owned());
            }
            let got: ActionArtifactsResponse = api.client().json(req).await?;
            Ok((got.artifacts, Some(got.total_count)))
        },
    )
    .await
}
