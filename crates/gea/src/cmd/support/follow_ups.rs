//! What a command did after its main write: the steps that follow it (put the new issue on a
//! board, record a dependency, attach a file, push a new repository), each done, failed or not
//! run.
//!
//! Once the issue (or pull request, comment, repository) exists, stopping at the first failed
//! step would leave the user to work out which of the rest happened. So every independent step
//! runs, each outcome is recorded, and [`FollowUps::finish`] turns any failure into one
//! [`ErrorKind::PartlyDone`] (the first failed step's exit code, 1 for a refusal): what was done,
//! what failed and why, and the commands that finish the job, covering only what is not done.
//!
//! A step that needs an earlier one ([`FollowUps::skip`]) is not a failure of its own: it is
//! named under the failure that kept it from running, and its command is joined to that
//! failure's retry with `&&`, so it runs only once the retry has succeeded.

use std::fmt::Display;

use gitea_core::error::render::{Carried, Command, command_with};
use gitea_core::error::{Error, ErrorKind, Result, StepFailure};
use gitea_core::types::{RepoRef, RepoSlug};

use crate::cmd::support::Identity;
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

/// The steps after a command's main write, as they went.
#[derive(Debug)]
pub struct FollowUps {
    /// The main write, said as done: `issue #12 was created`.
    what: String,
    done: Vec<String>,
    /// Each failed step, in order, with what it kept from running.
    failed: Vec<Failed>,
    /// Where and as whom a retry acts.
    carry: Carry,
}

/// Where and as whom a follow-up command acts: the repository it names when the command was
/// pointed at one ([`carried`]), and the `--login` and `--sudo` it was run with, since what a
/// retry does (an issue's author, a board, a dependency) is the caller's.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Carry {
    /// The repository a retry names, when the command was pointed at one with `-R` or `--host`.
    pub repo: Option<RepoRef>,
    identity: Identity,
}

impl Carry {
    /// Retries that name no repository, as the caller.
    pub fn identity(globals: &GlobalOpts) -> Self {
        Self { repo: None, identity: Identity::of(globals) }
    }

    /// `cmd` as the caller this carries: with its `--login` and `--sudo`.
    pub fn as_caller(&self, cmd: Command) -> Command {
        self.identity.on(cmd)
    }

    /// `gea {words}` with `operands`, on the repository and as the caller this carries.
    pub fn command(&self, words: &str, operands: &[&str]) -> Command {
        let repo = self.repo.as_ref();
        let host = repo.and_then(|r| r.host.as_deref());
        self.identity.on(command_with(words, operands, host, repo.map(|r| &r.slug)))
    }
}

/// A step that failed, and the steps that needed it and so did not run.
#[derive(Debug)]
struct Failed {
    what: String,
    why: StepFailure,
    /// The command that retries it; `None` for a step with nothing to retry by itself (a read
    /// the steps after it needed).
    retry: Option<Carried>,
    /// What did not run because this failed, and the command that runs each.
    blocked: Vec<(String, Carried)>,
}

impl Failed {
    /// Its reason, naming what it kept from running, and the commands that finish its part of
    /// the job: its retry with each blocked step joined by `&&` (they run only once it
    /// succeeded), or with nothing to retry, each blocked step's own command.
    fn settle(self) -> ((String, StepFailure), Vec<Carried>) {
        let Self { what, mut why, retry, blocked } = self;
        if !blocked.is_empty() {
            let names: Vec<&str> = blocked.iter().map(|(what, _)| what.as_str()).collect();
            why.reason = format!("{}; so this did not run: {}", why.reason, names.join(", "));
        }
        let runs = blocked.into_iter().map(|(_, run)| run);
        let retry = match retry {
            None => runs.collect(),
            Some(retry) if runs.len() == 0 => vec![retry],
            Some(retry) => {
                let chain: Vec<String> =
                    std::iter::once(retry).chain(runs).map(|run| run.to_string()).collect();
                vec![Carried::Other(chain.join(" && "))]
            }
        };
        ((what, why), retry)
    }
}

