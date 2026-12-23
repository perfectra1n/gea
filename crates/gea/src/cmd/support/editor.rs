//! Where a title and a body come from: `-b`, `-F`, `-e`.
//!
//! # The first line is the title
//!
//! `docs/porcelain-conventions.md` fixes it and `gh` does the same. Getting it wrong is
//! **silent**: the whole message becomes the title, the issue or pull request is created, and
//! nobody notices until someone reads a list of 400-character titles. Hence its own function,
//! its own type, and its own tests.
//!
//! Two implementations of this existed. They disagreed in two places, and each one had a
//! property the other lacked:
//!
//! | | tuple version (`issue`) | struct version (`repo`) |
//! | --- | --- | --- |
//! | a UTF-8 BOM | kept, so it became part of the title | stripped |
//! | CRLF inside the body | normalised to LF | kept, so every body line ended `\r` |
//!
//! Both are things real editors produce on Windows — Notepad writes a BOM, and almost
//! everything there writes CRLF — so the version kept here does both, and returns the struct,
//! because `None` and `Some("")` are worth being able to tell apart.

use std::io::Read;
use std::path::Path;

use gitea_core::error::Result;

use crate::runtime::Runtime;

use super::interact::{Ext, Interact};
use super::usage;

/// A title and a body, however they were supplied.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TitleBody {
    pub title: Option<String>,
    pub body: Option<String>,
}

impl TitleBody {
    /// The pair as plain strings, with an absent half becoming `""`.
    ///
    /// For the call sites that go straight into a request body where the API treats an empty
    /// string and an absent field alike.
    pub fn parts(self) -> (String, String) {
        (self.title.unwrap_or_default(), self.body.unwrap_or_default())
    }

    /// The pair an editor session left for an edit whose buffer holds the title and the body:
    /// the title, and the body with a deleted one as `""` so that deleting it clears it.
    ///
    /// The buffer is the only thing that could have supplied the title, so an empty first line,
    /// an emptied buffer included, is refused as a usage error before anything is sent.
    pub fn edited(self) -> Result<(String, String)> {
        match self.title {
            Some(title) => Ok((title, self.body.unwrap_or_default())),
            None => {
                Err(usage("the first line of the editor buffer is the title, and it was empty"))
            }
        }
    }
}

/// Split what an editor session produced: **first line is the title, the rest is the body.**
///
/// The blank line conventionally following a title is swallowed, so `Title\n\nBody` does not
/// produce a body that starts with a newline. An abandoned session — saved empty, or all
/// whitespace — yields [`TitleBody::default`] rather than an object titled `""`.
pub fn split_editor_text(text: &str) -> TitleBody {
    let text = text.trim_start_matches('\u{feff}');
    let mut lines = text.lines();
    let title = lines.next().unwrap_or_default().trim();
    // `lines()` rather than `split_once('\n')`: it strips the `\r` of a CRLF file, so a body
    // written on Windows does not reach the server with a carriage return on every line.
    let rest = lines.collect::<Vec<_>>().join("\n");
    let body = rest.trim_matches('\n').trim_end();
    TitleBody {
        title: (!title.is_empty()).then(|| title.to_owned()),
        body: (!body.is_empty()).then(|| body.to_owned()),
    }
}

/// The template an editor session starts from.
pub fn editor_seed(title: &str, body: &str) -> String {
    format!("{title}\n\n{body}")
}

/// Read a value that may be in a file or on stdin. `-` means stdin.
///
/// The reader is a parameter so a test does not need a real stdin.
pub fn read_source(path: &Path, stdin: &mut dyn Read) -> Result<String> {
    if path == Path::new("-") {
        return super::read_stdin("", stdin);
    }
    std::fs::read_to_string(path)
        .map_err(|e| usage(format!("could not read {}: {e}", path.display())))
}

