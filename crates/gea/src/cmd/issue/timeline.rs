//! What happened on an issue or pull request, in order: `gea issue timeline` (and `gea pr
//! timeline`, over the same functions).
//!
//! `GET /issues/{index}/timeline` answers for a pull request too, addressed by its number, so
//! nothing here asks which kind it is. Each event is one row: when, who, and one sentence built
//! from its `type` ([`EventKind`]) and the fields that type fills in. The machine output is the
//! API's own `TimelineComment` documents.

use crate::output::table::Cell;
use clap::Args as ClapArgs;
use gitea_client::Api;
use gitea_client::query::IssueGetCommentsAndTimelineQuery;
use gitea_core::error::Result;
use gitea_core::types::RepoSlug;
use gitea_core::types::ids::IssueIndex;
use gitea_model::{Issue, TimelineComment};

use crate::args::TimeBound;
use crate::cmd::support::render::{self, Blank};
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;
use crate::output::Table;
use crate::output::table::{defang_line, defang_prose_line, defang_quoted_prose};

/// The flags a timeline takes, shared by `issue timeline` and `pr timeline`.
#[derive(Debug, ClapArgs)]
pub struct TimelineOpts {
    /// Only events after this: a date, an RFC 3339 instant, or a duration ago (7d)
    #[arg(long, value_name = "WHEN")]
    pub since: Option<TimeBound>,

    /// Maximum number of events (also settable as --limit)
    #[arg(short = 'L', value_name = "N")]
    pub limit: Option<usize>,
}

/// List the timeline of `index` in `slug` through `emit`.
pub async fn run(
    api: &Api,
    slug: &RepoSlug,
    index: IssueIndex,
    opts: &TimelineOpts,
    globals: &GlobalOpts,
    emit: &mut Emit,
) -> Result<()> {
    let mut query = IssueGetCommentsAndTimelineQuery::default();
    if let Some(since) = opts.since {
        query = query.with_since(since.0);
    }
    let ops = api.issue();
    let (owner, name) = (slug.owner.as_str(), slug.name.as_str());
    let fetched = support::fetch(
        globals,
        opts.limit,
        ops.get_comments_and_timeline(owner, name, index.get(), &query),
        |p| ops.get_comments_and_timeline_page(owner, name, index.get(), &query, p),
    )
    .await?;
    let noun = format!("events on #{index}");
    let events = &fetched.items;
    emit.list(events, fetched.counted(&noun), |table| render(table, events, slug))
}

/// The table: one row per event, oldest first, as the server orders them. `here` is the
/// repository the timeline is of: an issue in it is named `#N` alone.
pub fn render(table: &mut Table, events: &[TimelineComment], here: &RepoSlug) {
    table.headers(["WHEN", "WHO", "EVENT"]);
    for event in events {
        table.row([
            Cell::name(render::ago(event.created_at.as_ref(), Blank::EmDash)),
            Cell::name(render::dash(event.user.as_ref().map_or("", |u| u.login.as_str()))),
            Cell::prose(describe(event, here)),
        ]);
    }
}

/// Every event type Gitea writes on a timeline, and [`EventKind::Other`] for one it adds later.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventKind {
    Comment,
    Close,
    Reopen,
    Label,
    Milestone,
    Assignees,
    ChangeTitle,
    IssueRef,
    CommitRef,
    CommentRef,
    PullRef,
    ChangeIssueRef,
    Lock,
    Unlock,
    Pin,
    Unpin,
    AddedDeadline,
    ModifiedDeadline,
    RemovedDeadline,
    AddDependency,
    RemoveDependency,
    Project,
    ProjectColumn,
    StartTracking,
    StopTracking,
    CancelTracking,
    AddTimeManual,
    DeleteTimeManual,
    ChangeTimeEstimate,
    Review,
    ReviewRequest,
    DismissReview,
    Code,
    MergePull,
    PullPush,
    ChangeTargetBranch,
    DeleteBranch,
    PullScheduledMerge,
    PullCancelScheduledMerge,
    /// A type this build does not know, as the server spelled it.
    Other(String),
}

