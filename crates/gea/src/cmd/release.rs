//! `gea release` — releases and their assets.
//!
//! Uploads stream from disk and downloads come from the instance's web root; both live in
//! [`transfer`], which issue and comment attachments share. What stays here is release-specific:
//! which route an asset goes to, replacing a same-named asset (`--clobber`), and source archives.

use crate::output::table::Cell;
use std::path::{Path, PathBuf};

use clap::{Args as ClapArgs, Subcommand};
use futures::{StreamExt, TryStreamExt};
use gitea_core::dry_run::WithheldBody;
use gitea_core::error::render::{Carried, Command, command_with};
use gitea_core::error::{Error, ErrorKind, Result, StepFailure};
use gitea_core::http::{Method, encode};
use gitea_core::types::ids::ReleaseId;
use gitea_core::types::sha::abbreviate;
use gitea_core::types::{CommitSha, RepoSlug};
use gitea_model::{Attachment, Release};

use crate::args::{SortOrder, YesArg};
use crate::cmd::issue::shared::{self, Cx, ReleasePatch};
use crate::cmd::support;
use crate::cmd::support::Ext;
use crate::cmd::support::editor::{BodyNames, BodySource};
use crate::cmd::support::emit::{Emit, FieldTable, Prepared};
use crate::cmd::support::render::Blank;
use crate::cmd::support::resolve::{self, Matching};
use crate::cmd::support::targets::Plan;
use crate::cmd::support::transfer::{self, AttachmentName, Holder, SaveArgs};
use crate::global::GlobalOpts;
use crate::output::table::{defang_line, defang_prose_line};
use crate::output::{Table, Term};
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = LONG_ABOUT)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

const LONG_ABOUT: &str = "\
Manage releases and their assets.

