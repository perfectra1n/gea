//! `gea tag list`, `view`, and `protection list`.

use crate::output::table::Cell;
use clap::{Args as ClapArgs, Subcommand};
use gitea_core::error::{Resource, Result};
use gitea_core::http::encode;
use gitea_core::types::CommitSha;
use gitea_core::types::sha::abbreviate;
use gitea_model::{Tag, TagProtection};

use crate::args::RefName;
use crate::cmd::support::render::{dash, fact_name};
use crate::cmd::support::{self, Emit, Shown, resolve};
use crate::global::GlobalOpts;
use crate::output::table::defang_block;
use crate::output::{Table, Term};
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
            table.row([
                Cell::name(t.name.as_str()),
                Cell::name(commit_of(t)),
                Cell::prose(first_line(&t.message)),
            ]);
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
                .path(&encode::path_like(a.tag.as_str())?),
        );
    }
    let tag = support::api(rt)
        .repo()
        .get_tag(&slug.owner, &slug.name, a.tag.as_str())
        .await
        .map_err(|e| resolve::retarget_missing(e, Resource::Tag, &a.tag, &slug))?;
    emit.one_text(&tag, |term| tag_view(&tag, term))
}

/// A tag as its human view: the name and commit as facts, then, for an annotated tag, its whole
/// message as a block (defanged, its lines kept), as `commit view` prints a commit message.
pub(crate) fn tag_view(t: &Tag, term: &Term) -> String {
    let mut facts = Table::new(term);
    facts.name_row(["tag", &t.name]);
    facts.name_row(["commit", t.commit.as_ref().map(|c| c.sha.as_str()).unwrap_or_default()]);
    let mut out = facts.render_to_string();
    let message = t.message.trim_end();
    if !message.is_empty() {
        out.push('\n');
        out.push_str(&defang_block(message));
        out.push('\n');
    }
    out
}

/// The short id of the commit a tag points at.
fn commit_of(t: &Tag) -> String {
    t.commit.as_ref().map(|c| abbreviate(&c.sha, CommitSha::SHORT).to_owned()).unwrap_or_default()
}

/// The first line of a tag's message.
fn first_line(message: &str) -> &str {
    message.lines().next().unwrap_or_default()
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
            table.name_row([
                r.name_pattern.clone(),
                dash(&r.whitelist_usernames.join(", ")),
                dash(&r.whitelist_teams.join(", ")),
            ]);
        }
    })
}

/// A tag protection rule as a detail view, every value defanged by the table as a name
/// ([`fact_name`]).
pub(crate) fn rule_rows(r: &TagProtection) -> Vec<(String, crate::output::table::Cell)> {
    vec![
        fact_name("pattern", &r.name_pattern),
        fact_name("users", dash(&r.whitelist_usernames.join(", "))),
        fact_name("teams", dash(&r.whitelist_teams.join(", "))),
    ]
}
