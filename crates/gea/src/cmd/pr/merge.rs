//! `gea pr merge` — one style enum, and the server's own reason when it says no.
//!
//! # One enum, not three booleans
//!
//! `gh` has `--merge`, `--squash` and `--rebase` as three independent booleans, and then has to
//! reject two of them together. Gitea's API takes a single `do` field whose value is one of
//! `merge`, `rebase`, `rebase-merge`, `squash`, `fast-forward-only`, `manually-merged` — so `-s`
//! takes that value directly and cannot express a contradiction. `--merge`, `--squash` and
//! `--rebase` are kept as aliases because the muscle memory is real, and they are `conflicts_with`
//! each other so the contradiction is still a usage error rather than a coin toss.
//!
//! `fast-forward-only` has no `gh` equivalent at all. It is the option for a repository that wants a
//! linear history with no merge commit and no rewriting, and it is worth knowing exists.
//!
//! # The refusal
//!
//! **Gitea answers an un-mergeable pull request with HTTP 405** and a body explaining why: the
//! branch is behind, a required check has not passed, a review is missing, the pull request is a
//! draft. `tea`'s single worst bug is printing `failed to merge PR, is it still open?` for every one
//! of those.
//!
//! Nothing in this module is needed to avoid it any more. `gitea_core`'s classifier splits a 405
//! on its body: an HTML page or an empty body really is a missing route and stays
//! `RouteNotFound`, while a 405 that carries words becomes `ErrorKind::StateConflict`, which names
//! the resource (`pull request 4212`) and prints the server's own reason. So the merge goes
//! through the typed client like every other call, and the reason survives because the taxonomy
//! has somewhere to put it.

use clap::Args as ClapArgs;
use clap::builder::{PossibleValuesParser, TypedValueParser};
use gitea_core::Result;
use gitea_core::context::git::Checkout;
use gitea_core::types::{CommitSha, RepoSlug};
use gitea_model::{MergePullRequestOption, MergeStyle, PullRequest};

use super::common;
use crate::cmd::support;
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Merge a pull request.

Select a merge style with -s, including fast-forward-only. --merge, --rebase,
and --squash are also accepted. If merging is refused, the server's reason is shown.

-s manually-merged records a pull request whose change already reached the base
branch outside Gitea; --commit names the commit that landed it. The repository
must allow it first: gea raw repo edit --allow-manual-merge

  gea pr merge
  gea pr merge 42 --squash -d
  gea pr merge -s fast-forward-only
  gea pr merge --auto --squash
  gea pr merge 42 -s manually-merged --commit \"$(git rev-parse origin/main)\"")]
pub struct Args {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<String>,

    /// Merge style
    #[arg(
        short = 's',
        long,
        value_name = "STYLE",
        value_parser = PossibleValuesParser::new(STYLES).map(|s| MergeStyle::from(s.as_str())),
    )]
    pub style: Option<MergeStyle>,

    /// Alias for `-s merge`
    #[arg(long, conflicts_with_all = ["style", "rebase", "squash", "rebase_merge", "fast_forward_only"])]
    pub merge: bool,
    /// Alias for `-s rebase`
    #[arg(long, conflicts_with_all = ["style", "squash", "rebase_merge", "fast_forward_only"])]
    pub rebase: bool,
    /// Alias for `-s squash`
    #[arg(long, conflicts_with_all = ["style", "rebase_merge", "fast_forward_only"])]
    pub squash: bool,
    /// Alias for `-s rebase-merge`
    #[arg(long, conflicts_with_all = ["style", "fast_forward_only"])]
    pub rebase_merge: bool,
    /// Alias for `-s fast-forward-only`
    #[arg(long, conflicts_with = "style")]
    pub fast_forward_only: bool,

    /// Merge as soon as every required check has passed
    #[arg(long)]
    pub auto: bool,

    /// Delete the head branch afterwards
    #[arg(short = 'd', long)]
    pub delete_branch: bool,

    /// Merge commit subject. There is no `-t`: that is the global `--template`
    #[arg(long, value_name = "TEXT")]
    pub subject: Option<String>,

    /// Merge commit body
    #[arg(short = 'b', long, value_name = "TEXT")]
    pub body: Option<String>,

    /// The commit on the base branch that already contains this pull request's changes
    /// (required with -s manually-merged)
    #[arg(long, value_name = "SHA")]
    pub commit: Option<CommitSha>,
}

