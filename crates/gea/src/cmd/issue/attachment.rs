//! Attachments on issues, pull requests and their comments: `gea issue attachment` and `gea pr
//! attachment`, five leaves each over one body.
//!
//! A pull request is an issue to the attachment routes, and a comment is the other place files
//! hang, so [`Host`] is the one place that picks between the issue routes and the comment ones.
//! The bytes go through `support::transfer`, which release assets use too: uploads stream from
//! disk, a 413 stays the quota error it is, and downloads come from the web root.
//!
//! Attachments are named by file name. Gitea allows two with one name, so an ambiguous name is
//! refused with the ids listed, and `--id` picks one: the same escape hatch `gea project` has.

use crate::output::table::Cell;
use std::path::{Path, PathBuf};

use clap::{Args as ClapArgs, Subcommand};
use gitea_client::Api;
use gitea_client::query::{
    IssueCreateIssueAttachmentQuery, IssueCreateIssueCommentAttachmentQuery,
};
use gitea_core::error::Result;
use gitea_core::error::render::{Command, command_with};
use gitea_core::http::{Part, Progress};
use gitea_core::types::RepoSlug;
use gitea_core::types::ids::{AttachmentId, CommentId, IssueIndex};
use gitea_model::{Attachment, EditAttachmentOptions};

use super::comment::{self, On};
use crate::args::YesArg;
use crate::cmd::support::follow_ups::FollowUps;
use crate::cmd::support::render::{self, Blank};
use crate::cmd::support::resolve::{Matching, Miss, Noun, pick};
use crate::cmd::support::targets::Plan;
use crate::cmd::support::transfer::{self, Holder, SaveArgs, Sink};
use crate::cmd::support::{self, Emit, Shown};
use crate::global::GlobalOpts;
use crate::output::table::defang_line;
use crate::runtime::Runtime;

/// The five attachment leaves, over whatever positional `T` names the issue or pull request.
#[derive(Debug, Subcommand)]
pub enum AttachmentCmd<T: ClapArgs> {
    /// List the attachments
    List(Leaf<T, ListArgs>),
    /// Upload files as attachments
    Upload(Leaf<T, UploadArgs>),
    /// Download attachments
    Download(Leaf<T, DownloadArgs>),
    /// Rename an attachment
    Edit(Leaf<T, EditArgs>),
    /// Delete attachments
    Delete(Leaf<T, DeleteArgs>),
}

impl<T: ClapArgs> AttachmentCmd<T> {
    /// The positional that names the issue or pull request, whichever leaf this is.
    pub fn target(&self) -> &T {
        match self {
            Self::List(l) => &l.target,
            Self::Upload(l) => &l.target,
            Self::Download(l) => &l.target,
            Self::Edit(l) => &l.target,
            Self::Delete(l) => &l.target,
        }
    }

    /// The leaf's own flags.
    pub fn action(&self) -> Action<'_> {
        match self {
            Self::List(l) => Action::List(&l.leaf),
            Self::Upload(l) => Action::Upload(&l.leaf),
            Self::Download(l) => Action::Download(&l.leaf),
            Self::Edit(l) => Action::Edit(&l.leaf),
            Self::Delete(l) => Action::Delete(&l.leaf),
        }
    }
}

/// One leaf: the issue or pull request, then the leaf's own arguments.
#[derive(Debug, ClapArgs)]
pub struct Leaf<T: ClapArgs, L: ClapArgs> {
    #[command(flatten)]
    pub target: T,

    #[command(flatten)]
    pub leaf: L,
}