Pass asset paths to `create` or `upload`; shell wildcards are supported.
Uploads are streamed. Downloads use the server's web URLs.

  gea release create v1.0.0 ./dist/* --generate-notes
  gea release upload v1.0.0 ./dist/extra.tar.gz
  gea release download v1.0.0 -p '*.tar.gz' -D ./dl
  gea release download v1.0.0 -A tar.gz -O - | tar tzf -
  gea release view                       # the latest published release
  gea release edit-asset v1.0.0 gea.tgz --name gea-linux.tgz
  gea release edit v1.0.0 -e             # the notes in your editor
  gea release list --order asc           # every release, oldest first
  gea release delete v0.1.0 v0.2.0 --yes";

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List releases
    List(ListArgs),
    /// Create a release, optionally with assets
    Create(CreateArgs),
    /// Show one release
    View(ViewArgs),
    /// Change a release's title, notes or flags
    Edit(EditArgs),
    /// Delete releases
    Delete(DeleteArgs),
    /// Upload assets to an existing release
    Upload(UploadArgs),
    /// Download a release's assets, or its source archive
    Download(DownloadArgs),
    /// Delete assets from a release
    DeleteAsset(DeleteAssetArgs),
    /// Rename an asset of a release
    EditAsset(EditAssetArgs),
}

/// A release, by tag.
#[derive(Debug, ClapArgs)]
pub struct TagArgs {
    /// Tag name, e.g. v1.0.0
    #[arg(value_name = "TAG")]
    pub tag: String,
}

/// A release by tag, or the latest published one when no tag is given.
#[derive(Debug, Default, ClapArgs)]
pub struct MaybeTagArgs {
    /// Tag name; the latest published release when omitted
    #[arg(value_name = "TAG")]
    pub tag: Option<String>,
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    /// Maximum number of releases (also settable as --limit)
    #[arg(short = 'L', value_name = "N")]
    pub limit: Option<usize>,

    /// Only drafts, or only published releases
    #[arg(long, value_name = "BOOL")]
    pub draft: Option<bool>,

    /// Only prereleases, or only stable releases
    #[arg(long, value_name = "BOOL")]
    pub prerelease: Option<bool>,

    /// Read every release and sort by publish date, oldest (asc) or newest (desc) first
    #[arg(long, value_enum, value_name = "ORDER")]
    pub order: Option<SortOrder>,
}

#[derive(Debug, ClapArgs)]
pub struct CreateArgs {
    /// Tag to release. Created from --target if it does not exist
    #[arg(value_name = "TAG")]
    pub tag: String,

    /// Files to attach. Shell globs work: ./dist/*
    #[arg(value_name = "FILE")]
    pub assets: Vec<PathBuf>,

    /// Release title. Defaults to the tag
    #[arg(long, value_name = "TITLE")]
    pub title: Option<String>,

    /// Release notes
    #[arg(short = 'n', long, value_name = "TEXT")]
    pub notes: Option<String>,

    /// Read the notes from a file; '-' reads stdin
    #[arg(short = 'F', long = "notes-file", value_name = "FILE")]
    pub notes_file: Option<String>,

    /// Write the notes in the editor; seeded with the generated notes under --generate-notes
    #[arg(short = 'e', long, conflicts_with_all = ["notes", "notes_file"])]
    pub editor: bool,

    /// Write the notes from the commits since the previous release
    #[arg(long)]
    pub generate_notes: bool,

    /// Save as a draft rather than publishing
    #[arg(short = 'd', long)]
    pub draft: bool,

    /// Mark as a prerelease
    #[arg(short = 'p', long)]
    pub prerelease: bool,

    /// Branch or commit the tag should point at, when the tag does not exist yet
    #[arg(long, value_name = "REF")]
    pub target: Option<String>,

    /// Refuse to create the release unless the tag already exists
    #[arg(long)]
    pub verify_tag: bool,
}

#[derive(Debug, ClapArgs)]
pub struct ViewArgs {
    #[command(flatten)]
    pub target: MaybeTagArgs,

    /// Open the release in a browser
    #[arg(short = 'w', long)]
    pub web: bool,
}

#[derive(Debug, ClapArgs)]
pub struct EditArgs {
    #[command(flatten)]
    pub target: TagArgs,

    /// New title
    #[arg(long, value_name = "TITLE")]
    pub title: Option<String>,

    /// New notes
    #[arg(short = 'n', long, value_name = "TEXT")]
    pub notes: Option<String>,

    /// Read the new notes from a file; '-' reads stdin
    #[arg(short = 'F', long = "notes-file", value_name = "FILE")]
    pub notes_file: Option<String>,

    /// Edit the notes in the editor, starting from the current ones
    #[arg(short = 'e', long, conflicts_with_all = ["notes", "notes_file"])]
    pub editor: bool,

    /// The branch or commit the tag is created from. Only a draft's tag is still to be created
    #[arg(long = "target", value_name = "REF")]
    pub commitish: Option<String>,

    /// Make it a draft, or publish it
    #[arg(long, value_name = "BOOL")]
    pub draft: Option<bool>,

    /// Mark or unmark as a prerelease
    #[arg(long, value_name = "BOOL")]
    pub prerelease: Option<bool>,

    /// Rename the tag the release points at
    ///
    /// The field is `new_tag` so that its clap id does not collide with the positional `tag`
    /// flattened in above; clap answers two arguments with one id with a panic.
    #[arg(long = "tag", value_name = "TAG")]
    pub new_tag: Option<String>,
}

#[derive(Debug, ClapArgs)]
pub struct DeleteArgs {
    /// Tags of the releases to delete. All are checked before any is deleted
    #[arg(value_name = "TAG", required = true, num_args = 1..)]
    pub tags: Vec<String>,

    /// Also delete the git tag. A draft has one only if it was published before; one without is
    /// reported as having none
    #[arg(long)]
    pub cleanup_tag: bool,

    #[command(flatten)]
    pub yes: YesArg,
}

#[derive(Debug, ClapArgs)]
pub struct UploadArgs {
    #[command(flatten)]
    pub target: TagArgs,

    /// Files to attach
    #[arg(value_name = "FILE", required = true)]
    pub assets: Vec<PathBuf>,

    /// Replace an asset of the same name instead of failing
    #[arg(long)]
    pub clobber: bool,

    /// Name the asset something other than the file's basename. Only with one file
    #[arg(long, value_name = "NAME")]
    pub name: Option<AttachmentName>,
}

#[derive(Debug, ClapArgs)]
pub struct DownloadArgs {
    #[command(flatten)]
    pub target: MaybeTagArgs,

    /// Only assets with this name (ignoring case) or, failing that, whose name matches this glob
    /// (`*`, `?`, `[a-z]`, `{a,b}`; `\` matches the next character as itself). Repeatable
    #[arg(short = 'p', long, value_name = "GLOB")]
    pub pattern: Vec<String>,

    /// Download the source archive instead of the assets
    #[arg(short = 'A', long, value_name = "FORMAT", value_enum, conflicts_with = "pattern")]
    pub archive: Option<Archive>,

    #[command(flatten)]
    pub save: SaveArgs,
}

/// The two archive formats Gitea serves for a tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Archive {
    Zip,
    #[value(name = "tar.gz")]
    TarGz,
}

impl Archive {
    /// The suffix `GET /archive/{archive}` wants: the route is `{tag}.zip`, not `{tag}?fmt=zip`.
    fn suffix(self) -> &'static str {
        match self {
            Self::Zip => "zip",
            Self::TarGz => "tar.gz",
        }
    }
}

#[derive(Debug, ClapArgs)]
pub struct DeleteAssetArgs {
    #[command(flatten)]
    pub target: TagArgs,

    /// Asset names, as `gea release view` prints them. All are checked before any is deleted
    #[arg(value_name = "NAME", required = true, num_args = 1..)]
    pub names: Vec<String>,

    #[command(flatten)]
    pub yes: YesArg,
}

#[derive(Debug, ClapArgs)]
pub struct EditAssetArgs {
    #[command(flatten)]
    pub target: TagArgs,

    /// The asset's current name
    #[arg(value_name = "NAME")]
    pub name: String,

    /// Its new name
    #[arg(long = "name", value_name = "NEW-NAME", required = true)]
    pub new_name: AttachmentName,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let table = match &args.command {
        Cmd::Upload(_) | Cmd::DeleteAsset(_) | Cmd::EditAsset(_) => {
            gitea_client::fields::FIELDS_ATTACHMENT
        }
        Cmd::List(_)
        | Cmd::Create(_)
        | Cmd::View(_)
        | Cmd::Edit(_)
        | Cmd::Delete(_)
        | Cmd::Download(_) => gitea_client::fields::FIELDS_RELEASE,
    };
    let Prepared::Ready(emit) = Emit::prepare(globals, FieldTable::Model(table))? else {
        return Ok(());
    };

    crate::runtime::block_on(async move {
        let rt = Runtime::new(globals)?;
        let cx = &mut Cx::in_repo(&rt, globals, emit)?;
        match &args.command {
            Cmd::List(a) => list(cx, globals, a).await,
            Cmd::Create(a) => create(cx, a).await,
            Cmd::View(a) => view(cx, a).await,
            Cmd::Edit(a) => edit(cx, a).await,
            Cmd::Delete(a) => delete(cx, a).await,
            Cmd::Upload(a) => upload(cx, a).await,
            Cmd::Download(a) => download(cx, globals, a).await,
            Cmd::DeleteAsset(a) => delete_asset(cx, a).await,
            Cmd::EditAsset(a) => edit_asset(cx, a).await,
        }
    })
}

// ---------------------------------------------------------------------------------- list

async fn list(cx: &mut Cx, globals: &GlobalOpts, a: &ListArgs) -> Result<()> {
    let mut query = gitea_client::query::RepoListReleasesQuery::default();
    if let Some(v) = a.draft {
        query = query.with_draft(v);
    }
    if let Some(v) = a.prerelease {
        query = query.with_pre_release(v);
    }
    // Scoped so the borrow of `cx.api` ends before the table is written.
    let support::Fetched { items: releases, total, window } = {
        let (owner, name) = (cx.owner()?, cx.name()?);
        let ops = cx.api.repo();
        match a.order {
            Some(order) => {
                let all = ops.list_releases(owner, name, &query).try_collect().await?;
                sorted_window(all, order, support::Window::new(a.limit, globals))
            }
            None => {
                support::fetch(globals, a.limit, ops.list_releases(owner, name, &query), |p| {
                    ops.list_releases_page(owner, name, &query, p)
                })
                .await?
            }
        }
    };

    if cx.emit.machine() {
        return cx.emit.json(&releases);
    }
    let repo = cx.repo()?.clone();
    if releases.is_empty() {
        let otherwise = format!("no releases in {repo}");
        support::note(&cx.term, &window.empty_note(total, otherwise));
    }
    let n = total.unwrap_or(releases.len() as u64);
    let noun = format!("release{} in {repo}", support::plural_s(n));
    cx.emit.one(&releases, |table| {
        if releases.is_empty() {
            return;
        }
        table.headers(["TAG", "TITLE", "KIND", "ASSETS", "PUBLISHED"]);
        for r in &releases {
            table.row([
                Cell::name(r.tag_name.clone()),
                Cell::prose(r.name.clone()),
                Cell::name(kind(r).to_owned()),
                Cell::name(r.assets.len().to_string()),
                Cell::name(support::render::ago(r.published_at.as_ref(), Blank::EmDash)),
            ]);
        }
        table.banner(support::banner(releases.len(), total, &noun));
    })
}

/// `--order`: every release, sorted by when it was published (a draft by when it was created),
/// then cut to the window, so `-L 2 --order asc` is the two oldest rather than the oldest two of
/// the server's first page. The total is the whole collection's.
fn sorted_window(
    mut all: Vec<Release>,
    order: SortOrder,
    window: support::Window,
) -> support::Fetched<Release> {
    // The id breaks ties: two releases published in the same second keep the order they were
    // made in.
    all.sort_by_key(|r| (r.published_at.filter(|t| !t.is_unset()).or(r.created_at), r.id));
    if order == SortOrder::Desc {
        all.reverse();
    }
    let total = Some(all.len() as u64);
    window.apply_vec(&mut all);
    support::Fetched { items: all, total, window }
}

/// The one word that matters most about a release, and the one the table has room for.
fn kind(r: &Release) -> &'static str {
    match (r.draft, r.prerelease) {
        (true, _) => "draft",
        (false, true) => "prerelease",
        (false, false) => "release",
    }
}

// -------------------------------------------------------------------------------- create

/// `--verify-tag` found no such tag: say how to get one, on the 404 itself, which stays a
/// not-found (exit 5) with its request.
fn unverified_tag(e: Error, slug: Option<&RepoSlug>, tag: &str) -> Error {
    if !e.is_not_found() {
        return e;
    }
    e.with_hint(format!(
        "--verify-tag: {} has no tag {tag:?}; push the tag first, or drop --verify-tag to have \
         Gitea create it from --target",
        slug.map(ToString::to_string).unwrap_or_default(),
    ))
}

/// The repository's git tags, all of them in one request.
async fn git_tags(cx: &Cx) -> Result<Vec<String>> {
    match cx.api.repo().list_git_refs(cx.owner()?, cx.name()?, "tags").await {
        Ok(refs) => Ok(refs
            .iter()
            .filter_map(|r| r.r#ref.strip_prefix("refs/tags/").map(str::to_owned))
            .collect()),
        // Gitea's answer when there is none.
        Err(e) if e.answered_not_found() => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// The tag of every release there is, drafts among them for who may write releases.
async fn release_tags(cx: &Cx) -> Result<Vec<String>> {
    let query = gitea_client::query::RepoListReleasesQuery::default();
    let all = cx.api.repo().list_releases(cx.owner()?, cx.name()?, &query);
    all.map_ok(|release| release.tag_name).try_collect().await
}

/// The tag of `tags` that Gitea may take for `tag`: it looks a release or a tag up by the lower
/// case of the name (`GetRelease` in models/repo/release.go).
fn twin<'a>(tags: &'a [String], tag: &str) -> Option<&'a str> {
    tags.iter().map(String::as_str).find(|t| *t != tag && resolve::same_name_ci(t, tag))
}

async fn create(cx: &mut Cx, a: &CreateArgs) -> Result<()> {
    // Every asset is checked before the release exists. Creating a release and *then* failing on
    // a mistyped path leaves a published, empty release behind, which somebody has to clean up
    // by hand — and which a CI job has already announced.
    for path in &a.assets {
        transfer::check_readable(path)?;
    }
    let names = upload_names(cx, &a.assets, None, &a.tag, true)?;
    let notes_source =
        BodySource { text: a.notes.as_deref(), file: a.notes_file.as_deref(), names: NOTES };
    notes_source.check()?;

    if a.verify_tag {
        // gh's `--verify-tag`: refuse rather than create the tag. Gitea creates a tag from
        // `target_commitish` silently, which in a release pipeline is how you get `v1.0.0`
        // pointing at whatever the default branch happened to be.
        cx.api
            .repo()
            .get_tag(cx.owner()?, cx.name()?, &a.tag)
            .await
            .map_err(|e| unverified_tag(e, cx.repo().ok(), &a.tag))?;
    }

    // Gitea makes the release for the tag it already has in another case, `v1` for `V1`. Who
    // may write releases but not read the code cannot be told beforehand; any other failure to
    // list the tags stops the release, which could otherwise be made for the wrong one.
    let tags = match git_tags(cx).await {
        Ok(tags) => tags,
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::Forbidden { .. } | ErrorKind::InsufficientScope { .. }
            ) =>
        {
            Vec::new()
        }
        Err(e) => {
            let hint = format!(
                "the git tags are listed first, to refuse a tag {} that another differs from in \
                 case alone; nothing was created",
                a.tag
            );
            return Err(e.with_hint(hint));
        }
    };
    if let Some(twin) = twin(&tags, &a.tag) {
        let twin = defang_line(twin);
        return Err(support::usage(format!(
            "the repository has a tag {twin}, and Gitea ignores case when it looks for {}: it \
             could make the release for {twin}. Pick a tag that differs in more than case",
            a.tag
        )));
    }

    // Read once the tag is known to be good: standard input is drained, or an editor opened,
    // for nothing otherwise.
    let mut notes = notes_source.read(&mut crate::output::tty::stdin())?.unwrap_or_default();

    if a.generate_notes {
        let generated = generate_notes(cx, &a.tag).await?;
        // Appended rather than replacing: `-n 'headline' --generate-notes` is how a changelog
        // usually wants to read, and silently dropping the text the user typed would be worse.
        if notes.trim().is_empty() {
            notes = generated;
        } else {
            notes = format!("{}\n\n{generated}", notes.trim_end());
        }
    }
    if a.editor {
        // An empty buffer is a release with no notes, as gh has it; the release is still made.
        notes = cx.interact.edit(&notes, Ext::Markdown)?.trim_end().to_owned();
    }

    let body = gitea_model::CreateReleaseOption {
        tag_name: a.tag.clone(),
        target_commitish: a.target.clone(),
        name: Some(a.title.clone().unwrap_or_else(|| a.tag.clone())),
        body: Some(notes),
        draft: Some(a.draft),
        prerelease: Some(a.prerelease),
        ..gitea_model::CreateReleaseOption::default()
    };
    let release = match cx.api.repo().create_release(cx.owner()?, cx.name()?, &body).await {
        Ok(release) => release,
        Err(e) if gitea_core::dry_run::withheld(&e) => {
            // The uploads need the release's id, which a withheld create has not got: they are
            // previewed by hand, name and size, so the report shows every write the run makes.
            for (path, name) in a.assets.iter().zip(&names) {
                let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or_default();
                let size = support::size::human(i64::try_from(size).unwrap_or(i64::MAX));
                support::preview_write(
                    &cx.api,
                    Method::POST,
                    &format!(
                        "/repos/{}/{}/releases/<new release>/assets",
                        encode::seg(cx.owner()?)?,
                        encode::seg(cx.name()?)?
                    ),
                    WithheldBody::Described(format!("{name} ({size}) from {}", path.display())),
                );
            }
            return Err(e);
        }
        Err(e) => return Err(e),
    };

    if release.tag_name != a.tag && resolve::same_name_ci(&release.tag_name, &a.tag) {
        support::warn(&format!(
            "note: Gitea already knew the tag {} and made the release for it, not for {}",
            defang_line(&release.tag_name),
            defang_line(&a.tag)
        ));
    }

    let run = Run { clobber: false, created: true };
    let uploaded = upload_all(cx, &release, &a.assets, &names, run, &[]).await?;

    if cx.emit.machine() {
        // The release as it is *after* the uploads, so `--json assets` is not empty.
        let full = cx.api.repo().get_release(cx.owner()?, cx.name()?, release.id.get()).await?;
        return cx.emit.json(&full);
    }
    let mut text = format!(
        "Created {} {}\n{}\n",
        kind(&release),
        defang_line(&release.tag_name),
        defang_line(&release.html_url)
    );
    if !uploaded.is_empty() {
        text.push_str(&format!(
            "Uploaded {}\n",
            defang_line(&uploaded.iter().map(|a| a.name.clone()).collect::<Vec<_>>().join(", "))
        ));
    }
    cx.emit.text(&text)
}

/// `-n/--notes` and `-F/--notes-file`, as a refusal names them.
const NOTES: BodyNames = BodyNames { text: "-n/--notes", file: "-F/--notes-file", what: "notes" };

/// Notes from the commits between the previous release's tag and this one.
///
/// Gitea has no "generate release notes" endpoint — this is `GET /compare/{prev}...{tag}` plus
/// formatting, which is exactly the kind of multi-call orchestration a porcelain command is for.
/// With no previous release there is nothing to compare against, so the notes say so rather than
/// comparing against the root commit and printing the whole history.
async fn generate_notes(cx: &Cx, tag: &str) -> Result<String> {
    let query = gitea_client::query::RepoListReleasesQuery::default();
    let mut stream = cx.api.repo().list_releases(cx.owner()?, cx.name()?, &query).take(10);
    let mut previous: Option<String> = None;
    while let Some(item) = stream.next().await {
        let r = item?;
        if r.tag_name != tag && !r.draft {
            previous = Some(r.tag_name);
            break;
        }
    }

    let Some(prev) = previous else {
        cx.trace("--generate-notes: no previous release to compare against");
        return Ok(format!("First release, {tag}.\n"));
    };

    let compare = cx
        .api
        .repo()
        .compare_diff(cx.owner()?, cx.name()?, &format!("{prev}...{tag}"), &Default::default())
        .await?;
    let mut notes = format!("## Changes since {prev}\n\n");
    for commit in &compare.commits {
        let subject = commit
            .commit
            .as_ref()
            .map(|c| c.message.lines().next().unwrap_or_default().to_owned())
            .unwrap_or_default();
        let short = abbreviate(&commit.sha, CommitSha::SHORT);
        notes.push_str(&format!("- {subject} ({short})\n"));
    }
    if compare.commits.is_empty() {
        notes.push_str(&format!("- no commits between {prev} and {tag}\n"));
    }
    Ok(notes)
}

// ---------------------------------------------------------------------------------- view

async fn view(cx: &mut Cx, a: &ViewArgs) -> Result<()> {
    let release = shared::release_for(cx, a.target.tag.as_deref()).await?;
    if a.web {
        return cx.interact.open(&support::WebUrl::from_server(&release.html_url));
    }
    cx.emit.one_text(&release, |term| view_text(term, &release))
}

/// `release view`'s human form: the headline, the notes, the assets and the URL.
fn view_text(term: &Term, release: &Release) -> String {
    let mut text = String::new();
    text.push_str(&format!(
        "{} — {}\n",
        defang_line(&release.tag_name),
        defang_prose_line(&release.name)
    ));
    let mut facts = Vec::from([kind(release).to_owned()]);
    if let Some(author) = &release.author {
        facts.push(format!("published by {}", defang_line(&author.login)));
    }
    if release.published_at.is_some_and(|t| !t.is_unset()) {
        facts.push(support::render::ago(release.published_at.as_ref(), Blank::EmDash));
    }
    text.push_str(&format!("{}\n", facts.join(" • ")));
    text.push('\n');
    if release.body.trim().is_empty() {
        text.push_str("No release notes.\n");
    } else {
        text.push_str(&support::render::markdown(term, &release.body));
    }

    if !release.assets.is_empty() {
        let mut table = Table::new(term);
        table.headers(["ASSET", "SIZE", "DOWNLOADS"]);
        for asset in &release.assets {
            table.row([
                Cell::name(asset.name.clone()),
                Cell::name(support::size::human(asset.size)),
                Cell::name(asset.download_count.to_string()),
            ]);
        }
        text.push('\n');
        text.push_str(&table.render_to_string());
    }
    text.push_str(&format!("\n{}\n", defang_line(&release.html_url)));
    text
}

// ---------------------------------------------------------------------------------- edit

async fn edit(cx: &mut Cx, a: &EditArgs) -> Result<()> {
    let notes =
        BodySource { text: a.notes.as_deref(), file: a.notes_file.as_deref(), names: NOTES }
            .read(&mut crate::output::tty::stdin())?;

    let mut patch = ReleasePatch {
        tag_name: a.new_tag.clone(),
        target_commitish: a.commitish.clone(),
        name: a.title.clone(),
        body: notes,
        draft: a.draft,
        prerelease: a.prerelease,
    };
    if patch.is_empty() && !a.editor {
        return Err(nothing_to_change());
    }

    let existing = shared::release_by_tag(cx, &a.target.tag).await?;
    if a.editor {
        let edited = cx.interact.edit(&existing.body, Ext::Markdown)?;
        // An unchanged buffer changes nothing; trailing whitespace is the editor's, not a change.
        if edited.trim_end() != existing.body.trim_end() {
            patch.body = Some(edited.trim_end().to_owned());
        }
        if patch.is_empty() {
            return Err(nothing_to_change());
        }
    }
    if a.commitish.is_some() && !existing.draft {
        // Sent anyway: whether Gitea honours it is Gitea's call, and refusing would hide that.
        support::warn(&format!(
            "note: {} is published, so its tag already exists and --target has no effect on it",
            defang_line(&existing.tag_name)
        ));
    }
    // A sparse patch matters most here: `EditReleaseOption` sends `draft: false` whether or not
    // the user asked, so a `-n notes` edit of a draft release would publish it.
    let release = shared::patch_release(cx, existing.id, &patch).await?;
    cx.emit.one_text(&release, |_| {
        format!(
            "Updated {} {}\n{}\n",
            kind(&release),
            defang_line(&release.tag_name),
            defang_line(&release.html_url)
        )
    })
}

/// `release edit` with nothing to send, before or after the editor.
fn nothing_to_change() -> Error {
    support::usage(
        "nothing to change; pass --title, -n/--notes, -F/--notes-file, -e/--editor, --draft, \
         --prerelease, --tag or --target",
    )
}

// -------------------------------------------------------------------------------- delete

async fn delete(cx: &mut Cx, a: &DeleteArgs) -> Result<()> {
    let (tags, releases) = if a.cleanup_tag {
        (git_tags(cx).await?, release_tags(cx).await?)
    } else {
        (Vec::new(), Vec::new())
    };
    let plan = Plan::resolve(
        &a.tags,
        async |tag: &String| {
            let release = shared::release_by_tag(cx, tag).await?;
            // Its tag is deleted by name, which Gitea looks up ignoring case, among releases:
            // one of a draft, which has no git tag, stops it as well.
            let other = twin(&tags, &release.tag_name).map(|t| ("git tag", t));
            let other =
                other.or_else(|| twin(&releases, &release.tag_name).map(|t| ("release", t)));
            if let Some((what, twin)) = other.filter(|_| a.cleanup_tag) {
                let twin = defang_line(twin);
                return Err(support::usage(format!(
                    "the repository also has a {what} {twin}, and Gitea ignores case when it \
                     looks for the tag to delete; leave out --cleanup-tag, and delete {} with git",
                    defang_line(&release.tag_name)
                )));
            }
            Ok(release)
        },
        |release| release.id,
    )
    .await?;
    let repo = cx.repo()?.clone();
    let home = TagHome { host: cx.host().to_owned(), repo: repo.clone() };
    plan.confirm(a.yes, |release| {
        format!(
            "Delete {} {} and its {} asset(s) from {repo}",
            kind(release),
            defang_line(&release.tag_name),
            release.assets.len()
        )
    })?;
    // Tags `--cleanup-tag` could not delete. Their releases are gone, so they are reported as
    // deleted (and are in the `--json` array); each tag left behind is a warning with the command
    // that finishes the job, and the run fails because it did not do all that was asked.
    let left: std::cell::RefCell<Vec<(String, StepFailure)>> = std::cell::RefCell::new(Vec::new());
    // Drafts that had no git tag to clean up, so the line says no more than was done. Gitea
    // makes a draft's tag on publishing, but a release published and then made a draft again
    // keeps it, so whether a draft has one is asked ([`tag_to_clean`]), not assumed.
    let untagged: std::cell::RefCell<Vec<String>> = std::cell::RefCell::new(Vec::new());
    let mut deleted_tags: Vec<String> = Vec::new();
    let api = &cx.api;
    let result = plan
        .run_emitting(
            &mut cx.emit,
            async |release| {
                let deleted =
                    api.repo().delete_release(&repo.owner, &repo.name, release.id.get()).await;
                if let Err(e) = deleted {
                    // A dry run withheld the release DELETE; the tag DELETE belongs in the same
                    // preview, so it is asked for too (and withheld) before the run moves on.
                    // For a draft that is only when its tag exists, which the GET (a read, sent
                    // even in a dry run) decides as it does for the real run. A GET that fails is
                    // the answer: the real run would leave the tag behind and fail.
                    if gitea_core::dry_run::withheld(&e) {
                        match tag_to_clean(api, &repo, &release, a.cleanup_tag).await {
                            Ok(true) => {
                                let tag = &release.tag_name;
                                let _ = api.repo().delete_tag(&repo.owner, &repo.name, tag).await;
                            }
                            Ok(false) => {}
                            // Said as what it is: the tag check failed, while the release
                            // DELETE was only previewed.
                            Err(check) => {
                                let context = format!(
                                    "dry run: the DELETE of release {} was previewed, but \
                                     checking whether its git tag exists failed, so whether the \
                                     real run deletes the tag is not known",
                                    defang_line(&release.tag_name)
                                );
                                let hint = match &check.ctx.hint {
                                    Some(hint) => format!("{context}\n{hint}"),
                                    None => context,
                                };
                                return Err(check.with_hint(hint));
                            }
                        }
                    }
                    return Err(e);
                }
                deleted_tags.push(release.tag_name.clone());
                match tag_to_clean(api, &repo, &release, a.cleanup_tag).await {
                    Ok(true) => {}
                    Ok(false) => {
                        if a.cleanup_tag {
                            untagged.borrow_mut().push(release.tag_name.clone());
                        }
                        return Ok(release);
                    }
                    // Not known to be gone: a tag left behind, as a failed delete would be.
                    Err(e) => {
                        support::warn(&home.warning(&e, &release.tag_name));
                        left.borrow_mut().push((release.tag_name.clone(), StepFailure::from(&e)));
                        return Ok(release);
                    }
                }
                // A tag known to exist (a published release's must), so any failure here, a 404
                // included, is a tag left behind.
                if let Err(e) =
                    api.repo().delete_tag(&repo.owner, &repo.name, &release.tag_name).await
                {
                    // A dry run withheld it: what the preview asked for.
                    if gitea_core::dry_run::withheld(&e) {
                        return Err(e);
                    }
                    support::warn(&home.warning(&e, &release.tag_name));
                    left.borrow_mut().push((release.tag_name.clone(), StepFailure::from(&e)));
                }
                Ok(release)
            },
            |release| {
                let kept = left.borrow().iter().any(|(tag, _)| *tag == release.tag_name);
                let none = untagged.borrow().contains(&release.tag_name);
                let tag = match (a.cleanup_tag, kept, none) {
                    (true, _, true) => ", which had no git tag",
                    (true, false, false) => " and its git tag",
                    (true, true, false) => ", but not its git tag",
                    (false, _, _) => "",
                };
                format!("Deleted release {}{tag}\n", defang_line(&release.tag_name))
            },
        )
        .await;
    let outcome = Cleanup {
        home: &home,
        deleted: deleted_tags,
        left: left.into_inner(),
        untagged: untagged.into_inner(),
    };
    outcome.into_result(result)
}

/// What `release delete --cleanup-tag` did with the git tags, for the run's result.
struct Cleanup<'a> {
    home: &'a TagHome,
    /// Tags whose releases were deleted.
    deleted: Vec<String>,
    /// Tags whose releases were deleted but which were not, with why.
    left: Vec<(String, StepFailure)>,
    /// Drafts that had no tag to delete, so no tag delete is claimed for them.
    untagged: Vec<String>,
}

impl Cleanup<'_> {
    /// The run's result with the tags left behind in it, so a script sees a failure though their
    /// releases were deleted: [`ErrorKind::PartlyDone`] when every release went (what ran, what
    /// failed, and the commands that finish it, exiting with the first left tag's error code).
    /// When the run failed anyway (some releases were not deleted, or the results could not be
    /// written), its error stands and gains a hint naming each tag left behind and the command
    /// that deletes it; those tags are not failed targets, since re-running `release delete` for
    /// a release that is gone cannot delete its tag.
    fn into_result(self, result: Result<()>) -> Result<()> {
        if self.left.is_empty() {
            return result;
        }
        let Cleanup { home, deleted, left, untagged } = self;
        match result {
            Ok(()) => {
                let kept =
                    |tag: &String| left.iter().any(|(t, _)| t == tag) || untagged.contains(tag);
                let done = deleted
                    .iter()
                    .map(|tag| format!("delete release {tag}"))
                    .chain(
                        deleted.iter().filter(|t| !kept(t)).map(|t| format!("delete git tag {t}")),
                    )
                    .collect();
                let retry = left.iter().map(|(tag, _)| home.delete_command(tag).into()).collect();
                let failed = left
                    .into_iter()
                    .map(|(tag, why)| (format!("delete git tag {tag}"), why))
                    .collect();
                let n = deleted.len();
                let what = format!("{n} release{} deleted", if n == 1 { " was" } else { "s were" });
                Err(Error::new(ErrorKind::PartlyDone { what, done, failed, retry }))
            }
            Err(e) => {
                let left = left
                    .iter()
                    .map(|(tag, why)| home.left_behind(&why.reason, tag))
                    .collect::<Vec<_>>()
                    .join("; ");
                let hint = match &e.ctx.hint {
                    Some(hint) => format!("{hint}\n{left}"),
                    None => left,
                };
                Err(e.with_hint(hint))
            }
        }
    }
}

/// Whether `--cleanup-tag` (`cleanup`) has a tag to delete for `release`. A published release's
/// tag must exist. A draft's need not: Gitea makes it on publishing, so a draft that never was
/// published has none, while one published and then made a draft again keeps it. So for a draft
/// the tag is asked for: a 404 is no tag, any other failure is the error.
async fn tag_to_clean(
    api: &gitea_client::Api,
    repo: &RepoSlug,
    release: &Release,
    cleanup: bool,
) -> Result<bool> {
    if !cleanup {
        return Ok(false);
    }
    if !release.draft {
        return Ok(true);
    }
    match api.repo().get_tag(&repo.owner, &repo.name, &release.tag_name).await {
        Ok(_) => Ok(true),
        Err(e) if e.answered_not_found() => Ok(false),
        Err(e) => Err(e),
    }
}

/// Where the git tags `--cleanup-tag` deletes live, for the commands it suggests: the host as
/// saved (`--host`, since `gea raw` takes the repository as positional words) and the repository.
struct TagHome {
    /// The host as `hosts.toml` saves it.
    host: String,
    repo: RepoSlug,
}

impl TagHome {
    /// The warning for a `--cleanup-tag` that failed after its release was deleted: the release
    /// is gone, the tag is not, and this is the command that deletes it.
    fn warning(&self, e: &Error, tag: &str) -> String {
        format!("warning: {}", self.left_behind(&e.to_string(), tag))
    }

    /// One tag `--cleanup-tag` left behind, why, and the command that deletes it.
    fn left_behind(&self, why: &str, tag: &str) -> String {
        format!(
            "release {tag} was deleted but its git tag was not ({why}); delete the tag with `{}`",
            self.delete_command(tag)
        )
    }

    /// The command that deletes git tag `tag`, quoted for pasting.
    fn delete_command(&self, tag: &str) -> Command {
        let operands = [self.repo.owner.as_str(), self.repo.name.as_str(), tag];
        command_with("raw repo delete-tag", &operands, Some(&self.host), None)
    }
}

async fn delete_asset(cx: &mut Cx, a: &DeleteAssetArgs) -> Result<()> {
    let release = shared::release_by_tag(cx, &a.target.tag).await?;
    let repo = cx.repo()?.clone();
    let plan = Plan::resolve(
        &a.names,
        async |name: &String| asset_named(&release, &repo, name).cloned(),
        |asset| asset.id,
    )
    .await?;
    plan.confirm(a.yes, |asset| {
        format!(
            "Delete asset {} from {}",
            crate::output::table::defang_quoted(&asset.name),
            defang_line(&release.tag_name)
        )
    })?;
    let api = &cx.api;
    plan.run_emitting(
        &mut cx.emit,
        async |asset| {
            api.repo()
                .delete_release_attachment(
                    &repo.owner,
                    &repo.name,
                    release.id.get(),
                    asset.id.get(),
                )
                .await?;
            Ok(asset)
        },
        |asset| {
            format!(
                "Deleted asset {} from {}\n",
                crate::output::table::defang_quoted(&asset.name),
                defang_line(&release.tag_name)
            )
        },
    )
    .await
}

// ---------------------------------------------------------------------------- edit-asset

async fn edit_asset(cx: &mut Cx, a: &EditAssetArgs) -> Result<()> {
    let release = shared::release_by_tag(cx, &a.target.tag).await?;
    let asset = asset_named(&release, cx.repo()?, &a.name)?;
    // The asset's own name, which the lookup matched exactly: renaming `a.tgz` to `A.tgz` is a
    // change.
    if a.new_name.as_str() == asset.name {
        return Err(support::usage(format!(
            "the asset is already called {}",
            crate::output::table::defang_quoted(&asset.name)
        )));
    }
    // Gitea would accept the duplicate, and a release with two files of one name serves one of
    // them at random. Compared as `release download` compares them, ignoring case: two names
    // that are one file on a case-insensitive disk could not both be downloaded. The asset
    // itself does not count, so `a.tgz` can become `A.tgz`.
    let clash = release
        .assets
        .iter()
        .find(|other| other.id != asset.id && same_asset_name(&other.name, a.new_name.as_str()));
    if let Some(clash) = clash {
        // raw on purpose: the names go into a printed command, which `Command` defangs
        return Err(support::usage(format!(
            "{} already has an asset called {}; delete it first with `{}`",
            defang_line(&release.tag_name),
            crate::output::table::defang_quoted(&clash.name),
            hint_command(cx, "release delete-asset", &[&release.tag_name, &clash.name])?
        )));
    }
    let body = gitea_model::EditAttachmentOptions { name: Some(a.new_name.to_string()) };
    let renamed = cx
        .api
        .repo()
        .edit_release_attachment(cx.owner()?, cx.name()?, release.id.get(), asset.id.get(), &body)
        .await?;
    cx.emit.one_text(&renamed, |_| {
        format!(
            "Renamed asset {} to {} on {}\n",
            crate::output::table::defang_quoted(&asset.name),
            crate::output::table::defang_quoted(&renamed.name),
            defang_line(&release.tag_name)
        )
    })
}

/// A release's asset, called by its name.
const ASSET: resolve::Noun = resolve::Noun {
    one: "asset",
    many: "assets",
    called: "called",
    keys: "names",
    field: "name",
    prose: false,
};

/// The one asset of `release` (of `repo`) called exactly `name`, case included, for the commands
/// that delete or rename one: a release can hold `a.tgz` and `A.tgz`, and a deletion typed a
/// second time must not find the other. A name that matches only ignoring case is refused with
/// the asset it would have been. Several of one name (Gitea accepts two) are refused with the
/// by-id commands, since a name cannot tell them apart.
fn asset_named<'a>(release: &'a Release, repo: &RepoSlug, name: &str) -> Result<&'a Attachment> {
    let miss = match resolve::pick(&release.assets, name, |a| a.name.as_str(), Matching::Exact) {
        Ok(hit) => return Ok(hit),
        Err(miss) => miss,
    };
    let near: Vec<String> = release
        .assets
        .iter()
        .filter(|a| same_asset_name(&a.name, name))
        .map(|a| crate::output::table::defang_quoted(&a.name))
        .collect();
    if matches!(miss, resolve::Miss::None { .. }) && !near.is_empty() {
        return Err(support::usage(format!(
            "{} has no asset called exactly {}; did you mean {}?",
            defang_line(&release.tag_name),
            crate::output::table::defang_quoted(name),
            near.join(" or ")
        )));
    }
    let collection = assets_route(repo, release);
    Err(miss.into_error(ASSET, name, &release.tag_name, &collection, |a| a.id.to_string()))
}

/// The API route `release`'s assets live at, for the commands that reach one by id.
fn assets_route(repo: &RepoSlug, release: &Release) -> String {
    // raw on purpose: an API route built from the repository as the user named it
    format!("repos/{}/{}/releases/{}/assets", repo.owner, repo.name, release.id)
}

// -------------------------------------------------------------------------------- upload

async fn upload(cx: &mut Cx, a: &UploadArgs) -> Result<()> {
    if a.name.is_some() && a.assets.len() > 1 {
        return Err(support::usage(
            "--name renames one asset, so it cannot be used with several files",
        ));
    }
    for path in &a.assets {
        transfer::check_readable(path)?;
    }
    let rename = a.name.as_ref().map(AttachmentName::as_str);
    let names = upload_names(cx, &a.assets, rename, &a.target.tag, false)?;
    let release = shared::release_by_tag(cx, &a.target.tag).await?;
    // Every name is checked against the release before the first upload, so a refusal (exit 2)
    // still means nothing was sent.
    if !a.clobber {
        let taken = a.assets.iter().zip(&names).find(|(_, name)| {
            release.assets.iter().any(|asset| same_asset_name(&asset.name, name))
        });
        if let Some((path, name)) = taken {
            return Err(asset_taken(name, path));
        }
    }

    let run = Run { clobber: a.clobber, created: false };
    let uploaded = upload_all(cx, &release, &a.assets, &names, run, &release.assets).await?;

    cx.emit.one_text(&uploaded, |_| {
        uploaded
            .iter()
            .map(|asset| {
                format!(
                    "Uploaded {} ({})\n",
                    defang_line(&asset.name),
                    support::size::human(asset.size)
                )
            })
            .collect()
    })
}

/// The asset name each file uploads as (`rename`, else its basename), refusing two files that
/// would upload as one name: two assets of one name are served at random. Checked before
/// anything is sent; the refusal's command uploads to release `tag` of `cx`'s repository, which
/// `creating` it does not exist yet.
fn upload_names(
    cx: &Cx,
    paths: &[PathBuf],
    rename: Option<&str>,
    tag: &str,
    creating: bool,
) -> Result<Vec<String>> {
    let names =
        paths.iter().map(|path| transfer::upload_name(path, rename)).collect::<Result<Vec<_>>>()?;
    for (i, name) in names.iter().enumerate() {
        if let Some(j) = names[..i].iter().position(|earlier| same_asset_name(earlier, name)) {
            return Err(support::usage(format!(
                "{} and {} would both be uploaded as {}; {}upload one of them on its own \
                 under another name with `{}`",
                paths[j].display(),
                paths[i].display(),
                crate::output::table::defang_quoted(name),
                if creating { "create the release without one of them, then " } else { "" },
                hint_command(cx, "release upload", &[tag, &paths[i].display().to_string()])?
                    .flag("--name <NEW>"),
            )));
        }
    }
    Ok(names)
}

/// Whether two asset names are one asset name: ignoring case, the rule `release download`
/// applies, because a case-insensitive disk saves both to one file.
fn same_asset_name(a: &str, b: &str) -> bool {
    support::resolve::same_name_ci(a, b)
}

/// Uploading `path` as `name`, which the release already has, without `--clobber`.
///
/// `Usage`, not `ErrorKind::Conflict`: nothing has been sent, so a headline saying the *server*
/// refused a conflict would point at the wrong place.
fn asset_taken(name: &str, path: &Path) -> Error {
    support::usage(format!(
        "an asset called {} is already attached to this release (uploading {}); pass \
         --clobber to replace it",
        crate::output::table::defang_quoted(name),
        path.display()
    ))
}

/// How a run of uploads came about, for what its error says when it stops partway.
#[derive(Debug, Clone, Copy)]
struct Run {
    /// `--clobber`, which the command finishing the job needs too.
    clobber: bool,
    /// `release create` made the release first: a failure, even on the first file, leaves it.
    created: bool,
}

/// Upload each of `paths` as its name in `names`, in order.
///
/// A dry run withholds every write: each is previewed in turn rather than the run stopping at
/// the first, and the run then ends as that first withheld write. A failure that leaves
/// something done (an earlier upload, the created release) keeps its own error and says so in a
/// hint; see [`stopped`].
async fn upload_all(
    cx: &Cx,
    release: &Release,
    paths: &[PathBuf],
    names: &[String],
    run: Run,
    existing: &[Attachment],
) -> Result<Vec<Attachment>> {
    let mut uploaded = Vec::new();
    let mut withheld = None;
    for (i, (path, name)) in paths.iter().zip(names).enumerate() {
        match upload_one(cx, release, path, name, run.clobber, existing, names).await {
            Ok(asset) => uploaded.push(asset),
            Err(e) if gitea_core::dry_run::withheld(&e) => {
                withheld.get_or_insert(e);
            }
            Err(e) => {
                // Alone, the first file's failure is the command's own, unless the release was
                // made for it, or it is a replace that stopped (partway, or on the quota) with
                // files still to go, which the hint names.
                let partly = matches!(e.kind(), ErrorKind::PartlyDone { .. });
                let advised = quota_replace(run, replaces(existing, name), &e);
                let more = i + 1 < paths.len();
                if uploaded.is_empty() && !run.created && !((partly || advised) && more) {
                    return Err(e);
                }
                return Err(stopped(cx, release, &uploaded, &paths[i..], run, advised, e)?);
            }
        }
    }
    match withheld {
        Some(e) => Err(e),
        None => Ok(uploaded),
    }
}

/// Whether the asset `name` would replace any of `existing`: under `--clobber`, its upload is a
/// replace.
fn replaces(existing: &[Attachment], name: &str) -> bool {
    existing.iter().any(|a| same_asset_name(&a.name, name))
}

/// Whether `e` stopped a `--clobber` replace (`replacing`: the file had an asset of its name) on
/// the quota: that replace's own hint covers the file. A new file in a `--clobber` run is an
/// upload like any other, and gets no such hint.
fn quota_replace(run: Run, replacing: bool, e: &Error) -> bool {
    run.clobber && replacing && matches!(e.kind(), ErrorKind::QuotaExceeded { .. })
}

/// A run of uploads that stopped at `rest[0]` with `e`, after the release was made (`run`) or
/// `uploaded` went up.
///
/// The upload's own error stands, kind and all (a 413 keeps the server's words and the quota
/// remedy), with a hint saying what is done and the command that uploads the rest. When `e` is
/// itself partly done (a `--clobber` replace that stopped after its upload), the two merge into
/// one [`ErrorKind::PartlyDone`]: its steps and retries are kept, and the re-upload covers only
/// the files after it. `advised` says `rest[0]` was a replace the quota stopped, whose own hint
/// already covers it ([`quota_replace`]), so the re-upload starts after it too.
fn stopped(
    cx: &Cx,
    release: &Release,
    uploaded: &[Attachment],
    rest: &[PathBuf],
    run: Run,
    advised: bool,
    e: Error,
) -> Result<Error> {
    let tag = defang_line(&release.tag_name);
    let n = uploaded.len();
    let names =
        defang_line(&uploaded.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join(", "));
    let assets = format!("{n} asset{} ({names})", if n == 1 { "" } else { "s" });
    let so_far = match (run.created, n) {
        (true, 0) => Some(format!("release {tag} was created")),
        (true, _) => Some(format!("release {tag} was created, and {assets} uploaded")),
        (false, 0) => None,
        (false, _) => Some(format!("{assets} {} uploaded", if n == 1 { "was" } else { "were" })),
    };
    let upload_rest = |files: &[PathBuf]| -> Result<Option<Carried>> {
        if files.is_empty() {
            return Ok(None);
        }
        let files: Vec<String> = files.iter().map(|p| p.display().to_string()).collect();
        // The tag as it is: `hint_command` makes an operand safe to show, and a command built
        // from the defanged copy would name a tag that does not exist.
        let operands: Vec<&str> = std::iter::once(release.tag_name.as_str())
            .chain(files.iter().map(String::as_str))
            .collect();
        // A file named like a flag puts every operand after `--`, so it stays a file.
        let command = hint_command(cx, "release upload", &operands)?;
        Ok(Some(if run.clobber { command.flag("--clobber") } else { command }.into()))
    };
    if let ErrorKind::PartlyDone { what, done: inner, failed, retry } = e.kind() {
        let mut done: Vec<String> =
            run.created.then(|| format!("create release {tag}")).into_iter().collect();
        done.extend(uploaded.iter().map(|a| format!("upload {}", defang_line(&a.name))));
        done.extend(inner.iter().cloned());
        let mut retry = retry.clone();
        retry.extend(upload_rest(rest.get(1..).unwrap_or_default())?);
        let what = match so_far {
            Some(so_far) => format!("{so_far}, and {what}"),
            None => what.clone(),
        };
        return Ok(Error::new(ErrorKind::PartlyDone { what, done, failed: failed.clone(), retry }));
    }
    // A 413 on a `--clobber` replace carries its own advice for that file (the quota hint);
    // re-running it with the rest would only meet the same 413, so the rest starts after it.
    let (files, which) = if advised {
        (rest.get(1..).unwrap_or_default(), "the files after it")
    } else {
        (rest, "the rest")
    };
    let rest_note = upload_rest(files)?.map(|command| format!("upload {which} with `{command}`"));
    let note = so_far.into_iter().chain(rest_note).collect::<Vec<_>>().join("; ");
    let hint = match &e.ctx.hint {
        Some(hint) => format!("{note}\n{hint}"),
        None => note,
    };
    Ok(e.with_hint(hint))
}

async fn upload_one(
    cx: &Cx,
    release: &Release,
    path: &Path,
    name: &str,
    clobber: bool,
    existing: &[Attachment],
    run: &[String],
) -> Result<Attachment> {
    let olds: Vec<&Attachment> =
        existing.iter().filter(|a| same_asset_name(&a.name, name)).collect();
    if olds.is_empty() {
        return send(cx, release.id, path, name).await;
    }
    if !clobber {
        return Err(asset_taken(name, path));
    }
    replace(cx, release, path, name, &olds, existing, run).await
}

/// `--clobber`: `path` takes the place of `olds` (every asset of that name; Gitea accepts twins)
/// in the order that never leaves the release without one: the new file is uploaded under a
/// temporary name, then the old ones are deleted, then the new one is renamed. A failed upload
/// loses nothing; a failure after it is [`ErrorKind::PartlyDone`], naming the temporary asset
/// and the commands that finish the job.
///
/// A dry run previews all of it: the upload, each delete, and the rename of the asset the upload
/// would have made.
async fn replace(
    cx: &Cx,
    release: &Release,
    path: &Path,
    name: &str,
    olds: &[&Attachment],
    existing: &[Attachment],
    run: &[String],
) -> Result<Attachment> {
    let temp = temporary_name(name, existing, run);
    let tag = release.tag_name.as_str();
    let (owner, repo) = (cx.owner()?, cx.name()?);
    // `gea raw` takes the repository as positional words, so only the host is added.
    let delete_old = |old: &Attachment| {
        let (release, asset) = (release.id.to_string(), old.id.to_string());
        let operands = [owner, repo, release.as_str(), asset.as_str()];
        command_with("raw repo delete-release-attachment", &operands, Some(cx.host()), None)
    };
    // `Err` only for a dry run's withheld upload, which goes on to preview the rest.
    let new = match send(cx, release.id, path, &temp).await {
        Ok(new) => Ok(new),
        Err(e) if gitea_core::dry_run::withheld(&e) => Err(e),
        Err(e) if matches!(e.kind(), ErrorKind::QuotaExceeded { .. }) => {
            let delete_by_id = |old: &&Attachment| format!("`{}`", delete_old(old));
            let file = path.display().to_string();
            // raw on purpose: a printed command, which `hint_command` defangs
            let upload = format!(
                "`{}`",
                hint_command(cx, "release upload", &[tag, &file])?.flag_value("--name", name)
            );
            let hint = quota_hint(&e, olds, delete_by_id, &upload);
            return Err(e.with_hint(hint));
        }
        Err(e) => return Err(e),
    };
    let rename_command =
        hint_command(cx, "release edit-asset", &[tag, &temp])?.flag_value("--name", name);
    let mut done = vec![format!("upload {} as {temp}", path.display())];
    for (i, old) in olds.iter().enumerate() {
        let deleted = cx
            .api
            .repo()
            .delete_release_attachment(cx.owner()?, cx.name()?, release.id.get(), old.id.get())
            .await;
        match deleted {
            Ok(()) => {
                done.push(format!("delete the old {} (asset {})", defang_line(&old.name), old.id))
            }
            Err(e) if gitea_core::dry_run::withheld(&e) => {}
            Err(e) => {
                return Err(Error::new(ErrorKind::PartlyDone {
                    what: format!("{} was uploaded as {temp}", path.display()),
                    done,
                    failed: vec![(
                        format!("delete the old {} (asset {})", defang_line(&old.name), old.id),
                        StepFailure::from(&e),
                    )],
                    // Every old asset not yet deleted, by id: twins share a name, and a name
                    // would find only one of them.
                    retry: olds[i..]
                        .iter()
                        .map(|left| delete_old(left).into())
                        .chain([rename_command.into()])
                        .collect(),
                }));
            }
        }
    }
    let new = match new {
        Ok(new) => new,
        Err(withheld) => {
            // The asset the withheld upload would have made has no id yet: its rename is previewed
            // by hand, so the report shows every write the real run makes.
            let body = WithheldBody::Json(serde_json::json!({ "name": name }));
            support::preview_write(
                &cx.api,
                Method::PATCH,
                &format!(
                    "/repos/{}/{}/releases/{}/assets/<new asset>",
                    encode::seg(cx.owner()?)?,
                    encode::seg(cx.name()?)?,
                    release.id
                ),
                body,
            );
            return Err(withheld);
        }
    };
    let body = gitea_model::EditAttachmentOptions { name: Some(name.to_owned()) };
    cx.api
        .repo()
        .edit_release_attachment(cx.owner()?, cx.name()?, release.id.get(), new.id.get(), &body)
        .await
        .map_err(|e| {
            if gitea_core::dry_run::withheld(&e) {
                return e;
            }
            Error::new(ErrorKind::PartlyDone {
                what: format!("{} was uploaded as {temp}", path.display()),
                done,
                failed: vec![(format!("rename {temp} to {name}"), StepFailure::from(&e))],
                retry: vec![rename_command.into()],
            })
        })
}

/// `gea <words> <operands> --host <saved> -R owner/name`: a command a hint or a retry suggests
/// for this repository, with `operands` (data the user or the server named) quoted.
fn hint_command(cx: &Cx, words: &str, operands: &[&str]) -> Result<Command> {
    Ok(command_with(words, operands, Some(cx.host()), Some(cx.repo()?)))
}

/// What a 413 on `--clobber`'s first upload means for the old asset: unchanged, always. Only
/// when the server names a quota (both files must fit at once) does it say how to replace the
/// asset anyway, deleting `olds` by id (twins share a name) and then running `upload`: a 413 that
/// is a size limit would refuse the new file again, after the old one was gone.
fn quota_hint(
    e: &Error,
    olds: &[&Attachment],
    delete_by_id: impl Fn(&&Attachment) -> String,
    upload: &str,
) -> String {
    let ErrorKind::QuotaExceeded { server_message, .. } = e.kind() else { return String::new() };
    if !server_message.to_lowercase().contains("quota") {
        return "the old asset is unchanged: --clobber uploads the new file before deleting the \
                old one. The server did not say a quota refused it, so the file may instead be \
                over a size limit (the instance's attachment limit, or a proxy's), which \
                deleting the old one would not change"
            .to_owned();
    }
    format!(
        "the old asset is unchanged: --clobber uploads the new file before deleting the old one, \
         so both must fit the quota at once. To replace it anyway, losing the old one if the \
         upload then fails, delete it with {} and then upload with {upload}",
        olds.iter().map(delete_by_id).collect::<Vec<_>>().join(" and ")
    )
}

/// A name for the new asset while the old one of `name` still exists: `gea-replacing-<name>`,
/// numbered when even that is taken on the release or by a file of this run (`run`).
///
/// A prefix, never a suffix: Gitea checks an upload's extension against the instance's allowed
/// attachment types, and `name.gea-replacing` would be refused where `name` is allowed.
fn temporary_name(name: &str, existing: &[Attachment], run: &[String]) -> String {
    let taken = |candidate: &str| {
        existing.iter().any(|a| same_asset_name(&a.name, candidate))
            || run.iter().any(|other| same_asset_name(other, candidate))
    };
    let first = format!("gea-replacing-{name}");
    (1..)
        .map(|n| if n == 1 { first.clone() } else { format!("gea-replacing-{n}-{name}") })
        .find(|candidate| !taken(candidate))
        .unwrap_or(first)
}

/// Upload `path` as `name` to `release`, streaming it from disk, with a progress bar on a
/// terminal.
///
/// **Errors are returned untouched.** A 413 here is `ErrorKind::QuotaExceeded`, which the
/// renderer turns into a message naming the quota and what to delete; replacing it with
/// "could not upload asset.tar.gz" would discard the only useful part.
async fn send(cx: &Cx, release: ReleaseId, path: &Path, name: &str) -> Result<Attachment> {
    let query = gitea_client::query::RepoCreateReleaseAttachmentQuery::default().with_name(name);
    let (owner, repo) = (cx.owner()?, cx.name()?);
    transfer::upload(&cx.term, path, name, |part, progress| async move {
        let ops = cx.api.repo();
        ops.create_release_attachment(owner, repo, release.get(), Some(part), &query, progress)
            .await
    })
    .await
}

// ------------------------------------------------------------------------------ download

async fn download(cx: &mut Cx, globals: &GlobalOpts, a: &DownloadArgs) -> Result<()> {
    if let Some(format) = a.archive {
        return download_archive(cx, globals, a, format).await;
    }

    let release = shared::release_for(cx, a.target.tag.as_deref()).await?;
    let collection = assets_route(cx.repo()?, &release);
    let assets = Holder { noun: ASSET, name: &release.tag_name, collection: &collection };
    let wanted = transfer::select(&assets, &release.assets, &a.pattern)?;
    if wanted.is_empty() {
        // Not an error when the release simply has no assets; a pattern that matched nothing
        // already was one, inside `select`.
        support::note(&cx.term, &format!("{} has no assets", defang_line(&release.tag_name)));
        return Ok(());
    }
    a.save.check_count(&assets, wanted.len())?;

    // Every destination is checked before the first is written, so a refusal of one already on
    // disk (exit 2) means nothing was written.
    let mut todo = Vec::with_capacity(wanted.len());
    for asset in wanted {
        let dest = a.save.destination(&asset.name)?;
        if a.save.proceed(&cx.term, &dest)? {
            todo.push((asset, dest));
        }
    }
    for (asset, dest) in todo {
        let url = &asset.browser_download_url;
        let mut sink = transfer::Sink {
            debug: cx.is_debug(),
            emit: &mut cx.emit,
            term: &cx.term,
            force: globals.force,
        };
        let named = (gitea_core::error::Resource::Asset, asset.name.as_str());
        sink.fetch(&cx.api, url, &dest, named, Some(asset.size as u64)).await?;
    }
    Ok(())
}

async fn download_archive(
    cx: &mut Cx,
    globals: &GlobalOpts,
    a: &DownloadArgs,
    format: Archive,
) -> Result<()> {
    // `{tag}.zip` / `{tag}.tar.gz` — the format is part of the path, and this is one of the few
    // API routes that answers with bytes rather than JSON.
    let tag = match &a.target.tag {
        Some(tag) => tag.clone(),
        None => shared::release_for(cx, None).await?.tag_name,
    };
    let name = format!("{tag}.{}", format.suffix());
    let dest = a.save.destination(&name)?;
    if !a.save.proceed(&cx.term, &dest)? {
        return Ok(());
    }
    let (mime, mut body) =
        cx.api.repo().get_archive(cx.owner()?, cx.name()?, &name, &Default::default()).await?;
    let mut sink = transfer::Sink {
        debug: cx.is_debug(),
        emit: &mut cx.emit,
        term: &cx.term,
        force: globals.force,
    };
    sink.save(mime.as_str(), &mut body, &dest, &name, None).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::capture::Buffer;
    use gitea_core::error::ErrorKind;
    use gitea_core::http::transport::Canned;
    use gitea_core::http::{Auth, Client, FakeTransport, RetryPolicy};
    use std::sync::Arc;

    macro_rules! method {
        ($name:literal) => {
            $name.parse().expect("a valid HTTP method")
        };
    }

    /// **Security.** Bug this prevents: a release's name, tag, author, notes, asset names or
    /// URL reaching the terminal as the server sent them, so a release could hide text or fake
    /// a link. Every one is defanged; the notes keep their lines.
    #[test]
    fn release_view_defangs_what_the_server_sent() {
        let h = crate::cmd::support::testing::HOSTILE;
        let release: Release = serde_json::from_value(serde_json::json!({
            "id": 1,
            "tag_name": format!("v1{h}"),
            "name": format!("name{h}"),
            "body": format!("first line\nsecond{h}"),
            "author": {"login": format!("eve{h}")},
            "html_url": format!("https://git.example.org/o/r/releases/v1{h}"),
            "assets": [{"id": 2, "name": format!("a.tgz{h}"), "size": 3}],
        }))
        .expect("a release");
        for term in [crate::cmd::support::testing::plain_tty(), Term::piped()] {
            let out = view_text(&term, &release);
            crate::cmd::support::testing::assert_inert(&out);
            assert!(out.contains("first line\n"), "{out}");
        }
    }

    /// Bug this prevents: a release's title shown through the name filter, which escapes every
    /// zero-width joiner, so `Family 👨‍👩‍👧` came out with `\u{200d}` between the faces. A
    /// title is prose: a joiner that joins stays, in the view and in the list.
    #[test]
    fn a_release_title_keeps_its_emoji() {
        let family = "Family \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}";
        let release: Release = serde_json::from_value(serde_json::json!({
            "id": 1, "tag_name": "v1", "name": family,
        }))
        .expect("a release");
        let out = view_text(&crate::cmd::support::testing::plain_tty(), &release);
        assert!(out.contains(family), "{out:?}");
    }

    fn cx(fake: Arc<FakeTransport>, buf: &Buffer, globals: &GlobalOpts, term: Term) -> Cx {
        let client = Client::builder("https://git.example.org", Auth::token("t"))
            .transport(fake)
            .retry(RetryPolicy { max: 1, ..RetryPolicy::default() })
            .build()
            .expect("a well-formed base URL");
        let api = gitea_client::Api::new(client);
        let slug = Some(RepoSlug::new("perf3ct", "gea"));
        Cx::for_test(api, slug, term, globals, gitea_client::fields::FIELDS_RELEASE, buf)
    }

    fn text(buf: &Buffer) -> String {
        buf.text()
    }

    const RELEASE: &str = r#"{
        "id": 3, "tag_name": "v1.0.0", "name": "First", "draft": false, "prerelease": false,
        "body": "notes here", "html_url": "https://git.example.org/perf3ct/gea/releases/tag/v1.0.0",
        "author": {"login": "alice"},
        "assets": [
            {"id": 11, "name": "gea-x86_64.tar.gz", "size": 2048, "download_count": 7,
             "browser_download_url": "https://git.example.org/perf3ct/gea/releases/download/v1.0.0/gea-x86_64.tar.gz"},
            {"id": 12, "name": "checksums.txt", "size": 64, "download_count": 1,
             "browser_download_url": "https://git.example.org/perf3ct/gea/releases/download/v1.0.0/checksums.txt"}
        ]
    }"#;

    fn by_tag() -> FakeTransport {
        FakeTransport::new().on(
            method!("GET"),
            "/api/v1/repos/perf3ct/gea/releases/tags/v1.0.0",
            Canned::json(200, RELEASE),
        )
    }

    /// [`by_tag`] with the repository's git tags listed, none of them: what `create` reads first.
    fn by_tag_untagged() -> FakeTransport {
        by_tag().on(
            method!("GET"),
            "/api/v1/repos/perf3ct/gea/git/refs/tags",
            Canned::json(200, "[]"),
        )
    }

    #[tokio::test]
    async fn view_renders_notes_and_an_asset_table() {
        let fake = Arc::new(by_tag());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake, &buf, &globals, Term::tty(80));
        view(
            &mut cx,
            &ViewArgs { target: MaybeTagArgs { tag: Some("v1.0.0".to_owned()) }, web: false },
        )
        .await
        .unwrap();
        insta::assert_snapshot!("view_human", text(&buf));
    }

    /// The list on a terminal: padded columns and the counted banner.
    #[tokio::test]
    async fn list_renders_a_table_with_a_banner_on_a_terminal() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("GET"),
                    "/api/v1/settings/api",
                    Canned::json(200, r#"{"max_response_items":50}"#),
                )
                .on_sequence(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/gea/releases",
                    Vec::from([
                        Canned::json(200, format!("[{RELEASE}]")),
                        Canned::json(200, "[]".to_owned()),
                    ]),
                ),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake, &buf, &globals, Term::tty(80));
        let args = ListArgs { limit: None, draft: None, prerelease: None, order: None };
        list(&mut cx, &globals, &args).await.unwrap();
        insta::assert_snapshot!("list_human", text(&buf));
    }

    /// Bug this prevents: a missing tag reported without its request. Re-pointing the 404 at
    /// the release the user named rebuilt the error from scratch, which dropped the `request:`
    /// line and the status along with the classifier's work.
    #[tokio::test]
    async fn a_missing_release_names_the_tag_and_keeps_the_request() {
        let fake = Arc::new(listing(
            FakeTransport::new()
                .on(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/gea/releases/tags/v9",
                    Canned::json(
                        404,
                        r#"{"message":"Not Found","url":"https://git.example.org/api/swagger"}"#,
                    ),
                )
                .on(method!("GET"), "/api/v1/repos/perf3ct/gea", Canned::json(200, "{}")),
            "[]",
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake, &buf, &globals, Term::piped());
        let e = view(
            &mut cx,
            &ViewArgs { target: MaybeTagArgs { tag: Some("v9".to_owned()) }, web: false },
        )
        .await
        .unwrap_err();
        assert_eq!(e.exit_code(), 5);
        let ErrorKind::ResourceNotFound { kind, id, .. } = e.kind() else {
            panic!("expected ResourceNotFound, got {:?}", e.kind());
        };
        assert_eq!((*kind, id.as_str()), (gitea_core::error::Resource::Release, "v9"));
        assert_eq!(e.ctx.status, Some(404));
        assert_eq!(e.ctx.path.as_deref(), Some("/api/v1/repos/perf3ct/gea/releases/tags/v9"));
    }

    /// Bug this prevents: `--verify-tag` turning the server's 404 into a usage error (exit 2),
    /// so a script testing for "not found" (5) missed it, and the request line was lost.
    #[test]
    fn an_unverified_tag_stays_a_not_found_and_says_how_to_fix_it() {
        let e = Error::new(ErrorKind::ResourceNotFound {
            kind: gitea_core::error::Resource::Tag,
            id: "v9".into(),
            slug: Some(RepoSlug::new("perf3ct", "gea")),
            org: None,
            server_message: None,
        })
        .with_ctx(gitea_core::error::RequestCtx { status: Some(404), ..Default::default() });
        let e = unverified_tag(e, Some(&RepoSlug::new("perf3ct", "gea")), "v9");
        assert_eq!(e.exit_code(), 5);
        assert_eq!(e.ctx.status, Some(404));
        let msg = gitea_core::error::render::render(&e, gitea_core::error::render::Color::Never);
        assert!(msg.contains("perf3ct/gea has no tag \"v9\"; push the tag first"), "{msg}");

        let other = unverified_tag(
            Error::new(ErrorKind::Forbidden { server_message: "no".into() }),
            None,
            "v9",
        );
        assert!(other.ctx.hint.is_none(), "only a not-found is explained");
    }

    #[tokio::test]
    async fn view_json_projects_fields() {
        let fake = Arc::new(by_tag());
        let buf = Buffer::default();
        let globals = GlobalOpts {
            json: Some("tag_name,draft,prerelease".to_owned()),
            ..GlobalOpts::default()
        };
        let mut cx = cx(fake, &buf, &globals, Term::piped());
        view(
            &mut cx,
            &ViewArgs { target: MaybeTagArgs { tag: Some("v1.0.0".to_owned()) }, web: false },
        )
        .await
        .unwrap();
        insta::assert_snapshot!("view_json", text(&buf));
    }

    /// Bug this prevents: `release edit -n notes` on a **draft** release publishing it, which is
    /// what `EditReleaseOption` does — it serialises `draft: false` whether or not the user said
    /// anything about drafts.
    #[tokio::test]
    async fn edit_sends_only_what_was_asked_for() {
        let fake = Arc::new(by_tag().on(
            method!("PATCH"),
            "/api/v1/repos/perf3ct/gea/releases/3",
            Canned::json(200, RELEASE),
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = EditArgs {
            target: TagArgs { tag: "v1.0.0".to_owned() },
            title: None,
            notes: Some("new notes".to_owned()),
            notes_file: None,
            editor: false,
            commitish: None,
            draft: None,
            prerelease: None,
            new_tag: None,
        };
        edit(&mut cx, &args).await.unwrap();
        let patch = fake.calls_to(&method!("PATCH"), "/api/v1/repos/perf3ct/gea/releases/3");
        assert_eq!(patch[0].body_str(), r#"{"body":"new notes"}"#);
    }

    /// Bug this prevents: uploading a second asset with a name that is already taken, leaving a
    /// release with two files called the same thing and a download that picks one at random.
    #[tokio::test]
    async fn uploading_over_an_existing_asset_needs_clobber() {
        let fake = Arc::new(by_tag());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("checksums.txt");
        std::fs::write(&path, b"deadbeef").unwrap();

        let args = UploadArgs {
            target: TagArgs { tag: "v1.0.0".to_owned() },
            assets: Vec::from([path.clone()]),
            clobber: false,
            name: None,
        };
        let e = upload(&mut cx, &args).await.unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("--clobber"), "{e}");
        assert!(e.to_string().contains("checksums.txt"), "{e}");
        assert!(
            fake.calls().iter().all(|c| c.method.as_str() != "POST"),
            "nothing is uploaded when the name is taken"
        );
    }

    /// `upload checksums.txt --clobber` over an existing `checksums.txt`, against `fake`.
    async fn clobber_checksums(fake: Arc<FakeTransport>) -> Result<()> {
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake, &buf, &globals, Term::piped());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("checksums.txt");
        std::fs::write(&path, b"deadbeef").unwrap();
        let args = UploadArgs {
            target: TagArgs { tag: "v1.0.0".to_owned() },
            assets: Vec::from([path]),
            clobber: true,
            name: None,
        };
        upload(&mut cx, &args).await
    }

    const ASSETS: &str = "/api/v1/repos/perf3ct/gea/releases/3/assets";

    /// Bug this prevents: `--clobber` deleting the old asset before uploading the new one, so a
    /// failed upload (a 413, a dropped connection) left the release with neither. The new one is
    /// uploaded under a temporary name first, then the old one deleted, then the new one renamed.
    #[tokio::test]
    async fn clobber_uploads_first_then_deletes_then_renames() {
        let fake = Arc::new(
            by_tag()
                .on(
                    method!("POST"),
                    ASSETS,
                    Canned::json(
                        201,
                        r#"{"id": 20, "name": "gea-replacing-checksums.txt", "size": 8}"#,
                    ),
                )
                .on(
                    method!("DELETE"),
                    "/api/v1/repos/perf3ct/gea/releases/3/assets/12",
                    Canned::new(204),
                )
                .on(
                    method!("PATCH"),
                    "/api/v1/repos/perf3ct/gea/releases/3/assets/20",
                    Canned::json(200, r#"{"id": 20, "name": "checksums.txt", "size": 8}"#),
                ),
        );
        clobber_checksums(fake.clone()).await.unwrap();
        let writes: Vec<String> = fake
            .calls()
            .iter()
            .filter(|c| c.method.as_str() != "GET")
            .map(|c| format!("{} {}", c.method, c.path))
            .collect();
        assert_eq!(
            writes,
            [format!("POST {ASSETS}"), format!("DELETE {ASSETS}/12"), format!("PATCH {ASSETS}/20"),]
        );
        let post = &fake.calls_to(&method!("POST"), ASSETS)[0];
        assert_eq!(post.query_param("name"), Some("gea-replacing-checksums.txt"));
        let patch = fake.calls_to(&method!("PATCH"), &format!("{ASSETS}/20"));
        assert_eq!(patch[0].body_str(), r#"{"name":"checksums.txt"}"#);
    }

    /// Bug this prevents: the temporary name changing the file's extension, which an instance
    /// limiting release attachment types refuses, so `--clobber` could never succeed there; and
    /// a temporary name another file of the same run is about to take.
    #[test]
    fn a_temporary_name_keeps_the_extension_and_is_free() {
        assert_eq!(temporary_name("gea.tar.gz", &[], &[]), "gea-replacing-gea.tar.gz");
        let taken = [attachment_named("gea-replacing-a.tgz")];
        assert_eq!(temporary_name("a.tgz", &taken, &[]), "gea-replacing-2-a.tgz");
        let run = ["gea-replacing-a.tgz".to_owned()];
        assert_eq!(temporary_name("a.tgz", &[], &run), "gea-replacing-2-a.tgz");
    }

    fn attachment_named(name: &str) -> Attachment {
        serde_json::from_value(serde_json::json!({"id": 1, "name": name})).unwrap()
    }

    /// A quota too small for both files at once: the old asset is kept, and the error says why
    /// and how to replace it anyway.
    #[tokio::test]
    async fn a_clobber_over_quota_keeps_the_old_asset_and_says_how_to_replace_it() {
        let fake = Arc::new(by_tag().on(
            method!("POST"),
            ASSETS,
            Canned::json(413, r#"{"message":"quota exceeded"}"#),
        ));
        let e = clobber_checksums(fake).await.unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::QuotaExceeded { .. }), "{:?}", e.kind());
        let hint = e.ctx.hint.as_deref().unwrap_or_default();
        assert!(hint.contains("both must fit"), "{hint}");
        // By id (twins share a name), then the upload under the asset's own name.
        assert!(
            hint.contains(
                "`gea raw repo delete-release-attachment perf3ct gea 3 12 --host git.example.org`"
            ),
            "{hint}"
        );
        assert!(
            hint.contains("--host git.example.org -R perf3ct/gea --name checksums.txt`"),
            "{hint}"
        );
    }

    /// Bug this prevents: `upload v1 a b --clobber` stopping on the quota at `a`, the first
    /// file, with only `a`'s advice, so `b` was never named. The hint gives the command for the
    /// files after it, which leaves `a` to its own advice.
    #[tokio::test]
    async fn a_quota_stop_on_the_first_replace_names_the_files_after_it() {
        let fake = Arc::new(by_tag().on(
            method!("POST"),
            ASSETS,
            Canned::json(413, r#"{"message":"quota exceeded"}"#),
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake, &buf, &globals, Term::piped());
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<PathBuf> = ["checksums.txt", "b.bin"]
            .iter()
            .map(|name| {
                let path = dir.path().join(name);
                std::fs::write(&path, "x").unwrap();
                path
            })
            .collect();
        let args = UploadArgs {
            target: TagArgs { tag: "v1.0.0".to_owned() },
            assets: paths,
            clobber: true,
            name: None,
        };
        let e = upload(&mut cx, &args).await.unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::QuotaExceeded { .. }), "{:?}", e.kind());
        let hint = e.ctx.hint.as_deref().unwrap_or_default();
        assert!(
            hint.starts_with("upload the files after it with `gea release upload v1.0.0 ")
                && hint.contains("b.bin --host git.example.org -R perf3ct/gea --clobber`"),
            "{hint}"
        );
        assert!(hint.contains("both must fit"), "the file's own quota advice stays: {hint}");
    }

    /// Bug this prevents: the command for the files left after a stop built from the tag
    /// already defanged (`v1^I`), which names a tag that does not exist. The command gets the
    /// tag as it is, and `hint_command` makes it safe to show. (The printed text is the same
    /// either way, since showing a command defangs it; what the command holds is not.)
    #[tokio::test]
    async fn the_retry_command_names_the_tag_as_it_is() {
        let release = RELEASE.replace(r#""tag_name": "v1.0.0""#, r#""tag_name": "v1.0.0\tx""#);
        assert_ne!(release, RELEASE, "the canned release names its tag");
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/gea/releases/tags/v1.0.0%09x",
                    Canned::json(200, release),
                )
                .on_sequence(
                    method!("POST"),
                    ASSETS,
                    Vec::from([
                        Canned::json(201, r#"{"id": 30, "name": "a.bin"}"#),
                        Canned::json(413, r#"{"message":"quota exceeded"}"#),
                    ]),
                ),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake, &buf, &globals, Term::piped());
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<PathBuf> = ["a.bin", "b.bin"]
            .iter()
            .map(|name| {
                let path = dir.path().join(name);
                std::fs::write(&path, "x").unwrap();
                path
            })
            .collect();
        let args = UploadArgs {
            target: TagArgs { tag: "v1.0.0\tx".to_owned() },
            assets: paths,
            clobber: false,
            name: None,
        };
        let e = upload(&mut cx, &args).await.unwrap_err();
        let hint = e.ctx.hint.as_deref().unwrap_or_default();
        let rest = args.assets[1].display().to_string();
        let raw = hint_command(&cx, "release upload", &["v1.0.0\tx", &rest]).unwrap();
        assert!(hint.contains(&raw.to_string()), "{hint:?} should hold {raw}");
    }

    /// Bug this prevents: a `--clobber` run stopping on a 413 at a file that replaced nothing
    /// leaving that file out of the command for the rest, as if a replace's own advice covered
    /// it. Only a replace's file is skipped; a new file is in the retry.
    #[tokio::test]
    async fn a_quota_stop_on_a_new_file_in_a_clobber_run_retries_that_file() {
        let fake = Arc::new(by_tag().on_sequence(
            method!("POST"),
            ASSETS,
            Vec::from([
                Canned::json(201, r#"{"id": 30, "name": "a.bin"}"#),
                Canned::json(413, r#"{"message":"quota exceeded"}"#),
            ]),
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake, &buf, &globals, Term::piped());
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<PathBuf> = ["a.bin", "b.bin", "c.bin"]
            .iter()
            .map(|name| {
                let path = dir.path().join(name);
                std::fs::write(&path, "x").unwrap();
                path
            })
            .collect();
        let args = UploadArgs {
            target: TagArgs { tag: "v1.0.0".to_owned() },
            assets: paths,
            clobber: true,
            name: None,
        };
        let e = upload(&mut cx, &args).await.unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::QuotaExceeded { .. }), "{:?}", e.kind());
        let hint = e.ctx.hint.as_deref().unwrap_or_default();
        let retry = hint.split('`').nth(1).unwrap_or_default();
        assert!(hint.contains("upload the rest with `"), "{hint}");
        assert!(retry.contains("b.bin") && retry.contains("c.bin"), "{hint}");
        assert!(!retry.contains("a.bin"), "{hint}");
    }

    /// Bug this prevents: a 413 that is a size limit (a proxy's, or Gitea's attachment size)
    /// advised deleting the old asset first, after which the new file still could not upload and
    /// the asset was lost. Without the server naming a quota, nothing is advised to delete.
    #[tokio::test]
    async fn a_413_that_names_no_quota_advises_no_delete() {
        let fake = Arc::new(by_tag().on(
            method!("POST"),
            ASSETS,
            Canned::new(413).with_header("content-type", "text/html").with_body("Too Large"),
        ));
        let e = clobber_checksums(fake).await.unwrap_err();
        let hint = e.ctx.hint.as_deref().unwrap_or_default();
        assert!(hint.contains("is unchanged"), "{hint}");
        assert!(!hint.contains("delete"), "{hint}");
    }

    /// Bug this prevents: `upload v1 a b c` failing at `b` with only `b`'s error, so nobody was
    /// told `a` went up and `c` never did.
    #[tokio::test]
    async fn a_failure_partway_through_several_uploads_says_what_went_up() {
        let fake = Arc::new(by_tag().on_sequence(
            method!("POST"),
            ASSETS,
            Vec::from([
                Canned::json(201, r#"{"id": 30, "name": "a.bin"}"#),
                Canned::json(500, r#"{"message":"boom"}"#),
            ]),
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake, &buf, &globals, Term::piped());
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<PathBuf> = ["a.bin", "b.bin", "c.bin"]
            .iter()
            .map(|name| {
                let path = dir.path().join(name);
                std::fs::write(&path, "x").unwrap();
                path
            })
            .collect();
        let args = UploadArgs {
            target: TagArgs { tag: "v1.0.0".to_owned() },
            assets: paths,
            clobber: false,
            name: None,
        };
        let e = upload(&mut cx, &args).await.unwrap_err();
        // The upload's own error, kind and all (a 413 keeps its server message and remedy),
        // with what went up and the command for the rest as its hint.
        assert!(!matches!(e.kind(), ErrorKind::PartlyDone { .. }), "{:?}", e.kind());
        let hint = e.ctx.hint.as_deref().unwrap_or_default();
        assert!(hint.starts_with("1 asset (a.bin) was uploaded"), "{hint}");
        let retry = hint.split('`').nth(1).unwrap_or_default();
        assert!(retry.contains("b.bin") && retry.contains("c.bin"), "{hint}");
        assert!(!retry.contains("a.bin"), "{hint}");
        assert!(retry.starts_with("gea release upload v1.0.0 "), "{hint}");
        assert!(retry.ends_with(" --host git.example.org -R perf3ct/gea"), "{hint}");
    }

    /// Bug this prevents: the first file's `--clobber` replace stopping after its upload
    /// returning only its own steps, so the files after it were never uploaded nor mentioned.
    #[tokio::test]
    async fn a_first_replace_stopping_partway_still_names_the_files_after_it() {
        let fake = Arc::new(
            by_tag()
                .on(
                    method!("POST"),
                    ASSETS,
                    Canned::json(201, r#"{"id": 31, "name": "gea-replacing-checksums.txt"}"#),
                )
                .on(
                    method!("DELETE"),
                    "/api/v1/repos/perf3ct/gea/releases/3/assets/12",
                    Canned::new(204),
                )
                .on(
                    method!("PATCH"),
                    "/api/v1/repos/perf3ct/gea/releases/3/assets/31",
                    Canned::json(500, r#"{"message":"boom"}"#),
                ),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake, &buf, &globals, Term::piped());
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<PathBuf> = ["checksums.txt", "c.bin"]
            .iter()
            .map(|name| {
                let path = dir.path().join(name);
                std::fs::write(&path, "x").unwrap();
                path
            })
            .collect();
        let args = UploadArgs {
            target: TagArgs { tag: "v1.0.0".to_owned() },
            assets: paths,
            clobber: true,
            name: None,
        };
        let e = upload(&mut cx, &args).await.unwrap_err();
        let ErrorKind::PartlyDone { what, retry, .. } = e.kind() else { panic!("{:?}", e.kind()) };
        assert!(what.contains("gea-replacing-checksums.txt"), "{what}");
        assert_eq!(retry.len(), 2, "{retry:?}");
        assert!(retry[1].to_string().contains("c.bin"), "{retry:?}");
    }

    /// Bug this prevents: a `--clobber` run stopping partway advising a retry without
    /// `--clobber` (refused at once), and losing the commands that finish a replace that itself
    /// stopped partway (the temporary asset's rename).
    #[tokio::test]
    async fn a_clobber_run_stopping_partway_keeps_clobber_and_the_replace_steps() {
        let fake = Arc::new(
            by_tag()
                .on_sequence(
                    method!("POST"),
                    ASSETS,
                    Vec::from([
                        Canned::json(201, r#"{"id": 30, "name": "a.bin"}"#),
                        Canned::json(201, r#"{"id": 31, "name": "gea-replacing-checksums.txt"}"#),
                    ]),
                )
                .on(
                    method!("DELETE"),
                    "/api/v1/repos/perf3ct/gea/releases/3/assets/12",
                    Canned::new(204),
                )
                .on(
                    method!("PATCH"),
                    "/api/v1/repos/perf3ct/gea/releases/3/assets/31",
                    Canned::json(500, r#"{"message":"boom"}"#),
                ),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake, &buf, &globals, Term::piped());
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<PathBuf> = ["a.bin", "checksums.txt", "c.bin"]
            .iter()
            .map(|name| {
                let path = dir.path().join(name);
                std::fs::write(&path, "x").unwrap();
                path
            })
            .collect();
        let args = UploadArgs {
            target: TagArgs { tag: "v1.0.0".to_owned() },
            assets: paths,
            clobber: true,
            name: None,
        };
        let e = upload(&mut cx, &args).await.unwrap_err();
        let ErrorKind::PartlyDone { failed, retry, .. } = e.kind() else {
            panic!("{:?}", e.kind())
        };
        assert_eq!(failed[0].0, "rename gea-replacing-checksums.txt to checksums.txt");
        let retry: Vec<String> = retry.iter().map(ToString::to_string).collect();
        assert!(
            retry[0].starts_with("gea release edit-asset v1.0.0 gea-replacing-checksums.txt"),
            "{retry:?}"
        );
        assert_eq!(retry.len(), 2, "{retry:?}");
        assert!(retry[1].contains("c.bin") && retry[1].ends_with(" --clobber"), "{retry:?}");
        assert!(!retry[1].contains("checksums.txt"), "{retry:?}");
    }

    /// Bug this prevents: `create v1 big.tgz` failing on the upload with only the upload's
    /// error, never saying a published, empty v1 now exists.
    #[tokio::test]
    async fn a_failed_upload_after_create_says_the_release_was_created() {
        let fake = Arc::new(
            by_tag_untagged()
                .on(
                    method!("POST"),
                    "/api/v1/repos/perf3ct/gea/releases",
                    Canned::json(201, RELEASE),
                )
                .on(method!("POST"), ASSETS, Canned::json(500, r#"{"message":"boom"}"#)),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake, &buf, &globals, Term::piped());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.tgz");
        std::fs::write(&path, "x").unwrap();
        let mut args = create_args("v1.0.0");
        args.assets = vec![path];
        let e = create(&mut cx, &args).await.unwrap_err();
        assert!(!matches!(e.kind(), ErrorKind::PartlyDone { .. }), "{:?}", e.kind());
        let hint = e.ctx.hint.as_deref().unwrap_or_default();
        assert!(hint.starts_with("release v1.0.0 was created"), "{hint}");
        assert!(hint.contains("`gea release upload v1.0.0 "), "{hint}");
    }

    /// A quota 413 on a later file's replace: the quota hint covers that file, so the command
    /// for the rest starts after it rather than meeting the same 413 again.
    #[tokio::test]
    async fn a_quota_stop_partway_through_a_clobber_run_leaves_that_file_to_its_hint() {
        let fake = Arc::new(by_tag().on_sequence(
            method!("POST"),
            ASSETS,
            Vec::from([
                Canned::json(201, r#"{"id": 30, "name": "a.bin"}"#),
                Canned::json(413, r#"{"message":"quota exceeded"}"#),
            ]),
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake, &buf, &globals, Term::piped());
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<PathBuf> = ["a.bin", "checksums.txt", "c.bin"]
            .iter()
            .map(|name| {
                let path = dir.path().join(name);
                std::fs::write(&path, "x").unwrap();
                path
            })
            .collect();
        let args = UploadArgs {
            target: TagArgs { tag: "v1.0.0".to_owned() },
            assets: paths,
            clobber: true,
            name: None,
        };
        let e = upload(&mut cx, &args).await.unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::QuotaExceeded { .. }), "{:?}", e.kind());
        let hint = e.ctx.hint.as_deref().unwrap_or_default();
        let rest = hint.split("upload the files after it with `").nth(1).unwrap_or_default();
        let rest = rest.split('`').next().unwrap_or_default();
        assert!(rest.contains("c.bin") && !rest.contains("checksums.txt"), "{hint}");
        assert!(hint.contains("both must fit"), "the file's own quota advice stays: {hint}");
    }

    /// Bug this prevents: a failed delete of one old asset retrying only that one, so a twin
    /// still clashed with the rename; every old asset left is deleted by id.
    #[tokio::test]
    async fn a_failed_delete_while_clobbering_retries_every_old_asset_by_id() {
        let release = RELEASE.replace(
            r#"{"id": 12, "name": "checksums.txt""#,
            r#"{"id": 13, "name": "CHECKSUMS.TXT", "size": 1}, {"id": 12, "name": "checksums.txt""#,
        );
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/gea/releases/tags/v1.0.0",
                    Canned::json(200, release),
                )
                .on(
                    method!("POST"),
                    ASSETS,
                    Canned::json(201, r#"{"id": 20, "name": "gea-replacing-checksums.txt"}"#),
                )
                .on(
                    method!("DELETE"),
                    "/api/v1/repos/perf3ct/gea/releases/3/assets/13",
                    Canned::json(500, r#"{"message":"boom"}"#),
                ),
        );
        let e = clobber_checksums(fake).await.unwrap_err();
        let ErrorKind::PartlyDone { retry, .. } = e.kind() else { panic!("{:?}", e.kind()) };
        let retry: Vec<String> = retry.iter().map(ToString::to_string).collect();
        assert_eq!(
            retry,
            [
                "gea raw repo delete-release-attachment perf3ct gea 3 13 --host git.example.org",
                "gea raw repo delete-release-attachment perf3ct gea 3 12 --host git.example.org",
                "gea release edit-asset v1.0.0 gea-replacing-checksums.txt --host git.example.org \
                 -R perf3ct/gea --name checksums.txt",
            ]
        );
    }

    /// A failed upload under `--clobber` leaves the old asset in place: nothing was deleted.
    #[tokio::test]
    async fn a_failed_clobbering_upload_keeps_the_old_asset() {
        let fake = Arc::new(by_tag().on(
            method!("POST"),
            ASSETS,
            Canned::json(413, r#"{"message":"quota exceeded"}"#),
        ));
        let e = clobber_checksums(fake.clone()).await.unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::QuotaExceeded { .. }), "{:?}", e.kind());
        assert!(fake.calls().iter().all(|c| c.method.as_str() != "DELETE"), "nothing deleted");
    }

    /// The new asset is up and the old one gone, but the rename failed: a PartlyDone naming the
    /// temporary asset, with the command that finishes the job on this repository.
    #[tokio::test]
    async fn a_failed_rename_after_clobbering_names_the_temporary_asset() {
        let fake = Arc::new(
            by_tag()
                .on(
                    method!("POST"),
                    ASSETS,
                    Canned::json(
                        201,
                        r#"{"id": 20, "name": "gea-replacing-checksums.txt", "size": 8}"#,
                    ),
                )
                .on(
                    method!("DELETE"),
                    "/api/v1/repos/perf3ct/gea/releases/3/assets/12",
                    Canned::new(204),
                )
                .on(
                    method!("PATCH"),
                    "/api/v1/repos/perf3ct/gea/releases/3/assets/20",
                    Canned::json(500, r#"{"message":"boom"}"#),
                ),
        );
        let e = clobber_checksums(fake).await.unwrap_err();
        let ErrorKind::PartlyDone { what, failed, retry, .. } = e.kind() else {
            panic!("expected PartlyDone, got {:?}", e.kind());
        };
        assert!(what.contains("gea-replacing-checksums.txt"), "{what}");
        assert_eq!(failed[0].0, "rename gea-replacing-checksums.txt to checksums.txt");
        let retry: Vec<String> = retry.iter().map(ToString::to_string).collect();
        assert_eq!(
            retry,
            ["gea release edit-asset v1.0.0 gea-replacing-checksums.txt --host git.example.org \
              -R perf3ct/gea --name checksums.txt"]
        );
    }

    /// Bug this prevents: `release create v1 a.tgz --dry-run` previewing the release and none of
    /// the uploads that would follow it.
    #[tokio::test]
    async fn a_dry_run_of_create_previews_every_upload_with_its_size() {
        use gitea_core::dry_run::{DryRunTransport, Withheld, WithheldBody};
        let globals = GlobalOpts { dry_run: true, ..GlobalOpts::default() };
        crate::session::begin(&globals);
        let log = crate::session::dry_run().unwrap().log();
        let client = Client::builder("https://git.example.org", Auth::token("t"))
            .transport(Arc::new(DryRunTransport::new(Arc::new(by_tag_untagged()), log.clone())))
            .retry(RetryPolicy { max: 1, ..RetryPolicy::default() })
            .build()
            .unwrap();
        let buf = Buffer::default();
        let mut cx = Cx::for_test(
            gitea_client::Api::new(client),
            Some(RepoSlug::new("perf3ct", "gea")),
            Term::piped(),
            &GlobalOpts::default(),
            gitea_client::fields::FIELDS_RELEASE,
            &buf,
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.tgz");
        std::fs::write(&path, vec![0u8; 2048]).unwrap();
        let mut args = create_args("v9.0.0");
        args.assets = vec![path];
        let e = create(&mut cx, &args).await.unwrap_err();
        assert!(gitea_core::dry_run::withheld(&e), "{e}");
        let entries = log.entries();
        assert_eq!(entries.len(), 2, "the release and its one upload: {entries:?}");
        let Withheld::Request(upload) = &entries[1] else { panic!("{entries:?}") };
        assert_eq!(upload.method.as_str(), "POST");
        assert!(upload.url.ends_with("/releases/<new release>/assets"), "{}", upload.url);
        let WithheldBody::Described(text) = &upload.body else { panic!("{:?}", upload.body) };
        assert!(text.starts_with("a.tgz (2 KiB)"), "{text}");
    }

    /// The commands a release error suggests reach this repository wherever they are pasted.
    #[test]
    fn suggested_commands_carry_the_host_and_the_repository() {
        assert_eq!(
            home().delete_command("v1").to_string(),
            "gea raw repo delete-tag perf3ct gea v1 --host git.example.org"
        );
    }

    /// The asset download goes to the **web** root, because no API route serves the bytes.
    #[tokio::test]
    async fn an_asset_is_fetched_from_the_web_root_not_the_api() {
        let fake = Arc::new(by_tag().on_fn(
            method!("GET"),
            "/perf3ct/gea/releases/download/v1.0.0/checksums.txt",
            |_| Canned::new(200).with_header("content-type", "text/plain").with_body("deadbeef"),
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let dir = tempfile::tempdir().unwrap();
        let args = DownloadArgs {
            target: MaybeTagArgs { tag: Some("v1.0.0".to_owned()) },
            pattern: Vec::from(["checksums*".to_owned()]),
            archive: None,
            save: SaveArgs { dir: Some(dir.path().to_path_buf()), ..SaveArgs::default() },
        };
        download(&mut cx, &globals, &args).await.unwrap();

        let get = fake
            .calls()
            .into_iter()
            .find(|c| c.path.ends_with("checksums.txt"))
            .expect("the asset request");
        // From the web root, rather than asking the API for bytes it does not serve.
        assert_eq!(get.path, "/perf3ct/gea/releases/download/v1.0.0/checksums.txt", "{}", get.url);
        assert_eq!(std::fs::read(dir.path().join("checksums.txt")).unwrap(), b"deadbeef");
    }

    /// Bug this prevents: wrapping an upload failure in a local message. Gitea answers 413
    /// when a repository's quota is exhausted — counting LFS, packages **and** release assets
    /// together — and `ErrorKind::QuotaExceeded` renders that with the remedy. A local
    /// "could not upload x.tar.gz" would throw away both the reason and the remedy, and would
    /// also lose the 413's exit code.
    #[tokio::test]
    async fn a_413_reaches_the_user_as_quota_exceeded() {
        let fake = Arc::new(by_tag().on(
            method!("POST"),
            "/api/v1/repos/perf3ct/gea/releases/3/assets",
            Canned::json(413, r#"{"message":"quota exceeded"}"#),
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake, &buf, &globals, Term::piped());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new.tar.gz");
        std::fs::write(&path, b"payload").unwrap();
        let args = UploadArgs {
            target: TagArgs { tag: "v1.0.0".to_owned() },
            assets: Vec::from([path]),
            clobber: false,
            name: None,
        };
        let e = upload(&mut cx, &args).await.unwrap_err();
        assert!(
            matches!(&*e.kind, ErrorKind::QuotaExceeded { .. }),
            "a 413 must stay a quota error, not become a local message: {:?}",
            e.kind
        );
    }

    #[tokio::test]
    async fn a_pattern_that_matches_nothing_is_an_error_naming_the_assets() {
        let fake = Arc::new(by_tag());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake, &buf, &globals, Term::piped());
        let args = DownloadArgs {
            target: MaybeTagArgs { tag: Some("v1.0.0".to_owned()) },
            pattern: Vec::from(["*.deb".to_owned()]),
            archive: None,
            save: SaveArgs::default(),
        };
        let e = download(&mut cx, &globals, &args).await.unwrap_err();
        assert!(e.to_string().contains("checksums.txt"), "{e}");
    }

    /// Bug this prevents: every file opened after the first in one invocation being appended to
    /// instead of replaced, so `-D dir --clobber` left the second asset as the old bytes with
    /// the new ones tacked on.
    #[tokio::test]
    async fn clobbering_two_assets_replaces_both() {
        let fake =
            Arc::new(by_tag().fallback(Canned::bytes(200, "application/octet-stream", "NEW")));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        crate::session::begin(&globals);
        let mut cx = cx(fake, &buf, &globals, Term::piped());
        let dir = tempfile::tempdir().unwrap();
        for name in ["gea-x86_64.tar.gz", "checksums.txt"] {
            std::fs::write(dir.path().join(name), "OLD CONTENTS").unwrap();
        }
        let args = DownloadArgs {
            target: MaybeTagArgs { tag: Some("v1.0.0".to_owned()) },
            pattern: Vec::new(),
            archive: None,
            save: SaveArgs {
                dir: Some(dir.path().to_path_buf()),
                clobber: true,
                ..SaveArgs::default()
            },
        };
        download(&mut cx, &globals, &args).await.unwrap();
        for name in ["gea-x86_64.tar.gz", "checksums.txt"] {
            let got = std::fs::read_to_string(dir.path().join(name)).unwrap();
            assert_eq!(got, "NEW", "{name}");
        }
    }

    fn create_args(tag: &str) -> CreateArgs {
        CreateArgs {
            tag: tag.to_owned(),
            assets: Vec::new(),
            title: None,
            notes: Some(String::new()),
            notes_file: None,
            editor: false,
            generate_notes: false,
            draft: false,
            prerelease: false,
            target: None,
            verify_tag: false,
        }
    }

    /// Bug this prevents: `-D new-dir` created before anything was known to be written, so a
    /// download that failed (a 404 for the asset) left an empty directory behind.
    #[tokio::test]
    async fn a_failed_download_creates_no_directory() {
        let fake = Arc::new(by_tag().fallback(Canned::json(
            404,
            r#"{"message":"Not Found","url":"https://git.example.org/api/swagger"}"#,
        )));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake, &buf, &globals, Term::piped());
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("dl");
        let args = DownloadArgs {
            target: MaybeTagArgs { tag: Some("v1.0.0".to_owned()) },
            pattern: Vec::from(["checksums*".to_owned()]),
            archive: None,
            save: SaveArgs { dir: Some(target.clone()), ..SaveArgs::default() },
        };
        download(&mut cx, &globals, &args).await.unwrap_err();
        assert!(!target.exists(), "-D was created for a download that wrote nothing");
    }

    fn edit_args(tag: &str) -> EditArgs {
        EditArgs {
            target: TagArgs { tag: tag.to_owned() },
            title: None,
            notes: None,
            notes_file: None,
            editor: false,
            commitish: None,
            draft: None,
            prerelease: None,
            new_tag: None,
        }
    }

    const V2: &str = r#"{"id": 4, "tag_name": "v2.0.0", "name": "Second", "draft": false,
        "prerelease": false, "body": "", "html_url": "https://git.example.org/perf3ct/gea/releases/tag/v2.0.0",
        "assets": []}"#;

    /// Bug this prevents: deleting the first release and then stopping on a typo in the second,
    /// leaving the user to work out which half happened.
    #[tokio::test]
    async fn delete_checks_every_tag_before_deleting_any() {
        let fake = Arc::new(listing(
            by_tag().on(
                method!("GET"),
                "/api/v1/repos/perf3ct/gea/releases/tags/v9",
                Canned::json(
                    404,
                    r#"{"message":"Not Found","url":"https://git.example.org/api/swagger"}"#,
                ),
            ),
            &format!("[{RELEASE}]"),
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = DeleteArgs {
            tags: Vec::from(["v1.0.0".to_owned(), "v9".to_owned()]),
            cleanup_tag: false,
            yes: YesArg { yes: true },
        };
        let e = delete(&mut cx, &args).await.unwrap_err();
        let ErrorKind::TargetsFailed { failed, .. } = e.kind() else {
            panic!("expected TargetsFailed, got {:?}", e.kind());
        };
        assert_eq!(failed.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>(), ["v9"]);
        assert!(fake.calls().iter().all(|c| c.method.as_str() != "DELETE"), "nothing deleted");
    }

    const RELEASES: &str = "/api/v1/repos/perf3ct/gea/releases";
    const REFS: &str = "/api/v1/repos/perf3ct/gea/git/refs/tags";

    /// The git tags `tags`, as `GET …/git/refs/tags` lists them.
    fn refs(tags: &[&str]) -> Canned {
        let refs: Vec<_> =
            tags.iter().map(|t| serde_json::json!({"ref": format!("refs/tags/{t}")})).collect();
        Canned::json(200, serde_json::Value::from(refs).to_string())
    }

    /// `fake` with the releases `listed` (a JSON array) behind `GET …/releases`.
    fn listing(fake: FakeTransport, listed: &str) -> FakeTransport {
        fake.on(
            method!("GET"),
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        )
        .on_sequence(
            method!("GET"),
            RELEASES,
            Vec::from([Canned::json(200, listed.to_owned()), Canned::json(200, "[]")]),
        )
    }

    /// `fake` with the lists `--cleanup-tag` reads first: the git tags and the releases, `v1.0.0`
    /// and `v2.0.0` in both.
    fn with_tag_lists(fake: FakeTransport) -> FakeTransport {
        listing(
            fake.on(method!("GET"), REFS, refs(&["v1.0.0", "v2.0.0"])),
            &format!("[{RELEASE},{V2}]"),
        )
    }

    fn delete_args(tag: &str, cleanup_tag: bool) -> DeleteArgs {
        DeleteArgs { tags: Vec::from([tag.to_owned()]), cleanup_tag, yes: YesArg { yes: true } }
    }

    /// Bug this prevents: `release delete V1.0.0` deleting `v1.0.0`. Gitea finds a release by the
    /// lower case of its tag (`GetRelease`, models/repo/release.go), so its answer for one tag can
    /// be another's.
    #[tokio::test]
    async fn a_release_is_found_by_its_exact_tag_alone() {
        let upper = RELEASE.replace("v1.0.0", "V1.0.0").replace("\"id\": 3", "\"id\": 9");
        let forge = |listed: String| {
            let fake = FakeTransport::new()
                .on(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/gea/releases/tags/V1.0.0",
                    Canned::json(200, RELEASE),
                )
                .on(method!("DELETE"), "/api/v1/repos/perf3ct/gea/releases/9", Canned::new(204));
            Arc::new(listing(fake, &listed))
        };
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let fake = forge(format!("[{RELEASE}]"));
        let mut c = cx(fake.clone(), &buf, &globals, Term::piped());
        let e = delete(&mut c, &delete_args("V1.0.0", false)).await.unwrap_err();
        assert!(format!("{e:?}").contains("v1.0.0"), "names what Gitea found: {e:?}");
        assert!(fake.calls().iter().all(|c| c.method.as_str() != "DELETE"), "nothing deleted");

        let fake = forge(format!("[{RELEASE},{upper}]"));
        let mut c = cx(fake.clone(), &buf, &globals, Term::piped());
        delete(&mut c, &delete_args("V1.0.0", false)).await.expect("the exact one, by its id");
        let deleted: Vec<_> =
            fake.calls().into_iter().filter(|c| c.method.as_str() == "DELETE").collect();
        assert_eq!(deleted.len(), 1);
        assert_eq!(deleted[0].path, "/api/v1/repos/perf3ct/gea/releases/9");
    }

    /// Bug this prevents: a release `V1.0.0` not found, because Gitea comes to the tag `v1.0.0`
    /// first, which has no release, and answers 404.
    #[tokio::test]
    async fn a_release_behind_a_tag_of_another_case_is_found() {
        let upper = RELEASE.replace("v1.0.0", "V1.0.0").replace("\"id\": 3", "\"id\": 9");
        let fake = FakeTransport::new()
            .on(
                method!("GET"),
                "/api/v1/repos/perf3ct/gea/releases/tags/V1.0.0",
                Canned::json(
                    404,
                    r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
                ),
            )
            .on(
                method!("GET"),
                "/api/v1/repos/perf3ct/gea/releases/tags/v9",
                Canned::json(
                    404,
                    r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
                ),
            )
            .on(method!("GET"), "/api/v1/repos/perf3ct/gea", Canned::json(200, "{}"))
            .on(method!("GET"), REFS, refs(&["v1.0.0", "V1.0.0", "v2.0.0"]));
        let fake = Arc::new(listing(fake, &format!("[{upper}]")));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut c = cx(fake.clone(), &buf, &globals, Term::piped());
        let found = shared::release_by_tag(&c, "V1.0.0").await.expect("found in the list");
        assert_eq!(found.id.get(), 9);
        let listed = |fake: &FakeTransport| {
            fake.calls().iter().filter(|c| c.path == RELEASES && c.method.as_str() == "GET").count()
        };
        let before = listed(&fake);
        // Bug this prevents: every release paged through for a tag that is simply not there.
        // Gitea's 404 is only in doubt when a tag in another case could have shadowed it.
        let e = shared::release_by_tag(&c, "v9").await.unwrap_err();
        assert!(e.answered_not_found(), "{e:?}");
        assert_eq!(listed(&fake), before, "no twin of v9 among the tags: nothing to page");
        let _ = &mut c;
    }

    /// Bug this prevents: `delete v1.0.0 --cleanup-tag` deleting the git tag `V1.0.0`, and
    /// `create V1.0.0` making the release for the tag `v1.0.0`. Gitea finds the tag to delete,
    /// and the release to make, by the lower case of the name.
    #[tokio::test]
    async fn a_tag_that_differs_in_case_alone_stops_what_goes_by_name() {
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let fake = Arc::new(listing(
            by_tag().on(method!("GET"), REFS, refs(&["V1.0.0", "v1.0.0"])),
            &format!("[{RELEASE}]"),
        ));
        let mut c = cx(fake.clone(), &buf, &globals, Term::piped());
        let e = delete(&mut c, &delete_args("v1.0.0", true)).await.unwrap_err();
        assert!(format!("{e:?}").contains("also has a git tag V1.0.0"), "{e:?}");
        assert!(fake.calls().iter().all(|c| c.method.as_str() != "DELETE"), "nothing deleted");

        // A draft has no git tag, and is found by its tag all the same.
        let draft =
            RELEASE.replace("v1.0.0", "V1.0.0").replace("\"draft\": false", "\"draft\": true");
        let fake = Arc::new(listing(
            by_tag().on(method!("GET"), REFS, refs(&["v1.0.0"])),
            &format!("[{RELEASE},{draft}]"),
        ));
        let mut c = cx(fake.clone(), &buf, &globals, Term::piped());
        let e = delete(&mut c, &delete_args("v1.0.0", true)).await.unwrap_err();
        assert!(format!("{e:?}").contains("also has a release V1.0.0"), "{e:?}");
        assert!(fake.calls().iter().all(|c| c.method.as_str() != "DELETE"), "nothing deleted");

        let fake = Arc::new(FakeTransport::new().on(method!("GET"), REFS, refs(&["v1.0.0"])));
        let mut c = cx(fake.clone(), &buf, &globals, Term::piped());
        let e = create(&mut c, &create_args("V1.0.0")).await.unwrap_err();
        assert!(e.to_string().contains("the repository has a tag v1.0.0"), "{e}");
        assert!(fake.calls().iter().all(|c| c.method.as_str() != "POST"), "nothing created");
        // Bug this prevents: a notes file that cannot be read found only once the tags were
        // listed, where the assets are checked before any request. Standard input (`-F -`) is
        // read only once the tag is good.
        let args = CreateArgs {
            notes: None,
            notes_file: Some("/nonexistent/gea-notes.md".to_owned()),
            ..create_args("V1.0.0")
        };
        let fake = Arc::new(FakeTransport::new().on(method!("GET"), REFS, refs(&["v1.0.0"])));
        let mut c = cx(fake.clone(), &buf, &globals, Term::piped());
        let e = create(&mut c, &args).await.unwrap_err();
        assert!(e.to_string().starts_with("-F/--notes-file /nonexistent/gea-notes.md: "), "{e}");
        assert!(fake.calls().is_empty(), "nothing asked before the notes file is known readable");
    }

    /// Bug this prevents: the check for a tag in another case skipped whenever the tags could
    /// not be listed, a server error or a timeout as much as a token that may not read the code,
    /// so `create V1` made the release for `v1`. Only a refusal to show the code passes it over.
    #[tokio::test]
    async fn the_tags_are_checked_unless_the_code_cannot_be_read() {
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let created = Canned::json(201, RELEASE);
        for (tags, made) in [
            (Canned::json(500, r#"{"message":"boom"}"#), false),
            (Canned::json(401, r#"{"message":"token is required"}"#), false),
            (Canned::json(403, r#"{"message":"forbidden"}"#), true),
            (
                Canned::json(
                    404,
                    r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
                ),
                true,
            ),
        ] {
            let fake = Arc::new(
                FakeTransport::new()
                    .on(method!("GET"), REFS, tags)
                    .on(method!("POST"), RELEASES, created.clone())
                    .on(
                        method!("GET"),
                        "/api/v1/repos/perf3ct/gea/releases/3",
                        Canned::json(200, RELEASE),
                    ),
            );
            let mut c = cx(fake.clone(), &buf, &globals, Term::piped());
            let got = create(&mut c, &create_args("v1.0.0")).await;
            let posted = fake.calls().iter().any(|c| c.method.as_str() == "POST");
            assert_eq!((got.is_ok(), posted), (made, made), "{got:?}");
        }
    }

    /// Several targets under `--json` are one array, not two documents in a row.
    #[tokio::test]
    async fn several_targets_print_one_json_array() {
        let fake = Arc::new(
            by_tag()
                .on(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/gea/releases/tags/v2.0.0",
                    Canned::json(200, V2),
                )
                .on(method!("DELETE"), "/api/v1/repos/perf3ct/gea/releases/3", Canned::new(204))
                .on(method!("DELETE"), "/api/v1/repos/perf3ct/gea/releases/4", Canned::new(204)),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts { json: Some("tag_name".to_owned()), ..GlobalOpts::default() };
        let mut cx = cx(fake, &buf, &globals, Term::piped());
        let args = DeleteArgs {
            tags: Vec::from(["v1.0.0".to_owned(), "v2.0.0".to_owned()]),
            cleanup_tag: false,
            yes: YesArg { yes: true },
        };
        delete(&mut cx, &args).await.unwrap();
        assert_eq!(text(&buf), "[{\"tag_name\":\"v1.0.0\"},{\"tag_name\":\"v2.0.0\"}]\n");
    }

    /// A failed `--cleanup-tag` is that release's failure, and says how to finish the job.
    #[tokio::test]
    async fn a_tag_left_behind_keeps_the_release_done_and_warns() {
        let fake = Arc::new(
            with_tag_lists(by_tag())
                .on(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/gea/releases/tags/v2.0.0",
                    Canned::json(200, V2),
                )
                .on(method!("DELETE"), "/api/v1/repos/perf3ct/gea/releases/3", Canned::new(204))
                .on(method!("DELETE"), "/api/v1/repos/perf3ct/gea/releases/4", Canned::new(204))
                .on(method!("DELETE"), "/api/v1/repos/perf3ct/gea/tags/v2.0.0", Canned::new(204))
                .on(
                    method!("DELETE"),
                    "/api/v1/repos/perf3ct/gea/tags/v1.0.0",
                    Canned::json(403, r#"{"message":"protected tag"}"#),
                ),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts { json: Some("tag_name".to_owned()), ..GlobalOpts::default() };
        let mut cx = cx(fake, &buf, &globals, Term::piped());
        let args = DeleteArgs {
            tags: Vec::from(["v1.0.0".to_owned(), "v2.0.0".to_owned()]),
            cleanup_tag: true,
            yes: YesArg { yes: true },
        };
        let e = delete(&mut cx, &args).await.unwrap_err();
        assert_eq!(e.exit_code(), 1, "the tag was asked for too, so a script must notice");
        let ErrorKind::PartlyDone { what, done, failed, retry } = e.kind() else {
            panic!("expected PartlyDone, got {:?}", e.kind());
        };
        assert_eq!(what, "2 releases were deleted");
        assert_eq!(done.len(), 3, "two releases and v2.0.0's tag: {done:?}");
        assert_eq!(failed[0].0, "delete git tag v1.0.0");
        let retry: Vec<String> = retry.iter().map(ToString::to_string).collect();
        assert_eq!(retry, ["gea raw repo delete-tag perf3ct gea v1.0.0 --host git.example.org"]);
        // Both releases are gone, so both are in the document.
        assert_eq!(text(&buf), "[{\"tag_name\":\"v1.0.0\"},{\"tag_name\":\"v2.0.0\"}]\n");
        let warning = home().warning(
            &Error::new(ErrorKind::Forbidden { server_message: "protected tag".into() }),
            "v1.0.0",
        );
        assert!(
            warning.contains("gea raw repo delete-tag perf3ct gea v1.0.0 --host git.example.org"),
            "{warning}"
        );
    }

    /// `delete v1.0.0 --cleanup-tag` of a draft whose tag GET answers `tag`, run through `fake`
    /// (a dry run when `dry`); the transport and the release's output.
    async fn delete_a_draft(tag: Canned, dry: bool) -> (Result<()>, String, Vec<String>) {
        use gitea_core::dry_run::{DryRunLog, DryRunTransport};
        let release = RELEASE.replace("\"draft\": false", "\"draft\": true");
        let fake = Arc::new(
            with_tag_lists(FakeTransport::new())
                .on(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/gea/releases/tags/v1.0.0",
                    Canned::json(200, release),
                )
                .on(method!("GET"), "/api/v1/repos/perf3ct/gea/tags/v1.0.0", tag)
                .on(method!("DELETE"), "/api/v1/repos/perf3ct/gea/releases/3", Canned::new(204))
                .on(method!("DELETE"), "/api/v1/repos/perf3ct/gea/tags/v1.0.0", Canned::new(204)),
        );
        let log = DryRunLog::new();
        let transport: Arc<dyn gitea_core::http::transport::Transport> = if dry {
            Arc::new(DryRunTransport::new(fake.clone(), log.clone()))
        } else {
            fake.clone()
        };
        let client = Client::builder("https://git.example.org", Auth::token("t"))
            .transport(transport)
            .retry(RetryPolicy { max: 1, ..RetryPolicy::default() })
            .build()
            .unwrap();
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = Cx::for_test(
            gitea_client::Api::new(client),
            Some(RepoSlug::new("perf3ct", "gea")),
            Term::piped(),
            &globals,
            gitea_client::fields::FIELDS_RELEASE,
            &buf,
        );
        let args = DeleteArgs {
            tags: Vec::from(["v1.0.0".to_owned()]),
            cleanup_tag: true,
            yes: YesArg { yes: true },
        };
        let result = delete(&mut cx, &args).await;
        let sent: Vec<String> = if dry {
            log.entries().iter().map(|e| format!("{e:?}")).collect()
        } else {
            fake.calls()
                .iter()
                .filter(|c| c.method.as_str() == "DELETE")
                .map(|c| c.url.to_string())
                .collect()
        };
        (result, text(&buf), sent)
    }

    const TAG: &str = r#"{"name": "v1.0.0", "id": "abc"}"#;

    /// Bug this prevents: `delete <draft> --cleanup-tag` leaving behind the tag a draft does
    /// have once it was published and then made a draft again. Whether a draft has a tag is
    /// asked, not assumed; one that exists is deleted as any release's.
    #[tokio::test]
    async fn a_draft_whose_tag_exists_has_it_deleted() {
        let (result, out, deletes) = delete_a_draft(Canned::json(200, TAG), false).await;
        result.unwrap();
        assert_eq!(out, "Deleted release v1.0.0 and its git tag\n");
        assert!(deletes.iter().any(|u| u.ends_with("/tags/v1.0.0")), "{deletes:?}");
    }

    /// A draft that never was published has no tag (Gitea makes it on publishing): no tag
    /// DELETE is sent, and the line says it had none.
    #[tokio::test]
    async fn a_draft_with_no_tag_sends_no_tag_delete() {
        let missing = Canned::json(
            404,
            r#"{"message":"Not Found","url":"https://git.example.org/api/swagger"}"#,
        );
        let (result, out, deletes) = delete_a_draft(missing, false).await;
        result.unwrap();
        assert_eq!(out, "Deleted release v1.0.0, which had no git tag\n");
        assert!(!deletes.iter().any(|u| u.contains("/tags/")), "{deletes:?}");
    }

    /// A dry run previews what the real run would decide: the tag DELETE when the draft's tag
    /// exists, nothing more when it does not.
    #[tokio::test]
    async fn a_dry_run_of_a_draft_previews_the_tag_delete_only_when_the_tag_exists() {
        let (result, _, previewed) = delete_a_draft(Canned::json(200, TAG), true).await;
        assert!(gitea_core::dry_run::withheld(&result.unwrap_err()));
        assert_eq!(previewed.len(), 2, "{previewed:?}");
        assert!(previewed[1].contains("tags/v1.0.0"), "{previewed:?}");

        let missing = Canned::json(
            404,
            r#"{"message":"Not Found","url":"https://git.example.org/api/swagger"}"#,
        );
        let (result, _, previewed) = delete_a_draft(missing, true).await;
        assert!(gitea_core::dry_run::withheld(&result.unwrap_err()));
        assert_eq!(previewed.len(), 1, "{previewed:?}");
    }

    /// Bug this prevents: a dry run reading a failed tag GET as "no tag", so its preview showed
    /// no tag DELETE and exit 0 while the real run would leave the tag behind and fail. The
    /// GET's error is the dry run's answer.
    #[tokio::test]
    async fn a_dry_run_whose_tag_check_fails_says_so() {
        let failing = Canned::json(500, r#"{"message":"boom"}"#);
        let (result, _, _) = delete_a_draft(failing, true).await;
        let e = result.unwrap_err();
        assert!(!gitea_core::dry_run::withheld(&e), "the failed check was hidden: {e}");
        // Said as the tag check failing, not the release delete: that was only previewed.
        let hint = e.ctx.hint.as_deref().unwrap_or_default();
        assert!(hint.contains("DELETE of release v1.0.0 was previewed"), "{hint}");
        assert!(hint.contains("git tag"), "{hint}");
    }

    /// Bug this prevents: a 404 for a *published* release's tag (whose tag must exist: a route
    /// the server or a proxy refuses) read as "it had none", exit 0 with the tag still there.
    #[tokio::test]
    async fn a_published_release_whose_tag_delete_404s_left_its_tag_behind() {
        let (result, out) = delete_with_a_missing_tag().await;
        let e = result.unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::PartlyDone { .. }), "{:?}", e.kind());
        assert_eq!(out, "Deleted release v1.0.0, but not its git tag\n");
    }

    /// `delete v1.0.0 --cleanup-tag` of a published release whose tag DELETE answers 404.
    async fn delete_with_a_missing_tag() -> (Result<()>, String) {
        let fake = Arc::new(
            with_tag_lists(FakeTransport::new())
                .on(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/gea/releases/tags/v1.0.0",
                    Canned::json(200, RELEASE),
                )
                .on(method!("DELETE"), "/api/v1/repos/perf3ct/gea/releases/3", Canned::new(204))
                .on(
                    method!("DELETE"),
                    "/api/v1/repos/perf3ct/gea/tags/v1.0.0",
                    Canned::json(
                        404,
                        r#"{"message":"Not Found","url":"https://git.example.org/api/swagger"}"#,
                    ),
                ),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake, &buf, &globals, Term::piped());
        let args = DeleteArgs {
            tags: Vec::from(["v1.0.0".to_owned()]),
            cleanup_tag: true,
            yes: YesArg { yes: true },
        };
        let result = delete(&mut cx, &args).await;
        (result, text(&buf))
    }

    /// Bug this prevents: `upload a b --dry-run` previewing only `a`'s upload, so the real run
    /// did more than the preview showed.
    #[tokio::test]
    async fn a_dry_run_previews_every_upload() {
        use gitea_core::dry_run::{DryRunLog, DryRunTransport};
        let log = DryRunLog::new();
        let client = Client::builder("https://git.example.org", Auth::token("t"))
            .transport(Arc::new(DryRunTransport::new(Arc::new(by_tag()), log.clone())))
            .retry(RetryPolicy { max: 1, ..RetryPolicy::default() })
            .build()
            .unwrap();
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = Cx::for_test(
            gitea_client::Api::new(client),
            Some(RepoSlug::new("perf3ct", "gea")),
            Term::piped(),
            &globals,
            gitea_client::fields::FIELDS_RELEASE,
            &buf,
        );
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<PathBuf> = ["a.tgz", "checksums.txt"]
            .iter()
            .map(|name| {
                let path = dir.path().join(name);
                std::fs::write(&path, "x").unwrap();
                path
            })
            .collect();
        let args = UploadArgs {
            target: TagArgs { tag: "v1.0.0".to_owned() },
            assets: paths,
            clobber: true,
            name: None,
        };
        let e = upload(&mut cx, &args).await.unwrap_err();
        assert!(gitea_core::dry_run::withheld(&e), "{e}");
        let writes = log.entries();
        assert_eq!(writes.len(), 3, "a's upload, checksums.txt's delete and upload: {writes:?}");
    }

    /// Bug this prevents: `upload v1 a.tgz checksums.txt` uploading a.tgz and only then
    /// refusing checksums.txt as already attached, so exit 2 no longer meant nothing was sent.
    #[tokio::test]
    async fn upload_checks_every_name_against_the_release_before_sending() {
        let fake = Arc::new(by_tag());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<PathBuf> = ["a.tgz", "checksums.txt"]
            .iter()
            .map(|name| {
                let path = dir.path().join(name);
                std::fs::write(&path, "x").unwrap();
                path
            })
            .collect();
        let args = UploadArgs {
            target: TagArgs { tag: "v1.0.0".to_owned() },
            assets: paths,
            clobber: false,
            name: None,
        };
        let e = upload(&mut cx, &args).await.unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("\"checksums.txt\" is already attached"), "{e}");
        assert!(fake.calls().iter().all(|c| c.method.as_str() == "GET"), "nothing was uploaded");
    }

    /// Names that differ only in case are one asset name, as `release download` sees them:
    /// `upload v1 CHECKSUMS.TXT` beside `checksums.txt` is refused like an exact clash.
    #[tokio::test]
    async fn upload_refuses_a_name_that_differs_only_in_case() {
        let fake = Arc::new(by_tag());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("CHECKSUMS.TXT");
        std::fs::write(&path, "x").unwrap();
        let args = UploadArgs {
            target: TagArgs { tag: "v1.0.0".to_owned() },
            assets: vec![path],
            clobber: false,
            name: None,
        };
        let e = upload(&mut cx, &args).await.unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(fake.calls().iter().all(|c| c.method.as_str() == "GET"), "nothing was sent");
    }

    /// `create` with two files of one name advises creating without one and uploading it
    /// after, not an upload to a release that does not exist yet.
    #[tokio::test]
    async fn create_with_two_files_of_one_name_advises_uploading_one_after() {
        let fake = Arc::new(by_tag());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<PathBuf> = ["linux", "mac"]
            .iter()
            .map(|sub| {
                std::fs::create_dir(dir.path().join(sub)).unwrap();
                let path = dir.path().join(sub).join("app.tgz");
                std::fs::write(&path, "x").unwrap();
                path
            })
            .collect();
        let mut args = create_args("v9.0.0");
        args.assets = paths;
        let e = create(&mut cx, &args).await.unwrap_err().to_string();
        assert!(e.contains("create the release without one of them"), "{e}");
        assert!(fake.calls().is_empty(), "nothing was sent");
    }

    /// Bug this prevents: `upload v1 linux/app.tgz mac/app.tgz` making two assets of one name,
    /// which the release then serves at random.
    #[tokio::test]
    async fn upload_refuses_two_files_of_one_name_before_any_request() {
        let fake = Arc::new(by_tag());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<PathBuf> = ["linux", "mac"]
            .iter()
            .map(|sub| {
                std::fs::create_dir(dir.path().join(sub)).unwrap();
                let path = dir.path().join(sub).join("app.tgz");
                std::fs::write(&path, "x").unwrap();
                path
            })
            .collect();
        let args = UploadArgs {
            target: TagArgs { tag: "v1.0.0".to_owned() },
            assets: paths,
            clobber: false,
            name: None,
        };
        let e = upload(&mut cx, &args).await.unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("would both be uploaded as \"app.tgz\""), "{e}");
        assert!(
            e.to_string().contains(" --host git.example.org -R perf3ct/gea --name <NEW>`"),
            "{e}"
        );
        assert!(fake.calls().is_empty(), "nothing was sent");
    }

    /// Bug this prevents: a tag left behind counted as one more failed target when another
    /// release failed, so the error said "2 of 2 targets failed" and advised re-running
    /// `release delete` for a release that is gone, which cannot delete its tag.
    #[tokio::test]
    async fn a_tag_left_behind_beside_a_failed_release_is_a_hint_not_a_target() {
        let fake = Arc::new(
            with_tag_lists(by_tag())
                .on(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/gea/releases/tags/v2.0.0",
                    Canned::json(200, V2),
                )
                .on(
                    method!("DELETE"),
                    "/api/v1/repos/perf3ct/gea/releases/3",
                    Canned::json(403, r#"{"message":"forbidden"}"#),
                )
                .on(method!("DELETE"), "/api/v1/repos/perf3ct/gea/releases/4", Canned::new(204))
                .on(
                    method!("DELETE"),
                    "/api/v1/repos/perf3ct/gea/tags/v2.0.0",
                    Canned::json(403, r#"{"message":"protected tag"}"#),
                ),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake, &buf, &globals, Term::piped());
        let args = DeleteArgs {
            tags: Vec::from(["v1.0.0".to_owned(), "v2.0.0".to_owned()]),
            cleanup_tag: true,
            yes: YesArg { yes: true },
        };
        let e = delete(&mut cx, &args).await.unwrap_err();
        let ErrorKind::TargetsFailed { failed, total, .. } = e.kind() else {
            panic!("expected TargetsFailed, got {:?}", e.kind());
        };
        assert_eq!(failed.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>(), ["v1.0.0"]);
        assert_eq!(*total, 2);
        let hint = e.ctx.hint.as_deref().unwrap_or_default();
        assert!(
            hint.contains("gea raw repo delete-tag perf3ct gea v2.0.0 --host git.example.org"),
            "{hint}"
        );
    }

    /// A tag with a character a shell would expand is quoted in the command that deletes it.
    #[test]
    fn the_delete_tag_command_quotes_what_a_shell_would_expand() {
        assert_eq!(
            home().delete_command("v1;$x").to_string(),
            "gea raw repo delete-tag perf3ct gea 'v1;$x' --host git.example.org"
        );
    }

    fn home() -> TagHome {
        TagHome { host: "git.example.org".to_owned(), repo: RepoSlug::new("perf3ct", "gea") }
    }

    /// Bug this prevents: a dry run of `delete --cleanup-tag` previewing the release DELETE and
    /// not the tag DELETE the real run would send after it.
    #[tokio::test]
    async fn a_dry_run_previews_the_tag_delete_too() {
        use gitea_core::dry_run::{DryRunLog, DryRunTransport};
        let log = DryRunLog::new();
        let client = Client::builder("https://git.example.org", Auth::token("t"))
            .transport(Arc::new(DryRunTransport::new(
                Arc::new(with_tag_lists(by_tag())),
                log.clone(),
            )))
            .retry(RetryPolicy { max: 1, ..RetryPolicy::default() })
            .build()
            .unwrap();
        let api = gitea_client::Api::new(client);
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let slug = Some(RepoSlug::new("perf3ct", "gea"));
        let mut cx = Cx::for_test(
            api,
            slug,
            Term::piped(),
            &globals,
            gitea_client::fields::FIELDS_RELEASE,
            &buf,
        );
        let args = DeleteArgs {
            tags: Vec::from(["v1.0.0".to_owned()]),
            cleanup_tag: true,
            yes: YesArg { yes: true },
        };
        let e = delete(&mut cx, &args).await.unwrap_err();
        assert!(gitea_core::dry_run::withheld(&e));
        let previewed: Vec<String> = log.entries().iter().map(|e| format!("{e:?}")).collect();
        assert_eq!(previewed.len(), 2, "{previewed:?}");
        assert!(previewed[1].contains("tags/v1.0.0"), "{previewed:?}");
    }

    #[tokio::test]
    async fn several_assets_are_deleted_after_one_confirmation() {
        let fake = Arc::new(
            by_tag()
                .on(
                    method!("DELETE"),
                    "/api/v1/repos/perf3ct/gea/releases/3/assets/11",
                    Canned::new(204),
                )
                .on(
                    method!("DELETE"),
                    "/api/v1/repos/perf3ct/gea/releases/3/assets/12",
                    Canned::new(204),
                ),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = DeleteAssetArgs {
            target: TagArgs { tag: "v1.0.0".to_owned() },
            names: Vec::from(["gea-x86_64.tar.gz".to_owned(), "checksums.txt".to_owned()]),
            yes: YesArg { yes: true },
        };
        delete_asset(&mut cx, &args).await.unwrap();
        assert_eq!(
            text(&buf),
            "Deleted asset \"gea-x86_64.tar.gz\" from v1.0.0\nDeleted asset \"checksums.txt\" \
             from v1.0.0\n"
        );
        let deletes = fake.calls().iter().filter(|c| c.method.as_str() == "DELETE").count();
        assert_eq!(deletes, 2);
    }

    /// Bug this prevents: `delete-asset v1 a.tgz` with two assets of that name (Gitea accepts
    /// them) deleting the first and reporting success, and `delete-asset v1 A.TGZ` run a second
    /// time deleting `a.tgz`. A name matches exactly; one that matches only ignoring case is
    /// refused with the asset it would have been, and twins with the commands that reach each by
    /// id.
    #[tokio::test]
    async fn an_asset_name_matches_ignoring_case_and_twins_are_refused() {
        let twins = r#"{"id": 3, "tag_name": "v1.0.0", "name": "First", "draft": false,
            "prerelease": false, "assets": [
                {"id": 21, "name": "a.tgz", "size": 1, "download_count": 0,
                 "browser_download_url": "https://git.example.org/perf3ct/gea/releases/download/v1.0.0/a.tgz"},
                {"id": 22, "name": "a.tgz", "size": 1, "download_count": 0,
                 "browser_download_url": "https://git.example.org/perf3ct/gea/releases/download/v1.0.0/a.tgz"}
            ]}"#;
        let fake = Arc::new(FakeTransport::new().on(
            method!("GET"),
            "/api/v1/repos/perf3ct/gea/releases/tags/v1.0.0",
            Canned::json(200, twins),
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut twin_cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = DeleteAssetArgs {
            target: TagArgs { tag: "v1.0.0".to_owned() },
            names: Vec::from(["a.tgz".to_owned()]),
            yes: YesArg { yes: true },
        };
        let e = delete_asset(&mut twin_cx, &args).await.unwrap_err();
        assert_eq!(e.exit_code(), 2);
        let msg = e.to_string();
        assert!(msg.contains("(ids 21, 22)"), "{msg}");
        assert!(msg.contains("gea api -X DELETE repos/perf3ct/gea/releases/3/assets/21"), "{msg}");
        assert!(fake.calls().iter().all(|c| c.method.as_str() == "GET"), "nothing is deleted");

        let fake = Arc::new(by_tag().on(
            method!("DELETE"),
            "/api/v1/repos/perf3ct/gea/releases/3/assets/12",
            Canned::new(204),
        ));
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = DeleteAssetArgs {
            target: TagArgs { tag: "v1.0.0".to_owned() },
            names: Vec::from(["CHECKSUMS.TXT".to_owned()]),
            yes: YesArg { yes: true },
        };
        let e = delete_asset(&mut cx, &args).await.unwrap_err();
        assert!(e.to_string().contains(r#"did you mean "checksums.txt"?"#), "{e}");
        assert!(fake.calls().iter().all(|c| c.method.as_str() == "GET"), "nothing is deleted");
        let args = DeleteAssetArgs { names: Vec::from(["checksums.txt".to_owned()]), ..args };
        delete_asset(&mut cx, &args).await.unwrap();
        assert_eq!(
            fake.calls_to(&method!("DELETE"), "/api/v1/repos/perf3ct/gea/releases/3/assets/12")
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn edit_asset_renames_by_name() {
        let fake = Arc::new(by_tag().on(
            method!("PATCH"),
            "/api/v1/repos/perf3ct/gea/releases/3/assets/12",
            Canned::json(200, r#"{"id": 12, "name": "SHA256SUMS", "size": 64}"#),
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = EditAssetArgs {
            target: TagArgs { tag: "v1.0.0".to_owned() },
            name: "checksums.txt".to_owned(),
            new_name: "SHA256SUMS".parse().unwrap(),
        };
        edit_asset(&mut cx, &args).await.unwrap();
        let patch =
            fake.calls_to(&method!("PATCH"), "/api/v1/repos/perf3ct/gea/releases/3/assets/12");
        assert_eq!(patch[0].body_str(), r#"{"name":"SHA256SUMS"}"#);
        assert_eq!(text(&buf), "Renamed asset \"checksums.txt\" to \"SHA256SUMS\" on v1.0.0\n");
    }

    /// Bug this prevents: `edit-asset v1 checksums.txt --name checksums.TXT` refused as "already
    /// called", so a rename that only changes case could not be made; and the success line
    /// naming the asset other than as it was called. The asset is named exactly.
    #[tokio::test]
    async fn edit_asset_compares_with_the_assets_own_name() {
        let fake = Arc::new(by_tag().on(
            method!("PATCH"),
            "/api/v1/repos/perf3ct/gea/releases/3/assets/12",
            Canned::json(200, r#"{"id": 12, "name": "checksums.TXT", "size": 64}"#),
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = EditAssetArgs {
            target: TagArgs { tag: "v1.0.0".to_owned() },
            name: "checksums.txt".to_owned(),
            new_name: "checksums.TXT".parse().unwrap(),
        };
        edit_asset(&mut cx, &args).await.unwrap();
        let patch =
            fake.calls_to(&method!("PATCH"), "/api/v1/repos/perf3ct/gea/releases/3/assets/12");
        assert_eq!(patch[0].body_str(), r#"{"name":"checksums.TXT"}"#);
        assert_eq!(text(&buf), "Renamed asset \"checksums.txt\" to \"checksums.TXT\" on v1.0.0\n");

        // The asset's own name again is nothing to change.
        let args = EditAssetArgs {
            target: TagArgs { tag: "v1.0.0".to_owned() },
            name: "checksums.txt".to_owned(),
            new_name: "checksums.txt".parse().unwrap(),
        };
        let e = edit_asset(&mut cx, &args).await.unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("already called \"checksums.txt\""), "{e}");
        // A name that matches only ignoring case renames nothing.
        let args = EditAssetArgs {
            target: TagArgs { tag: "v1.0.0".to_owned() },
            name: "CHECKSUMS.TXT".to_owned(),
            new_name: "sums.txt".parse().unwrap(),
        };
        let e = edit_asset(&mut cx, &args).await.unwrap_err();
        assert!(e.to_string().contains("did you mean"), "{e}");
    }

    /// Bug this prevents: two assets of one name, which Gitea accepts and a download then
    /// picks between at random.
    #[tokio::test]
    async fn edit_asset_refuses_a_taken_name_before_any_request() {
        let fake = Arc::new(by_tag());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = EditAssetArgs {
            target: TagArgs { tag: "v1.0.0".to_owned() },
            name: "checksums.txt".to_owned(),
            new_name: "gea-x86_64.tar.gz".parse().unwrap(),
        };
        let e = edit_asset(&mut cx, &args).await.unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert_eq!(
            e.to_string(),
            "v1.0.0 already has an asset called \"gea-x86_64.tar.gz\"; delete it first with \
             `gea release delete-asset v1.0.0 gea-x86_64.tar.gz --host git.example.org -R perf3ct/gea`"
        );
        assert!(fake.calls().iter().all(|c| c.method.as_str() == "GET"), "no write was sent");
    }

    #[tokio::test]
    async fn view_without_a_tag_uses_the_latest_release() {
        let fake = Arc::new(FakeTransport::new().on(
            method!("GET"),
            "/api/v1/repos/perf3ct/gea/releases/latest",
            Canned::json(200, RELEASE),
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts { json: Some("tag_name".to_owned()), ..GlobalOpts::default() };
        let mut cx = cx(fake, &buf, &globals, Term::piped());
        view(&mut cx, &ViewArgs { target: MaybeTagArgs::default(), web: false }).await.unwrap();
        assert_eq!(text(&buf), "{\"tag_name\":\"v1.0.0\"}\n");
    }

    #[tokio::test]
    async fn no_published_release_is_a_not_found_with_a_hint() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/gea/releases/latest",
                    Canned::json(
                        404,
                        r#"{"message":"Not Found","url":"https://git.example.org/api/swagger"}"#,
                    ),
                )
                // The classifier asks whether the repository is there before blaming the release.
                .on(method!("GET"), "/api/v1/repos/perf3ct/gea", Canned::json(200, "{}")),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake, &buf, &globals, Term::piped());
        let e = view(&mut cx, &ViewArgs { target: MaybeTagArgs::default(), web: false })
            .await
            .unwrap_err();
        assert_eq!(e.exit_code(), 5);
        let hint = e.ctx.hint.clone().unwrap_or_default();
        assert!(hint.contains("perf3ct/gea has no published release"), "{hint}");
    }

    /// An editor that appends a line to the buffer it is given, so the test sees the seed.
    const APPENDING: &str = r#"sh -c 'printf "\nadded" >> "$0"'"#;

    #[tokio::test]
    async fn editor_on_edit_is_seeded_with_the_current_notes() {
        let fake = Arc::new(by_tag().on(
            method!("PATCH"),
            "/api/v1/repos/perf3ct/gea/releases/3",
            Canned::json(200, RELEASE),
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        cx.interact = support::Interact::for_test(APPENDING);
        edit(&mut cx, &EditArgs { editor: true, ..edit_args("v1.0.0") }).await.unwrap();
        let patch = fake.calls_to(&method!("PATCH"), "/api/v1/repos/perf3ct/gea/releases/3");
        assert_eq!(patch[0].body_str(), r#"{"body":"notes here\nadded"}"#);
    }

    /// Saving the notes unchanged is nothing to change, not an edit that sends them back.
    #[tokio::test]
    async fn an_unchanged_editor_buffer_changes_nothing() {
        let fake = Arc::new(by_tag());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let e = edit(&mut cx, &EditArgs { editor: true, ..edit_args("v1.0.0") }).await.unwrap_err();
        assert!(e.to_string().starts_with("nothing to change"), "{e}");
        assert!(fake.calls().iter().all(|c| c.method.as_str() == "GET"));
    }

    #[tokio::test]
    async fn editor_on_create_is_seeded_with_generated_notes() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/gea/releases",
                    Canned::json(200, "[]".to_owned()),
                )
                .on(method!("POST"), "/api/v1/repos/perf3ct/gea/releases", Canned::json(201, V2))
                .on(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/gea/git/refs/tags",
                    Canned::json(200, "[]"),
                ),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        cx.interact = support::Interact::for_test(APPENDING);
        let args = CreateArgs {
            tag: "v2.0.0".to_owned(),
            assets: Vec::new(),
            title: None,
            notes: None,
            notes_file: None,
            editor: true,
            generate_notes: true,
            draft: false,
            prerelease: false,
            target: None,
            verify_tag: false,
        };
        create(&mut cx, &args).await.unwrap();
        let body = &fake.calls_to(&method!("POST"), "/api/v1/repos/perf3ct/gea/releases")[0];
        let sent: serde_json::Value = serde_json::from_str(&body.body_str()).unwrap();
        assert_eq!(sent["body"], "First release, v2.0.0.\n\nadded");
    }

    /// `--target` reaches the server as `target_commitish`, and alone.
    #[tokio::test]
    async fn edit_target_sends_target_commitish_only() {
        let fake = Arc::new(by_tag().on(
            method!("PATCH"),
            "/api/v1/repos/perf3ct/gea/releases/3",
            Canned::json(200, RELEASE),
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = EditArgs { commitish: Some("main".to_owned()), ..edit_args("v1.0.0") };
        edit(&mut cx, &args).await.unwrap();
        let patch = fake.calls_to(&method!("PATCH"), "/api/v1/repos/perf3ct/gea/releases/3");
        assert_eq!(patch[0].body_str(), r#"{"target_commitish":"main"}"#);
    }

    /// Bug this prevents: `-L 2 --order asc` sorting only the first page, so "the two oldest"
    /// were the two oldest of the newest fifty.
    #[tokio::test]
    async fn order_asc_sorts_across_pages_then_limits() {
        let release = |id: u32, tag: &str, published: &str| {
            format!(
                r#"{{"id":{id},"tag_name":"{tag}","name":"","draft":false,"prerelease":false,
                "body":"","html_url":"","assets":[],"published_at":"{published}"}}"#
            )
        };
        let page1 = format!(
            "[{},{}]",
            release(3, "v3", "2026-03-01T00:00:00Z"),
            release(2, "v2", "2026-02-01T00:00:00Z")
        );
        let page2 = format!("[{}]", release(1, "v1", "2026-01-01T00:00:00Z"));
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("GET"),
                    "/api/v1/settings/api",
                    Canned::json(200, r#"{"max_response_items":2}"#),
                )
                .on_sequence(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/gea/releases",
                    Vec::from([
                        Canned::json(200, page1),
                        Canned::json(200, page2),
                        Canned::json(200, "[]".to_owned()),
                    ]),
                ),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts { json: Some("tag_name".to_owned()), ..GlobalOpts::default() };
        let mut cx = cx(fake, &buf, &globals, Term::piped());
        let args =
            ListArgs { limit: Some(2), draft: None, prerelease: None, order: Some(SortOrder::Asc) };
        list(&mut cx, &globals, &args).await.unwrap();
        assert_eq!(text(&buf), "[{\"tag_name\":\"v1\"},{\"tag_name\":\"v2\"}]\n");
    }

    #[tokio::test]
    async fn edit_with_no_flags_is_a_usage_error_before_any_request() {
        let fake = Arc::new(FakeTransport::new());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = EditArgs {
            target: TagArgs { tag: "v1.0.0".to_owned() },
            title: None,
            notes: None,
            notes_file: None,
            editor: false,
            commitish: None,
            draft: None,
            prerelease: None,
            new_tag: None,
        };
        assert_eq!(edit(&mut cx, &args).await.unwrap_err().exit_code(), 2);
        assert_eq!(fake.call_count(), 0);
    }
}

#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use gitea_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const RELEASE: &str = r#"{
        "id": 3, "tag_name": "v1.0.0", "name": "First", "draft": false, "prerelease": false,
        "body": "notes here", "html_url": "https://forge.test/o/r/releases/tag/v1.0.0",
        "author": {"login": "alice"},
        "assets": [
            {"id": 11, "name": "gea-x86_64.tar.gz", "size": 2048, "download_count": 7,
             "browser_download_url": "https://forge.test/o/r/releases/download/v1.0.0/gea-x86_64.tar.gz"},
            {"id": 12, "name": "checksums.txt", "size": 64, "download_count": 1,
             "browser_download_url": "https://forge.test/o/r/releases/download/v1.0.0/checksums.txt"}
        ]
    }"#;
    const BARE: &str = r#"{"id": 4, "tag_name": "v0.1.0", "name": "", "draft": true,
        "prerelease": false, "body": "", "html_url": "https://forge.test/o/r/releases/tag/v0.1.0",
        "assets": []}"#;
    const RENAMED: &str = r#"{"id": 12, "name": "SHA256SUMS", "size": 64, "download_count": 1,
        "browser_download_url": "https://forge.test/o/r/releases/download/v1.0.0/SHA256SUMS"}"#;
    const ASSET: &str = r#"{"id": 13, "name": "notes.txt", "size": 5, "download_count": 0,
        "browser_download_url": "https://forge.test/o/r/releases/download/v1.0.0/notes.txt"}"#;

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, and the empty list, per leaf.
    #[test]
    fn every_leaf_in_every_output_mode() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/releases",
            t::one_page(&format!("[{RELEASE},{BARE}]")),
        );
        let fake = t::on(fake, "GET", "/api/v1/repos/o/empty/releases", t::one_page("[]"));
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/releases/tags/v1.0.0",
            Canned::json(200, RELEASE),
        );
        let fake =
            t::on(fake, "GET", "/api/v1/repos/o/r/releases/tags/v0.1.0", Canned::json(200, BARE));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/releases/3", Canned::json(200, RELEASE));
        let fake = t::on(fake, "POST", "/api/v1/repos/o/r/releases", Canned::json(201, RELEASE));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/git/refs/tags", Canned::json(200, "[]"));
        let fake = t::on(fake, "PATCH", "/api/v1/repos/o/r/releases/3", Canned::json(200, RELEASE));
        let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/releases/3", t::empty());
        let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/releases/4", t::empty());
        let fake =
            t::on(fake, "GET", "/api/v1/repos/o/r/releases/latest", Canned::json(200, RELEASE));
        let fake = t::on(
            fake,
            "PATCH",
            "/api/v1/repos/o/r/releases/3/assets/12",
            Canned::json(200, RENAMED),
        );
        let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/releases/3/assets/12", t::empty());
        let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/releases/3/assets/11", t::empty());
        let fake =
            t::on(fake, "POST", "/api/v1/repos/o/r/releases/3/assets", Canned::json(201, ASSET));
        let fake = t::on(
            fake,
            "GET",
            "/o/r/releases/download/v1.0.0/gea-x86_64.tar.gz",
            Canned::bytes(200, "application/octet-stream", "TARBALL"),
        );
        let fake = t::on(
            fake,
            "GET",
            "/o/r/releases/download/v1.0.0/checksums.txt",
            Canned::bytes(200, "text/plain", "deadbeef\n"),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/archive/v1.0.0.tar.gz",
            Canned::bytes(200, "text/plain", "ARCHIVE\n"),
        );

        let dir = tempfile::tempdir().expect("a temporary directory");
        let root = dir.path().display().to_string();
        let file = dir.path().join("notes.txt");
        std::fs::write(&file, "notes").expect("an asset to upload");
        let file = file.display().to_string();
        let (all, one, both) =
            (format!("{root}/all"), format!("{root}/one"), format!("{root}/both"));

        let runs: Vec<Vec<&str>> = vec![
            vec!["release", "list"],
            vec!["release", "list", "--json", "tag_name,draft"],
            vec!["release", "list", "--jq", ".[].tag_name"],
            vec!["release", "list", "--json"],
            vec!["release", "list", "-R", "o/empty"],
            vec!["release", "list", "-R", "o/empty", "--json", "id"],
            vec!["release", "view", "v1.0.0"],
            vec!["release", "view", "v0.1.0"],
            vec!["release", "view", "v1.0.0", "--json", "tag_name,name"],
            vec!["release", "view", "v1.0.0", "--jq", ".assets[].name"],
            vec!["release", "view", "v1.0.0", "--json"],
            vec!["release", "create", "v1.0.0", "-n", "notes here"],
            vec!["release", "create", "v1.0.0", "-n", "notes here", "--json", "id,tag_name"],
            vec!["release", "create", "v1.0.0", "-n", "notes here", "--jq", ".assets | length"],
            vec!["release", "create", "v1.0.0", &file],
            vec!["release", "edit", "v1.0.0", "--title", "First"],
            vec!["release", "edit", "v1.0.0", "--title", "First", "--json", "name"],
            vec!["release", "edit", "v1.0.0", "--title", "First", "--jq", ".html_url"],
            vec!["release", "delete", "v1.0.0", "--yes"],
            vec!["release", "delete", "v1.0.0", "--yes", "--json", "tag_name"],
            vec!["release", "delete", "v1.0.0", "--yes", "--jq", ".id"],
            vec!["release", "delete-asset", "v1.0.0", "checksums.txt", "--yes"],
            vec![
                "release",
                "delete-asset",
                "v1.0.0",
                "checksums.txt",
                "--yes",
                "--json",
                "id,name",
            ],
            vec!["release", "delete-asset", "v1.0.0", "checksums.txt", "--yes", "--jq", ".size"],
            vec!["release", "delete-asset", "v1.0.0", "checksums.txt", "--json"],
            vec!["release", "upload", "v1.0.0", &file],
            vec!["release", "upload", "v1.0.0", &file, "--json", "name,size"],
            vec!["release", "upload", "v1.0.0", &file, "--jq", ".[].name"],
            vec!["release", "upload", "v1.0.0", &file, "--json"],
            vec!["release", "download", "v1.0.0", "-D", &all],
            vec!["release", "download", "v1.0.0", "-D", &one, "-p", "*.txt", "--json", "id"],
            vec!["release", "download", "v1.0.0", "-D", &all, "--skip-existing"],
            vec!["release", "download", "v1.0.0", "-D", &both, "--jq", "."],
            vec!["release", "download", "v0.1.0"],
            vec!["release", "download", "v1.0.0", "-A", "tar.gz", "-O", "-"],
            vec!["release", "view"],
            vec!["release", "view", "--json", "tag_name"],
            vec!["release", "list", "--order", "asc"],
            vec!["release", "list", "--order", "desc", "--json", "tag_name"],
            vec!["release", "edit-asset", "v1.0.0", "checksums.txt", "--name", "SHA256SUMS"],
            vec![
                "release",
                "edit-asset",
                "v1.0.0",
                "checksums.txt",
                "--name",
                "SHA256SUMS",
                "--json",
                "id,name",
            ],
            vec!["release", "delete", "v1.0.0", "v0.1.0", "--yes"],
            vec!["release", "delete", "v1.0.0", "v0.1.0", "--yes", "--json", "tag_name"],
            vec![
                "release",
                "delete-asset",
                "v1.0.0",
                "checksums.txt",
                "gea-x86_64.tar.gz",
                "--yes",
            ],
        ];
        let runs: Vec<&[&str]> = runs.iter().map(Vec::as_slice).collect();
        let report = t::output_report(&runs, &Arc::new(fake), t::checkout);
        insta::assert_snapshot!(report.replace(&root, "[tmp]"));
    }

    /// Bug this prevents: `--output` keeping only the last line of a download of several
    /// assets, because each line reopened (and so truncated) the file.
    #[test]
    fn a_download_of_several_assets_keeps_every_line_in_output() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/repos/o/r/releases/tags/v1.0.0",
            Canned::json(200, RELEASE),
        )
        .fallback(Canned::bytes(200, "application/octet-stream", "NEW"));
        let dir = tempfile::tempdir().expect("a temporary directory");
        let (assets, report) = (dir.path().join("assets"), dir.path().join("report.txt"));
        let (assets, report_arg) = (assets.display().to_string(), report.display().to_string());
        let argv = ["release", "download", "v1.0.0", "-D", &assets, "--output", &report_arg];
        let (result, stdout) = t::run_captured(&argv, Arc::new(fake), t::checkout);
        result.expect("the download succeeds");
        assert_eq!(stdout, "", "everything went to --output");
        let written = std::fs::read_to_string(&report).expect("--output was written");
        assert_eq!(
            written.replace(&assets, "[dir]"),
            "Downloaded [dir]/gea-x86_64.tar.gz (3 B)\nDownloaded [dir]/checksums.txt (3 B)\n"
        );
    }

    /// Bug this prevents: `release create -n x -F notes.md` (and a missing `--notes-file`)
    /// blaming `-b/--body` and `-F/--body-file`, flags `release` does not have.
    #[test]
    fn a_notes_refusal_names_the_notes_flags() {
        for verb in ["create", "edit"] {
            let argv = ["release", verb, "v1.0.0", "-n", "x", "-F", "notes.md"];
            let (result, _) = t::run_captured(&argv, Arc::new(t::transport()), t::checkout);
            let e = result.expect_err("two sources for the notes");
            assert_eq!(e.exit_code(), 2);
            assert_eq!(
                e.to_string(),
                "-n/--notes and -F/--notes-file both set the notes; use one of them",
                "{verb}"
            );
            let argv = ["release", verb, "v1.0.0", "-F", "/nonexistent/notes.md"];
            let (result, _) = t::run_captured(&argv, Arc::new(t::transport()), t::checkout);
            let e = result.expect_err("an unreadable notes file").to_string();
            assert!(e.starts_with("-F/--notes-file /nonexistent/notes.md: "), "{verb}: {e}");
        }
    }
}
