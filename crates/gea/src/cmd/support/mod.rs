//! The plumbing every layer-3 group shares: field tables, the `--json`/`--jq`/`--template`
//! triad, pagination caps, prompting, and the stderr note.
//!
//! # Why this module exists
//!
//! It did not, for a while, and the reason is worth recording because it shaped six other
//! files. `cmd/mod.rs` was frozen while several groups were built out in parallel: a module can
//! only be declared from a file that already exists, so no wave could add a neutral
//! `cmd/support.rs` without colliding with the others. Each wave grew a private copy instead —
//! `cmd/admin/support.rs`, `cmd/run/emit.rs`, `cmd/repo/shared.rs`, `cmd/auth/common.rs`,
//! `cmd/issue/shared.rs` and `cmd/times/porcelain.rs` — and one of them was then reached
//! *across* into, so eleven command groups imported `crate::cmd::admin::support` for
//! general-purpose output plumbing: a dependency graph claiming repository topics depend on
//! instance administration.
//!
//! The copies had already begun to disagree. Six adapters from the generated field tables
//! described the same `Vec<String>` field three different ways; two `split_editor_text`s each
//! mishandled a different half of what a Windows editor writes; two `label_ids` disagreed about
//! whether an organization's labels count.
//!
//! Everything genuinely common now lives here. What stayed behind stayed deliberately: a
//! helper that needs a `PullRequest`, an `Issue` or a `Label` is domain code, and moving it here
//! would relocate the coupling rather than remove it.
//!
//! # The rules it encodes
//!
//! 1. **`--json` field discovery answers before any HTTP request.** Bare `--json` prints the
//!    field list to stdout and exits 0 (`docs/output.md`, divergence 2), and it must work with
//!    no token, no network, and no configured host. Every entry point that resolves `--json`
//!    ([`emit::Emit::prepare`] and [`machine::Triad`]'s callers) is called
//!    *before* the runtime is built.
//! 2. **A command never decides its own presentation.** The machine-versus-human fork lives in
//!    one of the facades here, so a group cannot accidentally print a table into a pipe or a
//!    banner into `head -1`.
//! 3. **Progress and advice go to stderr, and only for a terminal.** [`note`].
//! 4. **Prompting needs stdin *and* stdout to be real terminals**, per
//!    `docs/porcelain-conventions.md`. [`interact`].
//!
//! # One facade
//!
//! [`emit::Emit`] is the output facade: [`emit::Emit::prepare`] answers `--json` against a
//! [`emit::FieldTable`] before the runtime exists, and the bound `Emit` decides between the
//! machine document and the human view, writing to `--output` or stdout (or, in a test, a
//! buffer).

use std::io::Write;

use gitea_core::error::render::Command;
use gitea_core::error::{Error, ErrorKind, Resource};
use gitea_core::types::RepoSlug;

use crate::output::Term;

pub mod download;
pub mod editor;
pub mod emit;
pub mod fields;
pub mod follow_ups;
pub mod fs;
pub mod glob;
pub mod interact;
pub mod machine;
pub mod page;
pub mod poll;
pub mod render;
pub mod resolve;
pub mod select;
pub mod set_edit;
pub mod size;
pub mod targets;
#[cfg(test)]
pub mod testing;
pub mod transfer;
pub mod tree_moves;
pub mod value_file;
pub mod web;

pub use editor::{
    BodyOpts, TitleBody, WHOLE_BUFFER_HELP, editor_seed, read_flagged, read_source,
    split_editor_text,
};
pub use emit::{Emit, FieldTable, Prepared, Shown, Sink};
pub use interact::{Action, Ext, Interact, can_prompt, confirm, may_prompt, open_url};
pub use page::{
    DEFAULT_LIMIT, Fetched, PAGE_SIZE, Scan, Scanned, Walked, Window, banner, envelope, fetch,
    pages, pages_where, plural_s, scan, total_if_truncated, truncation_banner,
};
pub use poll::{Interval, Outage, Resume, Tick, Ticker, Timeout};
pub use set_edit::{Compare, SetEdit};
pub use tree_moves::{
    Forwarded, HELD_ELSEWHERE, KEPT, RemoteCommit, fast_forward_to, fetch_ref_commit,
    fetch_remote_tip, git_hint, git_said, in_the_way, kept_refs_note, name_commits,
    refuse_conflicts_left, refuse_mid_operation, reset_checked_out, set_aside, unpushed,
};
pub use value_file::{FileArg, Shape};
pub use web::WebUrl;

