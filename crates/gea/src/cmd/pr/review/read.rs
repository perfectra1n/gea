//! `gea pr review list` and `gea pr review view`: the reviews a pull request has.
//!
//! `list` shows every review, a team's review request included (its reviewer is `org/team`).
//! `view` shows one, with its inline comments under it; a review's comments are also what
//! `gea pr threads --review ID` lists, grouped into threads.

use std::fmt::Write as _;

use clap::Args as ClapArgs;
use gitea_core::Result;
use gitea_core::error::Resource;
use gitea_core::types::ids::ReviewId;
use gitea_model::{PullReview, PullReviewComment};

use super::super::{common, threads};
use crate::args::PrSelector;
use crate::cmd::diff_view::sanitize;
use crate::cmd::support::render::{self, Blank};
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;
use crate::output::Term;
use crate::output::table::Cell;
use crate::output::table::Table;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
List the reviews of a pull request: who reviewed, the verdict, how many inline comments,
and when. Pending reviews are listed for their author only (the server hides others').

  gea pr review list
  gea pr review list 42 --json id,state,user")]
pub struct ListArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// Maximum number of reviews. The long form is the global `--limit`
    #[arg(short = 'L', value_name = "N")]
    pub limit: Option<usize>,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show one review and its inline comments.

  gea pr review view --review 9
  gea pr review view 42 --review 9 --json state,body")]
pub struct ViewArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// The review's id, from `gea pr review list`
    #[arg(long, value_name = "ID", value_parser = crate::args::refusing::<ReviewId>)]
    pub review: ReviewId,
}

pub async fn run_list(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &ListArgs,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let (owner, name, index) = (&found.slug.owner, &found.slug.name, found.index());
    let query = gitea_client::query::RepoListPullReviewsQuery::default();
    let ops = api.repo();
    let fetched = support::fetch(
        globals,
        args.limit,
        ops.list_pull_reviews(owner, name, index, &query),
        |p| ops.list_pull_reviews_page(owner, name, index, &query, p),
    )
    .await?;
    let noun = format!("reviews on #{}", found.pr.number);
    let shown = fetched.counted(&noun);
    let term = *rt.term();
    emit.list(&fetched.items, shown, |t| table(t, &fetched.items, owner, &term))
}

fn table(t: &mut Table, reviews: &[PullReview], owner: &str, term: &Term) {
    t.headers(["ID", "REVIEWER", "STATE", "COMMENTS", "SUBMITTED", "FLAGS"]);
    for r in reviews {
        t.row([
            Cell::name(r.id.to_string()),
            Cell::name(reviewer(r, owner)),
            render::state_cell(term, r.state.as_str()),
            Cell::name(r.comments_count.to_string()),
            Cell::name(render::ago(r.submitted_at.as_ref(), Blank::Dash)),
            Cell::name(render::dash(&flags(r))),
        ]);
    }
}

/// The user, or `org/team` for a review requested of a team of `owner`'s, the base repository's
/// owner ([`common::team_path`]).
pub(crate) fn reviewer(r: &PullReview, owner: &str) -> String {
    if let Some(user) = &r.user {
        return sanitize(&user.login, false);
    }
    match &r.team {
        Some(team) => sanitize(&common::team_path(team, Some(owner)), false),
        None => render::dash(""),
    }
}

/// `stale`, `dismissed`, `official`, as they apply.
fn flags(r: &PullReview) -> String {
    [(r.stale, "stale"), (r.dismissed, "dismissed"), (r.official, "official")]
        .into_iter()
        .filter_map(|(on, word)| on.then_some(word))
        .collect::<Vec<_>>()
        .join(",")
}

pub async fn run_view(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &ViewArgs,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let review = get(&api, &found, args.review).await?;
    if emit.machine() {
        return emit.json(&review);
    }
    let comments = api
        .repo()
        .get_pull_review_comments(
            &found.slug.owner,
            &found.slug.name,
            found.index(),
            args.review.get(),
        )
        .await?;
    emit.text(&detail(&review, &comments, &found.slug.owner, rt.term()))
}

/// One review, by id; a 404 names the review rather than the route.
pub(crate) async fn get(
    api: &gitea_client::Api,
    found: &common::Found,
    id: ReviewId,
) -> Result<PullReview> {
    api.repo()
        .get_pull_review(&found.slug.owner, &found.slug.name, found.index(), id.get())
        .await
        .map_err(|e| missing_review(e, found, id))
}

/// A 404 from a review route, said as review N, a name the headline can show as one; the pull
/// request it was looked for on is the hint.
pub(crate) fn missing_review(
    e: gitea_core::Error,
    found: &common::Found,
    id: ReviewId,
) -> gitea_core::Error {
    // A 404 under a repository that exists reads as "repository or resource"; the pull request
    // was just found, so it is the review.
    if e.answered_not_found() {
        support::not_found(Resource::Review, id, &found.slug)
            .with_hint(format!("#{} has no review {id}", found.pr.number))
    } else {
        e
    }
}