/// [`read_source`], with the flag that named the path in the message.
///
/// `-` support is not a nicety: `pr create -F - <<'EOF'` and `… | gea issue comment -F -` are
/// how bodies are supplied from a script, and a `-` read as a filename fails with
/// "No such file or directory: -".
pub fn read_flagged(flag: &str, path: &str, stdin: &mut dyn Read) -> Result<String> {
    if path == "-" {
        return super::read_stdin(&format!("{flag} -"), stdin);
    }
    std::fs::read_to_string(path).map_err(|e| usage(format!("{flag} {path}: {e}")))
}

/// `-e`'s help on a command with no title, whose editor buffer is the body whole (a comment, a
/// review, a reply): [`BodyOpts`]' own help says the first line becomes a title.
pub const WHOLE_BUFFER_HELP: &str = "Open the editor; the whole buffer is the body";

/// `-b/--body`, `-F/--body-file`, `-e/--editor` — the three ways to supply prose.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct BodyOpts {
    /// Body text
    #[arg(short = 'b', long, value_name = "TEXT")]
    pub body: Option<String>,

    /// Read the body from a file; `-` reads stdin
    #[arg(short = 'F', long = "body-file", value_name = "FILE", conflicts_with = "body")]
    pub body_file: Option<String>,

    /// Open the editor (see `gea help environment`); the first line becomes the title and the
    /// rest the body
    #[arg(short = 'e', long, conflicts_with_all = ["body", "body_file"])]
    pub editor: bool,
}

impl BodyOpts {
    /// Whether any of the three was given.
    pub fn given(&self) -> bool {
        self.body.is_some() || self.body_file.is_some() || self.editor
    }

    /// Resolve to a title/body pair. `template` seeds an editor session.
    ///
    /// Only `--editor` can produce a title, and it always may: that is the documented contract of
    /// the flag, and it is why this returns a pair rather than just a body.
    pub fn resolve(&self, rt: &Runtime, template: &str) -> Result<TitleBody> {
        Ok(match self.text(rt, template, Ext::Markdown)? {
            Some(Text::Given(body)) => TitleBody { title: None, body: Some(body) },
            Some(Text::Edited(text)) => split_editor_text(&text),
            None => TitleBody::default(),
        })
    }

    /// The body alone, or `None` when no source was named: for a command whose title is not in
    /// the editor buffer (`wiki edit`, a comment, a review, a reply), which gets the buffer whole.
    /// [`BodyOpts::resolve`] would split its first line off as a title and lose it. `seed` starts the editor session, which is what makes
    /// `wiki edit -e` an edit rather than a retype; `ext` is the buffer's kind.
    pub fn read(&self, rt: &Runtime, seed: &str, ext: Ext) -> Result<Option<String>> {
        Ok(self.text(rt, seed, ext)?.map(|t| match t {
            Text::Given(text) | Text::Edited(text) => text,
        }))
    }

    fn text(&self, rt: &Runtime, seed: &str, ext: Ext) -> Result<Option<Text>> {
        let given = BodySource {
            text: self.body.as_deref(),
            file: self.body_file.as_deref(),
            names: BodyNames { text: "--body", file: "--body-file", what: "body" },
        };
        if let Some(text) = given.read(&mut crate::output::tty::stdin())? {
            return Ok(Some(Text::Given(text)));
        }
        if self.editor {
            return Ok(Some(Text::Edited(Interact::of(rt).edit(seed, ext)?)));
        }
        Ok(None)
    }
}

/// Where a body came from: the command line, or an editor session.
enum Text {
    Given(String),
    Edited(String),
}

/// How a pair of text flags is named in an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BodyNames {
    /// The inline flag, as the reader typed it: `-b/--body`.
    pub text: &'static str,
    /// The file flag: `-F/--body-file`.
    pub file: &'static str,
    /// What the two supply, for a sentence: `body`, `notes`.
    pub what: &'static str,
}

/// `-b/--body` and `-F/--body-file`, for an issue or a comment.
pub const BODY: BodyNames = BodyNames { text: "-b/--body", file: "-F/--body-file", what: "body" };

