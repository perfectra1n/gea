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
use std::sync::Arc;

use gitea_core::dry_run::DryRunLog;

use crate::global::GlobalOpts;

thread_local! {
    static CURRENT: RefCell<Session> = RefCell::new(Session::default());
}

#[derive(Debug, Clone, Default)]
struct Session {
    dry_run: Option<DryRun>,
    no_input: bool,
}

/// An active dry run: where its withheld writes go, and how they are reported.
#[derive(Debug, Clone)]
pub struct DryRun {
    log: Arc<DryRunLog>,
    report: Report,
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
}

/// Install the modes `globals` asks for, replacing whatever this thread had before.
pub fn begin(globals: &GlobalOpts) {
    let dry_run = globals.dry_run.then(|| DryRun {
        log: DryRunLog::new(),
        report: if globals.json.is_some() || globals.jq.is_some() {
            Report::Json { jq: globals.jq.clone() }
        } else {
            Report::Text
        },
    });
    CURRENT.with(|s| *s.borrow_mut() = Session { dry_run, no_input: globals.no_input });
}

/// The active dry run, if this invocation is one.
pub fn dry_run() -> Option<DryRun> {
    CURRENT.with(|s| s.borrow().dry_run.clone())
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
    fn begin_installs_and_replaces_the_modes() {
        begin(&GlobalOpts { dry_run: true, no_input: true, ..GlobalOpts::default() });
        let dr = dry_run().expect("a dry run");
        assert_eq!(dr.report(), &Report::Text);
        assert!(no_input());

        begin(&GlobalOpts { dry_run: true, jq: Some(".requests".into()), ..GlobalOpts::default() });
        assert_eq!(
            dry_run().map(|d| d.report().clone()),
            Some(Report::Json { jq: Some(".requests".into()) })
        );
        assert!(!no_input());

        begin(&GlobalOpts::default());
        assert!(dry_run().is_none());
    }
}
