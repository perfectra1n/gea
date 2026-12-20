//! Writing what the server sends to disk: where each file goes, what to do about one already
//! there, the progress bar, and unpacking a ZIP archive.
//!
//! Shared by `release download` and `run download`, so `-D`, `-O`, `--clobber` and
//! `--skip-existing` mean the same on both, and so a name the server chose can never choose the
//! directory: only its base name is used, and a ZIP entry that would land outside the directory
//! is refused.

use std::io::{Read, Seek, SeekFrom, Write as _};
use std::path::{Path, PathBuf};

use clap::Args as ClapArgs;
use futures::StreamExt;
use gitea_core::error::Result;
use gitea_core::http::{ByteStream, Progress};

use super::{Emit, size, usage};
use crate::output::table::defang_line;
use crate::output::{self, Dest, Term};

/// Where downloaded files go; flattened into each download command.
#[derive(Debug, Clone, Default, ClapArgs)]
pub struct Destination {
    /// Directory to write into. Created if missing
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

/// What to do about a destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Existing {
    /// Nothing is there, or `--clobber` said to write over it.
    Write,
    /// Something is there and `--skip-existing` said to leave it.
    Skip,
}

impl Destination {
    /// `-D`, or the working directory. Created up front, so that a download of several files
    /// does not fail on the second.
    pub fn dir(&self) -> Result<PathBuf> {
        let dir = self.dir.clone().unwrap_or_else(|| PathBuf::from("."));
        std::fs::create_dir_all(&dir)
            .map_err(|e| usage(format!("-D/--dir {}: {e}", dir.display())))?;
        Ok(dir)
    }

    /// Where a file the server named goes: `-O` wins, then `-D`, then the working directory.
    ///
    /// The server chose the name, so it must not be able to choose the *directory*: a file
    /// called `../../.ssh/authorized_keys` would otherwise escape `-D`. Only its base name is
    /// used.
    pub fn file_for(&self, name: &str) -> Result<Dest> {
        if let Some(out) = &self.output {
            return Ok(if out == "-" { Dest::Stdout } else { Dest::File(PathBuf::from(out)) });
        }
        let base = Path::new(name)
            .file_name()
            .ok_or_else(|| usage(format!("{name:?} is not a usable file name")))?;
        Ok(Dest::File(self.dir()?.join(base)))
    }

    /// What to do about `path`, which is about to be written: write it when it is new or
    /// `--clobber` was given, skip it (saying so) with `--skip-existing`, refuse otherwise.
    pub fn check(&self, path: &Path, term: &Term) -> Result<Existing> {
        if !path.exists() {
            return Ok(Existing::Write);
        }
        if self.skip_existing {
            let shown = defang_line(&path.display().to_string());
            super::note(term, &format!("{shown} exists; skipping"));
            return Ok(Existing::Skip);
        }
        if self.clobber {
            return Ok(Existing::Write);
        }
        Err(usage(format!(
            "{} already exists; pass --clobber to overwrite it or --skip-existing to leave it \
             alone",
            defang_line(&path.display().to_string())
        )))
    }

    /// [`Self::check`] for a destination that may be stdout, which always takes the bytes.
    pub fn check_dest(&self, dest: &Dest, term: &Term) -> Result<Existing> {
        match dest {
            Dest::Stdout => Ok(Existing::Write),
            Dest::File(path) => self.check(path, term),
        }
    }
}

/// A progress bar on stderr, drawn only on a terminal: into a pipe it would become thousands of
/// carriage-return-separated lines in a CI log, and on stderr it leaves `--json` on stdout
/// parseable while it runs.
pub struct ProgressBar(Option<indicatif::ProgressBar>);