impl From<&str> for EventKind {
    fn from(kind: &str) -> Self {
        match kind {
            "comment" => Self::Comment,
            "close" => Self::Close,
            "reopen" => Self::Reopen,
            "label" => Self::Label,
            "milestone" => Self::Milestone,
            "assignees" => Self::Assignees,
            "change_title" => Self::ChangeTitle,
            "issue_ref" => Self::IssueRef,
            "commit_ref" => Self::CommitRef,
            "comment_ref" => Self::CommentRef,
            "pull_ref" => Self::PullRef,
            "change_issue_ref" => Self::ChangeIssueRef,
            "lock" => Self::Lock,
            "unlock" => Self::Unlock,
            "pin" => Self::Pin,
            "unpin" => Self::Unpin,
            "added_deadline" => Self::AddedDeadline,
            "modified_deadline" => Self::ModifiedDeadline,
            "removed_deadline" => Self::RemovedDeadline,
            "add_dependency" => Self::AddDependency,
            "remove_dependency" => Self::RemoveDependency,
            "project" => Self::Project,
            // Gitea renamed project boards to columns; older servers still say `board`.
            "project_board" | "project_column" => Self::ProjectColumn,
            "start_tracking" => Self::StartTracking,
            "stop_tracking" => Self::StopTracking,
            "cancel_tracking" => Self::CancelTracking,
            "add_time_manual" => Self::AddTimeManual,
            "delete_time_manual" => Self::DeleteTimeManual,
            "change_time_estimate" => Self::ChangeTimeEstimate,
            "review" => Self::Review,
            "review_request" => Self::ReviewRequest,
            "dismiss_review" => Self::DismissReview,
            "code" => Self::Code,
            "merge_pull" => Self::MergePull,
            "pull_push" => Self::PullPush,
            "change_target_branch" => Self::ChangeTargetBranch,
            "delete_branch" => Self::DeleteBranch,
            "pull_scheduled_merge" => Self::PullScheduledMerge,
            "pull_cancel_scheduled_merge" => Self::PullCancelScheduledMerge,
            other => Self::Other(other.to_owned()),
        }
    }
}

