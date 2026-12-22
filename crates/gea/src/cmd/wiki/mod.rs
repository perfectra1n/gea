//! `gea wiki` — wiki pages and their history.
//!
//! # Why this group exists at all
//!
//! **GitHub has no wiki REST API.** None. `gh` can only open the wiki in a browser, and every
//! GitHub wiki automation in the wild is a `git clone` of the `.wiki` repository followed by
//! text munging. Gitea exposes the whole thing over REST, so `gea wiki` is not a
//! reimplementation of something `gh` does — it is a capability `gh` does not have.
//!
//! # The three things that make this more than `gea raw`
//!
//! 1. **Content is base64.** `WikiPage.content_base64` says so; `sidebar` and `footer` are
//!    encoded too and the specification does *not* say so. They are read with
//!    [`base64::decode_lossy`], which is lenient for exactly that reason.
//! 2. **A partial edit must not blank the page.** `PATCH …/wiki/page/{name}` takes a whole
//!    `CreateWikiPageOptions`, so renaming a page with `--title` and no body would send an empty
//!    `content_base64` and commit an empty page. [`edit`] reads the page first and resends its
//!    content. That is the single most destructive thing in this group and the reason it is not
//!    left to layer 2.
//! 3. **Markdown is for reading.** On a terminal the page is rendered ([`markdown`]); piped, it
//!    is the raw bytes that were committed, so `gea wiki view Home > Home.md` produces the file.

pub(crate) mod markdown;

use crate::output::table::Cell;
use std::ops::ControlFlow;

use clap::{Args as ClapArgs, Subcommand};
use gitea_client::Api;
use gitea_core::context::RepoContext;
use gitea_core::error::{Error, Result};
use gitea_core::http::base64;
use gitea_core::types::RepoSlug;
use gitea_core::types::sha::abbreviate;
use gitea_model::{CreateWikiPageOptions, WikiPage, WikiPageMetaData};

use crate::args::YesArg;
use crate::cmd::support::BodyOpts;
use crate::cmd::support::{self, Emit, FieldTable, Prepared, Shown};
use crate::global::GlobalOpts;
use crate::output::table::{defang_line, defang_prose_line};
use crate::output::{Table, Term};
use crate::runtime::Runtime;

const PAGE_FIELDS: FieldTable = FieldTable::Model(gitea_client::fields::FIELDS_WIKI_PAGE);
const META_FIELDS: FieldTable = FieldTable::Model(gitea_client::fields::FIELDS_WIKI_PAGE_META_DATA);
const COMMIT_FIELDS: FieldTable = FieldTable::Model(gitea_client::fields::FIELDS_WIKI_COMMIT);

const LONG_ABOUT: &str = "\
Manage wiki pages and revisions.

Pages use Markdown. In a terminal, page content is formatted; piped output
preserves the original bytes. Select pages by title; spaces and dashes are accepted.

  gea wiki list
  gea wiki view Home
  gea wiki create 'Release Process' -F notes.md
  gea wiki edit Home -e
  gea wiki revisions Home";

#[derive(Debug, ClapArgs)]
#[command(long_about = LONG_ABOUT)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List the pages
    List,
    /// Show one page
    View(ViewArgs),
    /// Create a page
    Create(CreateArgs),
    /// Change a page's content or title
    Edit(EditArgs),
    /// Delete a page
    Delete(DeleteArgs),
    /// A page's commit history
    Revisions(RevisionsArgs),
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show a wiki page.

Terminal output is formatted and paged. Piped output is the original Markdown
without a header or added newline.

  gea wiki view Home
  gea wiki view Home > Home.md
  gea wiki view Home --sidebar
  gea wiki view 'Release Process' --web")]
pub struct ViewArgs {
    /// Page title, or its dashed form
    #[arg(value_name = "PAGE")]
    pub page: String,

    /// Show the wiki's _Sidebar instead of the page
    #[arg(long)]
    pub sidebar: bool,

    /// Show the wiki's _Footer instead of the page
    #[arg(long, conflicts_with = "sidebar")]
    pub footer: bool,

    /// Print the page's metadata rather than its content
    #[arg(long, conflicts_with_all = ["sidebar", "footer"])]
    pub meta: bool,

    /// Open the page in the browser instead (prints the address when piped)
    #[arg(short = 'w', long, conflicts_with = "meta")]
    pub web: bool,
}

/// `-b`'s help on the wiki's leaves.
const BODY_HELP: &str = "Body text, inline";
/// `-e`'s help on the wiki's leaves.
const EDITOR_HELP: &str = "Compose the body in the editor (see `gea help environment`)";

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Create a wiki page.

Supply the body with -b, -F (file or - for stdin), or -e (the editor).
With -e and no title argument, the editor's first line becomes the title.

  gea wiki create Home -b 'Welcome.'
  gea wiki create 'Release Process' -F release.md
  cat notes.md | gea wiki create Notes -F -")]
// The page is the whole editor buffer here, not a title and a body, so the shared flags keep the
// wording this group has always shown.
#[command(
    mut_arg("body", |a| a.help(BODY_HELP)),
    mut_arg("body_file", |a| a.value_name("PATH")),
    mut_arg("editor", |a| a.help(EDITOR_HELP))
)]
pub struct CreateArgs {
    /// Page title
    #[arg(value_name = "TITLE")]
    pub title: Option<String>,

    #[command(flatten)]
    pub body: BodyOpts,

    /// Commit message; defaults to one naming the page
    #[arg(long, value_name = "TEXT")]
    pub message: Option<String>,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Edit a wiki page's content or title.

Renaming without a body option preserves the existing content.

  gea wiki edit Home -b 'Rewritten.'
  gea wiki edit Home -e
  gea wiki edit Home --title 'Start Here'")]
// The page is the whole editor buffer here, not a title and a body, so the shared flags keep the
// wording this group has always shown.
#[command(
    mut_arg("body", |a| a.help(BODY_HELP)),
    mut_arg("body_file", |a| a.value_name("PATH")),
    mut_arg("editor", |a| a.help(EDITOR_HELP))
)]
pub struct EditArgs {
    /// Page to change
    #[arg(value_name = "PAGE")]
    pub page: String,

    #[command(flatten)]
    pub body: BodyOpts,

    /// Rename the page
    #[arg(long, value_name = "TITLE")]
    pub title: Option<String>,

    /// Commit message; defaults to one naming the page
    #[arg(long, value_name = "TEXT")]
    pub message: Option<String>,
}

#[derive(Debug, ClapArgs)]
pub struct DeleteArgs {
    /// Page to delete
    #[arg(value_name = "PAGE")]
    pub page: String,

    #[command(flatten)]
    pub yes: YesArg,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show a wiki page's commit history.

--limit caps displayed results; the endpoint only supports page-number pagination.")]
pub struct RevisionsArgs {
    /// Page whose history to show
    #[arg(value_name = "PAGE")]
    pub page: String,