impl FollowUps {
    /// The steps after `what` (`issue #12 was created`), whose retries act as `carry` says (see
    /// [`carried`]).
    pub fn new(what: impl Into<String>, carry: Carry) -> Self {
        Self { what: what.into(), done: Vec::new(), failed: Vec::new(), carry }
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
        self.carry.command(&words.to_string(), operands)
    }

    /// Say the main write as `what` instead, for a command that knows it only once the steps
    /// have run (`2 of 3 files went up to #4`).
    pub fn retitle(&mut self, what: String) {
        self.what = what;
    }

    /// Whether every step so far succeeded.
    pub fn is_done(&self) -> bool {
        self.failed.is_empty()
    }

    /// Whether any step went through.
    pub fn did_any(&self) -> bool {
        !self.done.is_empty()
    }

    /// The repository a retry names, when it names one.
    pub fn repo(&self) -> Option<&RepoRef> {
        self.carry.repo.as_ref()
    }

    /// Record step `what` as failed with no command to retry it by itself: a read the steps
    /// after it needed, which are then [`FollowUps::skip`]ped with their own commands, or one
    /// that only showed the result. A write a dry run withheld is returned, as in
    /// [`FollowUps::record`].
    pub fn fail(&mut self, what: String, err: Error) -> Result<()> {
        if gitea_core::dry_run::withheld(&err) {
            return Err(err);
        }
        self.failed.push(Failed {
            what,
            why: StepFailure::from(&err),
            retry: None,
            blocked: vec![],
        });
        Ok(())
    }

    /// Record step `what`, retried by `retry`. A write a dry run withheld ends the command as
    /// usual, so it is returned; any other failure is recorded and the next step runs.
    /// `Ok(true)` when the step succeeded.
    pub fn record(
        &mut self,
        what: String,
        retry: impl Into<Carried>,
        result: Result<()>,
    ) -> Result<bool> {
        match result {
            Ok(()) => {
                self.done.push(what);
                Ok(true)
            }
            Err(e) if gitea_core::dry_run::withheld(&e) => Err(e),
            Err(e) => {
                let why = StepFailure::from(&e);
                self.failed.push(Failed { what, why, retry: Some(retry.into()), blocked: vec![] });
                Ok(false)
            }
        }
    }

    /// Step `what` was sent and answered as done, but the server did not do it, for `reason`.
    /// No command is offered to finish it: the same request would be ignored the same way.
    pub fn ignored(&mut self, what: String, reason: &str) {
        self.failed.push(Failed {
            what,
            why: StepFailure::from(reason),
            retry: None,
            blocked: Vec::new(),
        });
    }

    /// Step `what` did not run because the last recorded step failed; `run` runs it once that
    /// one is fixed. Counted under that failure, not as a failure of its own.
    pub fn skip(&mut self, what: String, run: impl Into<Carried>) {
        let run = run.into();
        match self.failed.last_mut() {
            Some(failed) => failed.blocked.push((what, run)),
            // Nothing failed, so nothing blocked it: a caller bug, reported as the step itself
            // not running rather than lost.
            None => self.failed.push(Failed {
                what,
                why: StepFailure::from("not run"),
                retry: Some(run),
                blocked: Vec::new(),
            }),
        }
    }

    /// `Ok` when every step ran; otherwise [`ErrorKind::PartlyDone`] listing them.
    pub fn finish(self) -> Result<()> {
        if self.is_done() {
            return Ok(());
        }
        let Self { what, done, failed: steps, .. } = self;
        let mut failed = Vec::with_capacity(steps.len());
        let mut retry = Vec::new();
        for step in steps {
            let (failure, runs) = step.settle();
            failed.push(failure);
            retry.extend(runs);
        }
        Err(Error::new(ErrorKind::PartlyDone { what, done, failed, retry }))
    }
}

