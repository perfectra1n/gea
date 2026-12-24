//! Streaming uploads and downloads of attachments: release assets, and issue, pull request and
//! comment attachments. Nothing here reads a file into memory.
//!
//! # Uploads stream; they are never buffered
//!
//! `gitea_core::http::multipart` builds the body from a [`Part::file`], which is read as a
//! stream, so a 2 GB asset never lands in RAM. [`upload`] hands the client a `Part` and a
//! [`Progress`] rather than bytes, and that is the single most important property of this module.
//!
//! # Upload errors are returned untouched
//!
//! Gitea counts LFS objects, packages and attachments against one quota and answers 413 when it
//! is exceeded. `ErrorKind::QuotaExceeded` already renders that with a remedy, so wrapping an
//! upload error in a local "upload failed" would throw away both the reason and the remedy.
//!
//! # Attachments are downloaded from the web root, not from the API
//!
//! No API route returns an attachment's bytes: `GET …/assets/{id}` and `GET …/attachments/{id}`
//! answer with JSON metadata. Downloads therefore go to `Attachment.browser_download_url`, which
//! is under the instance's *web* root. See [`web_get`] for how that is reached.
//!
//! # What stays with the caller
//!
//! Which route to upload to, what to do about a same-named attachment on the server (Gitea
//! accepts duplicates), and where the attachments live: those are domain rules. This module owns
//! the bytes, the files on disk, and the flags every download shares ([`SaveArgs`]).

use std::future::Future;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use clap::Args as ClapArgs;
use futures::StreamExt;
use gitea_client::Api;
use gitea_core::error::Result;
use gitea_core::http::{ByteStream, Part, Progress};
use gitea_model::Attachment;

use crate::args::Refusal;
use crate::cmd::support::glob::{self, Dialect, Glob};
use crate::cmd::support::resolve::{self, Matching, Miss, Noun};
use crate::cmd::support::{self, Emit, size};
use crate::output::table::defang_line;
use crate::output::{self, Dest, Term};

// ---------------------------------------------------------------------------------- upload

/// Refuse a path that is missing or a directory, before anything is created.
///
/// Callers check every file before their first write: creating a release (or an issue) and
/// *then* failing on a mistyped path leaves a half-made thing behind for somebody to clean up.
pub fn check_readable(path: &Path) -> Result<()> {
    let meta = std::fs::metadata(path)
        .map_err(|e| support::usage(format!("cannot attach {}: {e}", path.display())))?;
    if meta.is_dir() {
        return Err(support::usage(format!(
            "{} is a directory; name the files instead (a shell glob such as ./dist/* expands to \
             them)",
            path.display()
        )));
    }
    // A regular file is opened, not only looked at: one that exists but cannot be read would
    // pass a stat and fail mid-upload, after the release it was for was made. Anything else (a
    // FIFO, a device) is not opened here, since opening a FIFO blocks until a writer comes.
    if meta.is_file() {
        std::fs::File::open(path)
            .map_err(|e| support::usage(format!("cannot attach {}: {e}", path.display())))?;
    }
    Ok(())
}

/// An attachment name as typed (`--name`): not blank, and one path segment, so a download can
/// never be asked to write it somewhere other than its directory. Checked at the command line,
/// before any request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentName(String);

impl AttachmentName {
    /// The name, as Gitea takes it.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::str::FromStr for AttachmentName {
    type Err = Refusal;

    fn from_str(s: &str) -> std::result::Result<Self, Refusal> {
        if s.trim().is_empty() {
            return Err(Refusal::new("an attachment name cannot be empty"));
        }
        if s.contains(['/', '\\']) {
            return Err(Refusal::new(format!(
                "{s:?} is not a file name: an attachment name cannot contain '/' or '\\'"
            )));
        }
        // A directory, not a file: a download could not save it under that name.
        if matches!(s.trim(), "." | "..") {
            return Err(Refusal::new(format!(
                "{s:?} is not a file name: an attachment name cannot be '.' or '..'"
            )));
        }
        Ok(Self(s.to_owned()))
    }
}

impl std::fmt::Display for AttachmentName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The attachment name for `path`: `rename`, else the file's basename.
pub fn upload_name(path: &Path, rename: Option<&str>) -> Result<String> {
    match rename {
        Some(name) => Ok(name.to_owned()),
        None => path.file_name().map(|n| n.to_string_lossy().into_owned()).ok_or_else(|| {
            support::usage(format!(
                "{} has no file name to use as the attachment name",
                path.display()
            ))
        }),
    }
}

/// Upload one file as `name`, streaming it from disk, with a progress bar on a terminal.
///
/// `send` makes the request: it gets the multipart [`Part`] (form field `attachment`, the field
/// every Gitea attachment route reads) and the [`Progress`] that drives the bar, and picks the
/// route — `create_release_attachment`, `create_issue_attachment`, and so on. Its error is
/// returned untouched (see the module docs).
pub async fn upload<T, F, Fut>(term: &Term, path: &Path, name: &str, send: F) -> Result<T>
where
    F: FnOnce(Part, Progress) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let bar = ProgressBar::for_transfer(term, name, std::fs::metadata(path).ok().map(|m| m.len()));
    let part = Part::file("attachment", path.to_path_buf()).with_filename(name.to_owned());
    let result = send(part, bar.hook()).await;
    bar.finish();
    result
}

// -------------------------------------------------------------------------------- progress

/// An `indicatif` bar on a terminal, and nothing at all otherwise.
///
/// A progress bar drawn into a pipe becomes thousands of carriage-return-separated lines in a CI
/// log, so this is a no-op unless stdout is a terminal. It also draws to **stderr**, so
/// `gea release upload … --json` stays parseable while the bar is running.
pub struct ProgressBar(Option<indicatif::ProgressBar>);