/// One sentence for a person: "closed this", "added label bug", "referenced this from #12" (an
/// issue in `here`, the timeline's repository, is `#N` alone).
pub fn describe(event: &TimelineComment, here: &RepoSlug) -> String {
    let body = event.body.trim();
    match EventKind::from(event.r#type.as_str()) {
        EventKind::Comment => "commented".to_owned(),
        EventKind::Close => "closed this".to_owned(),
        EventKind::Reopen => "reopened this".to_owned(),
        // Gitea writes "1" in the body of an added label and nothing for a removed one.
        EventKind::Label => {
            // A name inside a prose sentence: defanged as a name before the sentence is built.
            let name =
                event.label.as_ref().map_or_else(|| "a label".to_owned(), |l| defang_line(&l.name));
            if body == "1" {
                format!("added label {name}")
            } else {
                format!("removed label {name}")
            }
        }
        EventKind::Milestone => milestone(event),
        EventKind::Assignees => {
            let who = assignee(event);
            if event.removed_assignee {
                format!("unassigned {who}")
            } else {
                format!("assigned {who}")
            }
        }
        EventKind::ChangeTitle => {
            format!(
                "changed the title from {} to {}",
                defang_quoted_prose(&event.old_title),
                defang_quoted_prose(&event.new_title)
            )
        }
        EventKind::IssueRef | EventKind::CommentRef | EventKind::PullRef => {
            format!("referenced this from {}", issue_ref(event.ref_issue.as_ref(), here))
        }
        EventKind::CommitRef => {
            let sha: String = event.ref_commit_sha.chars().take(7).collect();
            format!("referenced this in commit {sha}")
        }
        EventKind::ChangeIssueRef => change("the branch", &event.old_ref, &event.new_ref),
        EventKind::Lock if body.is_empty() => "locked this".to_owned(),
        // raw on purpose: a table cell, which `Table::row` defangs
        EventKind::Lock => format!("locked this as {body}"),
        EventKind::Unlock => "unlocked this".to_owned(),
        EventKind::Pin => "pinned this".to_owned(),
        EventKind::Unpin => "unpinned this".to_owned(),
        // raw on purpose: a table cell, which `Table::row` defangs
        EventKind::AddedDeadline => format!("set the due date to {body}"),
        // The body is "new|old".
        EventKind::ModifiedDeadline => match body.split_once('|') {
            Some((new, old)) => change("the due date", old, new),
            // raw on purpose: a table cell, which `Table::row` defangs
            None => format!("changed the due date to {body}"),
        },
        // raw on purpose: a table cell, which `Table::row` defangs
        EventKind::RemovedDeadline => format!("removed the due date {body}"),
        EventKind::AddDependency => {
            format!("added a dependency on {}", issue_ref(event.dependent_issue.as_ref(), here))
        }
        EventKind::RemoveDependency => {
            format!("removed the dependency on {}", issue_ref(event.dependent_issue.as_ref(), here))
        }
        EventKind::Project if event.project_id > 0 => {
            format!("added this to project {}", event.project_id)
        }
        EventKind::Project => format!("removed this from project {}", event.old_project_id),
        EventKind::ProjectColumn => "moved this to another column".to_owned(),
        EventKind::StartTracking => "started working".to_owned(),
        EventKind::StopTracking => with_body("stopped working", body),
        EventKind::CancelTracking => "cancelled time tracking".to_owned(),
        EventKind::AddTimeManual => with_body("added spent time", body),
        EventKind::DeleteTimeManual => with_body("deleted spent time", body),
        EventKind::ChangeTimeEstimate => with_body("changed the time estimate to", body),
        EventKind::Review => "reviewed".to_owned(),
        EventKind::ReviewRequest if event.removed_assignee => {
            format!("removed the review request for {}", assignee(event))
        }
        EventKind::ReviewRequest => format!("requested a review from {}", assignee(event)),
        EventKind::DismissReview => "dismissed a review".to_owned(),
        EventKind::Code => "commented on the code".to_owned(),
        EventKind::MergePull => "merged this".to_owned(),
        EventKind::PullPush => "pushed commits".to_owned(),
        EventKind::ChangeTargetBranch => {
            change("the target branch", &event.old_ref, &event.new_ref)
        }
        EventKind::DeleteBranch => format!("deleted the branch {}", defang_line(&event.old_ref)),
        EventKind::PullScheduledMerge => "scheduled this to merge when checks pass".to_owned(),
        EventKind::PullCancelScheduledMerge => "cancelled the scheduled merge".to_owned(),
        EventKind::Other(kind) => kind,
    }
}

/// "moved from milestone 1.0 to 1.1", or the half of that an add or a removal fills in.
fn milestone(event: &TimelineComment) -> String {
    match (&event.old_milestone, &event.milestone) {
        (Some(old), Some(new)) => {
            format!(
                "moved this from milestone {} to {}",
                defang_prose_line(&old.title),
                defang_prose_line(&new.title)
            )
        }
        (None, Some(new)) => format!("added this to milestone {}", defang_prose_line(&new.title)),
        (Some(old), None) => {
            format!("removed this from milestone {}", defang_prose_line(&old.title))
        }
        (None, None) => "changed the milestone".to_owned(),
    }
}

/// The user or team an assignment or review request names.
fn assignee(event: &TimelineComment) -> String {
    match (&event.assignee, &event.assignee_team) {
        (Some(user), _) => defang_line(&user.login),
        (None, Some(team)) => format!("team {}", defang_line(&team.name)),
        (None, None) => "someone".to_owned(),
    }
}

/// `#12` for an issue in `here`, or `owner/other#12` when it is in another repository.
fn issue_ref(issue: Option<&Issue>, here: &RepoSlug) -> String {
    let Some(issue) = issue else {
        return "another issue".to_owned();
    };
    let elsewhere = issue.repository.as_ref().map(|r| r.full_name.as_str()).filter(|name| {
        !name.is_empty() && name.parse::<RepoSlug>().map_or(true, |slug| !slug.same_repo(here))
    });
    match elsewhere {
        Some(name) => format!("{}#{}", defang_line(name), issue.number),
        None => format!("#{}", issue.number),
    }
}