/// Where and as whom a follow-up command acts: as the caller (`--login`, `--sudo`), on `slug` on
/// this host when the command line pointed at it (`-R`, `--host`) or named another repository
/// than the checkout's (a pull request's URL), so the command runs as printed from anywhere; on
/// no named repository when it is the checkout's, where the command will run again.
pub fn carried(rt: &Runtime, globals: &GlobalOpts, slug: &RepoSlug) -> Carry {
    let named = globals.repo.is_some() || globals.host.is_some();
    let elsewhere = rt.repo(globals).map_or(true, |here| here.slug != *slug);
    let repo = (named || elsewhere)
        .then(|| RepoRef { host: Some(rt.host().to_string()), slug: slug.clone() });
    Carry { repo, ..Carry::identity(globals) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: the first failed step hiding the rest, and a finish hint that repeats
    /// steps that worked. Every step runs; only the failed ones are retried; exit 1.
    #[test]
    fn every_step_runs_and_only_the_failed_ones_are_retried() {
        let mut steps = FollowUps::new("issue #5 was created", Carry::default());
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

    /// Bug this prevents: a retry printed without the `--login` and `--sudo` the command ran
    /// with, so pasted it acted as the default account: an issue edited, or put on a board, as
    /// someone else.
    #[test]
    fn a_retry_acts_as_the_caller() {
        let globals = GlobalOpts {
            login: Some("ops".into()),
            sudo: Some("bob smith".into()),
            ..GlobalOpts::default()
        };
        let steps = FollowUps::new("issue #5 was created", Carry::identity(&globals));
        assert_eq!(
            steps.gea("issue edit 5").to_string(),
            "gea issue edit 5 --login ops --sudo 'bob smith'"
        );
    }

    #[test]
    fn nothing_failed_is_success() {
        let mut steps = FollowUps::new("issue #5 was created", Carry::default());
        steps.record("x".into(), Command::new("y"), Ok(())).unwrap();
        steps.finish().unwrap();
    }

    /// Bug this prevents: a step that needs a failed one retried on its own, after the retry of
    /// the one it needs failed again, or counted as a failure of its own.
    #[test]
    fn a_step_that_needs_a_failed_one_is_named_as_not_run() {
        let mut steps = FollowUps::new("o/r was created", Carry::default());
        let failed = steps
            .record(
                "add remote origin in src".into(),
                Carried::Other("git -C src remote add origin u".into()),
                Err(gitea_core::error::usage("boom")),
            )
            .unwrap();
        assert!(!failed);
        steps.skip(
            "push src to origin".into(),
            Carried::Other("git -C src push -u origin HEAD".into()),
        );
        let e = steps.finish().unwrap_err();
        assert_eq!(e.to_string(), "o/r was created, but 1 step after it failed");
        let ErrorKind::PartlyDone { failed, retry, .. } = e.kind() else { panic!("{e:?}") };
        assert_eq!(failed.len(), 1, "a blocked step is not a failure of its own: {failed:?}");
        assert_eq!(failed[0].1.reason, "boom; so this did not run: push src to origin");
        assert_eq!(
            retry,
            &[Carried::Other(
                "git -C src remote add origin u && git -C src push -u origin HEAD".into()
            )],
            "the push runs only if the remote was added"
        );
        assert!(FollowUps::new("o/r was created", Carry::default()).finish().is_ok());
    }

    /// Bug this prevents: a failed read the later steps needed reported without saying which
    /// steps it kept from running. They are named under it, each retried by its own command,
    /// since the read has none to join them to.
    #[test]
    fn a_failed_read_names_the_steps_it_kept_from_running() {
        let mut steps = FollowUps::new("issue #5 was updated", Carry::default());
        steps.fail("read #5's dependencies".into(), gitea_core::error::usage("boom")).unwrap();
        steps.skip("block #6".into(), Command::new("issue edit 5 --add-blocks 6"));
        steps.skip("block #7".into(), Command::new("issue edit 5 --add-blocks 7"));
        let e = steps.finish().unwrap_err();
        let ErrorKind::PartlyDone { failed, retry, .. } = e.kind() else { panic!("{e:?}") };
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].1.reason, "boom; so this did not run: block #6, block #7");
        assert_eq!(
            retry.iter().map(ToString::to_string).collect::<Vec<_>>(),
            ["gea issue edit 5 --add-blocks 6", "gea issue edit 5 --add-blocks 7"]
        );
    }
}
