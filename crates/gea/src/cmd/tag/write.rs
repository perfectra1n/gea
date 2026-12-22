//! `gea tag create` and `gea tag delete`.

use clap::Args as ClapArgs;
use gitea_core::error::{ErrorKind, Resource, Result};
use gitea_model::CreateTagOption;

use super::read::tag_view;
use crate::args::{RefName, RevArg, YesArg};
use crate::cmd::support::targets::Plan;
use crate::cmd::support::{self, Emit, resolve, usage};
use crate::global::GlobalOpts;
use crate::output::table::defang_line;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Create a tag on the server: lightweight, or annotated with --message.

  gea tag create v1.2.0
  gea tag create v1.2.0 --target release/1.2 --message 'Release 1.2.0'
  gea tag create nightly --target f36d1a7")]
pub struct CreateArgs {
    /// The new tag's name
    #[arg(value_name = "TAG")]
    pub tag: RefName,

    /// Branch, tag or commit to tag (default: the default branch)
    #[arg(long, value_name = "REF")]
    pub target: Option<RevArg>,

    /// Make an annotated tag with this message. There is no `-m`: it means milestone in gea
    #[arg(long, value_name = "TEXT")]
    pub message: Option<String>,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Delete tags on the server. Every tag is checked before any is deleted.

A tag that a release uses cannot be deleted on its own; delete the release with its tag:
  gea release delete TAG --cleanup-tag

  gea tag delete v1.2.0-rc1
  gea tag delete v1.2.0-rc1 v1.2.0-rc2 --yes")]
pub struct DeleteArgs {
    /// The tags to delete
    #[arg(value_name = "TAG", required = true, num_args = 1..)]
    pub tags: Vec<RefName>,

    #[command(flatten)]
    pub yes: YesArg,
}

/// An empty `--message` would make a lightweight tag the user did not ask for.
pub fn check_message(a: &CreateArgs) -> Result<()> {
    match &a.message {
        Some(m) if m.trim().is_empty() => {
            Err(usage("an annotated tag needs a message; drop --message for a lightweight tag"))
        }
        Some(_) | None => Ok(()),
    }
}

pub async fn create(
    rt: &Runtime,
    globals: &GlobalOpts,
    a: &CreateArgs,
    emit: &mut Emit,
) -> Result<()> {
    let ctx = rt.repo(globals)?;
    let slug = ctx.slug.clone();
    let api = support::api(rt);
    // Looked up first, so a target nothing has is named as typed rather than as the server's
    // answer to the tag.
    if let Some(target) = &a.target {
        resolve::commit_of(&api, &slug, target).await?;
    }
    let option = CreateTagOption {
        tag_name: a.tag.to_string(),
        target: a.target.as_ref().map(ToString::to_string),
        message: a.message.clone(),
    };
    let tag = api.repo().create_tag(&slug.owner, &slug.name, &option).await.map_err(|e| {
        if matches!(e.kind(), ErrorKind::Conflict { .. }) {
            e.with_hint(format!(
                "{} already exists: `{}`",
                a.tag,
                ctx.command_with("tag view", &[a.tag.as_str()])
            ))
        } else {
            e
        }
    })?;
    let kind = if a.message.is_some() { "annotated tag" } else { "tag" };
    emit.done(&format!("Created {kind} {} of {slug}", defang_line(&tag.name)));
    emit.one_text(&tag, |term| tag_view(&tag, term))
}

pub async fn delete(
    rt: &Runtime,
    globals: &GlobalOpts,
    a: &DeleteArgs,
    emit: &mut Emit,
) -> Result<()> {
    let ctx = rt.repo(globals)?;
    let slug = ctx.slug.clone();
    let api = support::api(rt);
    let plan = Plan::resolve(
        &a.tags,
        async |t: &RefName| {
            api.repo()
                .get_tag(&slug.owner, &slug.name, t.as_str())
                .await
                .map_err(|e| resolve::retarget_missing(e, Resource::Tag, t, &slug))
        },
        |t: &gitea_model::Tag| t.name.clone(),
    )
    .await?;
    plan.confirm(a.yes, |t| format!("delete tag {} of {slug}", defang_line(&t.name)))?;
    plan.run(async |t| {
        api.repo().delete_tag(&slug.owner, &slug.name, &t.name).await.map_err(|e| {
            let kind = e.kind();
            if matches!(kind, ErrorKind::Conflict { .. }) {
                // raw on purpose: the tag goes into a printed command, which `Command` defangs
                let hint = format!(
                    "a release uses {}: `{}` deletes both",
                    defang_line(&t.name),
                    ctx.command_with("release delete", &[&t.name]).flag("--cleanup-tag")
                );
                e.with_hint(hint)
            } else if matches!(kind, ErrorKind::Validation { .. } | ErrorKind::StateConflict { .. })
            {
                e.with_hint(format!(
                    "a protection rule may cover this tag: `{}`",
                    ctx.command("tag protection list")
                ))
            } else {
                e
            }
        })?;
        emit.done(&format!("Deleted tag {} of {slug}", defang_line(&t.name)));
        Ok(())
    })
    .await
}