impl ProgressBar {
    /// A bar for `name`, `total` bytes long when that is known, else a spinner.
    pub fn new(term: &Term, name: &str, total: Option<u64>) -> Self {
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
        bar.set_message(name.to_owned());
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

    /// Move the bar to `sent` of `total`.
    pub fn set(&self, sent: u64, total: Option<u64>) {
        if let Some(bar) = &self.0 {
            if let Some(t) = total {
                bar.set_length(t);
            }
            bar.set_position(sent);
        }
    }

    /// Take the bar off the screen.
    pub fn finish(&self) {
        if let Some(bar) = &self.0 {
            bar.finish_and_clear();
        }
    }
}

/// Copy a byte stream to its destination, refusing to put binary on a terminal.
///
/// The guard runs **before the first byte is written**: a few kilobytes of a tarball interpreted
/// as terminal input can leave a session needing `reset`. `--force` overrides it, and a pipe or a
/// file never triggers it.
pub async fn write_stream(
    mime: &str,
    body: &mut ByteStream,
    dest: &Dest,
    term: &Term,
    force: bool,
    bar: &ProgressBar,
) -> Result<u64> {
    output::guard_binary(mime, term, dest, force)?;
    let mut sink = output::open_dest(dest)?;
    let mut total = 0u64;
    while let Some(chunk) = body.next().await {
        let chunk = chunk?;
        total += chunk.len() as u64;
        sink.write_all(&chunk)?;
        bar.set(total, None);
    }
    sink.flush()?;
    Ok(total)
}

/// A whole body spooled to an anonymous temporary file in `dir` and rewound, for an archive that
/// has to be read before it can be unpacked. Never held in memory: an artifact can be gigabytes,
/// and a run can have several. In `dir`, the directory it unpacks into, rather than the system's
/// temporary directory, which may be a small RAM-backed file system when the destination has the
/// room. The file is deleted when it is dropped.
pub async fn spool(body: &mut ByteStream, dir: &Path, bar: &ProgressBar) -> Result<std::fs::File> {
    let mut file = tempfile::tempfile_in(dir)
        .map_err(|e| usage(format!("-D/--dir {}: {e}", dir.display())))?;
    let mut total = 0u64;
    while let Some(chunk) = body.next().await {
        let chunk = chunk?;
        total += chunk.len() as u64;
        file.write_all(&chunk)?;
        bar.set(total, None);
    }
    file.flush()?;
    file.seek(SeekFrom::Start(0))?;
    Ok(file)
}

/// Say what was written: `Downloaded ./x.tgz (1.5 MiB)` on stdout for a file, a note on stderr
/// for stdout (whose bytes *are* the output), and nothing under machine output, which has no
/// document to give.
pub fn report_written(
    emit: &mut Emit,
    term: &Term,
    dest: &Dest,
    name: &str,
    bytes: u64,
) -> Result<()> {
    let human = size::human(i64::try_from(bytes).unwrap_or(i64::MAX));
    match dest {
        Dest::Stdout => {
            super::note(term, &format!("wrote {human} of {} to stdout", defang_line(name)));
            Ok(())
        }
        Dest::File(_) if emit.machine() => Ok(()),
        Dest::File(path) => emit
            .text(&format!("Downloaded {} ({human})\n", defang_line(&path.display().to_string()))),
    }
}

/// Unpack a ZIP archive held in memory into `dir`, which is created; the files written, in
/// archive order. [`Unpack::plan`] then [`Unpack::write`]; a caller unpacking several archives
/// plans them all first, so a conflict in the last refuses before the first is written.
pub fn extract_zip(
    bytes: &[u8],
    dir: &Path,
    existing: &Destination,
    term: &Term,
) -> Result<Vec<PathBuf>> {
    Unpack::plan(std::io::Cursor::new(bytes), dir, existing, term)?.write()
}

/// A ZIP archive whose every entry has been placed and checked, and nothing written yet.
pub struct Unpack<R> {
    archive: zip::ZipArchive<R>,
    dir: PathBuf,
    dirs: Vec<PathBuf>,
    /// The entries to write (by index) and where; entries `--skip-existing` keeps are not here.
    files: Vec<(usize, PathBuf)>,
    /// How many files `--skip-existing` kept as they were.
    skipped: usize,
}

impl<R: Read + Seek> Unpack<R> {
    /// Place every entry of the archive `reader` holds under `dir` and settle what to do about each file already
    /// there, writing nothing.
    ///
    /// An entry that is absolute or climbs out with `..` would let whoever produced the archive
    /// write anywhere the user can, so the whole archive is refused. Files already there follow
    /// `existing` (`--clobber`, `--skip-existing`); a refusal of any of them refuses the archive.
    pub fn plan(reader: R, dir: &Path, existing: &Destination, term: &Term) -> Result<Self> {
        let mut archive = zip::ZipArchive::new(reader)
            .map_err(|e| usage(format!("the download is not a ZIP archive: {e}")))?;
        let mut dirs = Vec::new();
        let mut placed: Vec<(usize, PathBuf)> = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for i in 0..archive.len() {
            let entry = archive.by_index(i).map_err(|e| bad_archive(&e))?;
            let Some(inside) = entry.enclosed_name() else {
                return Err(usage(format!(
                    "the archive holds {}, which would be written outside {}; nothing was \
                     extracted",
                    defang_line(&format!("{:?}", entry.name())),
                    dir.display()
                )));
            };
            let path = dir.join(inside);
            if entry.is_dir() {
                dirs.push(path);
            } else if !seen.insert(collision_key(&path)) {
                // The second copy would silently replace the first.
                return Err(usage(format!(
                    "the archive holds {} twice; nothing was extracted",
                    defang_line(&format!("{:?}", entry.name()))
                )));
            } else {
                placed.push((i, path));
            }
        }
        refuse_blocked_dirs(dir, &dirs, &placed)?;
        let mut files = Vec::with_capacity(placed.len());
        let mut skipped = 0;
        for (i, path) in placed {
            match existing.check(&path, term)? {
                Existing::Write => files.push((i, path)),
                Existing::Skip => skipped += 1,
            }
        }
        Ok(Self { archive, dir: dir.to_owned(), dirs, files, skipped })
    }