impl ProgressBar {
    /// A bar for transferring `name`; a spinner when the length is unknown.
    pub fn for_transfer(term: &Term, name: &str, total: Option<u64>) -> Self {
        if !term.tty {
            return Self(None);
        }
        let bar = match total {
            Some(n) => indicatif::ProgressBar::new(n),
            // An unknown length (a stream) gets a spinner rather than a bar that never fills.
            None => indicatif::ProgressBar::new_spinner(),
        };
        bar.set_style(
            indicatif::ProgressStyle::with_template(
                "{msg} {bar:30} {bytes}/{total_bytes} {bytes_per_sec}",
            )
            .unwrap_or_else(|_| indicatif::ProgressStyle::default_bar()),
        );
        bar.set_message(bar_label(name));
        Self(Some(bar))
    }

    /// A [`Progress`] that drives the bar. Safe to hand to the client either way: with no bar
    /// the callback is absent and the client's counter is the only cost.
    pub fn hook(&self) -> Progress {
        match &self.0 {
            None => Progress::new(),
            Some(bar) => {
                let bar = bar.clone();
                Progress::new().with_callback(move |sent, total| {
                    if let Some(t) = total {
                        bar.set_length(t);
                    }
                    bar.set_position(sent);
                })
            }
        }
    }

    /// Move the bar to `sent` bytes, and set its length when it is known.
    pub fn set(&self, sent: u64, total: Option<u64>) {
        if let Some(bar) = &self.0 {
            if let Some(t) = total {
                bar.set_length(t);
            }
            bar.set_position(sent);
        }
    }

    /// Clear the bar from the terminal.
    pub fn finish(&self) {
        if let Some(bar) = &self.0 {
            bar.finish_and_clear();
        }
    }
}

// -------------------------------------------------------------------------------- download

/// What to do about a file that is already there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Existing {
    /// Stop with a usage error naming both ways out. The default.
    Refuse,
    /// Overwrite it (`--clobber`).
    Clobber,
    /// Leave it alone and go on to the next file (`--skip-existing`).
    Skip,
}

/// The download flags every attachment download shares.
#[derive(Debug, Default, ClapArgs)]
pub struct SaveArgs {
    /// Directory to write into. Created when the first file is written
    #[arg(short = 'D', long, value_name = "DIR")]
    pub dir: Option<PathBuf>,

    /// Write to this file; '-' is stdout. Only with a single file
    #[arg(short = 'O', value_name = "FILE")]
    pub output: Option<String>,

    /// Overwrite files that already exist
    #[arg(long, conflicts_with = "skip_existing")]
    pub clobber: bool,

    /// Leave files that already exist alone
    #[arg(long)]
    pub skip_existing: bool,
}

impl SaveArgs {
    /// `--clobber` and `--skip-existing` as one value (clap refuses both at once).
    pub fn existing(&self) -> Existing {
        match (self.clobber, self.skip_existing) {
            (true, _) => Existing::Clobber,
            (false, true) => Existing::Skip,
            (false, false) => Existing::Refuse,
        }
    }

    /// Where one file goes: `-O` wins, then `-D`, then the working directory.
    ///
    /// The server chose `name`, so it must not be able to choose the *directory*: an attachment
    /// called `../../.ssh/authorized_keys` keeps only its last segment.
    pub fn destination(&self, name: &str) -> Result<Dest> {
        if let Some(out) = &self.output {
            return Ok(if out == "-" { Dest::Stdout } else { Dest::File(PathBuf::from(out)) });
        }
        // Not created here: a destination is worked out while the command is still checking, and
        // a check that then refuses must leave nothing behind. [`write_stream`] makes it.
        let dir = self.dir.clone().unwrap_or_else(|| PathBuf::from("."));
        // A `-D` that exists as something else, or that runs through a file, can never be
        // written into: refused while the destination is worked out, before any file is
        // downloaded, rather than when the first one arrives. Missing is fine: it is made then.
        let not_a_dir = || support::usage(format!("-D/--dir {} is not a directory", dir.display()));
        match std::fs::metadata(&dir) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(not_a_dir()),
            // Missing is fine, unless what does exist on the way to it is a file: Windows
            // reports a path through a file as not found, not as "not a directory".
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let nearest = dir.ancestors().skip(1).find_map(|a| std::fs::metadata(a).ok());
                if nearest.is_some_and(|m| !m.is_dir()) {
                    return Err(not_a_dir());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotADirectory => return Err(not_a_dir()),
            Err(e) => {
                return Err(support::usage(format!("cannot use -D/--dir {}: {e}", dir.display())));
            }
        }
        let base = Path::new(name).file_name().ok_or_else(|| {
            support::usage(format!(
                "the attachment name {} is not a usable file name",
                crate::output::table::defang_quoted(name)
            ))
        })?;
        Ok(Dest::File(dir.join(base)))
    }

    /// `-O` names one file, so it cannot take `count` of them.
    pub fn check_count(&self, holder: &Holder<'_>, count: usize) -> Result<()> {
        if self.output.is_some() && count > 1 {
            return Err(support::usage(format!(
                "-O writes one file, and {count} {}s matched; use -D/--dir, or narrow -p/--pattern",
                holder.noun.one
            )));
        }
        Ok(())
    }

    /// Whether to write `dest`, applying [`SaveArgs::existing`]: `false` means it was skipped
    /// (and a note says so).
    pub fn proceed(&self, term: &Term, dest: &Dest) -> Result<bool> {
        let Dest::File(path) = dest else { return Ok(true) };
        // `symlink_metadata`, not `exists`: a dangling symlink is something there, and writing
        // through it would create its target, possibly outside the directory, unasked.
        if std::fs::symlink_metadata(path).is_err() {
            return Ok(true);
        }
        match self.existing() {
            Existing::Clobber => Ok(true),
            Existing::Skip => {
                support::note(term, &skip_note(path));
                Ok(false)
            }
            Existing::Refuse => Err(support::usage(format!(
                "{} already exists; pass --clobber to overwrite it or --skip-existing to leave \
                 it alone",
                shown(path)
            ))),
        }
    }
}

/// What a set of attachments belongs to, for messages: `asset` of `v1.0.0`, `attachment` of
/// `#12`.
#[derive(Debug, Clone, Copy)]
pub struct Holder<'a> {
    /// What one attachment is called here: `asset`, `attachment`.
    pub noun: Noun,
    /// What they are attached to, as the user named it.
    pub name: &'a str,
    /// The API route the attachments live at (`repos/o/r/releases/3/assets`), for the commands
    /// that rename or delete one of two of the very same name by id.
    pub collection: &'a str,
}

