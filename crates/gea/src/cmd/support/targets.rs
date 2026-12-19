//! Acting on several targets with one command: `close`, `reopen` and `delete` across the groups.
//!
//! The contract, in the order a command meets it:
//!
//! 1. **Check every target before changing any** ([`Plan::resolve`]). A typo in the third of
//!    three issue numbers must not leave the first two closed and the user working out which.
//!    When any check fails, nothing is written and every failed check is reported together.
//! 2. **Confirm once** ([`Plan::confirm`]), naming each target, rather than asking three times.
//! 3. **Act on each in order** ([`Plan::run`]). A failure is reported on stderr as it happens and
//!    the rest still run, because they were all checked and each is independent. A write that a
//!    dry run withheld counts as done: it is what the preview asked for. A verb that answers
//!    with a document uses [`Plan::run_emitting`], which prints one array for several targets.
//! 4. **Fail if any failed**: [`ErrorKind::TargetsFailed`], exit 1, listing each failure.
//!
//! With exactly one target every step is what the command did before it took several: the
//! confirmation is the same fragment, the output is the same, and a failure is that target's own
//! error, so `gea issue delete 9` on a missing issue still exits 5 and still names issue 9.

use std::fmt::Display;

use gitea_core::error::{Error, ErrorKind, Result};
use serde::Serialize;

use super::emit::Emit;
use super::interact::{self, Action};
use crate::args::YesArg;

/// Targets that have all been checked, waiting to be confirmed and acted on.
#[derive(Debug)]
pub struct Plan<T> {
    targets: Vec<Target<T>>,
}

/// One checked target, with the name the user gave it, for the failure report.
#[derive(Debug)]
struct Target<T> {
    label: String,
    value: T,
}

impl<T> Plan<T> {
    /// Check every raw target with `resolve`, before anything is written.
    ///
    /// All of them are checked even after one fails, so the error lists every bad target at
    /// once. With one target its own error is returned unchanged; with several, the failures
    /// become [`ErrorKind::TargetsFailed`], each named by the raw target's `Display`.
    ///
    /// Two raw targets that resolve to one thing (`key` gives what a resolved target *is*: an
    /// id, not the text typed) are acted on once, in first-seen order, with a note on stderr.
    /// Acting twice would fail the second time on what the first already did.
    pub async fn resolve<R: Display, K: PartialEq>(
        raw: &[R],
        resolve: impl AsyncFnMut(&R) -> Result<T>,
        key: impl Fn(&T) -> K,
    ) -> Result<Self> {
        Self::resolve_reporting(raw, resolve, key, &mut |line| super::warn(line)).await
    }

    /// [`Plan::resolve`], with the note about a merged duplicate sent to `report`.
    async fn resolve_reporting<R: Display, K: PartialEq>(
        raw: &[R],
        mut resolve: impl AsyncFnMut(&R) -> Result<T>,
        key: impl Fn(&T) -> K,
        report: &mut dyn FnMut(&str),
    ) -> Result<Self> {
        let total = raw.len();
        let mut targets: Vec<Target<T>> = Vec::with_capacity(total);
        let mut failed = Vec::new();
        for r in raw {
            match resolve(r).await {
                Ok(value) => {
                    let label = r.to_string();
                    let id = key(&value);
                    match targets.iter().find(|t| key(&t.value) == id) {
                        Some(first) => report(&format!(
                            "`{}` and `{label}` name the same target; acting on it once",
                            first.label
                        )),
                        None => targets.push(Target { label, value }),
                    }
                }
                Err(e) if total == 1 => return Err(e),
                Err(e) => failed.push((r.to_string(), e.to_string())),
            }
        }
        if failed.is_empty() {
            Ok(Self { targets })
        } else {
            Err(Error::new(ErrorKind::TargetsFailed { failed, total }))
        }
    }