/// What an attachment command does, borrowed from whichever group parsed it.
#[derive(Debug, Clone, Copy)]
pub enum Action<'a> {
    List(&'a ListArgs),
    Upload(&'a UploadArgs),
    Download(&'a DownloadArgs),
    Edit(&'a EditArgs),
    Delete(&'a DeleteArgs),
}

/// `--comment`, which every leaf takes.
#[derive(Debug, Default, ClapArgs)]
pub struct HostArgs {
    /// Use this comment's attachments instead (a comment id, as `view --comments` prints)
    #[arg(long, value_name = "COMMENT-ID", value_parser = crate::args::refusing::<CommentId>)]
    pub comment: Option<CommentId>,
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    #[command(flatten)]
    pub host: HostArgs,
}

#[derive(Debug, ClapArgs)]
pub struct UploadArgs {
    /// Files to upload
    #[arg(value_name = "FILE", required = true, num_args = 1..)]
    pub files: Vec<PathBuf>,

    /// Upload under this name instead of the file's. Only with one file
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,

    /// Replace an attachment that already has the name
    #[arg(long)]
    pub clobber: bool,

    #[command(flatten)]
    pub host: HostArgs,
}

#[derive(Debug, ClapArgs)]
pub struct DownloadArgs {
    /// Attachments to download, by name. All of them when none is named
    #[arg(value_name = "NAME")]
    pub names: Vec<String>,

    /// Only attachments with this name (ignoring case) or, failing that, whose name matches this
    /// glob (`*`, `?`, `[a-z]`, `{a,b}`; `\` matches the next character as itself). Repeatable
    #[arg(short = 'p', long, value_name = "GLOB")]
    pub pattern: Vec<String>,

    /// The attachment with this id, when two share a name. With a name, it must have that name
    #[arg(
        long,
        value_name = "ID",
        value_parser = crate::args::refusing::<AttachmentId>,
        conflicts_with = "pattern"
    )]
    pub id: Option<AttachmentId>,

    #[command(flatten)]
    pub save: SaveArgs,

    #[command(flatten)]
    pub host: HostArgs,
}

#[derive(Debug, ClapArgs)]
pub struct EditArgs {
    /// The attachment, by name
    #[arg(value_name = "NAME")]
    pub current: String,

    /// Its new name
    #[arg(long, value_name = "NEW", required = true)]
    pub name: String,

    /// Pick the attachment by id when two share the name
    #[arg(long, value_name = "ID", value_parser = crate::args::refusing::<AttachmentId>)]
    pub id: Option<AttachmentId>,

    #[command(flatten)]
    pub host: HostArgs,
}

#[derive(Debug, ClapArgs)]
pub struct DeleteArgs {
    /// Attachments to delete, by name. All are checked before any is deleted
    #[arg(value_name = "NAME", required = true, num_args = 1..)]
    pub names: Vec<String>,

    /// Pick the attachment by id when two share the name. Only with one name
    #[arg(long, value_name = "ID", value_parser = crate::args::refusing::<AttachmentId>)]
    pub id: Option<AttachmentId>,

    #[command(flatten)]
    pub yes: YesArg,

    #[command(flatten)]
    pub host: HostArgs,
}

impl Action<'_> {
    fn comment(self) -> Option<CommentId> {
        match self {
            Self::List(a) => a.host.comment,
            Self::Upload(a) => a.host.comment,
            Self::Download(a) => a.host.comment,
            Self::Edit(a) => a.host.comment,
            Self::Delete(a) => a.host.comment,
        }
    }

    /// What can be refused from the flags alone, before the runtime.
    pub fn validate(self) -> Result<()> {
        match self {
            Self::Upload(a) if a.name.is_some() && a.files.len() > 1 => {
                Err(support::usage("--name renames one file, so it cannot be used with several"))
            }
            Self::Delete(DeleteArgs { id: Some(_), names, .. })
            | Self::Download(DownloadArgs { id: Some(_), names, .. })
                if names.len() > 1 =>
            {
                Err(support::usage(
                    "--id picks one attachment, so it cannot be used with several names",
                ))
            }
            Self::List(_)
            | Self::Upload(_)
            | Self::Download(_)
            | Self::Edit(_)
            | Self::Delete(_) => Ok(()),
        }
    }
}

// ---------------------------------------------------------------------------------- host

/// Where the attachments are: an issue (or pull request), or one of its comments.
#[derive(Debug, Clone, Copy)]
pub enum Host {
    Issue(IssueIndex),
    Comment { issue: IssueIndex, comment: CommentId },
}

/// How an attachment is spoken of in a lookup's refusal.
const ATTACHMENT: Noun = Noun {
    one: "attachment",
    many: "attachments",
    called: "called",
    keys: "names",
    field: "name",
    prose: false,
};

impl Host {
    /// The API route the attachments here live at, for the commands that pick one by id.
    fn collection(self, slug: &RepoSlug) -> String {
        match self {
            Self::Issue(n) => format!("repos/{slug}/issues/{n}/assets"),
            Self::Comment { comment, .. } => {
                format!("repos/{slug}/issues/comments/{comment}/assets")
            }
        }
    }

    /// What the attachments belong to, for messages: `#12`, or `comment 55 on #12`.
    fn label(self) -> String {
        match self {
            Self::Issue(n) => format!("#{n}"),
            Self::Comment { issue, comment } => format!("comment {comment} on #{issue}"),
        }
    }

    /// `{group} attachment {verb} {n}`: the words after `gea` of a command acting here, before
    /// its operands. `group` is `issue` or `pr`.
    fn words(self, group: &str, verb: &str) -> String {
        let n = match self {
            Self::Issue(n) | Self::Comment { issue: n, .. } => n,
        };
        format!("{group} attachment {verb} {n}")
    }

    /// `cmd` acting here: with `--comment <id>` for a comment's files.
    fn on(self, cmd: Command) -> Command {
        match self {
            Self::Issue(_) => cmd,
            Self::Comment { comment, .. } => cmd.flag(&format!("--comment {comment}")),
        }
    }

    /// `gea {group} attachment {verb} {n} <operands>` acting here, for a retry: on the
    /// repository `steps` names ([`FollowUps::gea_with`]), with `--comment` for a comment's
    /// files.
    pub fn retry(self, steps: &FollowUps, group: &str, verb: &str, operands: &[&str]) -> Command {
        self.on(steps.gea_with(self.words(group, verb), operands))
    }

    pub async fn list(self, api: &Api, slug: &RepoSlug) -> Result<Vec<Attachment>> {
        let (o, r) = (&slug.owner, &slug.name);
        match self {
            Self::Issue(n) => api.issue().list_issue_attachments(o, r, n.get()).await,
            Self::Comment { comment, .. } => {
                api.issue().list_issue_comment_attachments(o, r, comment.get()).await
            }
        }
    }

    pub async fn upload(
        self,
        api: &Api,
        slug: &RepoSlug,
        part: Part,
        name: &str,
        progress: Progress,
    ) -> Result<Attachment> {
        let (o, r) = (&slug.owner, &slug.name);
        match self {
            Self::Issue(n) => {
                let q = IssueCreateIssueAttachmentQuery::default().with_name(name);
                api.issue().create_issue_attachment(o, r, n.get(), part, &q, progress).await
            }
            Self::Comment { comment, .. } => {
                let q = IssueCreateIssueCommentAttachmentQuery::default().with_name(name);
                api.issue()
                    .create_issue_comment_attachment(o, r, comment.get(), part, &q, progress)
                    .await
            }
        }
    }

    pub async fn rename(
        self,
        api: &Api,
        slug: &RepoSlug,
        id: AttachmentId,
        name: &str,
    ) -> Result<Attachment> {
        let (o, r) = (&slug.owner, &slug.name);
        let body = EditAttachmentOptions { name: Some(name.to_owned()) };
        match self {
            Self::Issue(n) => {
                api.issue().edit_issue_attachment(o, r, n.get(), id.get(), &body).await
            }
            Self::Comment { comment, .. } => {
                api.issue()
                    .edit_issue_comment_attachment(o, r, comment.get(), id.get(), &body)
                    .await
            }
        }
    }

    /// Delete attachment `id` here. An attachment's id is never reused, so a retry that finds it
    /// gone, after the first attempt's answer was lost, is the delete done
    /// ([`gitea_core::http::Client::deleting`]), not a failure.
    pub async fn delete(self, api: &Api, slug: &RepoSlug, id: AttachmentId) -> Result<()> {
        let (o, r) = (&slug.owner, &slug.name);
        let api = Api::new(api.client().deleting());
        match self {
            Self::Issue(n) => api.issue().delete_issue_attachment(o, r, n.get(), id.get()).await,
            Self::Comment { comment, .. } => {
                api.issue().delete_issue_comment_attachment(o, r, comment.get(), id.get()).await
            }
        }
    }
}

// ------------------------------------------------------------------------------------ run

/// One body for `issue attachment` and `pr attachment`, given the issue or pull request.
pub async fn run(
    rt: &Runtime,
    api: &Api,
    on: On<'_>,
    action: Action<'_>,
    emit: &mut Emit,
    globals: &GlobalOpts,
) -> Result<()> {
    action.validate()?;
    // A comment named by id is checked to be on this issue before anything else, for the
    // reason `comment::on_thread` gives.
    let host = match action.comment() {
        Some(id) => {
            comment::on_thread(api, on, id).await?;
            Host::Comment { issue: on.index, comment: id }
        }
        None => Host::Issue(on.index),
    };
    let label = host.label();
    let collection = host.collection(on.slug);
    let holder = Holder { noun: ATTACHMENT, name: &label, collection: &collection };
    let here =
        Here { api, slug: on.slug, host, holder, group: on.thread.group(), carried: on.carried };
    match action {
        Action::List(_) => list(&here, emit).await,
        Action::Upload(a) => upload(rt, &here, a, emit).await,
        Action::Download(a) => download(rt, &here, a, emit, globals).await,
        Action::Edit(a) => rename(&here, a, emit).await,
        Action::Delete(a) => delete(&here, a, emit).await,
    }
}

/// Where a leaf acts: the client, the repository, the issue or comment, and how messages name it.
struct Here<'a> {
    api: &'a Api,
    slug: &'a RepoSlug,
    host: Host,
    holder: Holder<'a>,
    /// `issue` or `pr`, for the commands messages name.
    group: &'static str,
    /// The repository a retry names ([`carried`](crate::cmd::support::follow_ups::carried)).
    carried: &'a crate::cmd::support::follow_ups::Carry,
}