/// The attachments `patterns` pick: every one when there are none (possibly none), else what
/// each picks, in the server's order. A pattern with a wildcard, class or braces (`*`, `?`,
/// `[a-z]`, `{a,b}`) is a glob, matched as `pr diff --path` matches one, or as the name it is;
/// one without is a name, picked as every lookup by name is: ignoring case, an exact match
/// winning, so `-p CHECKSUMS.TXT` finds `checksums.txt` as `delete-asset` does.
///
/// An exact name that is not there, or patterns that match nothing, are usage errors listing
/// what exists, because the exit code is what a script checks. So are two picked attachments of
/// one name (Gitea accepts them): both would be saved to one file, the second refused as
/// existing or, with `--clobber`, silently replacing the first.
pub fn select<'a>(
    holder: &Holder<'_>,
    items: &'a [Attachment],
    patterns: &[String],
) -> Result<Vec<&'a Attachment>> {
    let picked = pick(holder, items, patterns)?;
    // Compared as the files they become: the last path segment (what `destination` keeps), and
    // ignoring case, since a case-insensitive disk (macOS, Windows) makes `A.tgz` and `a.tgz`
    // one file.
    let file =
        |a: &Attachment| Path::new(&a.name).file_name().map(|f| f.to_string_lossy().into_owned());
    // Two of the very same name first: no name tells them apart, so renaming "one" takes its
    // id. Looked for before twins that differ in case, which a rename by name does fix, so the
    // advice given is never one that leaves the harder pair in place.
    for (i, a) in picked.iter().enumerate() {
        if picked[..i].iter().any(|earlier| earlier.name == a.name) {
            let hits = picked.iter().copied().filter(|other| other.name == a.name).collect();
            return Err(by_id(holder, &a.name, hits));
        }
    }
    for (i, a) in picked.iter().enumerate() {
        let Some(this) = file(a) else { continue };
        let twin = picked[..i].iter().find(|earlier| {
            file(earlier).is_some_and(|other| support::resolve::same_name_ci(&other, &this))
        });
        let Some(twin) = twin else { continue };
        return Err(support::usage(format!(
            "{} has {}s called {} and {}, which would be saved to one file; rename one of \
             them first",
            defang_line(holder.name),
            holder.noun.one,
            crate::output::table::defang_quoted(&twin.name),
            crate::output::table::defang_quoted(&a.name)
        )));
    }
    Ok(picked)
}

/// A `-p` pattern compiled as a glob when it is one (see [`glob::is_glob`]); `None` for a name.
/// A glob that does not compile (an unclosed `[`) is a usage error saying why, as `--path`
/// refuses one, rather than a name that silently matches nothing; [`pick`] reports it when the
/// patterns pick nothing between them.
fn as_glob(pattern: &str) -> Result<Option<Glob>> {
    if !glob::is_glob(pattern) {
        return Ok(None);
    }
    Glob::new(pattern)
        .map(Some)
        .map_err(|why| support::usage(format!("{pattern:?} is not a glob: {why}")))
}

/// [`select`]'s picking, before the check for two of one name: what the patterns pick together.
/// A name that picks nothing is no failure while another pattern picks something; a name
/// several attachments answer to is refused whatever else is picked, as no guess is right.
fn pick<'a>(
    holder: &Holder<'_>,
    items: &'a [Attachment],
    patterns: &[String],
) -> Result<Vec<&'a Attachment>> {
    if patterns.is_empty() {
        return Ok(items.iter().collect());
    }
    // Every pattern is a name first, by the rule every lookup by name follows: ignoring case,
    // an exact match winning. So `-p 'Report[1].PDF'` finds `report[1].pdf` as a name would,
    // before its brackets are read as a class. A glob is tried only when it names nothing.
    let mut named: Vec<&Attachment> = Vec::new();
    let mut globs: Vec<Glob> = Vec::new();
    // A glob that does not compile is said only when nothing at all is picked: with another
    // pattern picking something, it is no more a failure than a name that picks nothing.
    let mut broken = None;
    for pattern in patterns {
        match resolve::pick(items, pattern, |a| a.name.as_str(), Matching::IgnoreCase) {
            Ok(one) => named.push(one),
            Err(Miss::None { .. }) => match as_glob(pattern) {
                Ok(glob) => globs.extend(glob),
                Err(e) => broken = broken.or(Some(e)),
            },
            Err(Miss::Ambiguous { hits }) => return Err(ambiguous(holder, pattern, hits)),
        }
    }
    // A name is one segment, so no separator is special.
    let globbed = |a: &Attachment| globs.iter().any(|g| g.matches(&a.name, Dialect::NAME));
    let picked: Vec<&Attachment> =
        items.iter().filter(|a| named.iter().any(|n| std::ptr::eq(*n, *a)) || globbed(a)).collect();
    if !picked.is_empty() {
        return Ok(picked);
    }
    if let Some(e) = broken {
        return Err(e);
    }
    // One pattern alone, a name or a glob that picked nothing, gets the lookup convention's own
    // refusal: what it names is not there, and here is what is.
    if let [only] = patterns {
        let known = items.iter().map(|a| a.name.as_str()).collect();
        let (noun, place, at) = (holder.noun, &holder.name, holder.collection);
        return Err(Miss::None { known }
            .into_error(noun, only, place, at, |a: &Attachment| a.id.to_string()));
    }
    Err(support::usage(format!(
        "no {} of {} matches {}; it has: {}",
        holder.noun.one,
        defang_line(holder.name),
        patterns.join(", "),
        listing(items)
    )))
}

