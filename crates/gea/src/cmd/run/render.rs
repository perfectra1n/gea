//! Cells and words every run verb prints the same way.

use gitea_client::Api;
use gitea_core::types::RepoSlug;

use crate::cmd::support;
use crate::runtime::Runtime;

/// Warn when the repository has Actions turned off, which makes every listing empty.
pub(crate) async fn warn_if_actions_disabled(rt: &Runtime, api: &Api, slug: &RepoSlug) {
    let Ok(repo) = api.repo().get(&slug.owner, &slug.name).await else { return };
    if !repo.has_actions {
        support::note(
            rt.term(),
            &format!(
                "Actions is disabled for {slug}. Enable it in the repository's settings, or with \
                 `gea repo edit --enable-actions`."
            ),
        );
    }
}

// ----------------------------------------------------------------------------------- helpers

/// What to print in a STATUS column: how it ended when it has ended, where it is otherwise.
pub(crate) fn outcome<'a>(status: &'a str, conclusion: &'a str) -> &'a str {
    if conclusion.is_empty() { status } else { conclusion }
}

/// `ci.yml` from the run's `path`, which Gitea spells `<workflow file>@<ref>`.
pub(crate) fn workflow_file(path: &str) -> &str {
    path.split_once('@').map_or(path, |(file, _)| file)
}

/// Labels as `a, b`, or a dash when there are none. A dash rather than an empty cell because in
/// this table an empty `RUNS-ON` is itself the bug being looked for.
pub(crate) fn labels(labels: &[String]) -> String {
    if labels.is_empty() { "-".to_owned() } else { labels.join(", ") }
}

/// Wall-clock time between two timestamps, or nothing when either is unset — which is what a run
/// that has not started, or not finished, reports.
pub(crate) fn duration(
    started: Option<&gitea_core::types::Timestamp>,
    completed: Option<&gitea_core::types::Timestamp>,
) -> String {
    let (Some(s), Some(c)) = (started, completed) else { return String::new() };
    if s.is_unset() || c.is_unset() {
        return String::new();
    }
    format_seconds(c.as_jiff().as_second() - s.as_jiff().as_second())
}

pub(super) fn format_seconds(seconds: i64) -> String {
    if seconds <= 0 {
        return String::new();
    }
    let (m, s) = (seconds / 60, seconds % 60);
    if m == 0 { format!("{s}s") } else { format!("{m}m{s:02}s") }
}

/// Bytes as `1.4 MiB`. Binary units, because that is what Gitea's own UI shows.
pub(super) fn size(bytes: i64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 { format!("{bytes} B") } else { format!("{value:.1} {}", UNITS[unit]) }
}