impl Here<'_> {
    async fn items(&self) -> Result<Vec<Attachment>> {
        self.host.list(self.api, self.slug).await
    }

    /// `gea {group} attachment {verb} …` acting here, for a hint: on this instance and
    /// repository, through the shared command builder.
    fn gea(&self, verb: &str) -> String {
        let words = self.host.words(self.group, verb);
        let instance = crate::session::instance();
        let cmd = command_with(&words, &[], instance.as_deref(), Some(self.slug));
        // As the caller: an attachment is uploaded, renamed or deleted as its uploader.
        self.carried.as_caller(self.host.on(cmd)).to_string()
    }
}

async fn list(here: &Here<'_>, emit: &mut Emit) -> Result<()> {
    let items = here.items().await?;
    // raw on purpose: what the attachments hang on, as the user named it
    let noun = format!("attachments on {}", here.holder.name);
    emit.list(&items, Shown::counted(&noun), |table| {
        table.headers(["NAME", "SIZE", "ID", "UPLOADED"]);
        for a in &items {
            table.row([
                Cell::name(a.name.clone()),
                Cell::name(support::size::human(a.size)),
                Cell::name(a.id.to_string()),
                Cell::name(render::ago(a.created_at.as_ref(), Blank::EmDash)),
            ]);
        }
    })
}

/// Upload every file, all checked readable first. A same-named attachment is refused, or with
/// `--clobber` deleted once the new one is there: Gitea accepts two with one name, and two
/// `log.txt` on an issue is worse than a refused upload.
///
/// Each upload, and each replacement, is a step: a failed one does not stop the next file, and
/// the command then reports what went up, what failed, and the commands that finish the rest
/// ([`ErrorKind::PartlyDone`](gitea_core::error::ErrorKind::PartlyDone)), since a plain re-run
/// would be refused over the names already taken.
async fn upload(rt: &Runtime, here: &Here<'_>, a: &UploadArgs, emit: &mut Emit) -> Result<()> {
    let Here { api, slug, host, group, .. } = *here;
    // Everything is checked before the first write: every file readable, no two uploads with
    // one name, and no name already taken unless `--clobber` says to replace it.
    let names = upload_names(&a.files, a.name.as_deref())?;
    let existing = here.items().await?;
    if !a.clobber {
        refuse_taken(host, &existing, &names, "pass --clobber to replace it, or rename the file")?;
    }
    let mut steps = FollowUps::new(String::new(), here.carried.clone());
    let mut uploaded = Vec::with_capacity(names.len());
    for (path, name) in a.files.iter().zip(&names) {
        let shown = path.display().to_string();
        let mut retry = host.retry(&steps, group, "upload", &[&retry_path(path)]);
        if a.name.is_some() {
            retry = retry.flag_value("--name", name);
        }
        if a.clobber {
            retry = retry.flag("--clobber");
        }
        let attach = format!("attach {shown} as {}", crate::output::table::defang_quoted(name));
        let new = match upload_one(rt, api, slug, host, path, name).await {
            Ok(new) => {
                steps.record(attach, retry, Ok(()))?;
                new
            }
            Err(e) => {
                steps.record(attach, retry, Err(e))?;
                continue;
            }
        };
        // Replaced only once the new one is there: a failed upload must not lose the old file.
        for old in existing.iter().filter(|old| old.name == *name && old.id != new.id) {
            let retry = host
                .retry(&steps, group, "delete", &[name])
                .flag(&format!("--id {} --yes", old.id));
            let deleted = host.delete(api, slug, old.id).await;
            steps.record(
                format!(
                    "delete the old {} (id {})",
                    crate::output::table::defang_quoted(name),
                    old.id
                ),
                retry,
                deleted,
            )?;
        }
        uploaded.push(new);
    }
    // Said by how many went up: "every file was checked" over a report of failures read as
    // success. With none up there is nothing to print: `[]` would read as success too.
    let (up, total) = (uploaded.len(), names.len());
    // raw on purpose: what the attachments hang on, as the user named it
    steps.retitle(format!("{up} of {total} files went up to {}", here.holder.name));
    if up > 0 || steps.is_done() {
        emit.one_text(&uploaded, |_| {
            uploaded
                .iter()
                .map(|a| {
                    format!(
                        "Uploaded {} ({})\n",
                        defang_line(&a.name),
                        support::size::human(a.size)
                    )
                })
                .collect()
        })?;
    }
    steps.finish()
}

/// `path` as a retry names it: absolute, since the retry carries `-R` to run from anywhere and a
/// relative path would then name another file, or none. As typed when it cannot be made so.
fn retry_path(path: &Path) -> String {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()).display().to_string()
}

/// The name each of `files` is uploaded as, every file checked readable first. Two files that
/// would land under one name are refused: the second would silently replace, or sit beside, the
/// first.
fn upload_names(files: &[PathBuf], rename: Option<&str>) -> Result<Vec<String>> {
    files.iter().try_for_each(|path| transfer::check_readable(path))?;
    let names =
        files.iter().map(|path| transfer::upload_name(path, rename)).collect::<Result<Vec<_>>>()?;
    for (i, name) in names.iter().enumerate() {
        if names[..i].contains(name) {
            return Err(support::usage(format!(
                "two of the files would both be attached as {}; rename one first",
                crate::output::table::defang_quoted(name)
            )));
        }
    }
    Ok(names)
}

/// Refuse a name `host` already has an attachment under. Gitea would accept a second one, and two
/// `log.txt` on an issue is worse than a refused upload.
/// `remedy` says what to do instead: `pass --clobber to replace it`.
fn refuse_taken(host: Host, existing: &[Attachment], names: &[String], remedy: &str) -> Result<()> {
    match names.iter().find(|name| existing.iter().any(|a| a.name == **name)) {
        Some(name) => Err(support::usage(format!(
            "{} already has an attachment called {}; {remedy}",
            host.label(),
            crate::output::table::defang_quoted(name)
        ))),
        None => Ok(()),
    }
}

/// One file to `host`, streamed, with a progress bar on a terminal; the route's error untouched.
async fn upload_one(
    rt: &Runtime,
    api: &Api,
    slug: &RepoSlug,
    host: Host,
    path: &Path,
    name: &str,
) -> Result<Attachment> {
    transfer::upload(rt.term(), path, name, |part, progress| {
        host.upload(api, slug, part, name, progress)
    })
    .await
}