/// `name` answered by several of `hits`, ignoring case. Hits that all share one name, or two or
/// more called exactly `name`, only an id tells apart: the ids and the by-id commands. Otherwise
/// names that differ only in case, which typing one exactly picks.
fn ambiguous(holder: &Holder<'_>, name: &str, hits: Vec<&Attachment>) -> gitea_core::Error {
    // All of one name, whatever the case typed: no name tells them apart either.
    if let Some(first) = hits.first()
        && hits.iter().all(|a| a.name == first.name)
    {
        let called = first.name.clone();
        return by_id(holder, &called, hits);
    }
    let exact: Vec<&Attachment> = hits.iter().copied().filter(|a| a.name == name).collect();
    if exact.len() > 1 {
        return by_id(holder, name, exact);
    }
    let called: Vec<String> =
        hits.iter().map(|a| crate::output::table::defang_quoted(&a.name)).collect();
    support::usage(format!(
        "{} has {}s called {}, which all match {} ignoring case; name one exactly as it is \
         called",
        defang_line(holder.name),
        holder.noun.one,
        defang_line(&called.join(" and ")),
        crate::output::table::defang_quoted(name)
    ))
}

/// Several attachments of the very same `name` (`twins`): the lookup convention's refusal, with
/// their ids and the commands that rename or delete one by id.
fn by_id(holder: &Holder<'_>, name: &str, twins: Vec<&Attachment>) -> gitea_core::Error {
    let (noun, place, at) = (holder.noun, &holder.name, holder.collection);
    Miss::Ambiguous { hits: twins }.into_error(noun, name, place, at, |a| a.id.to_string())
}

/// The names of `items`, sorted, or `none`.
fn listing(items: &[Attachment]) -> String {
    let mut names: Vec<&str> = items.iter().map(|a| a.name.as_str()).collect();
    names.sort_unstable();
    if names.is_empty() { "none".to_owned() } else { names.join(", ") }
}

/// GET an absolute URL under the instance's **web** root rather than its API root, with the API
/// client's credentials; any other URL is refused.
///
/// Attachments have no API route that returns bytes, so the only way to fetch one is its
/// `browser_download_url`, through [`Client::web_bytes`](gitea_core::http::Client::web_bytes):
/// the same credentials, retry policy and error classification as every other request.
///
/// A URL that is not under the web root is refused rather than followed (see
/// [`gitea_core::http::confine()`]). Gitea supports *external* attachments whose URL points
/// anywhere, and following one would make the server able to aim an authenticated client at a
/// host of its choosing.
pub async fn web_get(api: &Api, url: &str) -> Result<(String, ByteStream)> {
    let (mime, body) = api.client().web_bytes(url).await?;
    Ok((mime.as_str().to_owned(), body))
}

/// Copy a byte stream to its destination, refusing to put binary on a terminal, and return the
/// number of bytes written.
///
/// The guard runs **before the first byte is written**: a few kilobytes of a tarball interpreted
/// as terminal input can leave a session needing `reset`. `force` (the global `--force`)
/// overrides it, and a pipe or a file never triggers it.
pub async fn write_stream(
    mime: &str,
    body: &mut ByteStream,
    dest: &Dest,
    term: &Term,
    force: bool,
    bar: &ProgressBar,
) -> Result<u64> {
    output::guard_binary(mime, term, dest, force)?;
    // The directory (`-D`, or `-O`'s parent) is made now that a file is about to be written,
    // and not before: every check has passed and the bytes are arriving.
    if let Dest::File(path) = dest
        && let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| support::usage(format!("cannot create {}: {e}", parent.display())))?;
    }
    let mut sink = output::open_dest(dest)?;
    let mut total = 0u64;
    let written: Result<()> = async {
        while let Some(chunk) = body.next().await {
            let chunk = chunk?;
            total += chunk.len() as u64;
            sink.write_all(&chunk)?;
            bar.set(total, None);
        }
        sink.flush()?;
        Ok(())
    }
    .await;
    if let Err(e) = written {
        // A half-written file would pass for the download next time: refused as existing, or
        // kept by `--skip-existing`. Removed, so a rerun fetches it again; but only a regular
        // file, never a device or FIFO `-O` named (`-O /dev/null` as root), nor a path whose
        // bytes went to stderr because a dry-run report owns it.
        drop(sink);
        if let Dest::File(path) = dest
            && !crate::session::report_owns_output(path)
            && std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file())
        {
            let _ = std::fs::remove_file(path);
        }
        return Err(e);
    }
    Ok(total)
}

/// Where a download is written, and how the run reports it.
pub struct Sink<'a> {
    /// The command's output: "Downloaded …" lines go here.
    pub emit: &'a mut Emit,
    /// The terminal, for the progress bar, the binary guard and notes.
    pub term: &'a Term,
    /// The global `--force`: write binary to a terminal anyway.
    pub force: bool,
    /// `--debug`: say which URL a fetch GETs, redacted, since it leaves the API root.
    pub debug: bool,
}

impl Sink<'_> {
    /// Fetch `url` (under the web root, see [`web_get`]) and save it to `dest`, reporting it.
    /// `size` sizes the progress bar. `url` is the address of a listed file, a `kind` called
    /// `name`: a `404` there says that file is gone (or out of your reach), not that the server
    /// lacks a page, and is reported as such.
    pub async fn fetch(
        &mut self,
        api: &Api,
        url: &str,
        dest: &Dest,
        (kind, name): (gitea_core::error::Resource, &str),
        size: Option<u64>,
    ) -> Result<u64> {
        if self.debug {
            support::warn(&format!("debug: GET {}", gitea_core::http::redact::url(url)));
        }
        let (mime, mut body) = web_get(api, url).await.map_err(|e| match e.not_found() {
            Some(_) => e.retarget_not_found(kind, name, None).with_hint(
                "the file was listed, but its address answers 404: it was deleted since, or you \
                 may not read it; list them again",
            ),
            None => e,
        })?;
        self.save(&mime, &mut body, dest, name, size).await
    }

    /// Save a body already fetched — an archive from an API route — to `dest`, reporting it.
    pub async fn save(
        &mut self,
        mime: &str,
        body: &mut ByteStream,
        dest: &Dest,
        name: &str,
        size: Option<u64>,
    ) -> Result<u64> {
        let bar = ProgressBar::for_transfer(self.term, name, size);
        let written = write_stream(mime, body, dest, self.term, self.force, &bar).await;
        bar.finish();
        let written = written?;
        self.report(dest, name, written)?;
        Ok(written)
    }

    fn report(&mut self, dest: &Dest, name: &str, bytes: u64) -> Result<()> {
        let size = size::human(i64::try_from(bytes).unwrap_or(i64::MAX));
        match dest {
            // Nothing on stdout: the bytes *are* the output, and a "wrote N bytes" line would be
            // appended to the file the user is piping into.
            Dest::Stdout => {
                support::note(self.term, &stdout_note(&size, name));
                Ok(())
            }
            // Under machine output there is no document to give, so nothing at all.
            Dest::File(_) if self.emit.machine() => Ok(()),
            Dest::File(path) => self.emit.text(&downloaded_line(path, &size)),
        }
    }
}