    /// The one confirmation for every target: `describe` gives each one's fragment
    /// (`"delete webhook 4"`), exactly as the command worded it for a single target.
    ///
    /// `--yes`, a dry run and the no-prompt refusal behave as [`interact::confirm`] says.
    pub fn confirm(&self, yes: YesArg, describe: impl Fn(&T) -> String) -> Result<()> {
        match self.targets.as_slice() {
            [] => Ok(()),
            [one] => interact::confirm(yes, Action::Fragment(&describe(&one.value))),
            several => {
                let each: Vec<String> = several.iter().map(|t| describe(&t.value)).collect();
                interact::confirm(yes, Action::Several(&each))
            }
        }
    }

    /// Act on each target in order; `act` makes the change and prints what the command prints
    /// for it.
    ///
    /// One closure rather than an act and a report, because both need the command's context
    /// (its client to act, its output to report) and two closures cannot hold it at once.
    pub async fn run(self, act: impl AsyncFnMut(T) -> Result<()>) -> Result<()> {
        self.run_reporting(&mut |line| super::warn(line), act).await
    }

    /// [`Plan::run`] for a verb whose result is a document: `act` makes the change and returns
    /// what it produced, and this prints it.
    ///
    /// For a person, `human`'s text for each target as that target finishes. Under machine
    /// output, one target's result is the bare document it always was, and several targets'
    /// results are **one array** of the ones that succeeded, written after the loop and before
    /// any [`ErrorKind::TargetsFailed`] is returned: three documents in a row is not JSON a
    /// filter can read, and a failure halfway must not lose the successes before it.
    pub async fn run_emitting<R: Serialize>(
        self,
        emit: &mut Emit,
        act: impl AsyncFnMut(T) -> Result<R>,
        human: impl Fn(&R) -> String,
    ) -> Result<()> {
        self.emitting(&mut |line| super::warn(line), emit, act, human).await
    }

    /// [`Plan::run_emitting`], with the failure lines sent to `report`.
    async fn emitting<R: Serialize>(
        self,
        report: &mut dyn FnMut(&str),
        emit: &mut Emit,
        mut act: impl AsyncFnMut(T) -> Result<R>,
        human: impl Fn(&R) -> String,
    ) -> Result<()> {
        let gathered = emit.machine() && self.targets.len() > 1;
        let mut done = Vec::new();
        let mut withheld = 0usize;
        let result = self
            .run_reporting(report, async |target| {
                let r = act(target).await.inspect_err(|e| {
                    if gitea_core::dry_run::withheld(e) {
                        withheld += 1;
                    }
                })?;
                if gathered {
                    done.push(r);
                    Ok(())
                } else {
                    emit.one_text(&r, |_| human(&r))
                }
            })
            .await;
        // No result to give: a dry run withheld a write (the preview report is the answer; an
        // array of only the targets that needed none would read as if they were all that
        // matched), or every target failed (the error is; an empty array would read as "nothing
        // matched").
        if !gathered || withheld > 0 || (done.is_empty() && result.is_err()) {
            return result;
        }
        match (emit.json(&done), result) {
            (Ok(()), result) => result,
            (Err(write), Ok(())) => Err(write),
            // The targets that failed are the answer that matters: say what else went wrong,
            // and return them rather than the write error that would hide them.
            (Err(write), Err(failed)) => {
                report(&format!("the results could not be written either: {write}"));
                Err(failed)
            }
        }
    }