/// A usage error: exit 2, and the message is the whole content.
pub use gitea_core::error::usage;

/// All of `stdin`, as text, for a flag whose value was `-`.
///
/// `flag` is what asked for it, as typed (`--body-file -`), so a failure names the flag; empty
/// when nothing on the command line did. The reader is a parameter so a test needs no real
/// stdin.
pub fn read_stdin(flag: &str, stdin: &mut dyn std::io::Read) -> gitea_core::error::Result<String> {
    let mut buf = String::new();
    stdin.read_to_string(&mut buf).map_err(|e| stdin_failed(flag, &e))?;
    Ok(buf)
}

/// [`read_stdin`], as bytes, for a value that need not be text.
pub fn read_stdin_bytes(
    flag: &str,
    stdin: &mut dyn std::io::Read,
) -> gitea_core::error::Result<Vec<u8>> {
    let mut buf = Vec::new();
    stdin.read_to_end(&mut buf).map_err(|e| stdin_failed(flag, &e))?;
    Ok(buf)
}

fn stdin_failed(flag: &str, e: &std::io::Error) -> Error {
    if flag.is_empty() {
        usage(format!("could not read stdin: {e}"))
    } else {
        usage(format!("{flag}: could not read stdin: {e}"))
    }
}

/// A local "there is no such thing here" that reads like the server's own 404.
pub fn not_found(kind: Resource, id: impl std::fmt::Display, slug: &RepoSlug) -> Error {
    Error::new(ErrorKind::ResourceNotFound {
        kind,
        id: id.to_string(),
        slug: Some(slug.clone()),
        org: None,
        // Discovered locally: there was no server reply to quote.
        server_message: None,
    })
}

/// Record a write a dry run would make but cannot send even to be withheld, because a value it
/// needs (the id of a release or asset an earlier withheld write would have made) does not
/// exist: `path` (under the API root) names the missing part in angle brackets. Nothing outside
/// a dry run.
pub fn preview_write(
    api: &gitea_client::Api,
    method: gitea_core::http::Method,
    path: &str,
    body: gitea_core::dry_run::WithheldBody,
) {
    use gitea_core::dry_run::{Withheld, WithheldRequest};
    if let Some(dry_run) = crate::session::dry_run() {
        let url = format!("{}{path}", api.client().api_base());
        let _ = dry_run.log().withhold(Withheld::Request(WithheldRequest { method, url, body }));
    }
}

/// Build the runtime once, give `emit` its terminal, and run `verb` with both.
///
/// A group's `run` calls it after [`Emit::prepare`] and after any check of the command line that
/// needs no runtime, so a bare `--json` needs no host and a contradiction in the flags is refused
/// without a credential lookup. What a check produced travels into `verb` by capture.
pub fn in_runtime(
    globals: &crate::global::GlobalOpts,
    emit: Emit,
    verb: impl AsyncFnOnce(&crate::runtime::Runtime, &mut Emit) -> gitea_core::Result<()>,
) -> gitea_core::Result<()> {
    crate::runtime::block_on(async move {
        let rt = crate::runtime::Runtime::new(globals)?;
        let mut emit = emit.bind(rt.term());
        verb(&rt, &mut emit).await
    })
}

/// [`in_runtime`] for a command that decides itself what may go to a guessed host
/// ([`crate::runtime::Runtime::deciding_for_itself`]): `repo set-default`, the way out of the
/// refusal, which pins the host the command names and refuses one only guessed.
pub fn in_runtime_deciding_for_itself(
    globals: &crate::global::GlobalOpts,
    emit: Emit,
    verb: impl AsyncFnOnce(&crate::runtime::Runtime, &mut Emit) -> gitea_core::Result<()>,
) -> gitea_core::Result<()> {
    crate::runtime::block_on(async move {
        let rt = crate::runtime::Runtime::deciding_for_itself(globals)?;
        let mut emit = emit.bind(rt.term());
        verb(&rt, &mut emit).await
    })
}

/// The typed API surface over the runtime's client.
///
/// `Api` owns a `Client`, and `Client` is one `Arc`, so this is a refcount bump rather than a
/// second connection pool.
pub fn api(rt: &crate::runtime::Runtime) -> gitea_client::Api {
    gitea_client::Api::new(rt.client().clone())
}