async fn download(
    rt: &Runtime,
    here: &Here<'_>,
    a: &DownloadArgs,
    emit: &mut Emit,
    globals: &GlobalOpts,
) -> Result<()> {
    let (api, holder) = (here.api, &here.holder);
    let items = here.items().await?;
    let wanted = match (a.id, a.names.as_slice()) {
        (Some(id), [name]) => vec![named(here, &items, name, Some(id))?],
        (Some(id), _) => vec![items.iter().find(|i| i.id == id).ok_or_else(|| {
            support::usage(format!(
                "{} has no attachment with id {id}; `{}` lists them",
                defang_line(holder.name),
                here.gea("list")
            ))
        })?],
        (None, _) => {
            let patterns: Vec<String> = a.names.iter().chain(&a.pattern).cloned().collect();
            // Two of one name are refused inside, before anything is fetched: both would be
            // saved to one file. `--id` is how this command picks one of them.
            transfer::select(holder, &items, &patterns).map_err(|e| {
                e.with_hint("to download one of several attachments of one name, pass its --id")
            })?
        }
    };
    if wanted.is_empty() {
        // raw on purpose: what the attachments hang on, as the user named it
        support::note(rt.term(), &format!("{} has no attachments", holder.name));
        return Ok(());
    }
    a.save.check_count(holder, wanted.len())?;
    let mut sink = Sink { emit, term: rt.term(), force: globals.force, debug: rt.is_debug() };
    for attachment in wanted {
        let dest = a.save.destination(&attachment.name)?;
        if !a.save.proceed(rt.term(), &dest)? {
            continue;
        }
        let size = u64::try_from(attachment.size).ok();
        let named = (gitea_core::error::Resource::Attachment, attachment.name.as_str());
        sink.fetch(api, &attachment.browser_download_url, &dest, named, size).await?;
    }
    Ok(())
}

async fn rename(here: &Here<'_>, a: &EditArgs, emit: &mut Emit) -> Result<()> {
    let holder = &here.holder;
    let items = here.items().await?;
    let old = named(here, &items, &a.current, a.id)?.clone();
    // The same rule as an upload: a second attachment under one name is refused.
    let others: Vec<Attachment> = items.iter().filter(|i| i.id != old.id).cloned().collect();
    refuse_taken(here.host, &others, std::slice::from_ref(&a.name), "pick another name")?;
    let renamed = here.host.rename(here.api, here.slug, old.id, &a.name).await?;
    emit.one_text(&renamed, |_| {
        format!(
            "Renamed {} to {} on {}\n",
            crate::output::table::defang_quoted(&old.name),
            crate::output::table::defang_quoted(&renamed.name),
            defang_line(holder.name)
        )
    })
}

async fn delete(here: &Here<'_>, a: &DeleteArgs, emit: &mut Emit) -> Result<()> {
    let Here { api, slug, host, ref holder, .. } = *here;
    let items = here.items().await?;
    let plan = Plan::resolve(
        &a.names,
        async |name: &String| named(here, &items, name, a.id).cloned(),
        |attachment| attachment.id,
    )
    .await?;
    plan.confirm(a.yes, |attachment| {
        format!(
            "delete attachment {} from {}",
            crate::output::table::defang_quoted(&attachment.name),
            defang_line(holder.name)
        )
    })?;
    plan.run(async |attachment| {
        host.delete(api, slug, attachment.id).await?;
        emit.one_text(&attachment, |_| {
            format!(
                "Deleted {} from {}\n",
                crate::output::table::defang_quoted(&attachment.name),
                defang_line(holder.name)
            )
        })
    })
    .await
}

/// The attachment called `name`, or the one `id` picks. Two with the name are refused with
/// their ids, so `--id` can pick one.
fn named<'a>(
    here: &Here<'_>,
    items: &'a [Attachment],
    name: &str,
    id: Option<AttachmentId>,
) -> Result<&'a Attachment> {
    let holder = &here.holder;
    if let Some(id) = id {
        return items.iter().find(|a| a.id == id && a.name == name).ok_or_else(|| {
            support::usage(format!(
                "{} has no attachment {} with id {id}; `{}` lists them",
                defang_line(holder.name),
                crate::output::table::defang_quoted(name),
                here.gea("list")
            ))
        });
    }
    pick(items, name, |a| a.name.as_str(), Matching::Exact).map_err(|miss| match miss {
        Miss::None { known } => known_miss(known, name, holder),
        Miss::Ambiguous { hits } => support::usage(format!(
            "{} has {} attachments called {} (ids {}); pick one with --id",
            defang_line(holder.name),
            hits.len(),
            crate::output::table::defang_quoted(name),
            hits.iter().map(|a| a.id.to_string()).collect::<Vec<_>>().join(", ")
        )),
    })
}

/// `--attachment FILE` on `issue create`, `issue comment` and `pr comment`: checked readable
/// before anything is written, uploaded once the issue or comment exists.
#[derive(Debug, Default, ClapArgs)]
pub struct AttachArg {
    /// Attach this file. Repeatable
    #[arg(long = "attachment", value_name = "FILE")]
    pub files: Vec<PathBuf>,
}

impl AttachArg {
    /// Every file readable, and no two under one name, before anything is written.
    pub fn check(&self) -> Result<()> {
        upload_names(&self.files, None).map(drop)
    }

