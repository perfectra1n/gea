//! Review requests: `pr create -r` and `pr edit --add-reviewer/--remove-reviewer`.
//!
//! A reviewer is a user (`@me` included) or a team, written `ORG/TEAM` as `gh` writes it. Gitea
//! keeps the two in separate fields of one request (`reviewers` and `team_reviewers`, the latter
//! holding bare team names), and only a team of the organization that owns the repository can be
//! asked. So the teams are checked before anything is written: a team of another organization, or
//! any team on a repository a user owns, is a usage error with no request sent. A half with nobody
//! in it is left out of the body rather than sent as `[]`.

use gitea_client::Api;
use gitea_core::Result;
use gitea_core::error::render::command_with;
use gitea_core::types::RepoSlug;
use gitea_core::types::ids::IssueIndex;
use gitea_model::{PullReview, PullReviewRequestOptions};

use crate::args::{Principal, resolve_users};
use crate::cmd::protection::{TeamUse, check_teams_for};
use crate::cmd::support::follow_ups::FollowUps;

/// Refuse, before any write, a team that cannot review in `slug` (see the module docs).
pub async fn check(api: &Api, slug: &RepoSlug, who: &[&Principal]) -> Result<()> {
    check_teams_for(api, slug, who, TeamUse::Review).await
}

/// Which way a review request goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ask {
    /// Ask for a review.
    Request,
    /// Withdraw the request.
    Withdraw,
}

/// Ask (or stop asking) the reviewers in `body`, resolved before anything was written, to review
/// pull request `index`: a step in `steps`, so a failure is reported with what was done before it
/// and the `gea api` call that redoes it (no porcelain verb asks for a review). `None` asks
/// nobody and records nothing. `Ok(true)` when a request was sent and succeeded.
pub async fn step(
    api: &Api,
    slug: &RepoSlug,
    index: IssueIndex,
    ask: Ask,
    body: Option<&PullReviewRequestOptions>,
    steps: &mut FollowUps,
) -> Result<bool> {
    let Some(body) = body else { return Ok(false) };
    let (o, r, n) = (&slug.owner, &slug.name, index.get());
    let sent = match ask {
        Ask::Request => api.repo().create_pull_review_requests(o, r, n, body).await.map(drop),
        Ask::Withdraw => api.repo().delete_pull_review_requests(o, r, n, body).await,
    };
    let host = steps.repo().and_then(|repo| repo.host.as_deref());
    let path = format!("repos/{slug}/pulls/{index}/requested_reviewers");
    let users = body.reviewers.iter().flatten();
    let teams = body.team_reviewers.iter().flatten();
    let words = match ask {
        Ask::Request => "api",
        Ask::Withdraw => "api -X DELETE",
    };
    let retry = command_with(words, &[&path], host, None);
    let retry = users
        .clone()
        .fold(retry, |cmd, login| cmd.flag_value("-f", &format!("reviewers[]={login}")));
    let retry = teams
        .clone()
        .fold(retry, |cmd, team| cmd.flag_value("-f", &format!("team_reviewers[]={team}")));
    let who: Vec<&str> = users.chain(teams).map(String::as_str).collect();
    let what = match ask {
        Ask::Request => format!("ask {} to review", who.join(", ")),
        Ask::Withdraw => format!("withdraw the review request of {}", who.join(", ")),
    };
    steps.record(what, retry, sent)
}

/// The reviews of `found`, which [`nothing_withdrawn`] reads, when there are `withdrawn`
/// requests to judge; none, and no request, otherwise.
///
/// Read only for that note: when they cannot be, `None` (said under `--debug`), and the
/// withdrawal goes ahead without it.
pub async fn reviews_for(
    rt: &crate::runtime::Runtime,
    api: &Api,
    found: &super::common::Found,
    withdrawn: &[String],
) -> Option<Vec<PullReview>> {
    if withdrawn.is_empty() {
        return Some(Vec::new());
    }
    let query = gitea_client::query::RepoListPullReviewsQuery::default();
    let (o, r) = (&found.slug.owner, &found.slug.name);
    let reviews = api.repo().list_pull_reviews(o, r, found.index(), &query);
    futures::TryStreamExt::try_collect(reviews)
        .await
        .map_err(|e| {
            let n = found.pr.number;
            rt.trace(&format!("reviews of #{n} not read, so no note on withdrawals: {e}"));
        })
        .ok()
}

