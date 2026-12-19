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
//!    dry run withheld counts as done: it is what the preview asked for.
//! 4. **Fail if any failed**: [`ErrorKind::TargetsFailed`], exit 1, listing each failure.
//!
//! With exactly one target every step is what the command did before it took several: the
//! confirmation is the same fragment, the output is the same, and a failure is that target's own
//! error, so `gea issue delete 9` on a missing issue still exits 5 and still names issue 9.

use std::fmt::Display;

use gitea_core::error::{Error, ErrorKind, Result};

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