/// The client to send `req` with: the runtime's, or [`Client::once`]'s when repeating `req` after
/// an answer that was lost could change something else.
///
/// That is `DELETE /repos/{owner}/{repo}/milestones/{id}`, whose `{id}` Gitea reads as a title
/// when no milestone has that id: milestone 7 deleted with its answer lost, the retry deletes
/// the milestone titled `7`. It is the one route of Gitea's that falls back from an id to a
/// name (`getMilestoneByIDOrName`); its `GET` and `PATCH` do too, but a read is safe to repeat
/// and a `PATCH` is never repeated. For `gea raw` and `gea api`, where the path is typed.
///
/// [`Client::once`]: gitea_core::http::Client::once
pub fn client_for(
    client: &gitea_core::http::Client,
    req: &gitea_core::http::Request,
) -> gitea_core::http::Client {
    if sent_once(req) { client.once() } else { client.clone() }
}

/// Whether `req` is a `DELETE` of one milestone: see [`client_for`].
fn sent_once(req: &gitea_core::http::Request) -> bool {
    let path = req.path.split(['?', '#']).next().unwrap_or_default();
    let words: Vec<&str> = path.trim_matches('/').split('/').collect();
    req.method == gitea_core::http::Method::DELETE
        && matches!(words.as_slice(), ["repos", _, _, "milestones", id] if !id.is_empty())
}

/// A typed model as a `serde_json::Value`, for the machine path.
///
/// Infallible in practice — every generated model is a plain struct of JSON-representable
/// fields — but a `Decode` error is a far better report than an `unwrap` if that ever changes.
pub fn to_value<T: serde::Serialize + ?Sized>(
    value: &T,
) -> gitea_core::error::Result<serde_json::Value> {
    serde_json::to_value(value).map_err(|e| {
        Error::new(ErrorKind::Decode {
            pointer: "/".to_owned(),
            expected: format!("a JSON-representable model: {e}"),
            body_excerpt: String::new(),
        })
    })
}

/// Refuse a flag that `-w/--web` cannot carry to the page it opens. `page` names the page and
/// `carried` what it does take (`the new-issue form with --title and -b only`). Refused rather
/// than dropped: a page that silently ignored `-l bug` would read as the answer.
pub fn refuse_uncarried(page: &str, given: &[(&str, bool)]) -> gitea_core::error::Result<()> {
    match given.iter().find(|(_, given)| *given) {
        Some((flag, _)) => Err(usage(format!(
            "-w/--web opens {page}; it cannot carry {flag}, so drop one of them"
        ))),
        None => Ok(()),
    }
}

/// The error for a value that is required, missing, and cannot be asked for.
///
/// Naming the flag is the whole content of the message: "title is required" sends the reader to
/// the manual, "pass --title" does not.
pub fn missing(flag: &str, what: &str) -> Error {
    usage(format!("{what} is required; pass {flag} when prompting is unavailable"))
}

/// The "nothing matched" note. **Emptiness is exit 0**, so this is a note and not an error.
pub fn empty_note(term: &Term, what: &str) {
    note(term, &format!("no {what} matched"));
}

/// A progress or status line. **stderr**, and only when the output terminal is real.
///
/// stdout is the machine channel: `gea topic add rust --json topics | jq` must not receive
/// prose. The TTY check is because a note in a log file nobody reads is just noise.
///
/// `writeln!` with the result discarded rather than `eprintln!`: `eprintln!` *panics* when the
/// write fails, so `gea issue list 2>&1 | head -1` would abort the process on `EPIPE` instead
/// of printing a table. A note is advisory; failing to deliver it is not worth a crash.
///
/// [Made inert](crate::output::table::inert), as a human view is: a note often names something
/// the server sent.
pub fn note(term: &Term, message: &str) {
    if term.tty {
        let _ = writeln!(crate::output::stderr(), "{}", crate::output::table::inert(message));
    }
}

/// A line for the person at the terminal that stderr reaches, whatever stdout is: **stderr,
/// when it is a terminal.** For what a credential printer says beside the credential, which is
/// on stdout and often captured (`TOKEN=$(gea user token create ci)`): gating it on stdout, as
/// [`note`] does, would hide it in exactly that case.
///
/// [Made inert](crate::output::table::inert), as a note is.
pub fn aside(message: &str) {
    #[cfg(test)]
    if testing::aside(message) {
        return;
    }
    if crate::output::tty::stream_is_terminal(crate::output::Stream::Stderr) {
        let _ = writeln!(crate::output::stderr(), "{}", crate::output::table::inert(message));
    }
}