/// What a withdrawal of `withdrawn`'s review requests on #`number` did not do, by `reviews`, the
/// pull request's reviews read before it.
///
/// Gitea's `RemoveReviewRequest` (28.4) withdraws only when a reviewer's latest approval, change
/// request or review request (`GetReviewByIssueIDAndUserID`; a comment does not count) is a
/// request. Otherwise it does nothing and answers 204: the reviewer had already reviewed, or, with
/// none of the three, was never asked.
pub fn nothing_withdrawn(
    withdrawn: &[String],
    reviews: &[PullReview],
    number: IssueIndex,
) -> Vec<String> {
    use gitea_model::ReviewStateType as S;
    withdrawn
        .iter()
        .filter_map(|login| {
            let latest = reviews
                .iter()
                .filter(|r| r.team.is_none())
                .filter(|r| r.user.as_ref().is_some_and(|u| u.login.eq_ignore_ascii_case(login)))
                .filter(|r| matches!(r.state, S::Approved | S::RequestChanges | S::RequestReview))
                .max_by_key(|r| r.id.get());
            match latest.map(|r| &r.state) {
                Some(S::RequestReview) => None,
                Some(_) => Some(format!(
                    "{login} had already reviewed #{number}; there was no request to withdraw"
                )),
                None => Some(format!(
                    "{login} was not asked to review #{number}; there was no request to withdraw"
                )),
            }
        })
        .collect()
}