    /// The files [`Unpack::write`] will write, so a caller unpacking several archives can refuse
    /// two that write the same path.
    pub fn files(&self) -> impl Iterator<Item = &Path> {
        self.files.iter().map(|(_, path)| path.as_path())
    }

    /// How many of the archive's files `--skip-existing` left as they were.
    pub fn skipped(&self) -> usize {
        self.skipped
    }

    /// Write what [`Unpack::plan`] placed, each entry streamed to disk; the files written.
    pub fn write(mut self) -> Result<Vec<PathBuf>> {
        std::fs::create_dir_all(&self.dir)
            .map_err(|e| usage(format!("{}: {e}", self.dir.display())))?;
        for path in &self.dirs {
            std::fs::create_dir_all(path)?;
        }
        let mut written = Vec::with_capacity(self.files.len());
        for (i, path) in std::mem::take(&mut self.files) {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut entry = self.archive.by_index(i).map_err(|e| bad_archive(&e))?;
            let mut sink = output::open_dest(&Dest::File(path.clone()))?;
            std::io::copy(&mut entry, &mut sink).map_err(|e| bad_archive(&e))?;
            sink.flush()?;
            written.push(path);
        }
        Ok(written)
    }
}

/// The key two archive entries collide on: the path as this platform's default file system
/// tells names apart ([`NameFold::HERE`]).
pub(crate) fn collision_key(path: &Path) -> String {
    NameFold::HERE.key(path)
}

/// Which differences between two names a file system ignores, so that both name one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NameFold {
    /// None: every byte counts (Linux and the other Unixes).
    Exact,
    /// Case, where `README.md` and `readme.md` are one file (NTFS).
    Case,
    /// Case and Unicode normalisation, where `é` written as one code point and as `e` plus a
    /// combining accent are also one file (APFS and HFS+ on macOS).
    CaseAndForm,
}

impl NameFold {
    /// What the default file system of the platform `gea` was built for ignores.
    pub(crate) const HERE: Self = if cfg!(target_os = "macos") {
        Self::CaseAndForm
    } else if cfg!(windows) {
        Self::Case
    } else {
        Self::Exact
    };

    /// `path` with what this file system ignores folded away.
    pub(crate) fn key(self, path: &Path) -> String {
        let name = path.to_string_lossy();
        match self {
            Self::Exact => name.into_owned(),
            Self::Case => name.to_lowercase(),
            Self::CaseAndForm => {
                // Composed before folding case and after: lowercasing a composed letter may
                // decompose it, and a decomposed one lowercases letter by letter.
                let nfc = icu_normalizer::ComposingNormalizerBorrowed::new_nfc();
                nfc.normalize(&nfc.normalize(&name).to_lowercase()).into_owned()
            }
        }
    }
}

