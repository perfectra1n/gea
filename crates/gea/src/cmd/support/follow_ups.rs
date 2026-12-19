//! What a create did after its main write: the steps that follow it (put the new issue on a
//! board, record a dependency, attach a file), each done, failed or not run.
//!
//! Once the issue (or pull request, or comment) exists, stopping at the first failed step would
//! leave the user to work out which of the rest happened. So every independent step runs, each
//! outcome is recorded, and [`FollowUps::finish`] turns any failure into one
//! [`ErrorKind::PartlyDone`] (the first failed step's exit code, 1 for a refusal): what was done, what failed and why, and the commands that
//! finish the job, covering only what is not done. The same shape as `repo create`'s steps, so
//! the two can share one recorder.

use std::fmt::Display;

use gitea_core::error::render::{Carried, Command, command_with};
use gitea_core::error::{Error, ErrorKind, Result, StepFailure};
use gitea_core::types::{RepoRef, RepoSlug};

use crate::global::GlobalOpts;
use crate::runtime::Runtime;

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
    /// The repository a retry names, when the command was pointed at one with `-R` or `--host`.
    repo: Option<RepoRef>,
}

impl FollowUps {
    /// The steps after `what` (`issue #12 was created`), whose retries name `repo` (see
    /// [`carried`]).
    pub fn new(what: impl Into<String>, repo: Option<RepoRef>) -> Self {
        Self { what: what.into(), done: Vec::new(), failed: Vec::new(), retry: Vec::new(), repo }
    }

    /// `gea {command}`, reaching the repository the command acted on: with `--host <saved
    /// name> -R owner/name` when the command was pointed there, so the retry does not act on
    /// whatever repository the place it is pasted in has.
    pub fn gea(&self, words: impl Display) -> Command {
        self.gea_with(words, &[])
    }

    /// [`FollowUps::gea`] with operands: data the user named (a file, a name), quoted, and put
    /// behind `--` should one start with `-`.
    pub fn gea_with(&self, words: impl Display, operands: &[&str]) -> Command {
        let repo = self.repo.as_ref();
        let host = repo.and_then(|r| r.host.as_deref());
        command_with(&words.to_string(), operands, host, repo.map(|r| &r.slug))
    }

    /// Say the main write as `what` instead, for a command that knows it only once the steps
    /// have run (`2 of 3 files went up to #4`).
    pub fn retitle(&mut self, what: String) {
        self.what = what;
    }

    /// Whether every step so far succeeded.
    pub fn is_done(&self) -> bool {
        self.failed.is_empty() && self.retry.is_empty()
    }

    /// The repository a retry names, when it names one.
    pub fn repo(&self) -> Option<&RepoRef> {
        self.repo.as_ref()
    }

    /// Record step `what` as failed with no command to retry it by itself: a read the steps
    /// after it needed, which are then [`FollowUps::skip`]ped with their own commands, or one
    /// that only showed the result. A write a dry run withheld is returned, as in
    /// [`FollowUps::record`].
    pub fn fail(&mut self, what: String, err: Error) -> Result<()> {
        if gitea_core::dry_run::withheld(&err) {
            return Err(err);
        }
        self.failed.push((what, StepFailure::from(&err)));
        Ok(())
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
        if self.is_done() {
            return Ok(());
        }
        let Self { what, done, failed, retry, .. } = self;
        Err(Error::new(ErrorKind::PartlyDone { what, done, failed, retry }))
    }
}

/// The repository a follow-up command names: `slug` on this host when the command line pointed
/// at it (`-R`, `--host`) or named another repository than the checkout's (a pull request's URL),
/// so the command runs as printed from anywhere; `None` when the repository is the checkout's,
/// where the command will run again.
pub fn carried(rt: &Runtime, globals: &GlobalOpts, slug: &RepoSlug) -> Option<RepoRef> {
    let named = globals.repo.is_some() || globals.host.is_some();
    let elsewhere = rt.repo(globals).map_or(true, |here| here.slug != *slug);
    (named || elsewhere).then(|| RepoRef { host: Some(rt.host().to_string()), slug: slug.clone() })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: the first failed step hiding the rest, and a finish hint that repeats
    /// steps that worked. Every step runs; only the failed ones are retried; exit 1.
    #[test]
    fn every_step_runs_and_only_the_failed_ones_are_retried() {
        let mut steps = FollowUps::new("issue #5 was created", None);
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
        let mut steps = FollowUps::new("issue #5 was created", None);
        steps.record("x".into(), Command::new("y"), Ok(())).unwrap();
        steps.finish().unwrap();
    }
}