/// Something the caller needs even when nobody is watching. **stderr, always.**
///
/// The difference from [`note`] is who the message is for. A note is advisory — a hint a human
/// might like and a script has no use for — so gating it on a TTY keeps logs free of noise, and
/// that reasoning is right for what `note` carries.
///
/// It is wrong for a message reporting that the command did *not* fully do what its output
/// implies, which is exactly what a script cannot infer and most needs. The case this was added
/// for: an AGit push is accepted, the pull request exists, and reading it back fails. Exit 0 with
/// an empty stdout is then indistinguishable from success to `URL=$(gea pr create --agit …)`,
/// and gating the only explanation on a TTY makes it a silent failure in precisely the situation
/// where it matters.
///
/// Same discarded `writeln!` as `note`, for the same reason: `eprintln!` panics on `EPIPE`; and
/// made inert as a note is.
pub fn warn(message: &str) {
    #[cfg(test)]
    if testing::warned(message) {
        return;
    }
    let _ = writeln!(crate::output::stderr(), "{}", crate::output::table::inert(message));
}

/// How a `gea` command printed in a hint or a retry reaches the instance and the identity this
/// one ran as: a [`Command`] from the shared builder with `--host`, then `--login` and `--sudo`
/// as typed, each added with [`Command::flag_value`] so a value is quoted (and joined with `=`
/// when it starts with `-`).
///
/// The caller adds the rest in parts: data the user or the server named as
/// [`Command::operand`] or [`Command::flag_value`], constant flags with [`Command::flag`]. So a
/// value is never pasted into the command's words, and an operand starting with `-` is put
/// behind `--`, where it is not read as a flag.
///
/// `--host` is the instance as `hosts.toml` saves it once the command has picked one
/// ([`crate::session::instance`]); before that, the host typed with `--host`, or named only by
/// `-R HOST/OWNER/NAME` (the retry need not repeat `-R`).
#[derive(Debug, Clone, Copy)]
pub struct Reach<'a> {
    globals: &'a crate::global::GlobalOpts,
}

impl<'a> Reach<'a> {
    /// The reach of a command run with `globals`.
    pub fn of(globals: &'a crate::global::GlobalOpts) -> Self {
        Self { globals }
    }

    /// `gea <words>` reaching the same instance as the same user. `words` are the verb, pasted
    /// as given; data goes in through the returned [`Command`].
    pub fn command(&self, words: &str) -> Command {
        self.build(words, Who::Caller)
    }

    /// [`Reach::command`] in the repository typed with `-R` too: what a refusal made before the
    /// runtime exists names, when nothing but the flags typed says where the command acts.
    /// Pasted where this command ran, it reaches the same instance and repository.
    pub fn typed(&self, words: &str) -> Command {
        let cmd = self.command(words);
        match &self.globals.repo {
            Some(repo) => cmd.with_repo(&repo.slug),
            None => cmd,
        }
    }

    /// `gea <words>` for someone else to run: the same instance, but none of this command's
    /// identity flags, since `--login` names one of the caller's saved accounts and `--sudo`
    /// would act as whoever the caller named, not as the one asked to run it.
    pub fn for_another(&self, words: &str) -> Command {
        self.build(words, Who::Another)
    }

    /// `gea <words>` as the caller, for a command that refuses `--sudo` (a package registry
    /// write acts as the token's own user): `--host` and `--login`, no `--sudo`.
    pub fn without_sudo(&self, words: &str) -> Command {
        self.build(words, Who::TokenOwner)
    }

    fn build(&self, words: &str, who: Who) -> Command {
        let g = self.globals;
        let host = crate::session::instance()
            .or_else(|| g.host.clone().or_else(|| g.repo.as_ref()?.host.clone()));
        let cmd = Command::new(words);
        let cmd = match &host {
            Some(h) => cmd.with_host(h),
            None => cmd,
        };
        let identity = Identity::of(g);
        let identity = match who {
            Who::Caller => identity,
            Who::TokenOwner => Identity { sudo: None, ..identity },
            Who::Another => Identity::default(),
        };
        identity.on(cmd)
    }
}

/// Who a printed command acts as: the `--login` and `--sudo` this one was run with. Whatever is
/// per user (a stopwatch, tracked time, notifications, keys, the author of an issue) means
/// someone else's without them. [`Reach`] adds it; so does a retry that names its own repository
/// ([`follow_ups::Carry`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Identity {
    login: Option<String>,
    sudo: Option<String>,
}

impl Identity {
    /// The identity flags of a command run with `globals`.
    pub fn of(globals: &crate::global::GlobalOpts) -> Self {
        Self { login: globals.login.clone(), sudo: globals.sudo.clone() }
    }

