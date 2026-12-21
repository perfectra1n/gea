//! `gea pr view` — one pull request, in words.

use clap::Args as ClapArgs;
use gitea_core::Result;

use super::common;
use crate::args::PrSelector;
use crate::cmd::support::render::Blank;
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;
use crate::output::color::{paint, style_by_name};
use crate::output::table::{defang_block, defang_line};
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show a pull request.

Without an argument, uses the pull request for the current branch.

  gea pr view
  gea pr view 42 --comments
  gea pr view my-branch
  gea pr view -w
  gea pr view --json state,mergeable,head")]
pub struct Args {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// Open in a browser instead of printing
    #[arg(short = 'w', long)]
    pub web: bool,

    /// Print the comments too
    #[arg(short = 'c', long)]
    pub comments: bool,
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, args: &Args, emit: &mut Emit) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;

    if args.web {
        return support::Interact::of(rt).open(&support::WebUrl::from_server(&found.pr.html_url));
    }

    let comments = comments_for(&api, &found, args.comments && !emit.machine()).await?;

    emit.one_text(&found.pr, |term| {
        let mut view = common::detail(&found.pr, term, true);
        if args.comments {
            view.push_str(&render_comments(&comments, term));
        }
        view
    })
}

/// The comments, but only when something is going to print them.
///
/// Bug this prevents: `gea pr view 42 -c --json state` paying for a comments request whose answer
/// is then discarded. The machine path renders the pull request alone on the machine path, so `-c` is a
/// display flag and nothing more — and `pr view --json` is the shape a script polls in a loop.
/// `gea issue view` has always returned before its comments fetch; this is the same guard.
///
/// Takes a bare [`Api`](gitea_client::Api) rather than the [`Runtime`] it comes from, so a `FakeTransport` test can
/// assert the request this does *not* make without a network or a config file.
async fn comments_for(
    api: &gitea_client::Api,
    found: &common::Found,
    wanted: bool,
) -> Result<Vec<gitea_model::Comment>> {
    if !wanted {
        return Ok(Vec::new());
    }
    let query = gitea_client::query::IssueGetCommentsQuery::default();
    api.issue().get_comments(&found.slug.owner, &found.slug.name, found.index(), &query).await
}