/// The review's fields, its body, then each inline comment as `path:line` and its text.
fn detail(review: &PullReview, comments: &[PullReviewComment], owner: &str, term: &Term) -> String {
    let mut t = Table::new(term);
    let rows: [(&str, Cell); 7] = [
        ("Review", Cell::name(review.id.to_string())),
        ("Reviewer", Cell::name(reviewer(review, owner))),
        ("State", render::state_cell(term, review.state.as_str())),
        ("Submitted", Cell::name(render::ago(review.submitted_at.as_ref(), Blank::Dash))),
        ("Commit", Cell::name(render::dash(&sanitize(&review.commit_id, false)))),
        ("Flags", Cell::name(render::dash(&flags(review)))),
        ("URL", Cell::name(render::dash(&sanitize(&review.html_url, false)))),
    ];
    for (label, value) in rows {
        t.row([Cell::name(label), value]);
    }
    let mut out = t.render_to_string();
    if !review.body.trim().is_empty() {
        out.push('\n');
        out.push_str(&render::markdown(term, &sanitize(&review.body, false)));
        out.push('\n');
    }
    for c in comments {
        let who = c
            .user
            .as_ref()
            .map_or_else(String::new, |u| format!("  {}", sanitize(&u.login, false)));
        let _ = write!(out, "\n{}{who}\n", threads::location(c));
        out.push_str(&render::markdown(term, &sanitize(&c.body, false)));
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gitea_core::http::transport::Canned;

    use crate::cmd::support::testing;

    const PR: &str = r#"{"number":42,"title":"t","state":"open","html_url":"https://forge.test/o/r/pulls/42","head":{"ref":"feature","label":"feature","sha":"abc"},"base":{"ref":"main","label":"main","sha":"def"}}"#;
    const REVIEWS: &str = r#"[{"id":9,"state":"APPROVED","comments_count":0,"user":{"login":"bob"},"official":true},
        {"id":10,"state":"REQUEST_REVIEW","comments_count":0,"team":{"name":"core","organization":{"name":"acme","username":"acme-login"}}},
        {"id":12,"state":"REQUEST_REVIEW","comments_count":0,"team":{"name":"docs"}},
        {"id":11,"state":"COMMENT","comments_count":1,"user":{"login":"carol"},"stale":true,"dismissed":true,"body":"see inline"}]"#;
    const REVIEW: &str = r#"{"id":11,"state":"COMMENT","comments_count":1,"user":{"login":"carol"},"body":"see **inline**","commit_id":"abc","html_url":"https://forge.test/o/r/pulls/42#pullrequestreview-11"}"#;
    const COMMENTS: &str = r#"[{"id":5,"pull_request_review_id":11,"path":"src/a.rs","position":3,"original_position":0,"body":"rename this","user":{"login":"carol"}}]"#;

    fn fake() -> Arc<gitea_core::http::FakeTransport> {
        let f = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/42",
            Canned::json(200, PR),
        );
        let f =
            testing::on(f, "GET", "/api/v1/repos/o/r/pulls/42/reviews", testing::one_page(REVIEWS));
        let f = testing::on(
            f,
            "GET",
            "/api/v1/repos/o/r/pulls/42/reviews/11",
            Canned::json(200, REVIEW),
        );
        let f = testing::on(
            f,
            "GET",
            "/api/v1/repos/o/r/pulls/42/reviews/11/comments",
            Canned::json(200, COMMENTS),
        );
        let f = testing::on(
            f,
            "GET",
            "/api/v1/repos/o/r/pulls/42/reviews/99",
            Canned::json(
                404,
                r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
            ),
        );
        Arc::new(f)
    }

    #[test]
    fn list_columns_and_json() {
        let runs: &[&[&str]] = &[
            &["pr", "review", "list", "42", "-R", "o/r"],
            &["pr", "review", "list", "42", "-R", "o/r", "--json", "id,state"],
        ];
        insta::assert_snapshot!(testing::output_report(runs, &fake(), testing::checkout));
    }

    #[test]
    fn view_shows_comments_under_the_review() {
        let runs: &[&[&str]] = &[
            &["pr", "review", "view", "42", "-R", "o/r", "--review", "11"],
            &["pr", "review", "view", "42", "-R", "o/r", "--review", "11", "--json", "id,body"],
            &["pr", "review", "view", "42", "-R", "o/r", "--review", "99"],
        ];
        insta::assert_snapshot!(testing::output_report(runs, &fake(), testing::checkout));
    }
}