/// Refuse, before anything is written, an unpack that would fail half-way: a directory it must
/// create where a file is (on disk, or another entry of the archive), or a file it must write
/// where a directory is.
fn refuse_blocked_dirs(dir: &Path, dirs: &[PathBuf], placed: &[(usize, PathBuf)]) -> Result<()> {
    let files: std::collections::BTreeSet<&Path> =
        placed.iter().map(|(_, p)| p.as_path()).collect();
    let file_keys: std::collections::BTreeSet<String> =
        files.iter().map(|p| collision_key(p)).collect();
    let mut needed: std::collections::BTreeSet<&Path> = dirs.iter().map(PathBuf::as_path).collect();
    needed.insert(dir);
    for (_, path) in placed {
        needed.extend(path.ancestors().skip(1).take_while(|a| a.starts_with(dir)));
    }
    let shown = |p: &Path| defang_line(&p.display().to_string());
    for d in needed {
        if file_keys.contains(&collision_key(d)) {
            return Err(usage(format!(
                "the archive holds {} both as a file and as a directory; nothing was extracted",
                shown(d)
            )));
        }
        if d.exists() && !d.is_dir() {
            return Err(usage(format!(
                "{} exists and is not a directory, so nothing can be extracted under it; move it \
                 or pick another directory with -D",
                shown(d)
            )));
        }
    }
    if let Some(path) = files.iter().find(|p| p.is_dir()) {
        return Err(usage(format!(
            "{} is a directory, and the archive holds a file there; move it or pick another \
             directory with -D",
            shown(path)
        )));
    }
    Ok(())
}