/// Both flags of `names` given at once.
fn both(names: BodyNames) -> gitea_core::Error {
    let BodyNames { text, file, what } = names;
    usage(format!("{text} and {file} both set the {what}; use one of them"))
}

/// Text given inline or in a file (`-` reads stdin), for the commands whose flags are not
/// [`BodyOpts`]' (`issue`'s own `-b`/`-F`, `release`'s `--notes`/`--notes-file`). The editor is
/// the caller's, because what it is seeded with differs per command.
#[derive(Debug, Clone, Copy)]
pub struct BodySource<'a> {
    pub text: Option<&'a str>,
    pub file: Option<&'a str>,
    pub names: BodyNames,
}

impl BodySource<'_> {
    /// Refuse both flags at once, as [`BodySource::read`] does, and a path that is not there or
    /// is a directory, without opening it: for a command that reads the text only once what it
    /// is for is checked. Anything else (standard input, a FIFO from `-F <(…)`, a socket, a
    /// device, a file whatever its mode) is left for the read, as opening a FIFO waits for a
    /// writer and takes what it gives.
    pub fn check(&self) -> Result<()> {
        let file = self.names.file;
        match (self.text, self.file) {
            (Some(_), Some(_)) => Err(both(self.names)),
            (None, Some(path)) if path != "-" => {
                let refused = |why: String| usage(format!("{file} {path}: {why}"));
                let meta = std::fs::metadata(path).map_err(|e| refused(e.to_string()))?;
                // Whether it reads is the read's to say: a FIFO, a socket or a device is left
                // to it, and so is a file only the mode bits seem to refuse.
                if meta.is_dir() {
                    return Err(refused("a directory, not a file".to_owned()));
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// The text, or `None` when neither flag was given. Both at once is a usage error: one of
    /// them would silently lose. The reader is a parameter so a test needs no real stdin.
    pub fn read(&self, stdin: &mut dyn Read) -> Result<Option<String>> {
        let file = self.names.file;
        match (self.text, self.file) {
            (Some(_), Some(_)) => Err(both(self.names)),
            (Some(t), None) => Ok(Some(t.to_owned())),
            (None, Some(path)) => read_flagged(file, path, stdin).map(Some),
            (None, None) => Ok(None),
        }
    }

    /// [`BodySource::read`] from the process's stdin.
    pub fn read_stdin(&self) -> Result<Option<String>> {
        self.read(&mut crate::output::tty::stdin())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: `-F` naming a FIFO (`-F <(make-notes)`) opened by the check before any
    /// request, which blocks until a writer comes, and then read nothing, the writer's text
    /// lost to the open. The check never opens the file.
    #[cfg(unix)]
    #[test]
    fn checking_a_notes_file_never_opens_it() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("notes");
        let made = std::process::Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(made.success());
        let path = fifo.to_str().unwrap().to_owned();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let names = BodyNames { text: "-n/--notes", file: "-F/--notes-file", what: "notes" };
            let _ = tx.send(BodySource { text: None, file: Some(&path), names }.check().is_ok());
        });
        let checked = rx.recv_timeout(std::time::Duration::from_secs(3));
        assert_eq!(checked, Ok(true), "the check opened the FIFO");
        // Bug this prevents: a file the check took for unreadable by its mode bits (which say
        // nothing of root, or of an ACL) refused, and a socket refused as not a file. Whether
        // it reads is the read's to say.
        let names = BodyNames { text: "-n/--notes", file: "-F/--notes-file", what: "notes" };
        let locked = dir.path().join("locked.md");
        std::fs::write(&locked, "notes").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        }
        let sock = dir.path().join("notes.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        for ok in [&locked, &sock] {
            let path = ok.to_str().unwrap();
            BodySource { text: None, file: Some(path), names }.check().expect(path);
        }
        // What cannot be read is still refused, without opening it.
        let names = BodyNames { text: "-n/--notes", file: "-F/--notes-file", what: "notes" };
        let dir_path = dir.path().to_str().unwrap();
        for bad in ["/nonexistent/notes.md", dir_path] {
            let e = BodySource { text: None, file: Some(bad), names }.check().expect_err(bad);
            assert!(e.to_string().starts_with(&format!("-F/--notes-file {bad}: ")), "{e}");
        }
    }

    /// Bug this prevents: treating the whole editor buffer as the title, or as the body. The
    /// convention is fixed — first line is the title — and it is silent when broken.
    #[test]
    fn the_editors_first_line_is_the_title() {
        let tb = split_editor_text("Add the thing\n\nBecause the thing\nwas missing.\n");
        assert_eq!(tb.title.as_deref(), Some("Add the thing"));
        assert_eq!(tb.body.as_deref(), Some("Because the thing\nwas missing."));

        let tb = split_editor_text("Fix the thing\n\nIt is broken.\n\nBadly.\n");
        assert_eq!(tb.clone().parts().0, "Fix the thing");
        assert_eq!(tb.parts().1, "It is broken.\n\nBadly.");
    }

    #[test]
    fn a_one_line_editor_buffer_is_a_title_with_no_body() {
        let tb = split_editor_text("Just a title");
        assert_eq!(tb.title.as_deref(), Some("Just a title"));
        assert_eq!(tb.body, None);
        assert_eq!(split_editor_text("Just a title\n").parts(), ("Just a title".into(), "".into()));
    }

    /// An abandoned editor session (saved empty) must not produce an issue titled "".
    #[test]
    fn an_empty_editor_buffer_yields_nothing() {
        assert_eq!(split_editor_text("   \n\n  \n"), TitleBody::default());
        assert_eq!(split_editor_text(""), TitleBody::default());
    }

    /// A UTF-8 BOM is what several Windows editors write. Left in place it becomes part of the
    /// title, invisibly. One of the two implementations this replaced did exactly that.
    #[test]
    fn a_byte_order_mark_is_not_part_of_the_title() {
        let tb = split_editor_text("\u{feff}Title\n\nbody");
        assert_eq!(tb.title.as_deref(), Some("Title"));
    }

    /// The other half of the same story: a CRLF file must not leave a carriage return on the
    /// end of every body line, which is what the struct-returning implementation did.
    #[test]
    fn a_crlf_buffer_does_not_carry_carriage_returns_into_the_body() {
        let tb = split_editor_text("Title\r\n\r\nfirst\r\nsecond\r\n");
        assert_eq!(tb.title.as_deref(), Some("Title"));
        assert_eq!(tb.body.as_deref(), Some("first\nsecond"));
    }

    #[test]
    fn a_body_file_of_dash_reads_stdin_and_two_sources_are_refused() {
        let piped = BodySource { text: None, file: Some("-"), names: BODY };
        let mut stdin: &[u8] = b"from a pipe";
        assert_eq!(piped.read(&mut stdin).unwrap().as_deref(), Some("from a pipe"));

        let both = BodySource { text: Some("x"), file: Some("y"), names: BODY };
        let e = both.read(&mut std::io::empty()).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert_eq!(
            e.to_string(),
            "-b/--body and -F/--body-file both set the body; use one of them"
        );

        let none = BodySource { text: None, file: None, names: BODY };
        assert_eq!(none.read(&mut std::io::empty()).unwrap(), None);
    }

    #[test]
    fn a_dash_reads_stdin_and_a_flag_names_itself_in_the_error() {
        let mut stdin: &[u8] = b"from a pipe";
        assert_eq!(read_flagged("-F/--body-file", "-", &mut stdin).unwrap(), "from a pipe");
        let e = read_flagged("-F/--body-file", "/nope/nothing", &mut std::io::empty()).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("-F/--body-file"), "{e}");

        let mut stdin: &[u8] = b"key material";
        assert_eq!(read_source(Path::new("-"), &mut stdin).unwrap(), "key material");
    }
}
