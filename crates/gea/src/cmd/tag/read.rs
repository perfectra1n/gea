//! `gea tag list`, `view`, and `protection list`.

use clap::{Args as ClapArgs, Subcommand};
use gitea_core::error::{Resource, Result};
use gitea_core::types::CommitSha;
use gitea_core::types::sha::abbreviate;
use gitea_model::{Tag, TagProtection};

use crate::args::RefName;
use crate::cmd::diff_view::sanitize;
use crate::cmd::support::render::dash;
use crate::cmd::support::{self, Emit, Shown};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
List the repository's tags, newest first.

  gea tag list
  gea tag list -L 5 --json name --jq '.[].name'")]
pub struct ListArgs {
    /// Maximum number of tags (also settable as --limit)
    #[arg(short = 'L', value_name = "N")]
    pub limit: Option<usize>,

    /// Open the repository's tags page in a browser
    #[arg(short = 'w', long)]
    pub web: bool,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show a tag: the commit it points at, and an annotated tag's message.

  gea tag view v1.2.0
  gea tag view v1.2.0 --json commit --jq .commit.sha
  gea tag view v1.2.0 -w")]
pub struct ViewArgs {
    /// The tag
    #[arg(value_name = "TAG")]
    pub tag: RefName,

    /// Open the tag in a browser
    #[arg(short = 'w', long)]
    pub web: bool,
}

#[derive(Debug, ClapArgs)]
pub struct ProtectionArgs {
    #[command(subcommand)]
    pub command: ProtectionCmd,
}

#[derive(Debug, Subcommand)]
pub enum ProtectionCmd {
    /// List the repository's tag protection rules
    #[command(long_about = "\
List the repository's tag protection rules: the pattern, and who may create matching tags.

  gea tag protection list
  gea tag protection list --json name_pattern,whitelist_usernames")]
    List,
}

pub async fn list(rt: &Runtime, globals: &GlobalOpts, a: &ListArgs, emit: &mut Emit) -> Result<()> {
    let slug = rt.repo(globals)?.slug.clone();
    if a.web {
        return support::Interact::of(rt)
            .open(&support::WebUrl::root(rt).repo(&slug)?.segment("tags")?);
    }
    let api = support::api(rt);
    let query = gitea_client::query::RepoListTagsQuery::default();
    let ops = api.repo();
    let tags =
        support::fetch(globals, a.limit, ops.list_tags(&slug.owner, &slug.name, &query), |p| {
            ops.list_tags_page(&slug.owner, &slug.name, &query, p)
        })
        .await?;
    let shown = tags.counted("tags");
    let tags = tags.items;
    emit.list(&tags, shown, |table| {
        table.headers(["TAG", "COMMIT", "MESSAGE"]);
        for t in &tags {
            table.row([t.name.clone(), commit_of(t), first_line(&t.message)]);
        }
    })
}

pub async fn view(rt: &Runtime, globals: &GlobalOpts, a: &ViewArgs, emit: &mut Emit) -> Result<()> {
    let slug = rt.repo(globals)?.slug.clone();
    if a.web {
        return support::Interact::of(rt).open(
            &support::WebUrl::root(rt)
                .repo(&slug)?
                .segment("releases")?
                .segment("tag")?
                .segment(a.tag.as_str())?,
        );
    }
    let tag = support::api(rt)
        .repo()
        .get_tag(&slug.owner, &slug.name, a.tag.as_str())
        .await
        .map_err(|e| e.retarget_not_found(Resource::Tag, &a.tag, Some(&slug)))?;
    emit.detail(support::to_value(&tag)?, tag_rows(&tag))
}

/// A tag as a detail view.
pub(crate) fn tag_rows(t: &Tag) -> Vec<(String, String)> {
    let mut rows = vec![
        ("tag".to_owned(), t.name.clone()),
        ("commit".to_owned(), t.commit.as_ref().map(|c| c.sha.clone()).unwrap_or_default()),
    ];
    let message = t.message.trim_end();
    if !message.is_empty() {
        rows.push(("message".to_owned(), sanitize(message, false)));
    }
    rows
}

/// The short id of the commit a tag points at.
fn commit_of(t: &Tag) -> String {
    t.commit.as_ref().map(|c| abbreviate(&c.sha, CommitSha::SHORT).to_owned()).unwrap_or_default()
}

/// The first line of a tag's message, defanged.
fn first_line(message: &str) -> String {
    sanitize(message.lines().next().unwrap_or_default(), false)
}

/// Every tag protection rule of the repository; the route returns them all at once.
pub(crate) async fn rules(
    api: &gitea_client::Api,
    slug: &gitea_core::types::RepoSlug,
) -> Result<Vec<TagProtection>> {
    api.repo().list_tag_protection(&slug.owner, &slug.name).await
}

pub async fn protection_list(rt: &Runtime, globals: &GlobalOpts, emit: &mut Emit) -> Result<()> {
    let slug = rt.repo(globals)?.slug.clone();
    let all = rules(&support::api(rt), &slug).await?;
    let shown = Shown::counted("tag protection rules").total(Some(all.len() as u64));
    emit.list(&all, shown, |table| {
        table.headers(["PATTERN", "USERS", "TEAMS"]);
        for r in &all {
            table.row([
                r.name_pattern.clone(),
                dash(&r.whitelist_usernames.join(", ")),
                dash(&r.whitelist_teams.join(", ")),
            ]);
        }
    })
}

/// A tag protection rule as a detail view.
pub(crate) fn rule_rows(r: &TagProtection) -> Vec<(String, String)> {
    vec![
        ("pattern".to_owned(), r.name_pattern.clone()),
        ("users".to_owned(), dash(&r.whitelist_usernames.join(", "))),
        ("teams".to_owned(), dash(&r.whitelist_teams.join(", "))),
    ]
}
