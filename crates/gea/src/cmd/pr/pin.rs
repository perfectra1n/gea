//! `gea pr pin` and `gea pr unpin`: a pull request at the top of the repository's list.
//!
//! The pin itself is [`crate::cmd::conversation::pin`], shared with `gea issue pin`. A pull
//! request already in the state asked for is left alone, with a note, and exits 0.

use clap::Args as ClapArgs;
use gitea_client::Api;
use gitea_core::Result;
use gitea_model::PullRequest;

use super::common;
use crate::args::PrSelector;
use crate::cmd::conversation::{self, Pinning};
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;
use crate::output::table::{defang_line, defang_prose_line};
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
pub struct PinArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// Where among the pinned pull requests, counting from 1
    #[arg(long, value_name = "N")]
    pub position: Option<i64>,
}

#[derive(Debug, ClapArgs)]
pub struct UnpinArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,
}

pub async fn run_pin(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &PinArgs,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let (pinned, pinning) =
        conversation::pin(&api, &found.slug, found.pr.number, args.position).await?;
    match (pinning, args.position) {
        (Pinning::AlreadyPinned, None) => {
            // Nothing was written: no re-read, and stdout says where it already is rather than
            // that it pinned it.
            let already = format!("is already pinned, at {}", pinned.pin_order);
            emit.one_text(&found.pr, |_| state(&found.pr, &already))
        }
        (Pinning::AlreadyPinned, Some(position)) => {
            // Already pinned: the position is all that changed.
            let pr = reread(&api, &found).await?;
            emit.one_text(&pr, |_| moved(&pr, position))
        }
        (Pinning::Pinned, _) => {
            let pr = reread(&api, &found).await?;
            emit.one_text(&pr, |_| said("Pinned", &pr))
        }
    }
}

pub async fn run_unpin(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &UnpinArgs,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    if found.pr.pin_order == 0 {
        // Nothing was unpinned, so stdout does not say it was.
        return emit.one_text(&found.pr, |_| state(&found.pr, "is not pinned"));
    }
    api.issue().unpin_issue(&found.slug.owner, &found.slug.name, found.index()).await?;
    // Unpinning answers with no body.
    let pr = reread(&api, &found).await?;
    emit.one_text(&pr, |_| said("Unpinned", &pr))
}

/// The pull request after a write that answered with no body.
async fn reread(api: &Api, found: &common::Found) -> Result<PullRequest> {
    api.repo().get_pull_request(&found.slug.owner, &found.slug.name, found.index()).await
}

fn said(verb: &str, pr: &PullRequest) -> String {
    format!(
        "{verb} pull request #{} ({})\n{}\n",
        pr.number,
        defang_prose_line(&pr.title),
        defang_line(&pr.html_url)
    )
}

/// What `pr pin --position` prints for a pull request that was pinned already.
fn moved(pr: &PullRequest, position: i64) -> String {
    format!(
        "Moved pull request #{} ({}) to position {position}\n{}\n",
        pr.number,
        defang_prose_line(&pr.title),
        defang_line(&pr.html_url)
    )
}

