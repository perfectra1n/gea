//! What a create did after its main write: the steps that follow it (put the new issue on a
//! board, record a dependency, attach a file), each done, failed or not run.
//!
//! Once the issue (or pull request, or comment) exists, stopping at the first failed step would
//! leave the user to work out which of the rest happened. So every independent step runs, each
//! outcome is recorded, and [`FollowUps::finish`] turns any failure into one
//! [`ErrorKind::PartlyDone`] (the first failed step's exit code, 1 for a refusal): what was done, what failed and why, and the commands that
//! finish the job, covering only what is not done. The same shape as `repo create`'s steps, so
//! the two can share one recorder.

use gitea_core::error::render::{Carried, Command};
use gitea_core::error::{Error, ErrorKind, Result, StepFailure};

/// The steps after a create's main write, as they went.
#[derive(Debug)]
pub struct FollowUps {
    /// The main write, said as done: `issue #12 was created`.
    what: String,
    done: Vec<String>,
    /// Each failed step and why: its one-line reason, request, hint and exit code.
    failed: Vec<(String, StepFailure)>,
    /// The commands that finish the job, in order: one per failed or unrun step.
    retry: Vec<Carried>,
}

impl FollowUps {
    /// The steps after `what` (`issue #12 was created`).
    pub fn new(what: impl Into<String>) -> Self {
        Self { what: what.into(), done: Vec::new(), failed: Vec::new(), retry: Vec::new() }
    }

    /// Record step `what`, retried by `retry`. A write a dry run withheld ends the command as
    /// usual, so it is returned; any other failure is recorded and the next step runs.
    /// `Ok(true)` when the step succeeded.
    pub fn record(&mut self, what: String, retry: Command, result: Result<()>) -> Result<bool> {
        match result {
            Ok(()) => {
                self.done.push(what);
                Ok(true)
            }
            Err(e) if gitea_core::dry_run::withheld(&e) => Err(e),
            Err(e) => {
                self.failed.push((what, StepFailure::from(&e)));
                self.retry.push(retry.into());
                Ok(false)
            }
        }
    }

    /// A step that did not run because one it needs failed; `run` runs it.
    pub fn skip(&mut self, run: Command) {
        self.retry.push(run.into());
    }

    /// `Ok` when every step ran; otherwise [`ErrorKind::PartlyDone`] listing them.
    pub fn finish(self) -> Result<()> {
        if self.failed.is_empty() && self.retry.is_empty() {
            return Ok(());
        }
        let Self { what, done, failed, retry } = self;
        Err(Error::new(ErrorKind::PartlyDone { what, done, failed, retry }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: the first failed step hiding the rest, and a finish hint that repeats
    /// steps that worked. Every step runs; only the failed ones are retried; exit 1.
    #[test]
    fn every_step_runs_and_only_the_failed_ones_are_retried() {
        let mut steps = FollowUps::new("issue #5 was created");
        let failed = || Err(gitea_core::error::usage("no such board"));
        let edit = || Command::new("issue edit 5");
        assert!(
            !steps.record("put it on A".into(), edit().flag("--add-project A"), failed()).unwrap()
        );
        assert!(
            steps.record("put it on B".into(), edit().flag("--add-project B"), Ok(())).unwrap()
        );
        let e = steps.finish().unwrap_err();
        assert_eq!(e.exit_code(), 1);
        let ErrorKind::PartlyDone { done, failed, retry, .. } = e.kind() else {
            panic!("expected PartlyDone, got {:?}", e.kind())
        };
        assert_eq!(done, &["put it on B"]);
        assert_eq!(failed.len(), 1);
        assert_eq!(retry, &[Carried::Gea(edit().flag("--add-project A"))]);
    }

    #[test]
    fn nothing_failed_is_success() {
        let mut steps = FollowUps::new("issue #5 was created");
        steps.record("x".into(), Command::new("y"), Ok(())).unwrap();
        steps.finish().unwrap();
    }
}