// ---------------------------------------------------------------------------------- messages
//
// A downloaded file's name is the server's choice (an asset, an attachment, an artifact or an
// archive entry), so every message that names it prints it defanged: an escape sequence in a
// name must not reach the terminal. The path itself is untouched for the I/O.

/// A path as a message shows it, one line and defanged.
fn shown(path: &Path) -> String {
    defang_line(&path.display().to_string())
}

/// What `--skip-existing` says about a file it leaves alone.
fn skip_note(path: &Path) -> String {
    format!("{} exists; skipping", shown(path))
}

/// The report of a file written: `Downloaded ./x.tgz (1.5 MiB)`.
fn downloaded_line(path: &Path, size: &str) -> String {
    format!("Downloaded {} ({size})\n", shown(path))
}

/// The note for bytes written to stdout, whose bytes are the output.
fn stdout_note(size: &str, name: &str) -> String {
    format!("wrote {size} of {} to stdout", defang_line(name))
}

/// The progress bar's label.
///
/// The bar draws to the terminal itself, past [`crate::output::stderr`], so what was typed is
/// masked in it here ([`crate::output::as_stderr_says`]).
fn bar_label(name: &str) -> String {
    crate::output::as_stderr_says(&defang_line(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitea_core::http::{Auth, Client, FakeTransport};
    use std::sync::Arc;

    /// **Security.** Bug this prevents: a progress bar, which draws to the terminal past gea's
    /// stderr, labelled with a file name holding a password typed on the command line.
    #[test]
    fn a_bar_label_masks_what_was_typed() {
        let typed = gitea_core::http::redact::Typed::of(["u:s3cr3t,z9tail@h.example/o/r"]);
        crate::output::TYPED_IN_TEST.with(|t| *t.borrow_mut() = Some(typed));
        let bar = ProgressBar::for_transfer(&Term::tty(80), "u:s3cr3t,z9tail@h.example/o/r", None);
        crate::output::TYPED_IN_TEST.with(|t| *t.borrow_mut() = None);
        let label = bar.0.as_ref().map(indicatif::ProgressBar::message).unwrap_or_default();
        assert!(label.contains("<redacted>") && !label.contains("s3cr3t"), "{label}");
    }

    /// A name the server chose, with an escape sequence and a bell in it.
    const HOSTILE: &str = "evil\x1b]0;pwned\x07.zip";

    fn no_controls(text: &str) {
        assert!(!text.contains('\x1b') && !text.contains('\x07'), "{text:?}");
    }

    /// Bug this prevents: a downloaded file's server-chosen name reaching the terminal raw, so
    /// an escape sequence in an asset or artifact name could retitle or reprogram it. Every
    /// message that names the file prints it defanged.
    #[test]
    fn every_message_naming_a_download_defangs_it() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(HOSTILE);
        std::fs::write(&path, "x").unwrap();
        let dest = Dest::File(path.clone());

        let refused = SaveArgs::default().proceed(&Term::piped(), &dest).unwrap_err();
        no_controls(&refused.to_string());
        no_controls(&skip_note(&path));
        no_controls(&downloaded_line(&path, "1 B"));
        no_controls(&stdout_note("1 B", HOSTILE));
        no_controls(&bar_label(HOSTILE));
        // The real path is still the one written to.
        assert!(path.exists());
    }

    fn attachment(name: &str) -> Attachment {
        serde_json::from_value(serde_json::json!({"id": 1, "name": name})).unwrap()
    }

    const RELEASE: Holder<'static> = Holder {
        noun: crate::cmd::support::resolve::Noun {
            one: "asset",
            many: "assets",
            called: "called",
            keys: "names",
            field: "name",
            prose: false,
        },
        name: "v1.0.0",
        collection: "repos/o/r/releases/3/assets",
    };

    /// Bug this prevents: `-p` reading only `*` and `?`, so `-p 'gea-[ab].zip'` or
    /// `-p '*.{deb,rpm}'` was taken as a name and matched nothing, though `pr diff --path` reads
    /// the same pattern as a glob. Every glob in gea is one engine's; a name with glob
    /// characters in it still matches itself.
    #[test]
    fn a_pattern_reads_classes_and_braces_and_still_matches_itself() {
        let items = [
            attachment("gea-a.zip"),
            attachment("gea-c.zip"),
            attachment("gea.deb"),
            attachment("gea.rpm"),
            attachment("report[1].pdf"),
        ];
        let names = |v: Vec<&Attachment>| v.iter().map(|a| a.name.clone()).collect::<Vec<_>>();
        let picked = select(&RELEASE, &items, &["gea-[ab].zip".to_owned()]).unwrap();
        assert_eq!(names(picked), ["gea-a.zip"]);
        let picked = select(&RELEASE, &items, &["*.{deb,rpm}".to_owned()]).unwrap();
        assert_eq!(names(picked), ["gea.deb", "gea.rpm"]);
        let picked = select(&RELEASE, &items, &["report[1].pdf".to_owned()]).unwrap();
        assert_eq!(names(picked), ["report[1].pdf"]);
        // Bug this prevents: a name with glob characters typed in another case matching
        // nothing, its brackets read as a class first. It is a name first, ignoring case.
        let picked = select(&RELEASE, &items, &["Report[1].PDF".to_owned()]).unwrap();
        assert_eq!(names(picked), ["report[1].pdf"]);
        // Bug this prevents: `-p 'gea-[^a].zip'` reading the caret as a member of the class, as
        // Gitea's status-check globs do, though `--path` and a shell negate with it.
        let picked = select(&RELEASE, &items, &["gea-[^a].zip".to_owned()]).unwrap();
        assert_eq!(names(picked), ["gea-c.zip"]);
        // `\` escapes a glob character, so it is matched as itself.
        let starred = [attachment("gea*.zip"), attachment("gea-a.zip")];
        let picked = select(&RELEASE, &starred, &["gea\\*.z?p".to_owned()]).unwrap();
        assert_eq!(names(picked), ["gea*.zip"]);
        // Bug this prevents: a glob that does not compile taken for a name, so `-p 'gea-[ab.zip'`
        // said only that nothing matched. It is refused with why.
        let e = select(&RELEASE, &items, &["gea-[ab.zip".to_owned()]).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("\"gea-[ab.zip\" is not a glob"), "{e}");
        assert!(e.to_string().contains("'[' with no ']'"), "{e}");
        // Bug this prevents: a broken glob failing the download though another pattern picked
        // something. It is said only when nothing at all is picked.
        let pats = ["gea-[ab.zip".to_owned(), "*.deb".to_owned()];
        assert_eq!(names(select(&RELEASE, &items, &pats).unwrap()), ["gea.deb"]);
        let pats = ["gea-[ab.zip".to_owned(), "*.exe".to_owned()];
        let e = select(&RELEASE, &items, &pats).unwrap_err();
        assert!(e.to_string().contains("is not a glob"), "{e}");
    }

    /// Bug this prevents: a server-chosen name escaping `-D/--dir`. `browser_download_url` and
    /// the name beside it are both server data.
    #[test]
    fn an_asset_name_cannot_escape_the_download_directory() {
        let dir = tempfile::tempdir().unwrap();
        let save = SaveArgs { dir: Some(dir.path().to_path_buf()), ..SaveArgs::default() };
        let dest = save.destination("../../etc/passwd").unwrap();
        assert_eq!(dest, Dest::File(dir.path().join("passwd")));
    }

    #[test]
    fn dash_means_stdout() {
        let save = SaveArgs { output: Some("-".to_owned()), ..SaveArgs::default() };
        assert_eq!(save.destination("x.tgz").unwrap(), Dest::Stdout);
    }

    #[test]
    fn clobber_and_skip_existing_are_one_choice() {
        let mut save = SaveArgs::default();
        assert_eq!(save.existing(), Existing::Refuse);
        save.skip_existing = true;
        assert_eq!(save.existing(), Existing::Skip);
        save = SaveArgs { clobber: true, ..SaveArgs::default() };
        assert_eq!(save.existing(), Existing::Clobber);
    }

    #[test]
    fn an_existing_file_is_refused_skipped_or_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.txt");
        std::fs::write(&path, "old").unwrap();
        let dest = Dest::File(path);
        let term = Term::piped();

        let e = SaveArgs::default().proceed(&term, &dest).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("--clobber"), "{e}");
        let skip = SaveArgs { skip_existing: true, ..SaveArgs::default() };
        assert!(!skip.proceed(&term, &dest).unwrap());
        let clobber = SaveArgs { clobber: true, ..SaveArgs::default() };
        assert!(clobber.proceed(&term, &dest).unwrap());
        assert!(SaveArgs::default().proceed(&term, &Dest::Stdout).unwrap());
    }

    /// Bug this prevents: a dangling symlink at the destination read as nothing there, so the
    /// download wrote through it, creating its target outside the directory, without --clobber.
    #[cfg(unix)]
    #[test]
    fn a_dangling_symlink_counts_as_existing() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("a.tgz");
        std::os::unix::fs::symlink(dir.path().join("elsewhere"), &link).unwrap();
        let e = SaveArgs::default().proceed(&Term::piped(), &Dest::File(link)).unwrap_err();
        assert!(e.to_string().contains("already exists"), "{e}");
    }

    /// Working out where a file goes creates nothing: `-D` is made only when a file is written.
    #[test]
    fn a_destination_is_worked_out_without_creating_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("a").join("b");
        let save = SaveArgs { dir: Some(target.clone()), ..SaveArgs::default() };
        assert_eq!(save.destination("x.tgz").unwrap(), Dest::File(target.join("x.tgz")));
        assert!(!target.exists());
    }

    /// A `-D` that is a file is refused while working out the destination, before any request,
    /// rather than when the first file is written.
    #[test]
    fn a_dash_d_that_is_a_file_is_refused_up_front() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("out");
        std::fs::write(&file, "x").unwrap();
        let save = SaveArgs { dir: Some(file), ..SaveArgs::default() };
        let e = save.destination("x.tgz").unwrap_err();
        assert!(e.to_string().contains("not a directory"), "{e}");
        // A path through a file is refused too (Unix says "not a directory", Windows "not
        // found"), not left for the first write to fail on.
        let through =
            SaveArgs { dir: Some(dir.path().join("out").join("sub")), ..SaveArgs::default() };
        let e = through.destination("x.tgz").unwrap_err();
        assert!(e.to_string().contains("not a directory"), "{e}");
    }

    #[test]
    fn dash_o_takes_one_file() {
        let save = SaveArgs { output: Some("x".to_owned()), ..SaveArgs::default() };
        assert!(save.check_count(&RELEASE, 1).is_ok());
        let e = save.check_count(&RELEASE, 2).unwrap_err();
        assert!(e.to_string().starts_with("-O writes one file, and 2 assets matched"), "{e}");
        assert!(SaveArgs::default().check_count(&RELEASE, 2).is_ok());
    }

    #[test]
    fn select_takes_names_and_globs_and_lists_what_exists_on_a_miss() {
        let items = [attachment("a.tar.gz"), attachment("b.zip"), attachment("checksums.txt")];
        let names = |v: Vec<&Attachment>| v.iter().map(|a| a.name.clone()).collect::<Vec<_>>();

        assert_eq!(select(&RELEASE, &items, &[]).unwrap().len(), 3);
        let picked = select(&RELEASE, &items, &["b.zip".to_owned(), "*.txt".to_owned()]);
        assert_eq!(names(picked.unwrap()), ["b.zip", "checksums.txt"]);

        // One pattern alone, a glob too, is refused as a name lookup is.
        let e = select(&RELEASE, &items, &["*.deb".to_owned()]).unwrap_err();
        assert_eq!(
            e.to_string(),
            "v1.0.0 has no asset called \"*.deb\"; it has: a.tar.gz, b.zip, checksums.txt"
        );
        let e = select(&RELEASE, &items, &["c.zip".to_owned()]).unwrap_err();
        assert_eq!(
            e.to_string(),
            "v1.0.0 has no asset called \"c.zip\"; it has: a.tar.gz, b.zip, checksums.txt"
        );
        let e = select(&RELEASE, &[], &["c.zip".to_owned()]).unwrap_err();
        assert!(e.to_string().ends_with("it has: none"), "{e}");
    }

    /// Bug this prevents: `download -p NAME -p GLOB` failing because one of them picked
    /// nothing although the other did. The patterns fail only when, together, they pick
    /// nothing; a name several assets share is still refused.
    #[test]
    fn several_patterns_fail_only_when_together_they_pick_nothing() {
        let items = [attachment("a.tar.gz"), attachment("checksums.txt")];
        let pats = |v: &[&str]| v.iter().map(|p| (*p).to_owned()).collect::<Vec<_>>();
        let picked = select(&RELEASE, &items, &pats(&["nope.bin", "*.txt"])).unwrap();
        assert_eq!(picked.len(), 1);
        let picked = select(&RELEASE, &items, &pats(&["A.TAR.GZ", "*.deb"])).unwrap();
        assert_eq!(picked.len(), 1);
        let e = select(&RELEASE, &items, &pats(&["nope.bin", "*.deb"])).unwrap_err();
        assert_eq!(
            e.to_string(),
            "no asset of v1.0.0 matches nope.bin, *.deb; it has: a.tar.gz, checksums.txt"
        );
        let twins = [attachment("A.tgz"), attachment("a.TGZ"), attachment("checksums.txt")];
        let e = select(&RELEASE, &twins, &pats(&["a.tgz", "*.txt"])).unwrap_err();
        assert!(e.to_string().contains("name one exactly"), "{e}");
    }

    /// Bug this prevents: `-p A.TGZ` facing two assets both called `a.tgz` told to "name one
    /// exactly", which cannot pick one of two of the very same name. Hits that all share one
    /// name get the by-id advice, whatever the case typed.
    #[test]
    fn hits_of_one_name_typed_in_another_case_get_the_by_id_advice() {
        let named = |id: i64, name: &str| -> Attachment {
            serde_json::from_value(serde_json::json!({"id": id, "name": name})).unwrap()
        };
        let items = [named(4, "a.tgz"), named(5, "a.tgz")];
        let e = select(&RELEASE, &items, &["A.TGZ".to_owned()]).unwrap_err();
        assert!(e.to_string().contains("(ids 4, 5)"), "{e}");
        assert!(!e.to_string().contains("name one exactly"), "{e}");
    }

    /// Bug this prevents: a bare download of `A.tgz`, `a.tgz`, `a.tgz` told to rename one of
    /// `A.tgz` and `a.tgz`, which leaves the two of the very same name. An exact twin is looked
    /// for first, and gets the by-id advice.
    #[test]
    fn an_exact_twin_is_found_before_one_differing_in_case() {
        let named = |id: i64, name: &str| -> Attachment {
            serde_json::from_value(serde_json::json!({"id": id, "name": name})).unwrap()
        };
        let items = [named(4, "A.tgz"), named(5, "a.tgz"), named(6, "a.tgz")];
        let e = select(&RELEASE, &items, &[]).unwrap_err();
        assert!(e.to_string().contains("(ids 5, 6)"), "{e}");
    }

    /// Bug this prevents: an ambiguous name whose hits include two of the very name typed and
    /// one differing in case listing all three ids. Only the exact twins are named, by id.
    #[test]
    fn an_ambiguous_name_narrows_to_the_exact_matches() {
        let named = |id: i64, name: &str| -> Attachment {
            serde_json::from_value(serde_json::json!({"id": id, "name": name})).unwrap()
        };
        let items = [named(4, "a.tgz"), named(5, "a.tgz"), named(6, "A.tgz")];
        let e = select(&RELEASE, &items, &["a.tgz".to_owned()]).unwrap_err();
        assert!(e.to_string().contains("(ids 4, 5)"), "{e}");
    }

    /// Bug this prevents: `download v1 CHECKSUMS.TXT` refused as no such asset while
    /// `delete-asset v1 CHECKSUMS.TXT` finds `checksums.txt`. A name picks as every lookup does:
    /// ignoring case, an exact match winning, and several otherwise refused.
    #[test]
    fn select_matches_names_ignoring_case_an_exact_one_winning() {
        let items = [attachment("a.tar.gz"), attachment("checksums.txt")];
        let names = |v: Vec<&Attachment>| v.iter().map(|a| a.name.clone()).collect::<Vec<_>>();
        let picked = select(&RELEASE, &items, &["CHECKSUMS.TXT".to_owned()]).unwrap();
        assert_eq!(names(picked), ["checksums.txt"]);

        let twins = [attachment("A.tgz"), attachment("a.tgz")];
        let picked = select(&RELEASE, &twins, &["a.tgz".to_owned()]).unwrap();
        assert_eq!(names(picked), ["a.tgz"], "the exact match wins");
        let e = select(&RELEASE, &twins, &["A.TGZ".to_owned()]).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("\"A.tgz\" and \"a.tgz\""), "{e}");
    }

    /// Bug this prevents: two assets of the very same name, which `name one exactly` cannot
    /// help with, refused with that advice. Exact duplicates get the ids and the commands that
    /// rename or delete one by id, as `delete-asset` and `edit-asset` give them.
    #[test]
    fn exact_duplicates_get_the_by_id_advice() {
        let twin = |id: i64| -> Attachment {
            serde_json::from_value(serde_json::json!({"id": id, "name": "a.tgz"})).unwrap()
        };
        let e = select(&RELEASE, &[twin(4), twin(5)], &["a.tgz".to_owned()]).unwrap_err();
        let msg = e.to_string();
        assert_eq!(e.exit_code(), 2);
        assert!(msg.contains("(ids 4, 5)"), "{msg}");
        assert!(msg.contains("repos/o/r/releases/3/assets/4"), "the by-id commands: {msg}");
        assert!(!msg.contains("name one exactly"), "{msg}");
    }

    /// Bug this prevents: `download v1 -p CHECKSUMS.TXT` matching nothing while `delete-asset`
    /// and `edit-asset` find `checksums.txt`. A pattern with no wildcard is a name, picked as
    /// every name is; one with a wildcard is a glob.
    #[test]
    fn a_pattern_without_a_wildcard_is_a_name_ignoring_case() {
        let items = [attachment("a.tar.gz"), attachment("checksums.txt")];
        let picked = select(&RELEASE, &items, &["CHECKSUMS.TXT".to_owned()]).unwrap();
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].name, "checksums.txt");
        let picked = select(&RELEASE, &items, &["*.txt".to_owned(), "A.TAR.GZ".to_owned()]);
        assert_eq!(picked.unwrap().len(), 2);
    }

    /// Bug this prevents: two assets of one name (Gitea accepts them) downloaded to one file,
    /// the second refused as existing after the first was written, or with `--clobber` silently
    /// replacing it.
    #[test]
    fn two_picked_attachments_of_one_name_are_refused() {
        let items = [attachment("a.tgz"), attachment("b.zip"), attachment("a.tgz")];
        let e = select(&RELEASE, &items, &[]).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        // The very same name: renaming "one" cannot be done by name, so the ids and the by-id
        // commands, as for a name typed.
        assert!(e.to_string().contains("(ids 1, 1)"), "{e}");
        assert!(e.to_string().contains("repos/o/r/releases/3/assets/1"), "{e}");
        let e = select(&RELEASE, &items, &["*.tgz".to_owned()]).unwrap_err();
        assert!(e.to_string().contains("repos/o/r/releases/3/assets/1"), "a glob: {e}");
        // Names that differ only in case are told apart by name: rename one.
        let cased = [attachment("Gea.tgz"), attachment("gea.tgz")];
        let e = select(&RELEASE, &cased, &[]).unwrap_err();
        assert!(e.to_string().contains("rename one of them first"), "{e}");
        // One file on a case-insensitive disk, and one file once the directory is dropped.
        for twins in [["Gea.tgz", "gea.tgz"], ["x/a.tgz", "a.tgz"]] {
            let items = [attachment(twins[0]), attachment(twins[1])];
            assert!(select(&RELEASE, &items, &[]).is_err(), "{twins:?}");
        }
        // A pick that leaves the twins out is fine.
        assert_eq!(select(&RELEASE, &items, &["b.zip".to_owned()]).unwrap().len(), 1);
    }

    /// Bug this prevents: a download that failed halfway leaving a truncated file, which the
    /// next run then refused as existing or kept with `--skip-existing`.
    #[tokio::test]
    async fn a_failed_download_leaves_no_partial_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.tgz");
        let dest = Dest::File(path.clone());
        let chunks: Vec<Result<bytes::Bytes>> = vec![
            Ok(bytes::Bytes::from_static(b"half")),
            Err(gitea_core::Error::new(gitea_core::error::ErrorKind::Cancelled)),
        ];
        let mut body: ByteStream = Box::pin(futures::stream::iter(chunks));
        let bar = ProgressBar::for_transfer(&Term::piped(), "x.tgz", None);
        let e =
            write_stream("application/octet-stream", &mut body, &dest, &Term::piped(), false, &bar)
                .await
                .unwrap_err();
        assert!(matches!(e.kind(), gitea_core::error::ErrorKind::Cancelled), "{e}");
        assert!(!path.exists(), "the partial file was left behind");
    }

    #[test]
    fn an_attachment_name_is_one_non_blank_segment() {
        assert_eq!("gea.tgz".parse::<AttachmentName>().unwrap().as_str(), "gea.tgz");
        for bad in ["", "   ", "dist/gea.tgz", "..\\x", ".", "..", " .. "] {
            assert!(bad.parse::<AttachmentName>().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn an_upload_is_named_after_the_file_unless_renamed() {
        let path = Path::new("/tmp/dist/gea.tar.gz");
        assert_eq!(upload_name(path, None).unwrap(), "gea.tar.gz");
        assert_eq!(upload_name(path, Some("x.tgz")).unwrap(), "x.tgz");
        assert_eq!(upload_name(Path::new("/"), None).unwrap_err().exit_code(), 2);
    }

    #[test]
    fn a_directory_or_a_missing_file_cannot_be_attached() {
        let dir = tempfile::tempdir().unwrap();
        let e = check_readable(dir.path()).unwrap_err();
        assert!(e.to_string().contains("is a directory"), "{e}");
        let e = check_readable(&dir.path().join("missing")).unwrap_err();
        assert!(e.to_string().starts_with("cannot attach "), "{e}");
        let file = dir.path().join("f");
        std::fs::write(&file, "x").unwrap();
        assert!(check_readable(&file).is_ok());
    }

    /// Bug this prevents: following an *external* attachment URL with the user's token attached.
    /// Gitea lets an attachment point at any host, so the URL is server-controlled data.
    #[tokio::test]
    async fn an_external_attachment_url_is_refused() {
        let fake = Arc::new(FakeTransport::new());
        let client = Client::builder("https://git.example.org", Auth::token("t"))
            .transport(fake.clone())
            .build()
            .unwrap();
        let api = Api::new(client);
        // The second shares the instance's name as a prefix: a match on text alone took it for
        // a path on this instance.
        for url in [
            "https://evil.example.net/x.tar.gz",
            "https://git.example.org.evil.example/x.tar.gz",
            "http://git.example.org/x.tar.gz",
        ] {
            // `unwrap_err` would need `Debug` on a `ByteStream`, which is a trait object.
            let e = match web_get(&api, url).await {
                Err(e) => e,
                Ok(_) => panic!("an off-instance URL must be refused: {url}"),
            };
            assert_eq!(e.exit_code(), 2);
            assert!(e.to_string().contains("is outside https://git.example.org"), "{e}");
        }
        assert_eq!(fake.call_count(), 0, "not one byte is sent anywhere");
    }
}