fn bad_archive(e: &dyn std::fmt::Display) -> gitea_core::Error {
    usage(format!("the ZIP archive could not be read: {e}"))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// An archive holding `entries` (`(name, contents)`), stored uncompressed.
    pub(crate) fn zip_of(entries: &[(&str, &str)]) -> Vec<u8> {
        let mut buf = std::io::Cursor::new(Vec::new());
        let mut w = zip::ZipWriter::new(&mut buf);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for (name, contents) in entries {
            w.start_file(*name, opts).unwrap();
            w.write_all(contents.as_bytes()).unwrap();
        }
        w.finish().unwrap();
        buf.into_inner()
    }

    /// Bug this prevents: an archive holding one path twice, the second copy silently
    /// replacing the first.
    #[test]
    fn a_path_the_archive_holds_twice_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let bytes = zip_of(&[("a.txt", "one"), ("./a.txt", "two")]);
        let err =
            extract_zip(&bytes, tmp.path(), &Destination::default(), &Term::piped()).unwrap_err();
        assert!(err.to_string().contains("twice"), "{err}");
        assert!(!tmp.path().join("a.txt").exists());
    }

    /// Bug this prevents: on macOS, `café.txt` composed and decomposed are one file, so two
    /// artifacts (or archive entries) named so would write one file, the second replacing the
    /// first. Each platform's key ignores what its file system ignores, and no more.
    #[test]
    fn names_collide_as_the_file_system_compares_them() {
        let composed = Path::new("Caf\u{e9}.txt");
        let decomposed = Path::new("cafe\u{301}.TXT");
        let key = |fold: NameFold, p: &Path| fold.key(p);
        assert_eq!(key(NameFold::CaseAndForm, composed), key(NameFold::CaseAndForm, decomposed));
        assert_ne!(key(NameFold::Case, composed), key(NameFold::Case, decomposed));
        assert_eq!(key(NameFold::Case, composed), key(NameFold::Case, Path::new("CAF\u{c9}.txt")));
        assert_ne!(
            key(NameFold::Exact, composed),
            key(NameFold::Exact, Path::new("caf\u{e9}.txt"))
        );
        // A letter that only differs in form from another is still a different name.
        assert_ne!(
            key(NameFold::CaseAndForm, composed),
            key(NameFold::CaseAndForm, Path::new("cafe.txt"))
        );
    }

    #[test]
    fn an_archive_is_extracted_under_the_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let bytes = zip_of(&[("a.txt", "one"), ("sub/b.txt", "two")]);
        let written =
            extract_zip(&bytes, tmp.path(), &Destination::default(), &Term::piped()).unwrap();
        assert_eq!(written.len(), 2);
        assert_eq!(std::fs::read_to_string(tmp.path().join("sub/b.txt")).unwrap(), "two");
    }

    /// The security test: an entry named `../x` would write outside `-D`. Nothing is written.
    #[test]
    fn extract_refuses_an_entry_that_escapes_the_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("out");
        let bytes = zip_of(&[("fine.txt", "ok"), ("../escaped.txt", "owned")]);
        let err = extract_zip(&bytes, &dir, &Destination::default(), &Term::piped()).unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        assert!(err.to_string().contains("outside"), "{err}");
        assert!(!tmp.path().join("escaped.txt").exists());
        assert!(!dir.join("fine.txt").exists(), "checked before anything is written");
    }

    #[test]
    fn an_existing_file_is_refused_unless_clobbered_or_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let bytes = zip_of(&[("a.txt", "new")]);
        let piped = Term::piped();
        extract_zip(&bytes, tmp.path(), &Destination::default(), &piped).unwrap();
        let again = extract_zip(&bytes, tmp.path(), &Destination::default(), &piped);
        assert_eq!(again.unwrap_err().exit_code(), 2);
        let skip = Destination { skip_existing: true, ..Destination::default() };
        assert!(extract_zip(&bytes, tmp.path(), &skip, &piped).unwrap().is_empty());
        let clobber = Destination { clobber: true, ..Destination::default() };
        assert_eq!(extract_zip(&bytes, tmp.path(), &clobber, &piped).unwrap().len(), 1);
    }

    /// Bug this prevents: an archive whose second file already exists leaving its first file
    /// written before the refusal. Conflicts are found before any write.
    /// Bug this prevents: an unpack that failed half-way, after earlier artifacts were written,
    /// on a directory it could not create.
    #[test]
    fn a_directory_blocked_by_a_file_is_refused_before_writing() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("docs"), "a file").unwrap();
        let bytes = zip_of(&[("docs/a.txt", "x")]);
        let err =
            extract_zip(&bytes, tmp.path(), &Destination::default(), &Term::piped()).unwrap_err();
        assert!(err.to_string().contains("is not a directory"), "{err}");

        let into = tmp.path().join("out");
        let err =
            extract_zip(&bytes, &tmp.path().join("docs"), &Destination::default(), &Term::piped())
                .unwrap_err();
        assert!(err.to_string().contains("is not a directory"), "{err}");
        assert!(!into.exists());

        let both = zip_of(&[("a", "file"), ("a/b", "under it")]);
        let err = extract_zip(&both, &into, &Destination::default(), &Term::piped()).unwrap_err();
        assert!(err.to_string().contains("both as a file and as a directory"), "{err}");
        assert!(!into.exists());
    }

    #[test]
    fn a_conflict_anywhere_in_the_archive_writes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("b.txt"), "mine").unwrap();
        let bytes = zip_of(&[("a.txt", "new"), ("b.txt", "new")]);
        let err = extract_zip(&bytes, tmp.path(), &Destination::default(), &Term::piped());
        assert_eq!(err.unwrap_err().exit_code(), 2);
        assert!(!tmp.path().join("a.txt").exists(), "nothing was written");
        assert_eq!(std::fs::read_to_string(tmp.path().join("b.txt")).unwrap(), "mine");
    }

    #[test]
    fn a_server_name_cannot_choose_the_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = Destination { dir: Some(tmp.path().to_owned()), ..Destination::default() };
        let Dest::File(path) = dest.file_for("../../.ssh/authorized_keys").unwrap() else {
            panic!("a file")
        };
        assert_eq!(path, tmp.path().join("authorized_keys"));
    }

    /// Bug this prevents: an artifact spooled to the system temporary directory, which may be a
    /// small RAM-backed `/tmp` (or another file system) when the destination has the room. The
    /// spool lives in the directory it unpacks into: one that does not exist cannot take it.
    #[tokio::test]
    async fn an_archive_spools_in_the_destination_directory() {
        let body = || -> ByteStream {
            Box::pin(futures::stream::iter([Ok(bytes::Bytes::from_static(b"zip bytes"))]))
        };
        let tmp = tempfile::tempdir().unwrap();
        let bar = ProgressBar::new(&Term::piped(), "a", None);
        let mut spooled = spool(&mut body(), tmp.path(), &bar).await.unwrap();
        let mut back = String::new();
        spooled.read_to_string(&mut back).unwrap();
        assert_eq!(back, "zip bytes");
        let gone = tmp.path().join("missing");
        let err = spool(&mut body(), &gone, &bar).await.unwrap_err();
        // The failure names the directory it was about, as `-D` names it.
        assert!(err.to_string().contains(&format!("-D/--dir {}:", gone.display())), "{err}");
    }
}