/// What the merge request asks the server to do, resolved and checked before any request.
///
/// Two shapes, because Gitea's handler has two paths (`routers/api/v1/repo/pull.go`,
/// `MergePullRequest`). A real merge is checked, can be scheduled with `--auto`, and deletes the
/// head branch itself with `-d`. `manually-merged` skips every check, records the pull request as
/// merged by the commit in `merge_commit_id`, and returns — before the auto-merge schedule and
/// before the branch deletion. So the commit lives only in that variant, and "when" only in the
/// other: "manually merged with no commit", "squash with a commit" and "manually merged once
/// checks pass" cannot be represented past this point.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Strategy {
    /// The server merges, with this style.
    Merge { style: MergeStyle, when: When },
    /// The change already landed on the base branch, in this commit; the server only records it.
    ManuallyMerged(CommitSha),
}

/// When the server merges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum When {
    Now,
    /// `--auto`: once every required check has passed.
    ChecksPass,
}

impl Strategy {
    /// `-s` or its alias, `--commit` and `--auto`, as one value — or a usage error naming the fix.
    fn resolve(args: &Args) -> Result<Self> {
        match (style_of(args), &args.commit) {
            (MergeStyle::ManuallyMerged, _) if args.auto => Err(support::usage(
                "--auto does not apply to -s manually-merged: the change is already on the base \
                 branch, so there is nothing to wait for; drop --auto",
            )),
            (MergeStyle::ManuallyMerged, Some(commit)) => Ok(Self::ManuallyMerged(commit.clone())),
            (MergeStyle::ManuallyMerged, None) => Err(support::usage(
                "-s manually-merged needs --commit: the commit on the base branch that already \
                 contains the change; `git rev-parse origin/<base>` prints it",
            )),
            (style, Some(_)) => Err(support::usage(format!(
                "--commit only applies to -s manually-merged, not -s {style}; drop --commit to \
                 merge with {style}"
            ))),
            (style, None) => Ok(Self::Merge {
                style,
                when: if args.auto { When::ChecksPass } else { When::Now },
            }),
        }
    }
}

/// The request body for `strategy` and the remaining flags.
///
/// A manual merge sends only `do` and `merge_commit_id`: Gitea's manual path reads nothing else,
/// and sending `delete_branch_after_merge` would suggest the server acts on it. `-d` is carried
/// out by [`delete_head`] instead.
fn merge_body(args: &Args, strategy: &Strategy) -> MergePullRequestOption {
    match strategy {
        Strategy::Merge { style, when } => MergePullRequestOption {
            r#do: style.clone(),
            merge_title_field: args.subject.clone(),
            merge_message_field: args.body.clone(),
            delete_branch_after_merge: Some(args.delete_branch),
            merge_when_checks_succeed: Some(*when == When::ChecksPass),
            ..MergePullRequestOption::default()
        },
        Strategy::ManuallyMerged(commit) => MergePullRequestOption {
            r#do: MergeStyle::ManuallyMerged,
            merge_commit_id: Some(commit.to_string()),
            ..MergePullRequestOption::default()
        },
    }
}

