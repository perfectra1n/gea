//! The modes one invocation runs under, set once before the command starts.
//!
//! `--dry-run` and `--no-input` change what happens deep inside shared helpers — whether a
//! confirmation is asked, whether a prompt may appear, which transport a client is built on,
//! and what `exit` prints at the end. Threading [`GlobalOpts`] down to every one of those would
//! touch forty files and still leave a helper that forgot to ask. So `main` calls [`begin`] once
//! and the helpers ask this module.
//!
//! # Thread-local, on purpose
//!
//! Every command runs on the main thread: [`crate::runtime::block_on`] builds a current-thread
//! runtime, so the futures a command joins are polled where it started. A thread-local is
//! therefore exactly as global as the process for the binary, and it keeps parallel unit tests —
//! each on its own test thread — from seeing each other's dry runs.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gitea_core::dry_run::DryRunLog;

use crate::global::{GlobalOpts, ReportFormat};
use crate::output::Dest;

thread_local! {
    static CURRENT: RefCell<Session> = RefCell::new(Session::default());
}

#[derive(Debug, Clone, Default)]
struct Session {
    dry_run: Option<DryRun>,
    no_input: bool,
    /// `--cwd`: the directory git runs in, and the base a checkout path is relative to.
    work_dir: Option<PathBuf>,
    /// Whether `--output`'s file has been opened yet in this invocation. See [`claim_output`].
    output_opened: bool,
}

/// An active dry run: where its withheld writes go, and how they are reported.
#[derive(Debug, Clone)]
pub struct DryRun {
    log: Arc<DryRunLog>,
    report: Report,
    /// `--output`, which the report honours like any other output.
    dest: Dest,
}

/// How a dry run's report is written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Report {
    /// One `Dry run: would …` block per withheld write.
    Text,
    /// `{"dry_run":true,"requests":[…]}`, through `--jq` when one was given. Chosen by `--json`
    /// or `--jq`: a script that asked for JSON from the command gets JSON from its dry run.
    Json { jq: Option<String> },
}

impl DryRun {
    /// The log every transport and git wrapper in this invocation writes into.
    pub fn log(&self) -> Arc<DryRunLog> {
        Arc::clone(&self.log)
    }

    pub fn report(&self) -> &Report {
        &self.report
    }

    /// Where the report goes: `--output`'s file, or stdout.
    pub fn dest(&self) -> &Dest {
        &self.dest
    }
}

/// Install the modes `globals` asks for, replacing whatever this thread had before.
pub fn begin(globals: &GlobalOpts) {
    let dry_run = globals.dry_run.then(|| DryRun {
        log: DryRunLog::new(),
        report: match globals.report {
            ReportFormat::Json => Report::Json { jq: globals.jq.clone() },
            ReportFormat::Text => Report::Text,
        },
        dest: crate::output::dest_for(globals.output.as_deref()),
    });
    let work_dir = globals.cwd.as_ref().map(|d| d.path().to_path_buf());
    CURRENT.with(|s| {
        *s.borrow_mut() =
            Session { dry_run, no_input: globals.no_input, work_dir, output_opened: false }
    });
}

/// Record that `--output`'s file is being opened, answering whether it was opened before in
/// this invocation. The first opening truncates the file; a later one — a dry run's report
/// after the command's own output — appends, so neither overwrites the other.
pub fn claim_output() -> bool {
    CURRENT.with(|s| std::mem::replace(&mut s.borrow_mut().output_opened, true))
}

/// The active dry run, if this invocation is one.
pub fn dry_run() -> Option<DryRun> {
    CURRENT.with(|s| s.borrow().dry_run.clone())
}

/// A path naming a checkout, already resolved against `--cwd`.
///
/// Only [`checkout_path`] makes one, so a path cannot be resolved twice: a function that wants a
/// checkout's location takes this type, and a raw `Path` does not fit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPath(PathBuf);

impl ResolvedPath {
    pub fn as_path(&self) -> &Path {
        &self.0
    }

    pub fn into_path_buf(self) -> PathBuf {
        self.0
    }
}

/// Where a path naming a checkout — a clone's directory, a worktree, `--source` — really is.
///
/// git runs in `--cwd`, so a relative path it is given or hands back is relative to `--cwd`,
/// not to the shell. Every path that reaches [`crate::runtime::Runtime::git_in`] goes through
/// here, once. `None` is the work directory itself: `--cwd`, or `None` for the current directory.
pub fn checkout_path(path: Option<&Path>) -> Option<ResolvedPath> {
    let base = CURRENT.with(|s| s.borrow().work_dir.clone());
    let resolved = match (path, base) {
        (Some(p), Some(base)) if p.is_relative() => Some(base.join(p)),
        (Some(p), _) => Some(p.to_path_buf()),
        (None, base) => base,
    };
    resolved.map(ResolvedPath)
}

/// `--no-input` was given. Prefer `cmd::support::interact::prompting`, which also accounts for
/// a dry run, the environment, the configuration and the terminal.
pub fn no_input() -> bool {
    CURRENT.with(|s| s.borrow().no_input)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_is_truncated_once_then_appended_to() {
        begin(&GlobalOpts::default());
        assert!(!claim_output(), "the first opening truncates");
        assert!(claim_output(), "later ones append");
        begin(&GlobalOpts::default());
        assert!(!claim_output(), "a new invocation starts over");
    }

    #[test]
    fn begin_installs_and_replaces_the_modes() {
        begin(&GlobalOpts { dry_run: true, no_input: true, ..GlobalOpts::default() });
        let dr = dry_run().expect("a dry run");
        assert_eq!(dr.report(), &Report::Text);
        assert!(no_input());

        begin(&GlobalOpts {
            dry_run: true,
            jq: Some(".requests".into()),
            report: ReportFormat::Json,
            ..GlobalOpts::default()
        });
        assert_eq!(
            dry_run().map(|d| d.report().clone()),
            Some(Report::Json { jq: Some(".requests".into()) })
        );
        assert!(!no_input());

        begin(&GlobalOpts::default());
        assert!(dry_run().is_none());
    }

    /// Bug this prevents: `gea --cwd ../other repo clone o/r dir` cloning into `../other/dir`
    /// (git runs in --cwd) and then configuring `./dir`, which does not exist.
    #[test]
    fn a_checkout_path_is_relative_to_cwd() {
        let base = std::env::temp_dir();
        let cwd = base.to_string_lossy().parse().ok();
        begin(&GlobalOpts { cwd, ..GlobalOpts::default() });
        let at = |p: Option<&str>| checkout_path(p.map(Path::new)).map(ResolvedPath::into_path_buf);
        let base = std::fs::canonicalize(&base).unwrap();
        assert_eq!(at(Some("clone")), Some(base.join("clone")));
        assert_eq!(at(Some("/abs")), Some(PathBuf::from("/abs")));
        assert_eq!(at(None), Some(base.clone()));
        begin(&GlobalOpts::default());
        assert_eq!(at(Some("clone")), Some(PathBuf::from("clone")));
        assert_eq!(at(None), None);
    }
}