/// Comments, oldest first, each with its author and age.
///
/// Not routed through `Table`: a comment body is prose of arbitrary length, and a table would
/// truncate it to fit a column — which is the one thing that must not happen to the text somebody is
/// reading the command to see.
fn render_comments(comments: &[gitea_model::Comment], term: &crate::output::Term) -> String {
    let dim = style_by_name("gray").unwrap_or_default();
    let bold = style_by_name("bold").unwrap_or_default();
    if comments.is_empty() {
        return paint(term, dim, "\nNo comments.\n");
    }
    let mut out = String::new();
    for comment in comments {
        let who = comment.user.as_ref().map(|u| defang_line(&u.login)).unwrap_or_default();
        let when = support::render::ago(comment.created_at.as_ref(), Blank::Empty);
        out.push('\n');
        out.push_str(&paint(term, bold, &who));
        // The id is what `pr comment --edit`/`--delete` and `pr attachment --comment` take.
        let id = format!("(comment {})", comment.id);
        let meta = if when.is_empty() { id } else { format!("{when} {id}") };
        out.push_str(&paint(term, dim, &format!(" • {meta}\n")));
        for line in defang_block(&comment.body).lines() {
            out.push_str(&format!("  {line}\n"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing;
    use crate::output::Term;
    use gitea_core::types::ids::{CommentId, IssueIndex};
    use gitea_model::{Comment, PrBranchInfo, PullRequest, StateType, User};

    fn pr() -> PullRequest {
        PullRequest {
            number: IssueIndex::new(42),
            title: "Teach the parser about tabs".to_owned(),
            body: "Fixes #12\n\nThe lexer treated a tab as one column.".to_owned(),
            state: StateType::Open,
            additions: 24,
            deletions: 3,
            user: Some(User { login: "alice".to_owned(), ..User::default() }),
            base: Some(PrBranchInfo { r#ref: "main".to_owned(), ..PrBranchInfo::default() }),
            head: Some(PrBranchInfo {
                r#ref: "tabs".to_owned(),
                label: "alice:tabs".to_owned(),
                ..PrBranchInfo::default()
            }),
            html_url: "https://git.example.org/them/proj/pulls/42".to_owned(),
            ..PullRequest::default()
        }
    }

    /// **Security.** Bug this prevents: a title, a description, a name or a comment escaping
    /// into the terminal as it was sent, so a pull request could retitle the window, clear the
    /// screen or hide text. The description and comments keep their lines.
    #[test]
    fn server_text_reaches_the_terminal_defanged() {
        let h = testing::HOSTILE;
        let who = || Some(User { login: format!("eve{h}"), ..User::default() });
        let hostile = PullRequest {
            title: format!("title{h}"),
            body: format!("first line\nsecond{h}"),
            user: who(),
            labels: vec![gitea_model::Label { name: format!("bug{h}"), ..Default::default() }],
            assignees: vec![User { login: format!("bob{h}"), ..User::default() }],
            milestone: Some(gitea_model::Milestone {
                title: format!("1.0{h}"),
                ..Default::default()
            }),
            html_url: format!("https://git.example.org/o/r/pulls/42{h}"),
            ..pr()
        };
        let comment = Comment {
            id: CommentId::new(7),
            user: who(),
            body: format!("one\ntwo{h}"),
            ..Comment::default()
        };
        for term in [testing::plain_tty(), Term::piped()] {
            let mut out = common::detail(&hostile, &term, true);
            out.push_str(&render_comments(std::slice::from_ref(&comment), &term));
            testing::assert_inert(&out);
            assert!(out.contains("first line\n") && out.contains("one\n"), "{out}");
        }
    }

    #[test]
    fn detail_view_snapshot() {
        insta::assert_snapshot!(common::detail(&pr(), &Term::tty(80), true));
    }

    /// An AGit pull request has no head branch in the repository, which changes what `pr checkout`
    /// and `pr merge -d` can do — so the view has to say so.
    #[test]
    fn an_agit_pull_request_is_labelled_as_one() {
        let agit = PullRequest {
            head: Some(PrBranchInfo {
                r#ref: "refs/pull/42/head".to_owned(),
                ..PrBranchInfo::default()
            }),
            ..pr()
        };
        let out = common::detail(&agit, &Term::tty(80), false);
        assert!(out.contains("AGit"), "{out}");
    }

    /// Bug this prevents: an empty description rendering as a blank gap, so the reader cannot tell
    /// it apart from output that got cut off.
    #[test]
    fn an_empty_body_says_so() {
        let empty = PullRequest { body: String::new(), ..pr() };
        let out = common::detail(&empty, &Term::tty(80), true);
        assert!(out.contains("No description provided."), "{out}");
    }

    fn found() -> common::Found {
        common::Found { slug: gitea_core::types::RepoSlug::new("them", "proj"), pr: pr() }
    }

    /// Bug this prevents — the reported one. `gea pr view 42 -c --json state` fetched the
    /// comments and then threw them away: the machine path prints the pull request alone on the machine
    /// path, so `-c` never reaches a renderer. Two requests for one answer, in the shape a script
    /// polls in a loop. `gea issue view` returns before its comments fetch; this is the same
    /// guard, and this test is what keeps it.
    #[tokio::test]
    async fn the_machine_path_does_not_fetch_comments_it_will_not_print() {
        let fake = std::sync::Arc::new(testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/them/proj/issues/42/comments",
            gitea_core::http::transport::Canned::json(200, "[]"),
        ));
        let api = testing::api_at(testing::EXAMPLE, fake.clone());

        // `-c --json state`: the comments are not wanted, so nothing is asked for.
        assert!(comments_for(&api, &found(), false).await.unwrap().is_empty());
        assert_eq!(fake.call_count(), 0, "--json must not pay for comments: {:?}", fake.calls());

        // ...and the human `-c` still gets them, in one request.
        comments_for(&api, &found(), true).await.unwrap();
        assert_eq!(fake.call_count(), 1);
        assert_eq!(fake.calls()[0].path, "/api/v1/repos/them/proj/issues/42/comments");
    }

    /// Bug this prevents: `pr comment --edit <id>`, `--delete <id>` and `pr attachment
    /// --comment <id>` asking for an id `pr view --comments` never showed. Each comment names
    /// its id, as `issue view --comments` does.
    #[test]
    fn comments_render_with_author_age_and_id() {
        let comments = vec![Comment {
            id: CommentId::new(1234),
            body: "Looks right to me.".to_owned(),
            user: Some(User { login: "bob".to_owned(), ..User::default() }),
            ..Comment::default()
        }];
        let out = render_comments(&comments, &Term::tty(80));
        assert!(out.contains("bob"), "{out}");
        assert!(out.contains("  Looks right to me."), "{out}");
        assert!(out.contains("(comment 1234)"), "{out}");
        assert!(render_comments(&[], &Term::tty(80)).contains("No comments"));
    }
}