/// With `-d` on a manual merge, the head branch gea must delete itself, checked before the merge.
///
/// `None` when there is nothing to delete: no `-d`, a real merge (the server deletes it), or an
/// AGit pull request, which has no head branch. A head in another repository is refused rather
/// than deleted there: `-d` means "the branch this pull request came from, here", and reaching
/// into somebody's fork is not something to do as a side effect.
fn head_to_delete(
    args: &Args,
    strategy: &Strategy,
    found: &common::Found,
) -> Result<Option<String>> {
    let Strategy::ManuallyMerged(_) = strategy else { return Ok(None) };
    if !args.delete_branch || common::is_agit(&found.pr) {
        return Ok(None);
    }
    let head = found.pr.head.as_ref().map(|h| h.r#ref.clone()).unwrap_or_default();
    if head.is_empty() || !common::head_in_repo(&found.slug, &found.pr) {
        return Err(support::usage(format!(
            "-d with -s manually-merged deletes the head branch in {}, but #{}'s head is not \
             there; drop -d and delete the branch in its own repository",
            found.slug, found.pr.number
        )));
    }
    Ok(Some(head))
}

/// Delete the head branch after a manual merge, which Gitea's manual path never does.
async fn delete_head(api: &gitea_client::Api, slug: &RepoSlug, head: &str) -> Result<()> {
    api.repo().delete_branch(&slug.owner, &slug.name, head).await
}

/// The styles `-s` accepts, taken from the generated enum so a spec bump grows the list.
///
/// `MergeStyle::KNOWN` rather than a hand-written array: the values are the API's own, and a
/// hand-written copy is a list that goes stale silently.
const STYLES: &[&str] = MergeStyle::KNOWN;

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    // Before the runtime, so a contradiction is refused without a credential lookup or a request.
    let strategy = Strategy::resolve(args)?;
    crate::runtime::block_on(async move {
        let rt = Runtime::new(globals)?;
        let api = support::api(&rt);
        let found = common::find(&rt, globals, &api, args.pr.as_deref()).await?;
        let doomed_head = head_to_delete(args, &strategy, &found)?;

        // Said before the request, because the server's refusal for a draft is technically correct
        // and completely unhelpful ("Not mergeable") when the cause is a `WIP:` prefix the user
        // forgot about. Not for a manual merge: Gitea skips every check on that path, the draft
        // one included, so there is no refusal to explain.
        if found.pr.draft && matches!(strategy, Strategy::Merge { .. }) {
            support::note(
                rt.term(),
                &format!(
                    "#{} is a draft ({:?}). Mark it ready with `gea pr ready` before merging.",
                    found.pr.number, found.pr.title
                ),
            );
        }

        let body = merge_body(args, &strategy);
        api.repo()
            .merge_pull_request(&found.slug.owner, &found.slug.name, found.index(), &body)
            .await?;

        let number = found.pr.number;
        match &strategy {
            Strategy::Merge { style, when: When::ChecksPass } => support::note(
                rt.term(),
                &format!("#{number} will be merged with {style} once its checks pass"),
            ),
            Strategy::Merge { style, when: When::Now } => {
                support::note(rt.term(), &format!("Merged #{number} with {style}"));
                prune_local(&rt, args, &found.pr);
            }
            Strategy::ManuallyMerged(commit) => {
                support::note(rt.term(), &format!("Marked #{number} as merged by {commit}"));
                if let Some(head) = &doomed_head {
                    delete_head(&api, &found.slug, head).await?;
                    support::note(rt.term(), &format!("deleted branch {head} on {}", found.slug));
                }
                prune_local(&rt, args, &found.pr);
            }
        }
        Ok(())
    })
}

/// `-s`, or whichever alias was given, or `merge`.
///
/// `do` is a required field of the merge request, so something has to be sent; `merge` is the
/// value the API itself documents as the default.
pub(crate) fn style_of(args: &Args) -> MergeStyle {
    if let Some(style) = &args.style {
        return style.clone();
    }
    [
        (args.merge, MergeStyle::Merge),
        (args.rebase, MergeStyle::Rebase),
        (args.squash, MergeStyle::Squash),
        (args.rebase_merge, MergeStyle::RebaseMerge),
        (args.fast_forward_only, MergeStyle::FastForwardOnly),
    ]
    .into_iter()
    .find_map(|(given, style)| given.then_some(style))
    // `merge` is Gitea's own default for the field, and `MergeStyle::default()` says so.
    .unwrap_or_default()
}