/// The request body for `who`: logins (one `GET /user` for any number of `@me`) and team names,
/// each half `None` when empty; `None` overall when there is nobody.
pub async fn options(api: &Api, who: &[Principal]) -> Result<Option<PullReviewRequestOptions>> {
    if who.is_empty() {
        return Ok(None);
    }
    let (users, teams) = Principal::split(who);
    let users: Vec<_> = users.into_iter().cloned().collect();
    let logins = resolve_users(api, &users).await?;
    Ok(Some(PullReviewRequestOptions {
        reviewers: (!logins.is_empty()).then_some(logins),
        team_reviewers: (!teams.is_empty())
            .then(|| teams.iter().map(|t| t.team().to_owned()).collect()),
    }))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gitea_core::http::transport::Canned;

    use super::*;
    use crate::cmd::support::testing;

    fn who(list: &[&str]) -> Vec<Principal> {
        list.iter().map(|s| s.parse().expect("a principal")).collect()
    }

    #[tokio::test]
    async fn users_and_teams_go_to_their_own_fields_and_empty_halves_are_left_out() {
        let route = "/api/v1/repos/acme/r/pulls/5/requested_reviewers";
        let fake =
            Arc::new(testing::on(testing::transport(), "POST", route, Canned::json(201, "[]")));
        let api = testing::api(fake.clone());
        let slug = RepoSlug::new("acme", "r");
        let mut steps = FollowUps::new("#5", crate::cmd::support::follow_ups::Carry::default());
        for who in [who(&["bob", "acme/core"]), who(&["acme/core"]), Vec::new()] {
            let body = options(&api, &who).await.unwrap();
            let n = IssueIndex::new(5);
            step(&api, &slug, n, Ask::Request, body.as_ref(), &mut steps).await.unwrap();
        }
        assert!(steps.is_done());
        let sent: Vec<serde_json::Value> = testing::calls(&fake, "POST", route)
            .iter()
            .map(|c| serde_json::from_str(&c.body_str()).expect("json"))
            .collect();
        assert_eq!(
            sent,
            [
                serde_json::json!({"reviewers": ["bob"], "team_reviewers": ["core"]}),
                serde_json::json!({"team_reviewers": ["core"]}),
            ],
            "nobody, nothing sent"
        );
    }

    // ------------------------------------------------------------ through `pr create` and `pr edit`

    const PR: &str =
        r#"{"number":5,"title":"t","state":"open","html_url":"https://forge.test/acme/r/pulls/5"}"#;
    const REQUESTS: &str = "/api/v1/repos/acme/r/pulls/5/requested_reviewers";

    /// `acme/r`, owned by the organization `acme`, whose one team is `core`; and #5 in it.
    fn org_repo() -> Arc<gitea_core::http::FakeTransport> {
        org_repo_answering(Canned::json(201, "[]"), Canned::json(200, r#"{"login":"me"}"#))
    }

    /// [`org_repo`], whose review requests are answered with `requests`, `GET /user` with `me`,
    /// and `PATCH` of #5 with #5.
    fn org_repo_answering(requests: Canned, me: Canned) -> Arc<gitea_core::http::FakeTransport> {
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/orgs/acme",
            Canned::json(200, r#"{"id":1,"name":"acme"}"#),
        );
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/orgs/acme/teams",
            testing::one_page(r#"[{"id":7,"name":"core"}]"#),
        );
        let fake = testing::on(fake, "GET", "/api/v1/repos/acme/r/pulls/5", Canned::json(200, PR));
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/acme/r/pulls/5/reviews",
            testing::one_page(r#"[{"id":1,"state":"REQUEST_REVIEW","user":{"login":"bob"}}]"#),
        );
        let fake = testing::on(fake, "POST", "/api/v1/repos/acme/r/pulls", Canned::json(201, PR));
        let fake = testing::on(fake, "POST", REQUESTS, requests);
        let fake = testing::on(fake, "GET", "/api/v1/user", me);
        let fake =
            testing::on(fake, "PATCH", "/api/v1/repos/acme/r/pulls/5", Canned::json(200, PR));
        Arc::new(testing::on(fake, "DELETE", REQUESTS, testing::empty()))
    }

    fn create(fake: &Arc<gitea_core::http::FakeTransport>, extra: &[&str]) -> Result<()> {
        let mut argv = vec![
            "pr", "create", "-R", "acme/r", "--title", "t", "-b", "b", "-B", "main", "-H",
            "feature",
        ];
        argv.extend_from_slice(extra);
        testing::run_argv(&argv, fake.clone(), testing::checkout)
    }

    #[test]
    fn create_with_a_team_reviewer_fills_team_reviewers() {
        let fake = org_repo();
        create(&fake, &["-r", "bob", "-r", "acme/core"]).unwrap();
        assert_eq!(
            testing::body(&fake, "POST", REQUESTS),
            serde_json::json!({"reviewers": ["bob"], "team_reviewers": ["core"]})
        );
    }

    /// Bug this prevents: `team_reviewers: []` sent with every user-only review request.
    #[test]
    fn create_without_teams_sends_no_team_reviewers_key() {
        let fake = org_repo();
        create(&fake, &["-r", "bob"]).unwrap();
        assert_eq!(
            testing::body(&fake, "POST", REQUESTS),
            serde_json::json!({"reviewers": ["bob"]})
        );
        // And with no `-r` at all, no review request.
        let fake = org_repo();
        create(&fake, &[]).unwrap();
        assert!(testing::calls(&fake, "POST", REQUESTS).is_empty());
    }

    #[test]
    fn edit_add_and_remove_reviewer_hit_post_and_delete_review_requests() {
        let fake = org_repo();
        let argv = [
            "pr",
            "edit",
            "5",
            "-R",
            "acme/r",
            "--add-reviewer",
            "acme/core",
            "--remove-reviewer",
            "bob",
        ];
        testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap();
        assert_eq!(
            testing::body(&fake, "POST", REQUESTS),
            serde_json::json!({"team_reviewers": ["core"]})
        );
        assert_eq!(
            testing::body(&fake, "DELETE", REQUESTS),
            serde_json::json!({"reviewers": ["bob"]})
        );
        // Reviewers alone are a change: no PATCH, and no "no changes specified".
        assert!(testing::calls(&fake, "PATCH", "/api/v1/repos/acme/r/pulls/5").is_empty());
    }

    /// Bug this prevents: `pr edit 5 --title x --add-reviewer bob` whose review request failed
    /// after the `PATCH` aborted without saying the title had changed. The logins (`@me` too)
    /// are resolved before anything is written; the requests are steps after the `PATCH`, so a
    /// failed one is reported with what was done and the command that redoes it.
    #[test]
    fn a_failed_review_request_after_the_edit_says_what_changed() {
        let refused = Canned::json(422, r#"{"message":"bob is not a collaborator"}"#);
        let fake = org_repo_answering(refused, Canned::json(200, r#"{"login":"me"}"#));
        let argv = ["pr", "edit", "5", "-R", "acme/r", "--title", "x", "--add-reviewer", "bob"];
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).expect_err("partly");
        let said = gitea_core::error::render::render(&e, gitea_core::error::render::Color::Never);
        assert!(said.contains("pull request #5 was updated"), "{said}");
        assert!(said.contains("ask bob to review"), "{said}");
        assert!(said.contains("requested_reviewers") && said.contains("reviewers[]=bob"), "{said}");
        assert_eq!(testing::calls(&fake, "PATCH", "/api/v1/repos/acme/r/pulls/5").len(), 1);

        // `@me` that cannot be resolved stops it before the PATCH.
        let fake = org_repo_answering(Canned::json(201, "[]"), Canned::json(500, "{}"));
        let argv = ["pr", "edit", "5", "-R", "acme/r", "--title", "x", "--add-reviewer", "@me"];
        testing::run_argv(&argv, fake.clone(), testing::checkout).expect_err("no login");
        assert!(testing::calls(&fake, "PATCH", "/api/v1/repos/acme/r/pulls/5").is_empty());
    }

    /// A team of another organization cannot review here, and nothing is written: no pull
    /// request opened, no request sent.
    #[test]
    fn another_orgs_team_is_refused_before_any_write() {
        let fake = org_repo();
        let err = create(&fake, &["-r", "other/core"]).expect_err("another org's team");
        assert_eq!(err.exit_code(), 2, "{err}");
        assert!(err.to_string().contains("review pull requests in acme/r"), "{err}");
        assert!(testing::calls(&fake, "POST", "/api/v1/repos/acme/r/pulls").is_empty());

        let fake = org_repo();
        let argv = ["pr", "edit", "5", "-R", "acme/r", "--title", "x", "--add-reviewer", "other/t"];
        testing::run_argv(&argv, fake.clone(), testing::checkout).expect_err("refused");
        assert!(testing::calls(&fake, "PATCH", "/api/v1/repos/acme/r/pulls/5").is_empty());
        assert!(testing::calls(&fake, "POST", REQUESTS).is_empty());
    }

    #[test]
    fn same_reviewer_added_and_removed_is_refused() {
        let fake = Arc::new(testing::transport());
        let argv = [
            "pr",
            "edit",
            "5",
            "-R",
            "acme/r",
            "--add-reviewer",
            "Bob",
            "--remove-reviewer",
            "bob",
        ];
        let err = testing::run_argv(&argv, fake.clone(), testing::checkout).expect_err("both");
        assert_eq!(err.exit_code(), 2, "{err}");
        assert_eq!(fake.call_count(), 0, "refused before any request");
    }

    /// Validate first: a team that cannot review is refused before the editor would open, so
    /// nobody writes a description only to lose it to a usage error.
    #[test]
    fn a_bad_team_is_refused_before_the_editor_opens() {
        let fake = org_repo();
        let argv = [
            "pr",
            "create",
            "-R",
            "acme/r",
            "-e",
            "-B",
            "main",
            "-H",
            "feature",
            "-r",
            "other/core",
        ];
        let err = testing::run_argv(&argv, fake.clone(), testing::checkout).expect_err("refused");
        assert!(err.to_string().contains("review pull requests in acme/r"), "{err}");
        assert!(testing::calls(&fake, "POST", "/api/v1/repos/acme/r/pulls").is_empty());
    }
}