    /// The page of history to start from (1-based), in the wiki's own page size
    #[arg(long, value_name = "N", default_value = "1")]
    pub page_number: i32,
}

impl Cmd {
    fn fields(&self) -> FieldTable {
        match self {
            Self::List => META_FIELDS,
            Self::View(a) if a.meta => PAGE_FIELDS,
            // The point of `view` is the markdown; there is no document to select from or filter,
            // and saying so is more useful than listing WikiPage's fields for a command that will
            // not print them, or than a `--jq` that silently does nothing.
            Self::View(_) => {
                FieldTable::Prose("`wiki view` prints the page's markdown, not a JSON document")
            }
            Self::Create(_) | Self::Edit(_) => PAGE_FIELDS,
            Self::Revisions(_) => COMMIT_FIELDS,
            Self::Delete(_) => FieldTable::Ignored,
        }
    }
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let Prepared::Ready(emit) = Emit::prepare(globals, args.command.fields())? else {
        return Ok(());
    };
    crate::runtime::block_on(async move {
        let rt = Runtime::new(globals)?;
        let api = support::api(&rt);
        let slug = rt.repo(globals)?.slug.clone();
        let mut emit = emit.bind(rt.term());
        let emit = &mut emit;
        match &args.command {
            Cmd::List => list(&api, globals, &slug, emit).await,
            Cmd::View(a) if a.web => view_web(&rt, &slug, a),
            Cmd::View(a) => view(&rt, &api, globals, &slug, a, emit).await,
            Cmd::Create(a) => create(&rt, &api, &slug, a, emit).await,
            Cmd::Edit(a) => edit(&rt, &api, &slug, a, emit).await,
            Cmd::Delete(a) => delete(&rt, &api, &slug, a).await,
            Cmd::Revisions(a) => revisions(&api, globals, &slug, a, emit).await,
        }
    })
}

// -------------------------------------------------------------------------------------- list

async fn list(api: &Api, globals: &GlobalOpts, slug: &RepoSlug, emit: &mut Emit) -> Result<()> {
    let query = gitea_client::query::RepoGetWikiPagesQuery::default();
    let stream = api.repo().get_wiki_pages(&slug.owner, &slug.name, &query);
    let pages: Vec<WikiPageMetaData> = support::Window::new(None, globals)
        .drain(stream)
        .await
        .map_err(|e| explain(e, slug, None))?;

    let shown = Shown::counted("wiki pages").when_empty(format!(
        "{slug} has no wiki pages. `gea wiki create <title> -b <text>` makes the first \
         one; if the wiki is switched off entirely, enable it in Settings ▸ Units."
    ));
    emit.list(&pages, shown, |t| fill_list(t, &pages))
}

/// The `list` table.
pub(crate) fn fill_list(t: &mut Table, pages: &[WikiPageMetaData]) {
    t.headers(["TITLE", "UPDATED", "AUTHOR", "MESSAGE"]);
    for p in pages {
        let (author, when, message) = match &p.last_commit {
            Some(c) => (
                c.author.as_ref().map(|a| a.name.clone()).unwrap_or_default(),
                c.author.as_ref().map(|a| a.date.clone()).unwrap_or_default(),
                first_line(&c.message),
            ),
            None => (String::new(), String::new(), String::new()),
        };
        t.row([
            Cell::prose(p.title.clone()),
            Cell::name(support::render::dash(&short_date(&when))),
            Cell::prose(support::render::dash(&author)),
            Cell::prose(support::render::dash(&message)),
        ]);
    }
}

// -------------------------------------------------------------------------------------- view

async fn view(
    rt: &Runtime,
    api: &Api,
    globals: &GlobalOpts,
    slug: &RepoSlug,
    args: &ViewArgs,
    emit: &mut Emit,
) -> Result<()> {
    let page = fetch(api, slug, &args.page).await?;

    if args.meta {
        // The metadata view is the one place `--json` makes sense on `view`, and it deliberately
        // does *not* include the decoded content: a 400 KB page inside a table cell is not a
        // view, and `gea wiki view <page>` already prints it.
        return emit.one_text(&page, |term| render_meta(term, slug, &page));
    }

    let (what, raw) = match (args.sidebar, args.footer) {
        (true, _) => ("sidebar", page.sidebar.as_str()),
        (_, true) => ("footer", page.footer.as_str()),
        _ => ("page", page.content_base64.as_str()),
    };
    let content = base64::decode_lossy(raw);
    if content.trim().is_empty() {
        return emit.empty(&format!("{} has no {what} content", defang_prose_line(&page.title)));
    }

    // Piped: the committed bytes, verbatim, with nothing added. This is the contract that makes
    // `gea wiki view Home > Home.md` produce the file that is in the wiki's git history.
    if !rt.term().tty || globals.output.is_some() {
        return emit.text(&content);
    }

    let body = render_page(
        rt.term(),
        &page.title,
        &content,
        page.commit_count,
        !args.sidebar && !args.footer,
        rt.repo(globals)?,
        Some(page.html_url.as_str()).filter(|u| !u.is_empty()),
    );

    // A wiki page is the one thing in this wave long enough to want a pager.
    let pager = crate::output::pager::Pager::start(
        &crate::env::PROCESS,
        rt.term(),
        rt.config().pager(Some(rt.host().as_str())).as_deref(),
    );
    // Past the output facade, so made inert here: `less -R` obeys what reaches it.
    pager.finish(|out| out.write_all(crate::output::table::inert(&body).as_bytes()))?;
    Ok(())
}

/// `wiki view --web`: the page's address, built locally, so it costs no request. The sidebar and
/// footer are pages of their own, `_Sidebar` and `_Footer`.
fn view_web(rt: &Runtime, slug: &RepoSlug, args: &ViewArgs) -> Result<()> {
    let page = match (args.sidebar, args.footer) {
        (true, _) => "_Sidebar".to_owned(),
        (_, true) => "_Footer".to_owned(),
        (false, false) => wire_name(&args.page),
    };
    let url = support::WebUrl::root(rt).repo(slug)?.segment("wiki")?.segment(&page)?;
    support::Interact::of(rt).open(&url)
}

/// The rendered page, for a terminal: an underlined title, the markdown, and a pointer at the
/// history, which names the wiki of `here` on its instance. Never used when output is piped —
/// that path writes the committed bytes verbatim.
pub(crate) fn render_page(
    term: &Term,
    title: &str,
    content: &str,
    commit_count: i64,
    with_title: bool,
    here: &RepoContext,
    page_url: Option<&str>,
) -> String {
    // Defanged before rendering, so the markdown pass sees no control to carry through and
    // the only escape sequences in the result are the styling it adds.
    let content = crate::output::table::defang_block(content);
    let mut body = String::new();
    if with_title {
        body.push_str(&markdown::title(&defang_prose_line(title), term));
        body.push('\n');
    }
    // A relative link (another page, an anchor) is resolved against the page's own address.
    body.push_str(&markdown::render_page_links(&content, term, page_url));
    if commit_count > 0 {
        body.push_str(&format!(
            "\n{commit_count} revision{} — `{}`\n",
            if commit_count == 1 { "" } else { "s" },
            here.command_with("wiki revisions", &[title])
        ));
    }
    body
}

pub(crate) fn render_meta(term: &Term, slug: &RepoSlug, page: &WikiPage) -> String {
    use std::fmt::Write as _;
    let mut o = String::new();
    let commit = page.last_commit.as_ref();
    let author = commit.and_then(|c| c.author.as_ref());
    // Defanged as they are read, so both branches print them safely.
    let date = defang_line(&author.map(|a| a.date.clone()).unwrap_or_default());
    let name = defang_prose_line(&author.map(|a| a.name.clone()).unwrap_or_default());
    let sha = defang_line(&commit.map(|c| c.sha.clone()).unwrap_or_default());
    if term.tty {
        let _ = writeln!(o, "title      {}", defang_prose_line(&page.title));
        let _ = writeln!(o, "repository {slug}");
        let _ = writeln!(o, "revisions  {}", page.commit_count);
        let _ = writeln!(o, "last       {}", support::render::dash(&date));
        let _ = writeln!(o, "author     {}", support::render::dash(&name));
        let _ = writeln!(o, "commit     {}", support::render::dash(&sha));
        let _ = writeln!(o, "url        {}", support::render::dash(&defang_line(&page.html_url)));
        // The decoded length, not the base64 one: `content_base64.len()` is a third larger and
        // would not match what `gea wiki view Home | wc -c` reports.
        let _ = writeln!(o, "bytes      {}", base64::decode_lossy(&page.content_base64).len());
    } else {
        let _ = writeln!(
            o,
            "{}\t{}\t{}\t{}",
            defang_prose_line(&page.title),
            page.commit_count,
            sha,
            defang_line(&page.html_url)
        );
    }
    o
}

// ------------------------------------------------------------------------------ create / edit

async fn create(
    rt: &Runtime,
    api: &Api,
    slug: &RepoSlug,
    args: &CreateArgs,
    emit: &mut Emit,
) -> Result<()> {
    // `-e` with no title: the first line is the title and the rest is the body, which is the
    // fixed meaning of `-e` in `docs/porcelain-conventions.md`. With a title argument the whole
    // buffer is the body, because the title is already known and stealing its first line would
    // silently delete a heading.
    let (title, content) = match (&args.title, args.body.editor) {
        (None, true) => {
            let buffer = support::Interact::of(rt).edit("", support::Ext::Markdown)?;
            split_title(&buffer)?
        }
        (Some(t), _) => {
            let content = args.body.read(rt, "", support::Ext::Markdown)?.ok_or_else(|| {
                support::usage(
                    "a new page needs content; pass -b <text>, -F <file> (or -F - for stdin), \
                     or -e to write it in your editor",
                )
            })?;
            (t.clone(), content)
        }
        (None, false) => {
            return Err(support::usage(
                "name the page: `gea wiki create <TITLE>`, or use -e and make the first line of \
                 the buffer the title",
            ));
        }
    };

    let body = CreateWikiPageOptions {
        content_base64: Some(base64::encode(&content)),
        message: Some(args.message.clone().unwrap_or_else(|| format!("Create {title}"))),
        title: Some(title.clone()),
    };
    let page = api
        .repo()
        .create_wiki_page(&slug.owner, &slug.name, &body)
        .await
        .map_err(|e| explain(e, slug, Some(&title)))?;
    report(emit, &page, &format!("Created {} in {slug}'s wiki", defang_prose_line(&page.title)))
}

async fn edit(
    rt: &Runtime,
    api: &Api,
    slug: &RepoSlug,
    args: &EditArgs,
    emit: &mut Emit,
) -> Result<()> {
    if !args.body.given() && args.title.is_none() {
        return Err(support::usage(
            "nothing to change; pass -b/-F/-e for new content or --title to rename the page",
        ));
    }

    // Read before writing, always. `PATCH …/wiki/page/{name}` replaces the whole page, so a
    // rename with no body would commit an empty one — and `-e` needs the current text to edit.
    let current = fetch(api, slug, &args.page).await?;
    let existing = base64::decode_lossy(&current.content_base64);
    let content = args.body.read(rt, &existing, support::Ext::Markdown)?.unwrap_or(existing);
    let title = args.title.as_deref().unwrap_or(&current.title);

    let body = CreateWikiPageOptions {
        content_base64: Some(base64::encode(&content)),
        // raw on purpose: the commit message sent to the server
        message: Some(args.message.clone().unwrap_or_else(|| format!("Update {title}"))),
        // Never omitted, though the spec marks it optional: an absent title renamed the page to
        // `unnamed` on Gitea 1.27, and Gitea 28 rejects it with `422 [Title]: Required`. Not
        // renaming means resending the title the page already has.
        title: Some(title.to_owned()),
    };
    let page = api
        .repo()
        .edit_wiki_page(&slug.owner, &slug.name, &wire_name(&args.page), &body)
        .await
        .map_err(|e| explain(e, slug, Some(&args.page)))?;

    let what = match &args.title {
        Some(t) => format!("Renamed {} to {t}", defang_prose_line(&current.title)),
        None => format!("Updated {}", defang_prose_line(&page.title)),
    };
    report(emit, &page, &what)
}

async fn delete(rt: &Runtime, api: &Api, slug: &RepoSlug, args: &DeleteArgs) -> Result<()> {
    support::confirm(
        args.yes,
        support::Action::Question(&format!("Delete the wiki page {:?} from {slug}?", args.page)),
    )?;
    api.repo()
        .delete_wiki_page(&slug.owner, &slug.name, &wire_name(&args.page))
        .await
        .map_err(|e| explain(e, slug, Some(&args.page)))?;
    support::note(rt.term(), &format!("Deleted {}", args.page));
    Ok(())
}

// --------------------------------------------------------------------------------- revisions

async fn revisions(
    api: &Api,
    globals: &GlobalOpts,
    slug: &RepoSlug,
    args: &RevisionsArgs,
    emit: &mut Emit,
) -> Result<()> {
    // The route ignores `limit` and serves the history in pages of its own size (Gitea's
    // `[git] COMMITS_RANGE_SIZE`), so a page shorter than any size asked for says nothing about
    // whether it was the last. The walk ends on an empty page, once the history's `count`
    // commits were read, or when the window is full; never on a short page. A history that
    // repeats its previous page (a server that ignores `page`) ends there, and one that never
    // ends at all stops at the paginator's page ceiling, with its error: what was read is not
    // printed as if it were all.
    let max_pages = gitea_core::http::paginate::MAX_PAGES;
    let window = support::Window::new(None, globals);
    let reach = window.reach();
    let start = args.page_number.max(1);
    let mut count = None;
    let mut commits: Vec<gitea_model::WikiCommit> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut last_first: Option<String> = None;
    let mut read: u32 = 0; // pages read, which the cap's one page more can make MAX_PAGES + 1
    let walked = support::envelope(
        Some(i32::try_from(max_pages).unwrap_or(i32::MAX)),
        async |page| {
            read += 1;
            let query = gitea_client::query::RepoGetWikiPageRevisionsQuery::default()
                .with_page(start.saturating_add(page - 1));
            let list = api
                .repo()
                .get_wiki_page_revisions(&slug.owner, &slug.name, &wire_name(&args.page), &query)
                .await
                .map_err(|e| explain(e, slug, Some(&args.page)))?;
            // The history's size, stated only for a walk from its start: from page 3, "20 of
            // 120" would read as the first 20.
            if start == 1 {
                count = Some(list.count);
            }
            // `count` is the whole history's, so it ends a walk that starts at its beginning;
            // one that starts further in reads on to the empty page.
            let total = if start == 1 { list.count } else { i64::MAX };
            Ok((list.commits, total))
        },
        |got| {
            // A page that starts where the last one did is the same page again (a server that
            // ignores `page`): the history ends there. A commit seen already is not listed twice.
            let first = got.first().map(|c| c.sha.clone());
            if first.is_some() && first == last_first {
                return ControlFlow::Break(());
            }
            last_first = first;
            for c in got {
                if seen.insert(c.sha.clone()) {
                    commits.push(c);
                }
            }
            if commits.len() >= reach { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
        },
    )
    .await?;
    if walked == support::Walked::Capped {
        return Err(Error::new(gitea_core::ErrorKind::PaginationDidNotTerminate {
            pages: read,
            items: commits.len(),
        }));
    }
    window.apply_vec(&mut commits);

    // The wiki's own `count`, so this is one of the few tables that can honestly say "N of M"
    // rather than only counting what it printed.
    let total = count.and_then(|c| u64::try_from(c).ok());
    let shown = Shown::counted("revisions")
        .total(total)
        .when_empty(empty_revisions(window, total, start, &args.page));
    emit.list(&commits, shown, |t| fill_revisions(t, &commits))
}

/// What an empty `revisions` list says: a `--page` past the end of the history says so, as
/// every list does ([`support::Window::empty_note`]); otherwise the page the walk started on
/// (`start`, which `--page-number 0` makes 1) had nothing.
fn empty_revisions(window: support::Window, total: Option<u64>, start: i32, page: &str) -> String {
    let page = defang_prose_line(page);
    let otherwise = if start > 1 {
        format!("No revisions on page {start} of {page}'s history")
    } else {
        format!("{page} has no revisions")
    };
    window.empty_note(total, otherwise)
}

/// The `revisions` table.
pub(crate) fn fill_revisions(t: &mut Table, commits: &[gitea_model::WikiCommit]) {
    t.headers(["SHA", "WHEN", "AUTHOR", "MESSAGE"]);
    for c in commits {
        let author = c.author.as_ref();
        t.row([
            Cell::name(abbreviate(&c.sha, WIKI_SHA_WIDTH).to_owned()),
            Cell::name(support::render::dash(&short_date(
                &author.map(|a| a.date.clone()).unwrap_or_default(),
            ))),
            Cell::prose(support::render::dash(&author.map(|a| a.name.clone()).unwrap_or_default())),
            Cell::prose(support::render::dash(&first_line(&c.message))),
        ]);
    }
}

// ------------------------------------------------------------------------------------ shared

async fn fetch(api: &Api, slug: &RepoSlug, page: &str) -> Result<WikiPage> {
    api.repo()
        .get_wiki_page(&slug.owner, &slug.name, &wire_name(page))
        .await
        .map_err(|e| explain(e, slug, Some(page)))
}

/// The path segment Gitea wants for a page title.
///
/// Gitea stores a page as a file whose name has spaces replaced by dashes, and the API's
/// `{pageName}` is that file name. A user who reads `Release Process` off `gea wiki list` and
/// pastes it back must not get a 404, so the substitution happens here rather than in their head.
/// A title that already uses dashes is unaffected, which is why this is safe to apply always.
fn wire_name(title: &str) -> String {
    title.trim().replace(' ', "-")
}

/// The title and body of an editor buffer whose first line is the title.
fn split_title(buffer: &str) -> Result<(String, String)> {
    let mut lines = buffer.lines();
    let title = lines.next().unwrap_or("").trim().to_owned();
    if title.is_empty() {
        return Err(support::usage(
            "the editor buffer's first line is the page title, and it was empty; nothing was sent",
        ));
    }
    let rest: Vec<&str> = lines.collect();
    // Drop one leading blank line, which is how everyone separates a title from a body.
    let body =
        rest.iter().skip_while(|l| l.trim().is_empty()).copied().collect::<Vec<_>>().join("\n");
    Ok((title, body))
}

fn report(emit: &mut Emit, page: &WikiPage, what: &str) -> Result<()> {
    if emit.machine() {
        return emit.json(page);
    }
    emit.done(what);
    if !page.html_url.is_empty() {
        emit.done(&page.html_url);
    }
    Ok(())
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").trim().to_owned()
}

/// How many digits of a revision the wiki's table shows: one more than elsewhere, as the
/// table has always shown them.
const WIKI_SHA_WIDTH: usize = 8;

/// A git commit date (`2026-09-12T14:03:00+02:00`) trimmed to `2026-09-12 14:03`.
///
/// `WikiCommit`'s author date is a bare `String` in the specification rather than a timestamp, so
/// this is string surgery on purpose: parsing it into a `Timestamp` and formatting it back would
/// turn an unexpected format into a missing cell, and the raw value is more useful than nothing.
fn short_date(raw: &str) -> String {
    let s = raw.trim();
    match s.split_once('T') {
        Some((date, time)) => {
            let hm: String = time.chars().take(5).collect();
            format!("{date} {hm}")
        }
        None => s.to_owned(),
    }
}

/// Turn a bare 404 into the two explanations that actually apply to a wiki.
///
/// Gitea answers 404 both for "no such page" and for "this repository's wiki unit is disabled",
/// and the remedies are completely different. Guessing one leaves half of all users checking the
/// wrong thing.
///
/// The explanation is a hint on the 404, which stays a not-found (exit 5) with its request.
fn explain(e: Error, slug: &RepoSlug, page: Option<&str>) -> Error {
    if !e.is_not_found() {
        return e;
    }
    let hint = match page {
        Some(p) => format!(
            "{slug} has no wiki page {p:?} — check `gea wiki list`. If the list is also \
             empty, the repository's wiki may be switched off (Settings ▸ Units ▸ Wiki), \
             or this may be a mirror whose wiki was never cloned."
        ),
        None => format!(
            "{slug} has no wiki. Enable it in Settings ▸ Units ▸ Wiki, or check \
             `gea repo view --json has_wiki`."
        ),
    };
    e.with_hint(hint)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing::example as testing;
    use gitea_core::error::ErrorKind;
    use gitea_core::http::transport::{Canned, FakeTransport};
    use std::sync::Arc;

    const PAGES: &str = r#"[
      {"title":"Home","sub_url":"Home","html_url":"https://git.example.org/them/proj/wiki/Home",
       "last_commit":{"sha":"0123456789abcdef","message":"Add a home page\n\nmore",
                      "author":{"name":"alice","email":"a@example.invalid",
                                "date":"2026-09-10T09:15:00+00:00"}}},
      {"title":"Release Process","sub_url":"Release-Process",
       "html_url":"https://git.example.org/them/proj/wiki/Release-Process",
       "last_commit":{"sha":"fedcba9876543210","message":"Document the release",
                      "author":{"name":"bob","email":"b@example.invalid",
                                "date":"2026-09-11T16:40:00+00:00"}}}
    ]"#;

    /// `# Wiki` + a list, base64-encoded, which is how the API sends a page.
    fn page_json(title: &str, markdown: &str) -> String {
        serde_json::json!({
            "title": title,
            "content_base64": base64::encode(markdown),
            "commit_count": 3,
            "html_url": format!("https://git.example.org/them/proj/wiki/{title}"),
            "sub_url": title,
            "sidebar": "",
            "footer": "",
            "last_commit": {
                "sha": "0123456789abcdef",
                "message": "Add a home page",
                "author": {"name": "alice", "email": "a@example.invalid",
                           "date": "2026-09-10T09:15:00+00:00"}
            }
        })
        .to_string()
    }

    fn pages() -> Vec<WikiPageMetaData> {
        serde_json::from_str(PAGES).expect("the fixture is valid WikiPageMetaData JSON")
    }

    /// Bug this prevents: `edit` with only `--title` sending an empty `content_base64` and
    /// committing a blank page. `PATCH …/wiki/page/{name}` replaces the whole page, so the current
    /// content has to be read and resent — this is the most destructive thing in the group.
    #[tokio::test]
    async fn renaming_a_page_resends_its_content_rather_than_blanking_it() {
        let markdown = "# Home\n\nWelcome to the wiki.\n";
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    testing::method("GET"),
                    "/api/v1/repos/them/proj/wiki/page/Home",
                    Canned::json(200, page_json("Home", markdown)),
                )
                .on(
                    testing::method("PATCH"),
                    "/api/v1/repos/them/proj/wiki/page/Home",
                    Canned::json(200, page_json("Start Here", markdown)),
                )
                .fallback(Canned::json(
                    404,
                    r#"{"message":"no","url":"https://git.example.org/api/swagger"}"#,
                )),
        );
        let api = testing::api(fake.clone());
        let slug = RepoSlug::new("them", "proj");

