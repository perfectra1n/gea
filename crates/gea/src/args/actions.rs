//! The vocabulary Gitea Actions reports runs and jobs in, and `run list --status`.
//!
//! Gitea reports runs and jobs the way GitHub does: `status` is where one is in its life
//! (`queued`, `waiting`, `in_progress`, `completed`) and `conclusion` is how it ended (`success`,
//! `failure`, `cancelled`, `skipped`, ...), set only once `status` is `completed`. Both arrive as
//! strings in the generated models; [`ActionsOutcome`] reads them into these types so `run`, `ci`
//! and their tests share one definition of "finished", "queued" and "failed".

use clap::ValueEnum;
use gitea_model::{ActionWorkflowJob, ActionWorkflowRun};

/// Where a run or job is in its life.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunStatus {
    /// Waiting for a runner to pick it up.
    Queued,
    /// Blocked on something other than a runner: an approval, a `needs:`.
    Waiting,
    /// Gitea's own word for not started yet, on some versions.
    Pending,
    InProgress,
    /// Ended; the conclusion says how.
    Completed,
    /// A status this build does not know.
    Other(String),
}

impl RunStatus {
    /// The run or job has reached an end state.
    pub fn is_finished(&self) -> bool {
        *self == Self::Completed
    }

    /// Nothing has picked it up yet: the state a missing runner label produces. `waiting` counts,
    /// because it is still not moving and still worth a diagnosis.
    pub fn is_queued(&self) -> bool {
        matches!(self, Self::Queued | Self::Waiting | Self::Pending)
    }
}

impl From<&str> for RunStatus {
    fn from(s: &str) -> Self {
        match s {
            "queued" => Self::Queued,
            "waiting" => Self::Waiting,
            "pending" => Self::Pending,
            "in_progress" => Self::InProgress,
            "completed" => Self::Completed,
            other => Self::Other(other.to_owned()),
        }
    }
}

/// How a finished run or job ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Conclusion {
    Success,
    Failure,
    Cancelled,
    TimedOut,
    Skipped,
    Neutral,
    /// No conclusion yet (the empty string), or one this build does not know.
    Other(String),
}

impl Conclusion {
    /// It ended badly: `failure`, `cancelled` or `timed_out`. The one definition, used for a
    /// run's verdict, for `--exit-status`, and for which jobs `--log-failed` prints.
    pub fn is_failure(&self) -> bool {
        matches!(self, Self::Failure | Self::Cancelled | Self::TimedOut)
    }

    /// It ended without blocking anything: `success`, or `skipped`.
    pub fn is_passing(&self) -> bool {
        matches!(self, Self::Success | Self::Skipped)
    }
}

impl From<&str> for Conclusion {
    fn from(s: &str) -> Self {
        match s {
            "success" => Self::Success,
            "failure" => Self::Failure,
            "cancelled" => Self::Cancelled,
            "timed_out" => Self::TimedOut,
            "skipped" => Self::Skipped,
            "neutral" => Self::Neutral,
            other => Self::Other(other.to_owned()),
        }
    }
}

/// A run or a job, read as a [`RunStatus`] and a [`Conclusion`].
pub trait ActionsOutcome {
    /// Where it is in its life.
    fn run_status(&self) -> RunStatus;
    /// How it ended, if it has.
    fn conclusion(&self) -> Conclusion;
}

impl ActionsOutcome for ActionWorkflowRun {
    fn run_status(&self) -> RunStatus {
        RunStatus::from(self.status.as_str())
    }
    fn conclusion(&self) -> Conclusion {
        Conclusion::from(self.conclusion.as_str())
    }
}

impl ActionsOutcome for ActionWorkflowJob {
    fn run_status(&self) -> RunStatus {
        RunStatus::from(self.status.as_str())
    }
    fn conclusion(&self) -> Conclusion {
        Conclusion::from(self.conclusion.as_str())
    }
}