    /// [`Plan::run`], with the per-target failure lines sent to `report` rather than stderr.
    async fn run_reporting(
        self,
        report: &mut dyn FnMut(&str),
        mut act: impl AsyncFnMut(T) -> Result<()>,
    ) -> Result<()> {
        let total = self.targets.len();
        let mut targets = self.targets.into_iter();
        if total == 1 {
            return match targets.next() {
                Some(only) => act(only.value).await,
                None => Ok(()),
            };
        }
        let mut failed = Vec::new();
        for Target { label, value } in targets {
            match act(value).await {
                Ok(()) => {}
                // What the preview asked for; the dry-run report lists it.
                Err(e) if gitea_core::dry_run::withheld(&e) => {}
                Err(e) => {
                    report(&format!("failed: {label}: {e}"));
                    failed.push((label, e.to_string()));
                }
            }
        }
        if failed.is_empty() {
            Ok(())
        } else {
            Err(Error::new(ErrorKind::TargetsFailed { failed, total }))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gitea_client::Api;
    use gitea_core::dry_run::{DryRunLog, DryRunTransport};
    use gitea_core::http::transport::Canned;
    use gitea_core::http::{Auth, Client, FakeTransport, RetryPolicy};
    use gitea_core::types::ids::IssueIndex;

    use super::*;
    use crate::cmd::support::testing::{self, BASE};
    use crate::cmd::support::{Emit, FieldTable};
    use crate::global::GlobalOpts;

    const ISSUE: &str = "/api/v1/repos/o/r/issues";

    fn issue(n: i64) -> Canned {
        Canned::json(200, format!(r#"{{"number":{n},"title":"issue {n}"}}"#))
    }

    /// A repository with issues 1 to 3, where `missing` is a 404 and deleting `refused` is a 403.
    fn forge(missing: Option<i64>, refused: Option<i64>) -> Arc<FakeTransport> {
        let mut fake = testing::transport();
        for n in 1..=3 {
            let path = format!("{ISSUE}/{n}");
            let read = if Some(n) == missing {
                Canned::json(404, r#"{"message":"issue does not exist"}"#)
            } else {
                issue(n)
            };
            let delete = if Some(n) == refused {
                Canned::json(403, r#"{"message":"you may not delete this issue"}"#)
            } else {
                testing::empty()
            };
            fake = testing::on(testing::on(fake, "GET", &path, read), "DELETE", &path, delete);
        }
        Arc::new(fake)
    }

    fn numbers(ns: &[i64]) -> Vec<IssueIndex> {
        ns.iter().copied().map(IssueIndex::new).collect()
    }

    /// What `issue delete` does through a plan: check, act, report on stdout; the failure lines
    /// go to `report` and the result is returned whole.
    async fn delete(api: &Api, raw: &[IssueIndex], emit: &mut Emit) -> (Result<()>, Vec<String>) {
        let plan = match Plan::resolve(
            raw,
            async |n: &IssueIndex| api.issue().get_issue("o", "r", n.get()).await,
            |issue| issue.number,
        )
        .await
        {
            Ok(plan) => plan,
            Err(e) => return (Err(e), Vec::new()),
        };
        let mut lines = Vec::new();
        let result = plan
            .run_reporting(&mut |l| lines.push(l.to_owned()), async |issue| {
                api.issue().delete("o", "r", issue.number.get()).await?;
                emit.line(&format!("Deleted issue #{} ({})", issue.number, issue.title))
            })
            .await;
        (result, lines)
    }

    fn deletes(fake: &FakeTransport) -> Vec<String> {
        testing::requests(fake).into_iter().filter(|r| r.starts_with("DELETE")).collect()
    }

    /// Bug this prevents: deleting the targets before the bad one and then stopping, which
    /// leaves the user to work out what happened. One bad target means no write at all, and the
    /// error names it.
    #[tokio::test]
    async fn a_target_that_fails_its_check_stops_every_write() {
        let fake = forge(Some(2), None);
        let api = testing::api(fake.clone());
        let (mut emit, buf) =
            testing::buffered(&GlobalOpts::default(), FieldTable::Ignored, &testing::term());
        let (result, lines) = delete(&api, &numbers(&[1, 2, 3]), &mut emit).await;

        let e = result.unwrap_err();
        assert!(deletes(&fake).is_empty(), "{:?}", testing::requests(&fake));
        assert_eq!(buf.text(), "");
        assert!(lines.is_empty());
        let ErrorKind::TargetsFailed { failed, total } = e.kind() else {
            panic!("expected TargetsFailed, got {:?}", e.kind())
        };
        assert_eq!(*total, 3);
        assert_eq!(failed.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>(), ["2"]);
        assert_eq!(e.exit_code(), 1);
    }

    /// Bug this prevents: stopping at the first failed write, so the third target, checked and
    /// independent, is never attempted. Each one is tried, each is reported, and the command
    /// still fails.
    #[tokio::test]
    async fn a_failed_write_is_reported_and_the_rest_still_run() {
        let fake = forge(None, Some(2));
        let api = testing::api(fake.clone());
        let (mut emit, buf) =
            testing::buffered(&GlobalOpts::default(), FieldTable::Ignored, &testing::term());
        let (result, lines) = delete(&api, &numbers(&[1, 2, 3]), &mut emit).await;

        let e = result.unwrap_err();
        assert_eq!(deletes(&fake).len(), 3);
        assert_eq!(e.exit_code(), 1);
        let report = format!(
            "stdout:\n{}\nstderr:\n{}\n\n{}",
            buf.text(),
            lines.join("\n"),
            gitea_core::error::render::render(&e, gitea_core::error::render::Color::Never)
        );
        insta::assert_snapshot!(report);
    }

    /// With one target, nothing about the command changes: its own error (a 404 is exit 5, not
    /// `TargetsFailed`'s 1), and its own output when it works.
    #[tokio::test]
    async fn one_target_keeps_its_own_error_and_its_own_output() {
        let fake = forge(Some(2), Some(3));
        let api = testing::api(fake.clone());
        let (mut emit, buf) =
            testing::buffered(&GlobalOpts::default(), FieldTable::Ignored, &testing::term());

        let (missing, _) = delete(&api, &numbers(&[2]), &mut emit).await;
        let missing = missing.unwrap_err();
        assert_eq!(missing.exit_code(), 5, "{missing:?}");

        let (refused, lines) = delete(&api, &numbers(&[3]), &mut emit).await;
        assert!(matches!(refused.unwrap_err().kind(), ErrorKind::Forbidden { .. }));
        assert!(lines.is_empty(), "a single failure is the error itself, not a report line");

        let (ok, _) = delete(&api, &numbers(&[1]), &mut emit).await;
        ok.unwrap();
        assert_eq!(buf.text(), "Deleted issue #1 (issue 1)\n");
    }

    /// Bug this prevents: a dry run of several targets failing at the first withheld write, or
    /// reporting it as a failure. A withheld write is what the preview asked for, so every target
    /// is previewed and the command succeeds.
    #[tokio::test]
    async fn a_withheld_write_counts_as_done() {
        let fake = forge(None, None);
        let log = DryRunLog::new();
        let api = Api::new(
            Client::builder(BASE, Auth::token("t"))
                .transport(Arc::new(DryRunTransport::new(fake.clone(), log.clone())))
                .retry(RetryPolicy::none())
                .probe_404(false)
                .build()
                .expect("test client"),
        );
        let (mut emit, buf) =
            testing::buffered(&GlobalOpts::default(), FieldTable::Ignored, &testing::term());
        let (result, lines) = delete(&api, &numbers(&[1, 2, 3]), &mut emit).await;

        result.unwrap();
        assert!(lines.is_empty());
        assert_eq!(buf.text(), "", "nothing was deleted, so nothing says it was");
        assert!(deletes(&fake).is_empty(), "a dry run sends no write");
        assert_eq!(log.entries().len(), 3, "every target's write is in the preview");
    }

    /// Under `--json`, several targets that all failed write no `[]`: the error is the answer.
    #[tokio::test]
    async fn every_target_failing_prints_no_empty_array() {
        let mut fake = testing::transport();
        for n in 1..=2 {
            let path = format!("{ISSUE}/{n}");
            fake = testing::on(fake, "GET", &path, issue(n));
            fake = testing::on(fake, "DELETE", &path, Canned::json(403, r#"{"message":"no"}"#));
        }
        let api = testing::api(Arc::new(fake));
        let (mut emit, buf) =
            testing::buffered(&json("number"), ISSUES, &crate::output::Term::piped());
        let (result, _) = delete_emitting(&api, &numbers(&[1, 2]), &mut emit).await;
        assert!(matches!(result.unwrap_err().kind(), ErrorKind::TargetsFailed { .. }));
        assert_eq!(buf.text(), "");
    }

    /// Under `--json`, a dry run of several targets writes no `[]`: nothing was done, and an
    /// empty array would claim nothing matched.
    #[tokio::test]
    async fn a_dry_run_of_several_targets_prints_no_empty_array() {
        let fake = forge(None, None);
        let api = Api::new(
            Client::builder(BASE, Auth::token("t"))
                .transport(Arc::new(DryRunTransport::new(fake.clone(), DryRunLog::new())))
                .retry(RetryPolicy::none())
                .probe_404(false)
                .build()
                .expect("test client"),
        );
        let (mut emit, buf) =
            testing::buffered(&json("number"), ISSUES, &crate::output::Term::piped());
        let (result, _) = delete_emitting(&api, &numbers(&[1, 2]), &mut emit).await;
        result.unwrap();
        assert_eq!(buf.text(), "");
    }

    /// Bug this prevents: `issue close 1 2 --json number --dry-run`, with #1 already closed,
    /// printing `[{"number":1}]`, as if #2 were not part of the operation. A dry run that withheld
    /// any write prints no array: the preview report is the answer.
    #[tokio::test]
    async fn a_dry_run_that_withheld_some_writes_prints_no_partial_array() {
        let fake = forge(None, None);
        let api = Api::new(
            Client::builder(BASE, Auth::token("t"))
                .transport(Arc::new(DryRunTransport::new(fake.clone(), DryRunLog::new())))
                .retry(RetryPolicy::none())
                .probe_404(false)
                .build()
                .expect("test client"),
        );
        let (mut emit, buf) =
            testing::buffered(&json("number"), ISSUES, &crate::output::Term::piped());
        let plan = Plan::resolve(
            &numbers(&[1, 2]),
            async |n: &IssueIndex| api.issue().get_issue("o", "r", n.get()).await,
            |issue| issue.number,
        )
        .await
        .unwrap();
        let result = plan
            .emitting(
                &mut |_| {},
                &mut emit,
                // #1 needs no write (already in the asked-for state); #2's is withheld.
                async |issue| {
                    if issue.number.get() != 1 {
                        api.issue().delete("o", "r", issue.number.get()).await?;
                    }
                    Ok(issue)
                },
                |issue| format!("Deleted issue #{}\n", issue.number),
            )
            .await;
        result.unwrap();
        assert_eq!(buf.text(), "");
    }

    /// Bug this prevents: `label delete bug Bug` or `issue delete 1 '#1'` deleting once and then
    /// failing on the second, already-deleted target, so a command that did what was asked exited
    /// 1. Targets are merged by what they resolve to, not by their text, and the merge is said.
    #[tokio::test]
    async fn two_names_for_one_target_act_once_with_a_note() {
        let fake = forge(None, None);
        let api = testing::api(fake.clone());
        let mut notes = Vec::new();
        let raw = ["1", "#1", "2"];
        let plan = Plan::resolve_reporting(
            &raw,
            async |n: &&str| {
                let n: IssueIndex = n.parse().map_err(|_| gitea_core::error::usage("a number"))?;
                api.issue().get_issue("o", "r", n.get()).await
            },
            |issue| issue.number,
            &mut |l| notes.push(l.to_owned()),
        )
        .await
        .unwrap();
        let mut acted = Vec::new();
        plan.run_reporting(&mut |_| {}, async |issue| {
            acted.push(issue.number.get());
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(acted, [1, 2], "first-seen order, each once");
        assert_eq!(notes, ["`1` and `#1` name the same target; acting on it once"]);
    }

    /// What a state change does through [`Plan::run_emitting`]: delete each issue, answering with
    /// it.
    async fn delete_emitting(
        api: &Api,
        raw: &[IssueIndex],
        emit: &mut Emit,
    ) -> (Result<()>, Vec<String>) {
        let plan = match Plan::resolve(
            raw,
            async |n: &IssueIndex| api.issue().get_issue("o", "r", n.get()).await,
            |issue| issue.number,
        )
        .await
        {
            Ok(plan) => plan,
            Err(e) => return (Err(e), Vec::new()),
        };
        let mut lines = Vec::new();
        let result = plan
            .emitting(
                &mut |l| lines.push(l.to_owned()),
                emit,
                async |issue| {
                    api.issue().delete("o", "r", issue.number.get()).await?;
                    Ok(issue)
                },
                |issue| format!("Deleted issue #{}\n", issue.number),
            )
            .await;
        (result, lines)
    }

    const ISSUES: FieldTable = FieldTable::Model(gitea_client::fields::FIELDS_ISSUE);

    fn json(select: &str) -> GlobalOpts {
        GlobalOpts { json: Some(select.to_owned()), ..GlobalOpts::default() }
    }

    /// One target under `--json` is the bare document it always was, not a one-item array.
    #[tokio::test]
    async fn one_target_prints_the_bare_document() {
        let api = testing::api(forge(None, None));
        let (mut emit, buf) =
            testing::buffered(&json("number"), ISSUES, &crate::output::Term::piped());
        let (result, _) = delete_emitting(&api, &numbers(&[1]), &mut emit).await;
        result.unwrap();
        assert_eq!(buf.text(), "{\"number\":1}\n");
    }

    /// Bug this prevents: three documents written one after another, which no JSON reader
    /// accepts. Several targets are one array.
    #[tokio::test]
    async fn several_targets_print_one_array() {
        let api = testing::api(forge(None, None));
        let (mut emit, buf) =
            testing::buffered(&json("number"), ISSUES, &crate::output::Term::piped());
        let (result, _) = delete_emitting(&api, &numbers(&[1, 2, 3]), &mut emit).await;
        result.unwrap();
        assert_eq!(buf.text(), "[{\"number\":1},{\"number\":2},{\"number\":3}]\n");
    }

    /// Bug this prevents: a failure halfway losing the documents of the targets that did
    /// change. The successes are written, then the command fails.
    #[tokio::test]
    async fn a_failure_still_writes_the_successes_first() {
        let api = testing::api(forge(None, Some(2)));
        let (mut emit, buf) =
            testing::buffered(&json("number"), ISSUES, &crate::output::Term::piped());
        let (result, lines) = delete_emitting(&api, &numbers(&[1, 2, 3]), &mut emit).await;
        assert_eq!(result.unwrap_err().exit_code(), 1);
        assert_eq!(buf.text(), "[{\"number\":1},{\"number\":3}]\n");
        assert_eq!(lines.len(), 1, "{lines:?}");
    }

    /// Bug this prevents: a failed write of the array (a closed pipe) replacing the
    /// `TargetsFailed` that names the targets which failed. Those are still the error, and the
    /// write failure is reported beside them.
    #[tokio::test]
    async fn failed_targets_outlive_a_failed_write_of_the_results() {
        let api = testing::api(forge(None, Some(2)));
        let (emit, _) = testing::buffered(&json("number"), ISSUES, &crate::output::Term::piped());
        let mut emit = emit.to(crate::cmd::support::Sink::ClosedPipe);
        let (result, lines) = delete_emitting(&api, &numbers(&[1, 2, 3]), &mut emit).await;
        let e = result.unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::TargetsFailed { .. }), "{e:?}");
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[1].contains("could not be written"), "{lines:?}");
    }

    /// For a person, each target's line as it finishes.
    #[tokio::test]
    async fn a_person_reads_one_line_per_target() {
        let api = testing::api(forge(None, None));
        let (mut emit, buf) =
            testing::buffered(&GlobalOpts::default(), FieldTable::Ignored, &testing::term());
        let (result, _) = delete_emitting(&api, &numbers(&[1, 3]), &mut emit).await;
        result.unwrap();
        assert_eq!(buf.text(), "Deleted issue #1\nDeleted issue #3\n");
    }

    /// Several targets are confirmed in one question naming each; a single target keeps the
    /// fragment the command always used.
    #[test]
    fn one_confirmation_names_every_target() {
        let one = Plan { targets: vec![Target { label: "4".into(), value: 4 }] };
        let e = one.confirm(YesArg::default(), |n| format!("delete webhook {n}")).unwrap_err();
        assert_eq!(e.to_string(), "delete webhook 4 is destructive; pass --yes to confirm");

        let two = Plan {
            targets: vec![
                Target { label: "4".into(), value: 4 },
                Target { label: "5".into(), value: 5 },
            ],
        };
        let e = two.confirm(YesArg::default(), |n| format!("delete webhook {n}")).unwrap_err();
        assert!(e.to_string().contains("delete webhook 4; delete webhook 5"), "{e}");
        assert!(two.confirm(YesArg { yes: true }, |n| format!("delete webhook {n}")).is_ok());
    }
}
