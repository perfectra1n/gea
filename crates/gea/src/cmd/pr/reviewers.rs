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
use gitea_core::types::RepoSlug;
use gitea_core::types::ids::IssueIndex;
use gitea_model::PullReviewRequestOptions;

use crate::args::{Principal, resolve_users};
use crate::cmd::protection::{TeamUse, check_teams_for};

/// Refuse, before any write, a team that cannot review in `slug` (see the module docs).
pub async fn check(api: &Api, slug: &RepoSlug, who: &[&Principal]) -> Result<()> {
    check_teams_for(api, slug, who, TeamUse::Review).await
}

/// Ask `who` to review pull request `index`. Nothing is sent when `who` is empty.
///
/// The teams are expected to have passed [`check`] already, before the caller wrote anything
/// else; they are not checked again here.
pub async fn request(
    api: &Api,
    slug: &RepoSlug,
    index: IssueIndex,
    who: &[Principal],
) -> Result<()> {
    let Some(body) = options(api, who).await? else { return Ok(()) };
    api.repo()
        .create_pull_review_requests(&slug.owner, &slug.name, index.get(), &body)
        .await
        .map(|_| ())
}

/// Withdraw the review requests of `who` from pull request `index`. Nothing is sent when `who` is
/// empty.
pub async fn withdraw(
    api: &Api,
    slug: &RepoSlug,
    index: IssueIndex,
    who: &[Principal],
) -> Result<()> {
    let Some(body) = options(api, who).await? else { return Ok(()) };
    api.repo().delete_pull_review_requests(&slug.owner, &slug.name, index.get(), &body).await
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
        request(&api, &slug, IssueIndex::new(5), &who(&["bob", "acme/core"])).await.unwrap();
        request(&api, &slug, IssueIndex::new(5), &who(&["acme/core"])).await.unwrap();
        request(&api, &slug, IssueIndex::new(5), &[]).await.unwrap();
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
        let fake = testing::on(fake, "POST", "/api/v1/repos/acme/r/pulls", Canned::json(201, PR));
        let fake = testing::on(fake, "POST", REQUESTS, Canned::json(201, "[]"));
        Arc::new(testing::on(fake, "DELETE", REQUESTS, testing::empty()))
    }

    fn create(fake: &Arc<gitea_core::http::FakeTransport>, extra: &[&str]) -> Result<()> {
        let mut argv =
            vec!["pr", "create", "-R", "acme/r", "--title", "t", "-b", "b", "-B", "main"];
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
        let argv = ["pr", "create", "-R", "acme/r", "-e", "-B", "main", "-r", "other/core"];
        let err = testing::run_argv(&argv, fake.clone(), testing::checkout).expect_err("refused");
        assert!(err.to_string().contains("review pull requests in acme/r"), "{err}");
        assert!(testing::calls(&fake, "POST", "/api/v1/repos/acme/r/pulls").is_empty());
    }
}