/// What `pr pin` or `pr unpin` prints when it changed nothing: the pin state, not an action.
fn state(pr: &PullRequest, is: &str) -> String {
    format!(
        "Pull request #{} ({}) {is}\n{}\n",
        pr.number,
        defang_prose_line(&pr.title),
        defang_line(&pr.html_url)
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gitea_core::http::transport::Canned;

    use crate::cmd::support::testing;

    const PR: &str = "/api/v1/repos/o/r/pulls/5";
    const ISSUE: &str = "/api/v1/repos/o/r/issues/5";

    fn serving(pin_order: i64) -> Arc<gitea_core::http::FakeTransport> {
        let pr = format!(
            r#"{{"number":5,"title":"t","state":"open","pin_order":{pin_order},"html_url":"https://forge.test/o/r/pulls/5"}}"#
        );
        let issue = format!(r#"{{"number":5,"title":"t","pin_order":{pin_order}}}"#);
        let fake = testing::on(testing::transport(), "GET", PR, Canned::json(200, pr));
        let fake = testing::on(fake, "GET", ISSUE, Canned::json(200, issue));
        let fake = testing::on(fake, "POST", &format!("{ISSUE}/pin"), testing::empty());
        let fake = testing::on(fake, "PATCH", &format!("{ISSUE}/pin/1"), testing::empty());
        Arc::new(testing::on(fake, "DELETE", &format!("{ISSUE}/pin"), testing::empty()))
    }

    fn run(fake: &Arc<gitea_core::http::FakeTransport>, argv: &[&str]) -> gitea_core::Result<()> {
        testing::run_argv(argv, fake.clone(), testing::checkout)
    }

    /// `pr pin` is `issue pin`'s read-then-write, on the pull request's number.
    #[test]
    fn pin_reuses_the_issue_pin_logic_and_position() {
        let fake = serving(0);
        run(&fake, &["pr", "pin", "5", "-R", "o/r", "--position", "1"]).unwrap();
        assert_eq!(testing::calls(&fake, "POST", &format!("{ISSUE}/pin")).len(), 1);
        assert_eq!(testing::calls(&fake, "PATCH", &format!("{ISSUE}/pin/1")).len(), 1);

        // Already pinned and no position: nothing written, exit 0.
        let fake = serving(2);
        run(&fake, &["pr", "pin", "5", "-R", "o/r"]).unwrap();
        assert!(testing::calls(&fake, "POST", &format!("{ISSUE}/pin")).is_empty());
    }

    /// Bug this prevents: `pr pin 5 --position 1` on a pull request already pinned saying
    /// "Pinned pull request #5", which it did not do: it moved it. And re-reading the pull request
    /// when nothing was written.
    #[test]
    fn a_pinned_pull_request_given_a_position_is_moved() {
        let fake = serving(2);
        let (result, out) = testing::run_captured(
            &["pr", "pin", "5", "-R", "o/r", "--position", "1"],
            fake.clone(),
            testing::checkout,
        );
        result.unwrap();
        assert!(out.starts_with("Moved pull request #5 (t) to position 1"), "{out}");
        assert!(testing::calls(&fake, "POST", &format!("{ISSUE}/pin")).is_empty());

        let fake = serving(2);
        let (result, out) = testing::run_captured(
            &["pr", "pin", "5", "-R", "o/r"],
            fake.clone(),
            testing::checkout,
        );
        result.unwrap();
        assert!(out.contains("is already pinned, at 2"), "{out}");
        assert_eq!(testing::calls(&fake, "GET", PR).len(), 1, "read once, written nothing");
    }

    #[test]
    fn position_zero_is_refused_before_any_request() {
        let fake = serving(0);
        let err = run(&fake, &["pr", "pin", "5", "-R", "o/r", "--position", "0"]).unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert_eq!(fake.call_count(), 0);
    }

    #[test]
    fn unpin_of_an_unpinned_pr_writes_nothing() {
        let fake = serving(0);
        run(&fake, &["pr", "unpin", "5", "-R", "o/r"]).unwrap();
        assert!(testing::calls(&fake, "DELETE", &format!("{ISSUE}/pin")).is_empty());
        let fake = serving(4);
        run(&fake, &["pr", "unpin", "5", "-R", "o/r"]).unwrap();
        assert_eq!(testing::calls(&fake, "DELETE", &format!("{ISSUE}/pin")).len(), 1);
    }

    /// A hostile title reaches the terminal in caret notation.
    #[test]
    fn the_title_is_defanged() {
        let evil = gitea_model::PullRequest {
            title: "t\u{1b}]0;x\u{7}".to_owned(),
            ..gitea_model::PullRequest::default()
        };
        let text = super::said("Pinned", &evil);
        assert!(!text.contains('\u{1b}') && text.contains("^["), "{text:?}");
        let text = super::state(&evil, "is not pinned");
        assert!(!text.contains('\u{1b}') && text.contains("is not pinned"), "{text:?}");
        assert!(!text.contains("Unpinned"), "an unpin that never happened is not reported");
    }
}