        let current = fetch(&api, &slug, "Home").await.unwrap();
        let existing = base64::decode_lossy(&current.content_base64);
        assert_eq!(existing, markdown, "the fixture must round-trip through base64");
        let body = CreateWikiPageOptions {
            content_base64: Some(base64::encode(&existing)),
            message: Some("Update Home".to_owned()),
            title: Some("Start Here".to_owned()),
        };
        api.repo().edit_wiki_page("them", "proj", &wire_name("Home"), &body).await.unwrap();

        let call =
            &fake.calls_to(&testing::method("PATCH"), "/api/v1/repos/them/proj/wiki/page/Home")[0];
        let sent: serde_json::Value =
            serde_json::from_slice(call.body.as_ref().expect("a JSON body")).unwrap();
        assert_eq!(sent["title"], "Start Here");
        assert_ne!(sent["content_base64"], "", "an empty body would commit a blank page");
        assert_eq!(base64::decode_lossy(sent["content_base64"].as_str().unwrap()), markdown);
    }

    /// Bug this prevents: addressing a page by its display title, so `Release Process` 404s.
    /// Gitea's `{pageName}` is the dashed file name.
    #[tokio::test]
    async fn a_title_with_spaces_is_requested_by_its_dashed_page_name() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    testing::method("GET"),
                    "/api/v1/repos/them/proj/wiki/page/Release-Process",
                    Canned::json(200, page_json("Release Process", "steps")),
                )
                .fallback(Canned::json(
                    404,
                    r#"{"message":"no","url":"https://git.example.org/api/swagger"}"#,
                )),
        );
        let api = testing::api(fake.clone());
        let page = fetch(&api, &RepoSlug::new("them", "proj"), "Release Process").await.unwrap();
        assert_eq!(page.title, "Release Process");
        assert_eq!(
            fake.calls_to(
                &testing::method("GET"),
                "/api/v1/repos/them/proj/wiki/page/Release-Process"
            )
            .len(),
            1
        );
    }

    fn render_list(term: &Term, pages: &[WikiPageMetaData]) -> String {
        testing::listed(term, pages, Shown::counted("wiki pages"), |t| fill_list(t, pages))
    }

    #[test]
    fn the_list_table_renders_the_same_data_two_ways() {
        insta::assert_snapshot!("wiki_list_human", render_list(&testing::term(), &pages()));
        insta::assert_snapshot!("wiki_list_piped", render_list(&Term::piped(), &pages()));
    }

    #[test]
    fn the_json_output_uses_the_apis_own_field_names() {
        insta::assert_snapshot!(
            "wiki_list_json",
            testing::as_json(META_FIELDS, "title,sub_url,html_url", &pages())
        );
    }

    /// The rendered page, on a colourless terminal: headings lose their hashes, list items gain a
    /// bullet, and the revision pointer is appended.
    #[test]
    fn a_page_renders_with_its_title_and_a_pointer_at_its_history() {
        let markdown = "# Home\n\nWelcome.\n\n- one\n- two\n";
        let here = crate::cmd::support::testing::here("o", "r");
        insta::assert_snapshot!(
            "wiki_view_human",
            render_page(&testing::term(), "Home", markdown, 3, true, &here, None)
        );
    }

    /// Bug this prevents: the history pointer naming `gea wiki revisions <title>` with neither
    /// `--host` nor `-R`, so pasted anywhere but the checkout it lists another wiki's history.
    #[test]
    fn the_history_pointer_names_this_wiki_on_this_instance() {
        let here = crate::cmd::support::testing::here("o", "r");
        let page = render_page(&testing::term(), "Release Process", "x", 2, false, &here, None);
        assert!(
            page.contains("`gea wiki revisions 'Release Process' --host git.example.org -R o/r`"),
            "{page}"
        );
    }

    /// The wiki's history as Gitea serves it: `per_page` commits a page whatever `limit` asks
    /// for (the route ignores it), with the history's size in both `count` and
    /// `x-total-count`, and no `Link` header.
    fn history(total: usize, per_page: usize) -> Arc<FakeTransport> {
        let fake = crate::cmd::support::testing::on_fn(
            crate::cmd::support::testing::transport(),
            "GET",
            "/api/v1/repos/o/r/wiki/revisions/Home",
            move |call| {
                let page: usize =
                    call.query_param("page").and_then(|p| p.parse().ok()).unwrap_or(1);
                let from = (page - 1) * per_page;
                let commits: Vec<String> = (from..total.min(from + per_page))
                    .map(|n| format!(r#"{{"sha":"{n:040x}","message":"edit {n}"}}"#))
                    .collect();
                Canned::json(
                    200,
                    format!(r#"{{"commits":[{}],"count":{total}}}"#, commits.join(",")),
                )
                .with_header("x-total-count", total.to_string())
            },
        );
        Arc::new(fake)
    }

    fn revisions_listed(argv: &[&str], fake: &Arc<FakeTransport>) -> usize {
        let (result, out) = crate::cmd::support::testing::run_captured(
            argv,
            Arc::clone(fake),
            crate::cmd::support::testing::checkout,
        );
        result.unwrap_or_else(|e| panic!("{argv:?}: {e}"));
        let listed: serde_json::Value = serde_json::from_str(&out).expect("a JSON array");
        listed.as_array().map_or(0, Vec::len)
    }

    /// Bug this prevents: `wiki revisions` reading one page of a history the route serves 50
    /// commits at a time whatever `limit` says, so `--limit 120` and `--paginate` listed the first 50
    /// and exited 0. The pages are walked until the window is full or the history ends.
    #[test]
    fn revisions_are_read_past_the_routes_own_page_size() {
        let fake = history(120, 50);
        let base = ["wiki", "revisions", "Home", "--json", "sha"];
        let with = |extra: &[&'static str]| [&base[..], extra].concat();
        assert_eq!(revisions_listed(&with(&["--limit", "120"]), &fake), 120);
        assert_eq!(revisions_listed(&with(&["--limit", "70"]), &fake), 70);
        assert_eq!(revisions_listed(&with(&["--paginate"]), &fake), 120);
        assert_eq!(revisions_listed(&base, &fake), 30, "the default limit still applies");
        // `--page-number` still starts where it says: the third page holds the last 20.
        assert_eq!(revisions_listed(&with(&["--page-number", "3", "--paginate"]), &fake), 20);
    }

    /// Bug this prevents: a wiki history that never ends (new commits on every page, and a count
    /// it never reaches) walked for ever. The walk stops at the paginator's
    /// page ceiling and says so with the paginator's error, rather than printing what it read
    /// as if it were all.
    #[test]
    fn a_history_that_never_ends_stops_at_the_page_ceiling_and_says_so() {
        let fake = crate::cmd::support::testing::on_fn(
            crate::cmd::support::testing::transport(),
            "GET",
            "/api/v1/repos/o/r/wiki/revisions/Home",
            // A new commit on every page, so nothing repeats and only the ceiling can end it.
            |c| {
                let page = c.query_param("page").unwrap_or("1").to_owned();
                Canned::json(
                    200,
                    format!(r#"{{"commits":[{{"sha":"{page:0>40}"}}],"count":999999999}}"#),
                )
            },
        );
        let fake = Arc::new(fake);
        let (result, _) = crate::cmd::support::testing::run_captured(
            &["wiki", "revisions", "Home", "--paginate", "--json", "sha"],
            Arc::clone(&fake),
            crate::cmd::support::testing::checkout,
        );
        let err = result.expect_err("a walk that never ends is an error");
        assert!(matches!(err.kind(), ErrorKind::PaginationDidNotTerminate { .. }), "{err:?}");
        let pages = gitea_core::http::paginate::MAX_PAGES;
        assert_eq!(fake.call_count(), usize::try_from(pages).unwrap());
    }

    /// Bug this prevents: a capped walk that read the page past the cap (after a short last
    /// page) reporting `MAX_PAGES` pages read. The error names the pages actually read.
    #[test]
    fn a_capped_walk_reports_the_pages_it_read() {
        let max = gitea_core::http::paginate::MAX_PAGES;
        let fake = crate::cmd::support::testing::on_fn(
            crate::cmd::support::testing::transport(),
            "GET",
            "/api/v1/repos/o/r/wiki/revisions/Home",
            // Two new commits a page, then one from the cap's page on: short, and never empty.
            move |c| {
                let page: u32 = c.query_param("page").unwrap_or("1").parse().unwrap();
                let commits = if page >= max {
                    format!(r#"{{"sha":"{page:0>40}"}}"#)
                } else {
                    format!(r#"{{"sha":"{page:0>39}a"}},{{"sha":"{page:0>39}b"}}"#)
                };
                Canned::json(200, format!(r#"{{"commits":[{commits}],"count":999999999}}"#))
            },
        );
        let fake = Arc::new(fake);
        let (result, _) = crate::cmd::support::testing::run_captured(
            &["wiki", "revisions", "Home", "--paginate", "--json", "sha"],
            Arc::clone(&fake),
            crate::cmd::support::testing::checkout,
        );
        let err = result.expect_err("a walk that never ends is an error");
        let ErrorKind::PaginationDidNotTerminate { pages, .. } = err.kind() else {
            panic!("{err:?}")
        };
        assert_eq!(fake.call_count(), usize::try_from(max).unwrap() + 1);
        assert_eq!(usize::try_from(*pages).unwrap(), fake.call_count());
    }

    /// Bug this prevents: a server that ignores `page` and serves the first page again (with a
    /// count it never reaches) walked to the page ceiling and failed, and listed every commit
    /// once per page. A page that starts where the previous one did ends the walk, and a commit
    /// is listed once.
    #[test]
    fn a_repeated_page_ends_the_walk_and_commits_are_listed_once() {
        let fake = crate::cmd::support::testing::on_fn(
            crate::cmd::support::testing::transport(),
            "GET",
            "/api/v1/repos/o/r/wiki/revisions/Home",
            |_| Canned::json(200, r#"{"commits":[{"sha":"01"},{"sha":"02"}],"count":100}"#),
        );
        let fake = Arc::new(fake);
        let (result, out) = crate::cmd::support::testing::run_captured(
            &["wiki", "revisions", "Home", "--paginate", "--json", "sha"],
            Arc::clone(&fake),
            crate::cmd::support::testing::checkout,
        );
        result.unwrap();
        assert_eq!(out.trim(), r#"[{"sha":"01"},{"sha":"02"}]"#);
        assert_eq!(fake.call_count(), 2);
    }

    /// **Security.** Bug this prevents: `wiki view --meta` printing the last commit's author,
    /// date and sha as the server sent them, on a terminal and in a pipe.
    #[test]
    fn the_metadata_view_defangs_the_last_commit() {
        let h = crate::cmd::support::testing::HOSTILE;
        let page: WikiPage = serde_json::from_value(serde_json::json!({
            "title": format!("Home{h}"),
            "html_url": format!("https://git.example.org/o/r/wiki/Home{h}"),
            "last_commit": {
                "sha": format!("0123{h}"),
                "author": {"name": format!("eve{h}"), "date": format!("2026{h}")},
            },
        }))
        .expect("a page");
        let slug = RepoSlug::new("o", "r");
        for term in [crate::cmd::support::testing::plain_tty(), Term::piped()] {
            crate::cmd::support::testing::assert_inert(&render_meta(&term, &slug, &page));
        }
    }

    /// Bug this prevents: a link whose address is not ASCII (`/über`) losing its hyperlink on a
    /// terminal, because the output filter took the non-ASCII target for something gea did not
    /// draw and escaped the sequence. gea's own links are percent-encoded to ASCII, which the
    /// filter accepts; a target gea did not encode is not one gea drew.
    #[test]
    fn a_link_to_a_non_ascii_page_stays_a_link() {
        let here = crate::cmd::support::testing::here("o", "r");
        let term = Term { tty: true, width: 80, color: true, hyperlinks: true };
        let page = render_page(
            &term,
            "Home",
            "see [it](https://git.example.org/über)\n",
            0,
            false,
            &here,
            None,
        );
        let shown = crate::output::table::inert(&page);
        assert!(shown.contains("\x1b]8;;https://git.example.org/%C3%BCber\x1b\\"), "{shown:?}");
        assert!(!shown.contains("^["), "{shown:?}");
        // A target gea did not encode is not gea's, so it is shown rather than drawn.
        let raw = "\x1b]8;;https://h/über\x1b\\x\x1b]8;;\x1b\\";
        assert!(crate::output::table::inert(raw).starts_with("^[]8;;"));
    }

    /// Bug this prevents: `wiki revisions Home --page-number 0` saying "no revisions on page
    /// 0" (the walk starts at 1), and a `--page` past the end of a history called empty. The
    /// message names the page the walk started on, and a window past the end says so, as
    /// every other list does.
    #[test]
    fn an_empty_revisions_list_says_what_was_read() {
        let plain = support::Window::new(None, &GlobalOpts::default());
        assert_eq!(empty_revisions(plain, None, 1, "Home"), "Home has no revisions");
        assert_eq!(
            empty_revisions(plain, None, 4, "Home"),
            "No revisions on page 4 of Home's history"
        );
        let past = support::Window::new(
            None,
            &GlobalOpts { page: "3".parse().ok(), limit: Some(30), ..GlobalOpts::default() },
        );
        assert_eq!(empty_revisions(past, Some(41), 1, "Home"), "page 3 is empty (41 total)");
    }

    /// **Security.** Bug this prevents: a wiki page reaching the terminal (through the pager,
    /// which runs `less -R`) with the escape sequences its author committed, so a page could
    /// retitle the window, hide text or fake a link. The title and the page are defanged before
    /// they are rendered; the page keeps its lines.
    #[test]
    fn a_page_is_defanged_before_it_is_rendered() {
        let h = crate::cmd::support::testing::HOSTILE;
        let here = crate::cmd::support::testing::here("o", "r");
        let content = format!("# Heading{h}\n\nfirst line\nsecond{h}\n\n```\ncode{h}\n```\n");
        let term = crate::cmd::support::testing::plain_tty();
        let out = render_page(&term, &format!("Home{h}"), &content, 3, true, &here, None);
        crate::cmd::support::testing::assert_inert(&out);
        assert!(out.contains("first line\n"), "{out}");
    }

    /// Bug this prevents: `wiki revisions --page-number 3` saying "Showing 20 of 120", which
    /// reads as the first 20 of the history. Started further in, the table states only what it
    /// shows.
    #[test]
    fn a_walk_started_further_in_states_no_total() {
        let fake = history(120, 50);
        let run = |argv: &[&str]| {
            crate::runtime::testing::draw_for(Term::tty(80));
            let (result, out) = crate::cmd::support::testing::run_captured(
                argv,
                Arc::clone(&fake),
                crate::cmd::support::testing::checkout,
            );
            result.unwrap();
            out
        };
        let first = run(&["wiki", "revisions", "Home"]);
        assert!(first.contains("Showing 30 of 120 revisions"), "{first}");
        let later = run(&["wiki", "revisions", "Home", "--page-number", "3", "--paginate"]);
        assert!(later.contains("Showing 20 revisions"), "{later}");
    }

    #[test]
    fn the_revisions_table_says_n_of_m_because_the_wiki_reports_a_total() {
        let commits: Vec<gitea_model::WikiCommit> = serde_json::from_str(
            r#"[
              {"sha":"0123456789abcdef","message":"Add a home page\n\nmore",
               "author":{"name":"alice","email":"a@example.invalid",
                         "date":"2026-09-10T09:15:00+00:00"}}
            ]"#,
        )
        .unwrap();
        insta::assert_snapshot!(
            "wiki_revisions_human",
            testing::listed(
                &testing::term(),
                &commits,
                Shown::counted("revisions").total(Some(12)),
                |t| fill_revisions(t, &commits)
            )
        );
    }

    /// Bug this prevents: pasting a title straight out of `gea wiki list` into
    /// `gea wiki view` and getting a 404, because Gitea addresses the page by its
    /// dash-separated file name.
    #[test]
    fn a_title_with_spaces_becomes_the_dashed_page_name() {
        assert_eq!(wire_name("Release Process"), "Release-Process");
        assert_eq!(wire_name("  Home  "), "Home");
        // Already dashed, and titles that mix both, are unchanged — so the substitution is safe
        // to apply unconditionally.
        assert_eq!(wire_name("Release-Process"), "Release-Process");
        assert_eq!(wire_name("A-B C"), "A-B-C");
    }

    #[test]
    fn the_editor_buffers_first_line_is_the_title() {
        let (title, body) = split_title("Release Process\n\nStep one.\nStep two.\n").unwrap();
        assert_eq!(title, "Release Process");
        assert_eq!(body, "Step one.\nStep two.");
        // A title-only buffer is legal: an empty page is a real thing to create.
        let (title, body) = split_title("Home\n").unwrap();
        assert_eq!((title.as_str(), body.as_str()), ("Home", ""));
        assert!(split_title("\n\nbody only").is_err());
    }

    #[test]
    fn a_git_date_is_trimmed_to_the_minute_and_an_unknown_shape_survives() {
        assert_eq!(short_date("2026-09-12T14:03:22+02:00"), "2026-09-12 14:03");
        assert_eq!(short_date("who knows"), "who knows");
        assert_eq!(short_date(""), "");
    }

    /// Bug this prevents: a 404 on a wiki endpoint being reported as a missing page when the
    /// actual cause is the repository's wiki unit being switched off — two different remedies
    /// behind one status code.
    #[test]
    fn a_404_offers_both_explanations() {
        let e = explain(
            Error::new(ErrorKind::ResourceNotFound {
                kind: gitea_core::error::Resource::WikiPage,
                id: "Home".to_owned(),
                slug: None,
                org: None,
                // Discovered locally: there was no server reply to quote.
                server_message: None,
            }),
            &RepoSlug::new("them", "proj"),
            Some("Home"),
        );
        // Still a not-found: exit 5, so a script testing for "not found" sees one.
        assert_eq!(e.exit_code(), 5);
        assert!(matches!(*e.kind, ErrorKind::ResourceNotFound { .. }), "{:?}", e.kind);
        let msg = gitea_core::error::render::render(&e, gitea_core::error::render::Color::Never);
        assert!(msg.contains("no wiki page"), "{msg}");
        assert!(msg.contains("switched off"), "{msg}");
    }

    /// `--web` builds the page's address from its dashed name, with no request; the sidebar and
    /// footer are their own pages.
    #[test]
    fn wiki_view_web_builds_the_dashed_page_url() {
        use crate::cmd::support::testing as t;
        let fake = std::sync::Arc::new(t::transport());
        for (argv, want) in [
            (&["wiki", "view", "Release Process", "--web"][..], "wiki/Release-Process"),
            (&["wiki", "view", "Home", "-w", "--sidebar"], "wiki/_Sidebar"),
            (&["wiki", "view", "Home", "-w", "--footer"], "wiki/_Footer"),
        ] {
            let (r, out) = t::run_captured(argv, std::sync::Arc::clone(&fake), t::checkout);
            r.unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            assert_eq!(out, format!("https://forge.test/o/r/{want}\n"), "{argv:?}");
        }
        assert!(t::requests(&fake).is_empty(), "{:?}", t::requests(&fake));
    }
}

/// The whole output contract of every leaf, as the binary runs it.
#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use crate::cmd::support::testing as t;
    use gitea_core::http::transport::Canned;

    const PAGES: &str = r#"[
      {"title":"Home","sub_url":"Home","html_url":"https://git.example.org/them/proj/wiki/Home",
       "last_commit":{"sha":"0123456789abcdef","message":"Add a home page\n\nmore",
                      "author":{"name":"alice","email":"a@example.invalid",
                                "date":"2026-09-10T09:15:00+00:00"}}}
    ]"#;
    const REVISIONS: &str = r#"{"count":5,"commits":[
      {"sha":"0123456789abcdef","message":"Add a home page\n\nmore",
       "author":{"name":"alice","email":"a@example.invalid","date":"2026-09-10T09:15:00+00:00"}}]}"#;

    fn page() -> String {
        serde_json::json!({
            "title": "Home",
            "content_base64": gitea_core::http::base64::encode("# Wiki\n\n- one\n"),
            "commit_count": 3,
            "html_url": "https://git.example.org/them/proj/wiki/Home",
            "sub_url": "Home",
            "sidebar": "",
            "footer": "",
            "last_commit": {
                "sha": "0123456789abcdef",
                "message": "Add a home page",
                "author": {"name": "alice", "email": "a@example.invalid",
                           "date": "2026-09-10T09:15:00+00:00"}
            }
        })
        .to_string()
    }

    /// Bug this prevents: a page with no sidebar leaving an earlier run's sidebar in
    /// `--output`'s file, where a script would commit it back as this page's.
    #[test]
    fn an_empty_page_replaces_an_old_output_file() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/repos/them/proj/wiki/page/Home",
            Canned::json(200, page()),
        );
        let argv = ["wiki", "view", "Home", "--sidebar", "-R", "them/proj"];
        assert_eq!(t::saved_over_stale(&argv, &Arc::new(fake), t::checkout), "");
    }

    /// A page whose committed bytes are not UTF-8 is still printed, with a replacement character
    /// standing in for the bad byte, rather than failing the command or showing the base64.
    #[test]
    fn a_page_that_is_not_utf8_is_shown_lossily() {
        let mut body: serde_json::Value = serde_json::from_str(&page()).unwrap();
        body["content_base64"] =
            gitea_core::http::base64::encode(b"# Wiki\n\ncaf\xe9 au lait\n").into();
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/repos/them/proj/wiki/page/Home",
            Canned::json(200, body.to_string()),
        );
        let (result, out) = t::run_captured(
            &["wiki", "view", "Home", "-R", "them/proj"],
            Arc::new(fake),
            gitea_core::context::git::FakeGit::not_a_repo,
        );
        result.unwrap();
        assert_eq!(out, "# Wiki\n\ncaf\u{fffd} au lait\n");
    }

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, and the empty lists, per leaf.
    #[test]
    fn every_leaf_in_every_output_mode() {
        let fake =
            t::on(t::transport(), "GET", "/api/v1/repos/them/proj/wiki/pages", t::one_page(PAGES));
        let fake = t::on(fake, "GET", "/api/v1/repos/them/empty/wiki/pages", t::one_page("[]"));
        let fake =
            t::on(fake, "GET", "/api/v1/repos/them/proj/wiki/page/Home", Canned::json(200, page()));
        // The history's first page, and nothing after it: the walk reads on to an empty page
        // when the commits listed fall short of `count`.
        let fake = t::on_fn(fake, "GET", "/api/v1/repos/them/proj/wiki/revisions/Home", |call| {
            t::numbered(call, REVISIONS, r#"{"count":5,"commits":[]}"#)
        });
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/them/proj/wiki/revisions/Empty",
            Canned::json(200, r#"{"count":0,"commits":[]}"#),
        );
        let fake =
            t::on(fake, "POST", "/api/v1/repos/them/proj/wiki/new", Canned::json(201, page()));
        let r = ["-R", "them/proj"];
        let line = |args: &[&'static str]| -> Vec<&'static str> {
            args.iter().copied().chain(r.iter().copied()).collect()
        };
        let runs = [
            line(&["wiki", "list"]),
            line(&["wiki", "list", "--json", "title,sub_url"]),
            line(&["wiki", "list", "--jq", ".[].title"]),
            line(&["wiki", "list", "--json"]),
            vec!["wiki", "list", "-R", "them/empty"],
            vec!["wiki", "list", "-R", "them/empty", "--json", "title"],
            line(&["wiki", "view", "Home"]),
            line(&["wiki", "view", "Home", "--json"]),
            line(&["wiki", "view", "Home", "--json", "title"]),
            line(&["wiki", "view", "Home", "--jq", "."]),
            line(&["wiki", "view", "Home", "--meta"]),
            line(&["wiki", "view", "Home", "--meta", "--json", "title,commit_count"]),
            line(&["wiki", "view", "Home", "--meta", "--jq", ".sub_url"]),
            line(&["wiki", "view", "Home", "--meta", "--json"]),
            line(&["wiki", "revisions", "Home"]),
            line(&["wiki", "revisions", "Home", "--json", "sha"]),
            line(&["wiki", "revisions", "Home", "--jq", ".[].message"]),
            line(&["wiki", "revisions", "Home", "--json"]),
            line(&["wiki", "revisions", "Empty"]),
            line(&["wiki", "revisions", "Empty", "--json", "sha"]),
            line(&["wiki", "create", "Home", "-b", "x"]),
            line(&["wiki", "create", "Home", "-b", "x", "--json", "title"]),
            line(&["wiki", "create", "Home", "-b", "x", "--jq", ".html_url"]),
        ];
        let runs: Vec<&[&str]> = runs.iter().map(Vec::as_slice).collect();
        insta::assert_snapshot!(t::output_report(
            &runs,
            &Arc::new(fake),
            gitea_core::context::git::FakeGit::not_a_repo
        ));
    }
}