    /// `cmd` with `--login` and `--sudo` as typed, each value quoted as a value.
    pub fn on(&self, cmd: Command) -> Command {
        [("--login", &self.login), ("--sudo", &self.sudo)].into_iter().fold(
            cmd,
            |cmd, (flag, value)| match value {
                Some(v) => cmd.flag_value(flag, v),
                None => cmd,
            },
        )
    }
}

/// Who a printed command is for: the one who ran this command, or someone the hint asks.
#[derive(Debug, Clone, Copy)]
enum Who {
    Caller,
    /// The caller, as the token's own user rather than whoever `--sudo` named.
    TokenOwner,
    Another,
}

#[cfg(test)]
mod tests {

    /// Bug this prevents: `gea raw issue delete-milestone --id 7` or `gea api -X DELETE
    /// repos/o/r/milestones/7` retried after a lost answer, deleting the milestone titled `7`.
    #[test]
    fn a_milestone_delete_alone_is_sent_once() {
        use gitea_core::http::Request;
        assert!(super::sent_once(&Request::delete("/repos/o/r/milestones/7")));
        assert!(super::sent_once(&Request::delete("repos/o/r/milestones/v1.0?x=1")));
        assert!(!super::sent_once(&Request::get("/repos/o/r/milestones/7")));
        assert!(!super::sent_once(&Request::delete("/repos/o/r/labels/7")));
        assert!(!super::sent_once(&Request::delete("/repos/o/r/milestones")));
        assert!(!super::sent_once(&Request::delete("/repos/o/r/issues/1/milestones/7")));
    }

    /// A retry carries the instance and identity flags as typed, quoted, and nothing else.
    #[test]
    fn a_reached_command_carries_host_login_and_sudo() {
        let mut g = crate::global::GlobalOpts::default();
        assert_eq!(Reach::of(&g).command("org list").to_string(), "gea org list");
        g.host = Some("staging.example".to_owned());
        g.login = Some("ops".to_owned());
        g.sudo = Some("bob smith".to_owned());
        assert_eq!(
            Reach::of(&g).command("org view").operand("acme").to_string(),
            "gea org view acme --host staging.example --login ops --sudo 'bob smith'"
        );
        // A command for someone else to run keeps the instance and none of the identity.
        assert_eq!(
            Reach::of(&g).for_another("org list").to_string(),
            "gea org list --host staging.example"
        );
        // A command that refuses --sudo keeps the account and drops whoever --sudo named.
        assert_eq!(
            Reach::of(&g).without_sudo("package upload").to_string(),
            "gea package upload --host staging.example --login ops"
        );

        // A host named only by -R is carried as --host.
        let g = crate::global::GlobalOpts {
            repo: Some(gitea_core::types::RepoRef {
                host: Some("git.b.example".to_owned()),
                slug: "acme/thing".parse().unwrap(),
            }),
            ..Default::default()
        };
        assert_eq!(
            Reach::of(&g).command("org list").to_string(),
            "gea org list --host git.b.example"
        );
    }

    /// Bug this prevents: an identity value or an operand starting with `-` read as a flag when
    /// the printed command is pasted.
    #[test]
    fn a_reached_command_keeps_dashed_values_values() {
        let g = crate::global::GlobalOpts { login: Some("-ops".to_owned()), ..Default::default() };
        assert_eq!(
            Reach::of(&g).command("org view").operand("-acme").to_string(),
            "gea org view --login=-ops -- -acme"
        );
    }

    use super::*;

    #[test]
    fn stdin_is_read_whole_as_text_or_bytes() {
        assert_eq!(read_stdin("--body-file -", &mut &b"a\nb\n"[..]).unwrap(), "a\nb\n");
        assert_eq!(read_stdin_bytes("", &mut &[0xff, 0x00][..]).unwrap(), vec![0xff, 0x00]);
    }

    /// The flag that asked for stdin is what the reader needs to find the mistake.
    #[test]
    fn a_failed_read_names_the_flag_and_is_a_usage_error() {
        let e = read_stdin("--input -", &mut &[0xff, 0xfe][..]).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        let ErrorKind::Usage(m) = e.kind() else { panic!("{:?}", e.kind()) };
        assert!(m.starts_with("--input -: could not read stdin: "), "{m}");

        let e = read_stdin("", &mut &[0xff][..]).unwrap_err();
        let ErrorKind::Usage(m) = e.kind() else { panic!("{:?}", e.kind()) };
        assert!(m.starts_with("could not read stdin: "), "{m}");
    }
}