    /// Refuse, before anything is written, a file the instance will not take, as its attachment
    /// settings say (`GET /settings/attachment`): attachments switched off, a file larger than
    /// its limit, or one whose extension its list of allowed types leaves out. Otherwise the
    /// issue or comment was made first and its file refused afterwards. A list that names a
    /// media type (`image/*`) is judged by the file's content, which only the server reads: a
    /// file is refused for its type only when the list names extensions alone. Nothing is read
    /// when no file is given, and settings that cannot be read refuse nothing.
    pub async fn check_instance(&self, api: &Api) -> Result<()> {
        if self.files.is_empty() {
            return Ok(());
        }
        // Settings that cannot be read leave the judgement to the upload, which says why.
        let Ok(settings) = api.settings().get_general_attachment_settings().await else {
            return Ok(());
        };
        if !settings.enabled {
            return Err(support::usage(
                "this instance has attachments switched off, so --attachment cannot be used",
            ));
        }
        let allowed: Vec<String> = settings
            .allowed_types
            .replace('|', ",")
            .split(',')
            .map(|t| t.trim().to_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        let by_extension_only = !allowed.is_empty() && allowed.iter().all(|t| t.starts_with('.'));
        let names = upload_names(&self.files, None)?;
        for (path, name) in self.files.iter().zip(&names) {
            let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
            let limit = u64::try_from(settings.max_size).unwrap_or(0).saturating_mul(1 << 20);
            if limit > 0 && size > limit {
                return Err(support::usage(format!(
                    "{} is larger than the {} MiB this instance takes as an attachment",
                    path.display(),
                    settings.max_size
                )));
            }
            let extension = go_extension(name);
            if by_extension_only && !allowed.contains(&extension) {
                return Err(support::usage(format!(
                    "this instance does not take {} as an attachment; it takes {}",
                    crate::output::table::defang_quoted(name),
                    crate::output::table::defang_line(&allowed.join(", "))
                )));
            }
        }
        Ok(())
    }

    /// Refuse a name `host` already has an attachment under, for a host that exists before the
    /// command writes (an edited comment): checked before the edit, as `upload` checks.
    pub fn refuse_taken(&self, host: Host, existing: &[Attachment]) -> Result<()> {
        let names = upload_names(&self.files, None)?;
        refuse_taken(host, existing, &names, "rename the file, or delete the one there first")
    }

    /// Upload every file to `host`, each a step in `steps`, retried by its own `gea {group}
    /// attachment upload` command. A failed upload does not stop the next.
    pub async fn upload(
        &self,
        steps: &mut FollowUps,
        rt: &Runtime,
        api: &Api,
        slug: &RepoSlug,
        host: Host,
        group: &str,
    ) -> Result<()> {
        for path in &self.files {
            let shown = path.display().to_string();
            let uploaded = match transfer::upload_name(path, None) {
                Ok(name) => upload_one(rt, api, slug, host, path, &name).await.map(drop),
                Err(e) => Err(e),
            };
            let retry = host.retry(steps, group, "upload", &[&retry_path(path)]);
            steps.record(format!("attach {shown}"), retry, uploaded)?;
        }
        Ok(())
    }
}

/// A file name's extension as Gitea's check takes it (Go's `path.Ext`): from its last `.`, the
/// dot included, lowercased, so `.env` is `.env` and `notes` is none.
fn go_extension(name: &str) -> String {
    let base = name.rsplit('/').next().unwrap_or(name);
    base.rfind('.').map(|i| base[i..].to_lowercase()).unwrap_or_default()
}

/// The refusal for a name no attachment of `holder` has, listing what it does have.
fn known_miss(known: Vec<&str>, name: &str, holder: &Holder<'_>) -> gitea_core::Error {
    Miss::None { known }.into_error(
        ATTACHMENT,
        name,
        &holder.name,
        holder.collection,
        |a: &&str| (*a).to_owned(),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gitea_core::http::FakeTransport;
    use gitea_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const ISSUE: &str = "/api/v1/repos/o/r/issues/4/assets";

    /// Bug this prevents: `issue create --attachment notes.exe` (or a file over the limit, or
    /// with attachments switched off) making the issue and then failing its upload. The
    /// instance's attachment settings are read first and such a file is refused before anything
    /// is written.
    #[test]
    fn a_file_the_instance_will_not_take_is_refused_before_the_issue_is_made() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("notes.exe");
        std::fs::write(&exe, b"MZ").unwrap();
        let big = dir.path().join("big.txt");
        std::fs::write(&big, vec![b'x'; 2 << 20]).unwrap();
        let exe = exe.display().to_string();
        let big = big.display().to_string();
        let settings = |s: &str| {
            Arc::new(t::on(
                t::transport(),
                "GET",
                "/api/v1/settings/attachment",
                Canned::json(200, s.to_owned()),
            ))
        };
        let types = r#"{"enabled":true,"allowed_types":".txt,.zip","max_size":1,"max_files":5}"#;
        let off = r#"{"enabled":false,"allowed_types":"","max_size":4,"max_files":5}"#;
        for (file, s, said) in [
            (&exe, types, "does not take \"notes.exe\""),
            (&big, types, "larger than the 1 MiB"),
            (&exe, off, "attachments switched off"),
        ] {
            let fake = settings(s);
            let argv =
                ["issue", "create", "--title", "t", "-b", "", "--attachment", file, "-R", "o/r"];
            let e = t::run_argv(&argv, fake.clone(), t::checkout).unwrap_err();
            assert_eq!(e.exit_code(), 2, "{e}");
            assert!(e.to_string().contains(said), "{said}: {e}");
            assert!(t::requests(&fake).iter().all(|r| r.starts_with("GET")), "{said}");
        }
    }

    /// Bug this prevents: `--attachment .env` refused by an instance that takes `.env`: the
    /// extension is taken as Gitea takes it, from the last dot.
    #[test]
    fn an_extension_is_from_the_last_dot_as_gitea_takes_it() {
        assert_eq!(super::go_extension(".env"), ".env");
        assert_eq!(super::go_extension("a.tar.GZ"), ".gz");
        assert_eq!(super::go_extension("notes"), "");
        assert_eq!(super::go_extension("dir.d/notes"), "");
    }

    /// Bug this prevents: a delete whose answer was lost to a `502`, retried, and reported as a
    /// failure because the retry found the attachment already gone.
    #[tokio::test]
    async fn a_retried_delete_that_finds_it_gone_is_done() {
        use gitea_core::http::{Auth, Client, RetryPolicy};
        let path = format!("{ISSUE}/3");
        let gone = r#"{"errors":null,"message":"The target couldn't be found.","url":"x"}"#;
        let fake = Arc::new(FakeTransport::new().on_sequence(
            t::method("DELETE"),
            &path,
            vec![Canned::new(502), Canned::json(404, gone)],
        ));
        let client = Client::builder(t::BASE, Auth::token("t"))
            .transport(fake.clone())
            .retry(RetryPolicy {
                base: std::time::Duration::ZERO,
                jitter: 0.0,
                ..RetryPolicy::default()
            })
            .build()
            .unwrap();
        let api = gitea_client::Api::new(client);
        let slug = gitea_core::types::RepoSlug::new("o", "r");
        let host = super::Host::Issue(gitea_core::types::ids::IssueIndex::new(4));
        host.delete(&api, &slug, gitea_core::types::ids::AttachmentId::new(3)).await.unwrap();
        assert_eq!(t::calls(&fake, "DELETE", &path).len(), 2);
    }
    const COMMENT: &str = "/api/v1/repos/o/r/issues/comments/55/assets";

    /// Issue 4 with `a.txt` (3) and two `dup.txt` (5, 6); comment 55 on issue 4 with `c.txt`
    /// (7); comment 99 on issue 9. `ext.bin` (8) points outside the instance.
    fn forge() -> Arc<FakeTransport> {
        forge_with(Canned::json(
            201,
            r#"{"id":10,"name":"new.txt","size":3,"browser_download_url":"https://forge.test/attachments/n"}"#,
        ))
    }

    /// [`forge`], with the issue's upload route answering `upload`.
    fn forge_with(upload: Canned) -> Arc<FakeTransport> {
        let asset = |id: i64, name: &str, url: &str| {
            format!(r#"{{"id":{id},"name":"{name}","size":3,"browser_download_url":"{url}"}}"#)
        };
        let on_issue = format!(
            "[{},{},{},{}]",
            asset(3, "a.txt", "https://forge.test/attachments/a"),
            asset(5, "dup.txt", "https://forge.test/attachments/d5"),
            asset(6, "dup.txt", "https://forge.test/attachments/d6"),
            asset(8, "ext.bin", "https://elsewhere.example/x.bin")
        );
        let fake = t::on(t::transport(), "GET", ISSUE, Canned::json(200, &on_issue));
        let fake = t::on(
            fake,
            "GET",
            COMMENT,
            Canned::json(
                200,
                format!("[{}]", asset(7, "c.txt", "https://forge.test/attachments/c")),
            ),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/issues/comments/55",
            Canned::json(
                200,
                r#"{"id":55,"body":"x","issue_url":"https://forge.test/o/r/issues/4","assets":[{"id":7,"name":"c.txt"}]}"#,
            ),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/issues/comments/99",
            Canned::json(
                200,
                r#"{"id":99,"body":"x","issue_url":"https://forge.test/o/r/issues/9"}"#,
            ),
        );
        let created = Canned::json(201, asset(10, "new.txt", "https://forge.test/attachments/n"));
        let fake = t::on(fake, "POST", ISSUE, upload);
        let fake = t::on(fake, "POST", COMMENT, created);
        let mut fake = fake;
        for id in [3, 5, 6] {
            fake = t::on(fake, "DELETE", &format!("{ISSUE}/{id}"), t::empty());
            fake = t::on(
                fake,
                "PATCH",
                &format!("{ISSUE}/{id}"),
                Canned::json(200, asset(id, "renamed.txt", "")),
            );
        }
        fake = t::on(
            fake,
            "POST",
            "/api/v1/repos/o/r/issues",
            Canned::json(201, r#"{"number":4,"title":"t","state":"open"}"#),
        );
        Arc::new(fake)
    }

    fn writes(fake: &FakeTransport) -> Vec<String> {
        t::requests(fake).into_iter().filter(|r| !r.starts_with("GET")).collect()
    }

    fn file(dir: &tempfile::TempDir, name: &str) -> String {
        let path = dir.path().join(name);
        std::fs::write(&path, "abc").expect("a scratch file");
        path.display().to_string()
    }

    /// The file goes to the issue's route, named by `?name=`.
    #[test]
    fn upload_streams_a_named_part_to_the_issue_route() {
        let dir = tempfile::tempdir().unwrap();
        let path = file(&dir, "local.txt");
        let fake = forge();
        let (result, _) = t::run_captured(
            &["issue", "attachment", "upload", "4", &path, "--name", "new.txt", "-R", "o/r"],
            fake.clone(),
            t::checkout,
        );
        result.unwrap();
        let post = t::calls(&fake, "POST", ISSUE);
        assert_eq!(post.len(), 1);
        assert_eq!(post[0].query_param("name"), Some("new.txt"));
    }

    /// Bug this prevents: `attachment upload 4 a b c` with b's upload failing stopping there,
    /// with nothing said about a, so a re-run was refused over a's name. Every file is tried, and
    /// the report names what went up and retries only what did not.
    #[test]
    fn a_failed_upload_does_not_stop_the_rest_and_retries_only_itself() {
        let dir = tempfile::tempdir().unwrap();
        let (one, two, three) =
            (file(&dir, "one.txt"), file(&dir, "two.txt"), file(&dir, "three.txt"));
        let fake = t::on_fn(t::transport(), "POST", ISSUE, |call| match call.query_param("name") {
            Some("two.txt") => Canned::json(413, r#"{"message":"quota"}"#),
            Some(name) => Canned::json(201, format!(r#"{{"id":11,"name":"{name}","size":3}}"#)),
            None => Canned::json(400, r#"{"message":"no name"}"#),
        });
        let fake = Arc::new(t::on(fake, "GET", ISSUE, Canned::json(200, "[]")));
        let (result, out) = t::run_captured(
            &["issue", "attachment", "upload", "4", &one, &two, &three, "-R", "o/r"],
            fake.clone(),
            t::checkout,
        );
        let e = result.unwrap_err();
        let gitea_core::error::ErrorKind::PartlyDone { done, retry, .. } = e.kind() else {
            panic!("{:?}", e.kind())
        };
        assert_eq!(t::calls(&fake, "POST", ISSUE).len(), 3, "the third file is still tried");
        assert_eq!(done.len(), 2, "{done:?}");
        assert_eq!(retry.len(), 1, "{retry:?}");
        let retry = retry[0].to_string();
        assert!(
            retry.starts_with("gea issue attachment upload 4 ")
                && retry.contains("two.txt")
                && retry.ends_with(" --host forge.test -R o/r"),
            "{retry:?}"
        );
        assert!(out.contains("Uploaded one.txt") && out.contains("Uploaded three.txt"), "{out}");
    }

    /// Bug this prevents: every upload failing and `--json` still printing `[]`, under a
    /// headline saying the files were checked. Nothing is printed; the headline counts what went
    /// up; the retry names the file by its absolute path.
    #[test]
    fn every_upload_failing_prints_nothing_and_says_none_went_up() {
        let dir = tempfile::tempdir().unwrap();
        let (one, two) = (file(&dir, "one.txt"), file(&dir, "two.txt"));
        let fake =
            t::on(t::transport(), "POST", ISSUE, Canned::json(413, r#"{"message":"quota"}"#));
        let fake = Arc::new(t::on(fake, "GET", ISSUE, Canned::json(200, "[]")));
        let (result, out) = t::run_captured(
            &["issue", "attachment", "upload", "4", &one, &two, "--json", "name", "-R", "o/r"],
            fake,
            t::checkout,
        );
        let e = result.unwrap_err();
        let gitea_core::error::ErrorKind::PartlyDone { what, retry, .. } = e.kind() else {
            panic!("{:?}", e.kind())
        };
        assert_eq!(out, "");
        assert!(what.starts_with("0 of 2 files went up to "), "{what}");
        let absolute = std::path::absolute(&one).unwrap().display().to_string();
        assert!(retry[0].to_string().contains(&absolute), "{retry:?}");
    }

    /// `--clobber` replaces the old file only once the new one is there; a failed delete of the
    /// old one is a step with its own retry, by id, since two now share the name.
    #[test]
    fn a_failed_replacement_is_reported_with_a_delete_by_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = file(&dir, "a.txt");
        let fake = t::on(
            t::transport(),
            "GET",
            ISSUE,
            Canned::json(200, r#"[{"id":3,"name":"a.txt","size":3}]"#),
        );
        let fake =
            t::on(fake, "POST", ISSUE, Canned::json(201, r#"{"id":10,"name":"a.txt","size":3}"#));
        let fake = Arc::new(t::on(
            fake,
            "DELETE",
            &format!("{ISSUE}/3"),
            Canned::json(500, r#"{"message":"boom"}"#),
        ));
        let (result, _) = t::run_captured(
            &["issue", "attachment", "upload", "4", &path, "--clobber", "-R", "o/r"],
            fake,
            t::checkout,
        );
        let e = result.unwrap_err();
        let gitea_core::error::ErrorKind::PartlyDone { retry, .. } = e.kind() else {
            panic!("{:?}", e.kind())
        };
        assert_eq!(
            retry.iter().map(ToString::to_string).collect::<Vec<_>>(),
            ["gea issue attachment delete 4 a.txt --host forge.test -R o/r --id 3 --yes"]
        );
    }

    /// `--comment` moves every leaf onto the comment's routes, once the comment is checked to
    /// be on the issue.
    #[test]
    fn comment_flag_uses_the_comment_routes() {
        let dir = tempfile::tempdir().unwrap();
        let path = file(&dir, "local.txt");
        let fake = forge();
        let (result, _) = t::run_captured(
            &["issue", "attachment", "upload", "4", &path, "--comment", "55", "-R", "o/r"],
            fake.clone(),
            t::checkout,
        );
        result.unwrap();
        assert_eq!(writes(&fake), [format!("POST {COMMENT}")]);
    }

    /// Bug this prevents: `--comment 99` on issue 4 working on issue 9's comment.
    #[test]
    fn a_comment_on_another_issue_is_refused() {
        let fake = forge();
        let (result, _) = t::run_captured(
            &["issue", "attachment", "list", "4", "--comment", "99", "-R", "o/r"],
            fake,
            t::checkout,
        );
        let e = result.unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("not on #4"), "{e}");
    }

    /// Two attachments with one name: refused with both ids; `--id` picks one.
    #[test]
    fn an_ambiguous_name_lists_the_ids() {
        let fake = forge();
        let (result, _) = t::run_captured(
            &["issue", "attachment", "edit", "4", "dup.txt", "--name", "x.txt", "-R", "o/r"],
            fake.clone(),
            t::checkout,
        );
        let e = result.unwrap_err().to_string();
        assert!(e.contains("ids 5, 6") && e.contains("--id"), "{e}");
        assert!(writes(&fake).is_empty());
        let (result, _) = t::run_captured(
            &[
                "issue",
                "attachment",
                "edit",
                "4",
                "dup.txt",
                "--name",
                "x.txt",
                "--id",
                "6",
                "-R",
                "o/r",
            ],
            fake.clone(),
            t::checkout,
        );
        result.unwrap();
        assert_eq!(writes(&fake), [format!("PATCH {ISSUE}/6")]);
    }

    /// A same-named attachment is refused, or with `--clobber` deleted before the upload.
    #[test]
    fn clobber_deletes_the_old_attachment_first() {
        let dir = tempfile::tempdir().unwrap();
        let path = file(&dir, "a.txt");
        let fake = forge();
        let (result, _) = t::run_captured(
            &["issue", "attachment", "upload", "4", &path, "-R", "o/r"],
            fake.clone(),
            t::checkout,
        );
        assert!(result.unwrap_err().to_string().contains("--clobber"));
        assert!(writes(&fake).is_empty());
        let (result, _) = t::run_captured(
            &["issue", "attachment", "upload", "4", &path, "--clobber", "-R", "o/r"],
            fake.clone(),
            t::checkout,
        );
        result.unwrap();
        assert_eq!(writes(&fake), [format!("POST {ISSUE}"), format!("DELETE {ISSUE}/3")]);
    }

    /// Bug this prevents: `--clobber` deleting the old file and then failing the upload, which
    /// leaves the issue with neither. The old one is deleted only after the new one is there.
    #[test]
    fn a_failed_clobbering_upload_keeps_the_old_attachment() {
        let dir = tempfile::tempdir().unwrap();
        let path = file(&dir, "a.txt");
        let fake = forge_with(Canned::json(413, r#"{"message":"quota exceeded"}"#));
        let (result, _) = t::run_captured(
            &["issue", "attachment", "upload", "4", &path, "--clobber", "-R", "o/r"],
            fake.clone(),
            t::checkout,
        );
        assert!(result.is_err());
        assert_eq!(writes(&fake), [format!("POST {ISSUE}")], "nothing deleted");
    }

    /// Every name is checked before the first upload: a clash on the second file uploads
    /// nothing, and two files under one name are refused outright.
    #[test]
    fn names_are_checked_for_every_file_before_any_upload() {
        let dir = tempfile::tempdir().unwrap();
        let (fresh, taken) = (file(&dir, "fresh.txt"), file(&dir, "a.txt"));
        let other = tempfile::tempdir().unwrap();
        let twin = file(&other, "fresh.txt");
        let fake = forge();
        for argv in [
            &["issue", "attachment", "upload", "4", &fresh, &taken, "-R", "o/r"][..],
            &["issue", "attachment", "upload", "4", &fresh, &twin, "--clobber", "-R", "o/r"][..],
        ] {
            let (result, _) = t::run_captured(argv, fake.clone(), t::checkout);
            assert_eq!(result.unwrap_err().exit_code(), 2, "{argv:?}");
            assert!(writes(&fake).is_empty(), "{argv:?}: {:?}", t::requests(&fake));
        }
    }

    /// A rename onto a name another attachment has is refused, as an upload would be.
    #[test]
    fn a_rename_onto_a_taken_name_is_refused() {
        let fake = forge();
        let (result, _) = t::run_captured(
            &["issue", "attachment", "edit", "4", "a.txt", "--name", "ext.bin", "-R", "o/r"],
            fake.clone(),
            t::checkout,
        );
        let e = result.unwrap_err().to_string();
        assert!(e.contains("ext.bin"), "{e}");
        assert!(writes(&fake).is_empty());
    }

    /// The retry for a file names the group it came from, quoted, with its comment.
    #[test]
    fn an_upload_command_names_its_group_and_comment() {
        let host = super::Host::Comment {
            issue: gitea_core::types::ids::IssueIndex::new(5),
            comment: gitea_core::types::ids::CommentId::new(77),
        };
        let steps = super::FollowUps::new("x", crate::cmd::support::follow_ups::Carry::default());
        assert_eq!(
            host.retry(&steps, "pr", "upload", &["my notes.txt"]).to_string(),
            "gea pr attachment upload 5 'my notes.txt' --comment 77"
        );
    }

    /// Bug this prevents: the first failed attachment stopping the rest, and a hint that names
    /// files that were attached. Each file is tried; exit 1 retries only the failed one.
    #[test]
    fn a_failed_attachment_after_create_names_only_itself() {
        let dir = tempfile::tempdir().unwrap();
        let (one, two) = (file(&dir, "one.txt"), file(&dir, "two.txt"));
        let fake = t::on_fn(t::transport(), "POST", ISSUE, |call| match call.query_param("name") {
            Some("one.txt") => Canned::json(413, r#"{"message":"quota"}"#),
            _ => Canned::json(201, r#"{"id":11,"name":"two.txt","size":3}"#),
        });
        let fake = Arc::new(t::on(
            fake,
            "POST",
            "/api/v1/repos/o/r/issues",
            Canned::json(201, r#"{"number":4,"title":"t","state":"open"}"#),
        ));
        let (result, out) = t::run_captured(
            &[
                "issue",
                "create",
                "--title",
                "t",
                "-b",
                "",
                "--attachment",
                &one,
                "--attachment",
                &two,
                "-R",
                "o/r",
            ],
            fake.clone(),
            t::checkout,
        );
        let e = result.unwrap_err();
        assert_eq!(e.exit_code(), 1);
        let gitea_core::error::ErrorKind::PartlyDone { retry, done, .. } = e.kind() else {
            panic!("{:?}", e.kind())
        };
        assert_eq!(retry.len(), 1, "{retry:?}");
        let retry = retry[0].to_string();
        assert!(retry.starts_with("gea issue attachment upload 4 ") && retry.contains("one.txt"));
        assert_eq!(done.len(), 1, "{done:?}");
        assert!(out.starts_with("Created issue #4"), "{out}");
    }

    /// `comment --edit-last --attachment` with a name the comment already has is refused before
    /// the comment is edited.
    #[test]
    fn an_edit_with_a_clashing_attachment_edits_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = file(&dir, "c.txt");
        let fake = forge();
        let (result, _) = t::run_captured(
            &[
                "issue",
                "comment",
                "4",
                "--edit",
                "55",
                "-b",
                "x",
                "--attachment",
                &path,
                "-R",
                "o/r",
            ],
            fake.clone(),
            t::checkout,
        );
        let e = result.unwrap_err().to_string();
        assert!(e.contains("c.txt"), "{e} {:?}", t::requests(&fake));
        assert!(writes(&fake).is_empty(), "{:?}", t::requests(&fake));
    }

    /// Bug this prevents: `comment --edit 55 --attachment f --no-input` refused for a missing
    /// body (or, at a terminal, opening the editor), when only a file was to be added. The file
    /// goes onto the comment as it is; the comment is not edited.
    #[test]
    fn an_edit_with_only_files_attaches_them_without_editing() {
        let dir = tempfile::tempdir().unwrap();
        let path = file(&dir, "new.txt");
        let fake = forge();
        let (result, _) = t::run_captured(
            &[
                "issue",
                "comment",
                "4",
                "--edit",
                "55",
                "--attachment",
                &path,
                "--no-input",
                "-R",
                "o/r",
            ],
            fake.clone(),
            t::checkout,
        );
        result.unwrap();
        assert_eq!(writes(&fake), [format!("POST {COMMENT}")], "{:?}", t::requests(&fake));
    }

    /// A missing `--attachment` file stops `issue create` before the issue exists.
    #[test]
    fn create_with_an_unreadable_attachment_creates_nothing() {
        let fake = forge();
        let (result, _) = t::run_captured(
            &[
                "issue",
                "create",
                "--title",
                "t",
                "-b",
                "",
                "--attachment",
                "/nonexistent/x.log",
                "-R",
                "o/r",
            ],
            fake.clone(),
            t::checkout,
        );
        assert_eq!(result.unwrap_err().exit_code(), 2);
        assert!(writes(&fake).is_empty(), "{:?}", t::requests(&fake));
    }

    /// Bug this prevents: a download of an attachment deleted since it was listed reported as
    /// an endpoint this Gitea does not have. A 404 at a listed file's address is that file gone.
    #[test]
    fn a_listed_file_that_is_gone_is_said_to_be_gone() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().display().to_string();
        let fake = Arc::try_unwrap(forge()).unwrap();
        let gone = Canned::html(404, "<html>Not found</html>");
        let fake = Arc::new(t::on(fake, "GET", "/attachments/a", gone));
        let argv = ["issue", "attachment", "download", "4", "a.txt", "-D", &out, "-R", "o/r"];
        let e = t::run_argv(&argv, fake, t::checkout).unwrap_err();
        assert!(
            matches!(e.kind(), gitea_core::ErrorKind::ResourceNotFound { .. }),
            "{:?}",
            e.kind()
        );
        let shown = gitea_core::error::render::render(&e, gitea_core::error::render::Color::Never);
        assert!(!shown.contains("endpoint"), "{shown}");
        assert!(shown.contains("there is no attachment a.txt"), "{shown}");
        assert!(shown.contains("it was deleted"), "{shown}");
    }

    /// An attachment whose URL points outside the instance is not fetched with your token.
    #[test]
    fn download_refuses_an_external_url() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().display().to_string();
        let fake = forge();
        let (result, _) = t::run_captured(
            &["issue", "attachment", "download", "4", "ext.bin", "-D", &out, "-R", "o/r"],
            fake.clone(),
            t::checkout,
        );
        assert!(result.is_err());
        assert!(
            t::requests(&fake).iter().all(|r| !r.contains("elsewhere")),
            "{:?}",
            t::requests(&fake)
        );
    }

    /// Bug this prevents: `download 4 -D out` with two attachments called `dup.txt` writing the
    /// first and then stopping at (or overwriting with) the second. A repeated name is refused
    /// before anything is fetched, naming the ids; `--id` picks one.
    #[test]
    fn same_named_attachments_are_refused_before_any_download() {
        for names in [&[][..], &["dup.txt"][..]] {
            let dir = tempfile::tempdir().unwrap();
            let out = dir.path().display().to_string();
            let fake = forge();
            let mut argv = vec!["issue", "attachment", "download", "4"];
            argv.extend_from_slice(names);
            argv.extend_from_slice(&["-D", &out, "-R", "o/r"]);
            let (result, _) = t::run_captured(&argv, fake.clone(), t::checkout);
            let e = result.unwrap_err();
            assert_eq!(e.exit_code(), 2, "{argv:?}: {e}");
            let shown =
                gitea_core::error::render::render(&e, gitea_core::error::render::Color::Never);
            assert!(shown.contains("ids 5, 6") && shown.contains("--id"), "{shown}");
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "{argv:?}");
            let fetched: Vec<_> =
                t::requests(&fake).into_iter().filter(|r| r.contains("/attachments/")).collect();
            assert!(fetched.is_empty(), "{fetched:?}");
        }
    }

    /// `--id` picks one of two attachments with one name.
    #[test]
    fn download_by_id_picks_one_of_two_with_a_name() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().display().to_string();
        let fake = Arc::into_inner(forge()).expect("one owner");
        let fake = Arc::new(t::on(fake, "GET", "/attachments/d6", Canned::json(200, "six")));
        let argv = ["issue", "attachment", "download", "4", "dup.txt", "--id", "6", "-D", &out];
        let mut argv = argv.to_vec();
        argv.extend_from_slice(&["-R", "o/r"]);
        let (result, _) = t::run_captured(&argv, fake.clone(), t::checkout);
        result.unwrap();
        assert_eq!(std::fs::read_to_string(dir.path().join("dup.txt")).unwrap(), "six");
        let fetched: Vec<_> =
            t::requests(&fake).into_iter().filter(|r| r.contains("/attachments/")).collect();
        assert_eq!(fetched, ["GET /attachments/d6"]);
    }

    /// Several names: every one found first, one confirmation naming each, then each deleted.
    #[test]
    fn delete_several_confirms_once() {
        let fake = forge();
        let (result, _) = t::run_captured(
            &["issue", "attachment", "delete", "4", "a.txt", "nope.txt", "--yes", "-R", "o/r"],
            fake.clone(),
            t::checkout,
        );
        // The one failure, the unknown name, is a usage error, so the batch exits 2 as it does.
        assert_eq!(result.unwrap_err().exit_code(), 2);
        assert!(writes(&fake).is_empty());
        let (result, _) = t::run_captured(
            &["issue", "attachment", "delete", "4", "a.txt", "-R", "o/r"],
            fake.clone(),
            t::checkout,
        );
        assert!(result.unwrap_err().to_string().contains("a.txt"));
        let (result, out) = t::run_captured(
            &["issue", "attachment", "delete", "4", "a.txt", "--yes", "-R", "o/r"],
            fake.clone(),
            t::checkout,
        );
        result.unwrap();
        assert_eq!(writes(&fake), [format!("DELETE {ISSUE}/3")]);
        assert_eq!(out, "Deleted \"a.txt\" from #4\n");
    }
}