/// "changed `what` from `old` to `new`".
/// "changed `what` from `old` to `new`", the two values (refs, dates) defanged as names.
fn change(what: &str, old: &str, new: &str) -> String {
    format!("changed {what} from {} to {}", defang_line(old), defang_line(new))
}

/// `text`, then the body after a space when there is one.
fn with_body(text: &str, body: &str) -> String {
    if body.is_empty() { text.to_owned() } else { format!("{text} {body}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// [`super::describe`] on a timeline of `o/r`.
    fn describe(event: &TimelineComment) -> String {
        super::describe(event, &"o/r".parse().expect("a slug"))
    }

    fn event(json: serde_json::Value) -> TimelineComment {
        serde_json::from_value(json).expect("a timeline event")
    }

    /// Bug this prevents: a title change shown with Rust's debug quoting, which escapes a
    /// joined emoji or a direction mark (`\u{200d}`, `\u{200f}`) a title holds. The titles are
    /// prose in a prose sentence, defanged by the table as prose.
    #[test]
    fn a_title_change_shows_the_titles_as_prose() {
        let family = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}";
        let changed = event(serde_json::json!({
            "type": "change_title", "old_title": "old", "new_title": format!("for the {family}"),
        }));
        let said = describe(&changed);
        assert_eq!(said, format!("changed the title from \"old\" to \"for the {family}\""));
    }

    /// Bug this prevents: a label, a login or a branch named in an event's sentence keeping a
    /// zero-width space or a direction mark, because the sentence is prose: `main\u{200b}` read
    /// as `main`. Every name in it is defanged as a name before the sentence is built.
    #[test]
    fn names_in_a_sentence_are_defanged_as_names() {
        let z = "\u{200b}";
        let label = event(
            serde_json::json!({"type": "label", "body": "1", "label": {"name": format!("bug{z}")}}),
        );
        assert_eq!(describe(&label), "added label bug\\u{200b}");
        let assigned = event(
            serde_json::json!({"type": "assignees", "assignee": {"login": format!("eve{z}")}}),
        );
        assert_eq!(describe(&assigned), "assigned eve\\u{200b}");
        let deleted =
            event(serde_json::json!({"type": "delete_branch", "old_ref": format!("main{z}")}));
        assert_eq!(describe(&deleted), "deleted the branch main\\u{200b}");
        let moved = event(serde_json::json!({
            "type": "change_target_branch", "old_ref": format!("a{z}"), "new_ref": "b",
        }));
        assert!(describe(&moved).contains("a\\u{200b}"), "{}", describe(&moved));
    }

    /// Bug this prevents: an event type rendered as its raw type string, or two types sharing
    /// a sentence that means only one of them. Every type gea knows has its own.
    #[test]
    fn every_known_event_type_has_its_own_sentence() {
        let kinds = [
            "comment",
            "close",
            "reopen",
            "label",
            "milestone",
            "assignees",
            "change_title",
            "issue_ref",
            "commit_ref",
            "comment_ref",
            "pull_ref",
            "change_issue_ref",
            "lock",
            "unlock",
            "pin",
            "unpin",
            "added_deadline",
            "modified_deadline",
            "removed_deadline",
            "add_dependency",
            "remove_dependency",
            "project",
            "project_column",
            "start_tracking",
            "stop_tracking",
            "cancel_tracking",
            "add_time_manual",
            "delete_time_manual",
            "change_time_estimate",
            "review",
            "review_request",
            "dismiss_review",
            "code",
            "merge_pull",
            "pull_push",
            "change_target_branch",
            "delete_branch",
            "pull_scheduled_merge",
            "pull_cancel_scheduled_merge",
        ];
        for kind in kinds {
            assert_ne!(EventKind::from(kind), EventKind::Other(kind.to_owned()), "{kind}");
            let text = describe(&event(serde_json::json!({"type": kind})));
            assert!(!text.is_empty() && text != kind, "{kind} renders as {text:?}");
        }
        assert_eq!(EventKind::from("project_board"), EventKind::ProjectColumn);
    }

    /// A type a newer Gitea adds still renders, as its own name, rather than failing.
    #[test]
    fn an_unknown_event_type_still_renders() {
        assert_eq!(describe(&event(serde_json::json!({"type": "hologram"}))), "hologram");
    }

    /// The fields each sentence reads: label add or removal, a moved milestone, a reference
    /// from another repository, a changed due date.
    #[test]
    fn sentences_read_the_fields_their_type_fills_in() {
        let cases = [
            (
                serde_json::json!({"type": "label", "body": "1", "label": {"name": "bug"}}),
                "added label bug",
            ),
            (
                serde_json::json!({"type": "label", "body": "", "label": {"name": "bug"}}),
                "removed label bug",
            ),
            (
                serde_json::json!({"type": "milestone", "old_milestone": {"title": "1.0"}, "milestone": {"title": "1.1"}}),
                "moved this from milestone 1.0 to 1.1",
            ),
            (
                serde_json::json!({"type": "issue_ref", "ref_issue": {"number": 12, "repository": {"full_name": "o/other"}}}),
                "referenced this from o/other#12",
            ),
            (
                serde_json::json!({"type": "issue_ref", "ref_issue": {"number": 7, "repository": {"full_name": "O/R"}}}),
                "referenced this from #7",
            ),
            (
                serde_json::json!({"type": "add_dependency", "dependent_issue": {"number": 3, "repository": {"full_name": "o/r"}}}),
                "added a dependency on #3",
            ),
            (
                serde_json::json!({"type": "modified_deadline", "body": "2026-12-31|2026-11-30"}),
                "changed the due date from 2026-11-30 to 2026-12-31",
            ),
            (serde_json::json!({"type": "lock", "body": "Resolved"}), "locked this as Resolved"),
            (
                serde_json::json!({"type": "assignees", "removed_assignee": true, "assignee": {"login": "bob"}}),
                "unassigned bob",
            ),
        ];
        for (json, want) in cases {
            assert_eq!(describe(&event(json)), want);
        }
    }

    const TIMELINE: &str = "/api/v1/repos/o/r/issues/4/timeline";

    fn page() -> String {
        serde_json::json!([
            {"id": 1, "type": "comment", "body": "hi", "user": {"login": "alice"}},
            {"id": 2, "type": "label", "body": "1", "label": {"name": "bug"}, "user": {"login": "bob"}},
            {"id": 3, "type": "close", "user": {"login": "alice"}},
        ])
        .to_string()
    }

    /// One row per event: who, and the sentence; the machine output is the API's documents.
    #[test]
    fn timeline_renders_a_table() {
        use crate::cmd::support::testing as t;
        let fake =
            std::sync::Arc::new(t::on(t::transport(), "GET", TIMELINE, t::one_page(&page())));
        let report = t::output_report(
            &[
                &["issue", "timeline", "4", "-R", "o/r"],
                &["issue", "timeline", "4", "-R", "o/r", "--json", "id,type"],
            ],
            &fake,
            t::checkout,
        );
        insta::assert_snapshot!(report);
    }

    /// `--since` reaches the server as its `since` query, as an instant.
    #[test]
    fn since_is_sent_as_the_since_query() {
        use crate::cmd::support::testing as t;
        let fake = std::sync::Arc::new(t::on(t::transport(), "GET", TIMELINE, t::one_page("[]")));
        let (result, _) = t::run_captured(
            &["issue", "timeline", "4", "--since", "2026-01-02T03:04:05Z", "-R", "o/r"],
            fake.clone(),
            t::checkout,
        );
        result.unwrap();
        let calls = t::calls(&fake, "GET", TIMELINE);
        assert_eq!(
            calls[0].query_param("since"),
            Some("2026-01-02T03%3A04%3A05Z"),
            "{}",
            calls[0].query
        );
    }
}