/// What `run list --status` takes: a status or a conclusion, as the runs endpoint accepts them.
///
/// Gitea maps each onto its own internal states and answers anything else with a 400, so the list
/// is the server's and the flag rejects other words.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum RunStatusFilter {
    Queued,
    Waiting,
    #[value(name = "in_progress")]
    InProgress,
    Completed,
    Success,
    Failure,
    Cancelled,
    Skipped,
}

impl RunStatusFilter {
    /// The `status` query value.
    pub fn as_query(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Waiting => "waiting",
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
            Self::Success => "success",
            Self::Failure => "failure",
            Self::Cancelled => "cancelled",
            Self::Skipped => "skipped",
        }
    }

    /// Whether `run` is one the server would list for this filter: a status word compares the
    /// run's status, a conclusion word its conclusion. For several `--status` values, which the
    /// server's single `status` parameter cannot carry, so they are matched on the client.
    pub fn matches(self, run: &ActionWorkflowRun) -> bool {
        let status = run.run_status();
        let conclusion = run.conclusion();
        match self {
            Self::Queued => status == RunStatus::Queued,
            Self::Waiting => status == RunStatus::Waiting,
            Self::InProgress => status == RunStatus::InProgress,
            Self::Completed => status.is_finished(),
            Self::Success => conclusion == Conclusion::Success,
            Self::Failure => conclusion == Conclusion::Failure,
            Self::Cancelled => conclusion == Conclusion::Cancelled,
            Self::Skipped => conclusion == Conclusion::Skipped,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_status_filter_reads_the_status_or_the_conclusion_as_the_server_does() {
        let run = |status: &str, conclusion: &str| ActionWorkflowRun {
            status: status.into(),
            conclusion: conclusion.into(),
            ..Default::default()
        };
        let failed = run("completed", "failure");
        assert!(RunStatusFilter::Failure.matches(&failed));
        assert!(RunStatusFilter::Completed.matches(&failed));
        assert!(!RunStatusFilter::Success.matches(&failed));
        let queued = run("queued", "");
        assert!(RunStatusFilter::Queued.matches(&queued));
        assert!(!RunStatusFilter::Completed.matches(&queued));
        assert!(RunStatusFilter::InProgress.matches(&run("in_progress", "")));
    }

    /// Bug this prevents: `run logs --failed` skipping a job that was cancelled or timed out,
    /// while the run's own verdict counted it as failed.
    #[test]
    fn three_conclusions_are_failures() {
        for word in ["failure", "cancelled", "timed_out"] {
            assert!(Conclusion::from(word).is_failure(), "{word}");
        }
        for word in ["success", "skipped", "neutral", "", "stale"] {
            assert!(!Conclusion::from(word).is_failure(), "{word}");
        }
        assert!(
            Conclusion::from("success").is_passing() && Conclusion::from("skipped").is_passing()
        );
        assert!(!Conclusion::from("neutral").is_passing());
    }

    #[test]
    fn statuses_read_as_finished_or_queued() {
        assert!(RunStatus::from("completed").is_finished());
        assert!(!RunStatus::from("in_progress").is_finished());
        for word in ["queued", "waiting", "pending"] {
            assert!(RunStatus::from(word).is_queued(), "{word}");
        }
        assert!(!RunStatus::from("in_progress").is_queued());
        assert_eq!(RunStatus::from("blocked"), RunStatus::Other("blocked".to_owned()));
    }

    /// The flag is exactly as strict as the string list it replaced, and sends what it accepts.
    #[test]
    fn the_status_filter_accepts_the_servers_words_only() {
        let names: Vec<String> = RunStatusFilter::value_variants()
            .iter()
            .filter_map(|v| v.to_possible_value().map(|p| p.get_name().to_owned()))
            .collect();
        assert_eq!(
            names,
            [
                "queued",
                "waiting",
                "in_progress",
                "completed",
                "success",
                "failure",
                "cancelled",
                "skipped"
            ]
        );
        for v in RunStatusFilter::value_variants() {
            assert_eq!(RunStatusFilter::from_str(v.as_query(), false), Ok(*v));
        }
        assert!(RunStatusFilter::from_str("timed_out", false).is_err());
    }
}