/// After a merge with `-d`, tidy up locally too.
///
/// Best-effort and quiet: the branch is already gone on the server, and failing the command because
/// a local checkout could not be switched away from would be reporting a failure for something that
/// succeeded. An AGit pull request has no head branch at all, so there is nothing to do.
fn prune_local(rt: &Runtime, args: &Args, pr: &PullRequest) {
    if !args.delete_branch || common::is_agit(pr) {
        return;
    }
    let Some(head) = pr.head.as_ref().map(|h| h.r#ref.clone()) else { return };
    let Ok(Some(current)) = rt.git().current_branch() else { return };
    let git = rt.git();

    if current == head {
        // Switching away first, because git refuses to delete the branch you are on — and the base
        // branch is where the user wants to be after a merge anyway.
        let base = pr.base.as_ref().map(|b| b.r#ref.clone()).unwrap_or_default();
        let switched =
            !base.is_empty() && git.try_checkout(&Checkout::Rev(base.clone())).unwrap_or(false);
        if switched {
            support::note(rt.term(), &format!("switched to {base}"));
        } else {
            support::note(
                rt.term(),
                &format!("you are on {head}, which was merged; switch away to delete it locally"),
            );
            return;
        }
    }
    if git.delete_branch(&head, true).unwrap_or(false) {
        support::note(rt.term(), &format!("deleted local branch {head}"));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gitea_core::ErrorKind;
    use gitea_core::http::transport::Canned;
    use support::testing;

    use super::*;

    fn args(words: &[&str]) -> Args {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        <Harness as clap::Parser>::try_parse_from(words)
            .unwrap_or_else(|e| panic!("{words:?}: {e}"))
            .args
    }

    /// Bug this prevents: `--squash` being accepted and ignored, so a repository's history gains a
    /// merge commit somebody explicitly asked not to have.
    #[test]
    fn the_gh_shaped_aliases_all_map_onto_the_style_enum() {
        assert_eq!(style_of(&args(&["gea", "--squash"])), MergeStyle::Squash);
        assert_eq!(style_of(&args(&["gea", "--rebase"])), MergeStyle::Rebase);
        assert_eq!(style_of(&args(&["gea", "--merge"])), MergeStyle::Merge);
        assert_eq!(style_of(&args(&["gea", "--rebase-merge"])), MergeStyle::RebaseMerge);
        assert_eq!(style_of(&args(&["gea", "--fast-forward-only"])), MergeStyle::FastForwardOnly);
        // `-s` and the aliases agree, and `-s` wins when it is the one given.
        assert_eq!(style_of(&args(&["gea", "-s", "squash"])), MergeStyle::Squash);
        assert_eq!(style_of(&args(&["gea"])), MergeStyle::Merge);
    }

    /// Two styles at once is a contradiction, and picking one silently would produce a history the
    /// user did not ask for.
    #[test]
    fn two_styles_at_once_are_refused() {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        for words in [
            &["gea", "--squash", "--rebase"][..],
            &["gea", "--merge", "--squash"][..],
            &["gea", "-s", "squash", "--rebase"][..],
            &["gea", "--fast-forward-only", "--merge"][..],
        ] {
            assert!(<Harness as clap::Parser>::try_parse_from(words).is_err(), "{words:?}");
        }
    }

    /// Every style the API knows must be accepted by `-s`, or a spec bump leaves a value reachable
    /// through `gea raw` and not through here.
    #[test]
    fn every_style_the_api_knows_is_accepted() {
        for style in MergeStyle::KNOWN {
            assert_eq!(style_of(&args(&["gea", "-s", style])).as_str(), *style);
        }
        assert!(MergeStyle::KNOWN.contains(&"fast-forward-only"), "the one gh does not have");
    }

    /// **The headline test of this module.** `tea` answers every refusal with `failed to merge PR,
    /// is it still open?`, discarding the actual reason. Gitea sends that reason in the body of
    /// a **405**, so this goes through the real request path — typed client, real classifier —
    /// and asserts the server's words reach the rendered error.
    ///
    /// This used to be a unit test of a local helper that read the 405 body itself, because the
    /// classifier mapped every 405 to `RouteNotFound`, which has nowhere to put a message. The
    /// classifier now splits on the body, so the helper is gone and the property is asserted where
    /// it actually has to hold.
    #[tokio::test]
    async fn a_refused_merge_carries_the_servers_own_reason() {
        let t = Arc::new(testing::on(
            testing::transport(),
            "POST",
            "/api/v1/repos/them/proj/pulls/42/merge",
            Canned::json(405, r#"{"message":"Please rebase your branch onto main first"}"#),
        ));
        let err = testing::api_at(testing::EXAMPLE, t)
            .repo()
            .merge_pull_request("them", "proj", 42, &MergePullRequestOption::default())
            .await
            .expect_err("a 405 is a refusal");

        let rendered =
            gitea_core::error::render::render(&err, gitea_core::error::render::Color::Never);
        assert!(rendered.contains("Please rebase your branch onto main first"), "{rendered}");
        // ...and it names what was refused, which `RouteNotFound` could not.
        assert!(rendered.contains("pull request 42"), "{rendered}");
        // Not a usage error: the user typed nothing wrong.
        assert_eq!(err.exit_code(), 1);
        assert!(matches!(err.kind(), ErrorKind::StateConflict { .. }), "{:?}", err.kind());
    }

    /// The other half of the split, and the reason the 405 arm is not simply "always a refusal":
    /// a 405 whose body is an HTML page from a reverse proxy carries no reason to relay, and
    /// really does mean this instance has no such route. Reporting it as a merge refusal would
    /// invent a cause.
    #[tokio::test]
    async fn a_405_with_no_message_is_reported_as_a_missing_route() {
        let t = Arc::new(testing::on(
            testing::transport(),
            "POST",
            "/api/v1/repos/them/proj/pulls/42/merge",
            Canned::new(405)
                .with_header("content-type", "text/html")
                .with_body("<html>405 Not Allowed</html>"),
        ));
        let err = testing::api_at(testing::EXAMPLE, t)
            .repo()
            .merge_pull_request("them", "proj", 42, &MergePullRequestOption::default())
            .await
            .expect_err("a 405 is not a success");
        assert!(matches!(err.kind(), ErrorKind::RouteNotFound { .. }), "{:?}", err.kind());
    }

    /// `--auto` and `-d` are independent, and both have to reach the wire under their Gitea
    /// names — which are neither of the flag names.
    #[test]
    fn auto_and_delete_branch_use_the_apis_field_names() {
        let body = MergePullRequestOption {
            r#do: MergeStyle::Squash,
            delete_branch_after_merge: Some(true),
            merge_when_checks_succeed: Some(true),
            ..MergePullRequestOption::default()
        };
        let json = serde_json::to_value(&body).expect("serialisable");
        assert_eq!(json["do"], "squash", "Gitea spells it `do`, where Forgejo spells it `Do`");
        assert_eq!(json["delete_branch_after_merge"], true);
        assert_eq!(json["merge_when_checks_succeed"], true);
    }

    #[test]
    fn a_subject_and_body_reach_the_merge_commit_fields() {
        let body = MergePullRequestOption {
            merge_title_field: Some("Merge the thing".to_owned()),
            merge_message_field: Some("because".to_owned()),
            ..MergePullRequestOption::default()
        };
        let json = serde_json::to_value(&body).expect("serialisable");
        assert_eq!(json["merge_title_field"], "Merge the thing");
        assert_eq!(json["merge_message_field"], "because");
    }

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    /// Bug this prevents: `-s manually-merged` reaching the server with no `merge_commit_id`,
    /// which Gitea refuses — the style was unusable from `gea`.
    #[tokio::test]
    async fn manually_merged_sends_merge_commit_id() {
        let a = args(&["gea", "7", "-s", "manually-merged", "--commit", SHA]);
        let strategy = Strategy::resolve(&a).expect("a commit was given");
        assert_eq!(strategy, Strategy::ManuallyMerged(SHA.parse().expect("a full sha")));

        let t = Arc::new(testing::on(
            testing::transport(),
            "POST",
            "/api/v1/repos/them/proj/pulls/7/merge",
            testing::empty(),
        ));
        testing::api_at(testing::EXAMPLE, t.clone())
            .repo()
            .merge_pull_request("them", "proj", 7, &merge_body(&a, &strategy))
            .await
            .expect("the canned merge succeeds");
        let sent = testing::body(&t, "POST", "/api/v1/repos/them/proj/pulls/7/merge");
        assert_eq!(sent["do"], "manually-merged");
        assert_eq!(sent["merge_commit_id"], SHA);
    }

    /// Without a commit there is nothing for the server to record; refused locally, exit 2.
    #[test]
    fn manually_merged_without_commit_is_a_usage_error_and_sends_nothing() {
        let err =
            Strategy::resolve(&args(&["gea", "-s", "manually-merged"])).expect_err("no commit");
        assert!(matches!(err.kind(), ErrorKind::Usage(m) if m.contains("--commit")), "{err:?}");
        assert_eq!(err.exit_code(), 2);
    }

    /// Bug this prevents: `--commit` silently ignored by a squash, so the user believes they
    /// recorded something they did not.
    #[test]
    fn commit_with_another_style_is_a_usage_error() {
        for words in [
            &["gea", "--squash", "--commit", SHA][..],
            &["gea", "-s", "rebase", "--commit", SHA][..],
            &["gea", "--commit", SHA][..],
        ] {
            let err = Strategy::resolve(&args(words)).expect_err("a commit with no manual merge");
            assert!(
                matches!(err.kind(), ErrorKind::Usage(m) if m.contains("manually-merged")),
                "{words:?}: {err:?}"
            );
        }
    }

    /// A branch name is refused by clap, before the runtime exists: Gitea would resolve it to
    /// wherever the branch points now, which is not what a manual merge should record.
    #[test]
    fn a_branch_name_is_refused_as_a_commit_at_parse_time() {
        #[derive(Debug, clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        let err = <Harness as clap::Parser>::try_parse_from([
            "gea",
            "-s",
            "manually-merged",
            "--commit",
            "main",
        ])
        .expect_err("a branch is not a commit id");
        assert!(err.to_string().contains("git rev-parse"), "{err}");
    }

    /// Bug this prevents: `-s manually-merged --auto` printing "will be merged once its checks
    /// pass" about a pull request Gitea had already recorded as merged — its manual path returns
    /// before the auto-merge schedule is ever consulted.
    #[test]
    fn auto_with_a_manual_merge_is_refused() {
        let err =
            Strategy::resolve(&args(&["gea", "-s", "manually-merged", "--commit", SHA, "--auto"]))
                .expect_err("nothing to wait for");
        assert!(matches!(err.kind(), ErrorKind::Usage(m) if m.contains("--auto")), "{err:?}");
        assert_eq!(
            Strategy::resolve(&args(&["gea", "--squash", "--auto"])).expect("a scheduled squash"),
            Strategy::Merge { style: MergeStyle::Squash, when: When::ChecksPass }
        );
    }

    /// A manual merge sends what Gitea's manual path reads and nothing it would ignore.
    #[test]
    fn a_manual_merge_body_carries_no_flags_the_server_ignores() {
        let a = args(&["gea", "-s", "manually-merged", "--commit", SHA, "-d", "--subject", "x"]);
        let json = serde_json::to_value(merge_body(&a, &Strategy::resolve(&a).expect("valid")))
            .expect("serialisable");
        assert_eq!(json["do"], "manually-merged");
        for ignored in
            ["delete_branch_after_merge", "merge_when_checks_succeed", "merge_title_field"]
        {
            assert!(json.get(ignored).is_none_or(serde_json::Value::is_null), "{ignored}: {json}");
        }
    }

    fn found(head_ref: &str, head_repo: Option<&str>) -> common::Found {
        use gitea_core::types::ids::IssueIndex;
        use gitea_model::{PrBranchInfo, Repository};
        common::Found {
            slug: RepoSlug::new("them", "proj"),
            pr: PullRequest {
                number: IssueIndex::new(7),
                head: Some(PrBranchInfo {
                    r#ref: head_ref.to_owned(),
                    label: head_ref.to_owned(),
                    repo: head_repo.map(|full| Repository {
                        full_name: full.to_owned(),
                        ..Repository::default()
                    }),
                    ..PrBranchInfo::default()
                }),
                ..PullRequest::default()
            },
        }
    }

    /// Bug this prevents: `-d` on a manual merge leaving the remote head branch behind — Gitea's
    /// manual path returns before its branch deletion — while the local branch was pruned as if
    /// it were gone. gea deletes it itself, but only in the pull request's own repository.
    #[test]
    fn delete_branch_on_a_manual_merge_names_the_head_in_this_repository_only() {
        let manual = args(&["gea", "-s", "manually-merged", "--commit", SHA, "-d"]);
        let strategy = Strategy::resolve(&manual).expect("valid");
        // Case-insensitively the same repository: Gitea's names are.
        assert_eq!(
            head_to_delete(&manual, &strategy, &found("topic", Some("Them/Proj"))).expect("ok"),
            Some("topic".to_owned())
        );
        let err = head_to_delete(&manual, &strategy, &found("topic", Some("alice/proj")))
            .expect_err("a fork's branch is not deleted as a side effect");
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("drop -d"), "{err}");
        assert!(head_to_delete(&manual, &strategy, &found("topic", None)).is_err(), "deleted fork");
        // AGit has no head branch: nothing to delete, and nothing to refuse.
        let mut agit = found("refs/pull/7/head", None);
        if let Some(h) = agit.pr.head.as_mut() {
            h.label = String::new();
        }
        assert_eq!(head_to_delete(&manual, &strategy, &agit).expect("ok"), None);

        // Without -d, or on a real merge (the server deletes it), there is nothing for gea to do.
        let no_d = args(&["gea", "-s", "manually-merged", "--commit", SHA]);
        let s = Strategy::resolve(&no_d).expect("valid");
        assert_eq!(
            head_to_delete(&no_d, &s, &found("topic", Some("them/proj"))).expect("ok"),
            None
        );
        let squash = args(&["gea", "--squash", "-d"]);
        let s = Strategy::resolve(&squash).expect("valid");
        assert_eq!(
            head_to_delete(&squash, &s, &found("topic", Some("alice/proj"))).expect("ok"),
            None
        );
    }

    #[test]
    fn an_ordinary_merge_sends_no_merge_commit_id() {
        let a = args(&["gea", "--squash"]);
        let body = merge_body(&a, &Strategy::resolve(&a).expect("plain squash"));
        let json = serde_json::to_value(&body).expect("serialisable");
        assert_eq!(json["do"], "squash");
        assert!(json.get("merge_commit_id").is_none_or(serde_json::Value::is_null), "{json}");
    }
}
