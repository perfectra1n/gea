//! `gea pr diff` — the diff, with escape sequences defanged.
//!
//! The text is attacker-controlled, so it goes through [`crate::cmd::diff_view`], which defangs
//! escape sequences unless `--allow-escape-sequences` is given; that module says why.
//!
//! Note that `--color` is the **global** flag: it already means "when to colourise", it is
//! propagated into every command, and declaring a second `--color` here would be a duplicate long
//! name, which clap answers with a panic. So `gea pr diff --color never` works, and there is no
//! per-command flag to keep in step with it.

use clap::Args as ClapArgs;
use futures::StreamExt;
use gitea_core::Result;

use super::common;
use crate::args::PrSelector;
use crate::cmd::diff_view::{self, Dest, DiffFilterArgs, DiffKind, Summary, sanitize};
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show a pull request diff.

Terminal escape sequences are displayed as caret notation.
--allow-escape-sequences disables this protection; use it only for trusted content.
A --patch that is piped, redirected or saved with --output is written without caret notation
or color, so it applies with git am.
Color is controlled by the global --color option.

--path and --exclude keep or leave out files: a file, a directory/, or a glob ('*.rs' is
every Rust file; 'src/*.rs' only those directly in src). --name-only, --name-status and
--stat summarise what is left. None of them applies to --patch.

  gea pr diff
  gea pr diff 42 --name-only
  gea pr diff --path 'src/' --exclude '*.lock' --stat
  gea pr diff --patch > change.patch
  gea pr diff --color always | less -R")]
pub struct Args {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    #[command(flatten)]
    pub filter: DiffFilterArgs,

    /// Produce a `git am`-applicable patch rather than a diff
    #[arg(long)]
    pub patch: bool,

    /// Include binary file changes, so the diff applies with `git apply`
    #[arg(long)]
    pub binary: bool,

    /// Print escape sequences in the diff verbatim. See this command's help for why you would not
    #[arg(long)]
    pub allow_escape_sequences: bool,

    /// Open the pull request's changed files in a browser
    #[arg(short = 'w', long)]
    pub web: bool,
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, args: &Args, emit: &mut Emit) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;

    if args.web {
        return support::Interact::of(rt)
            .open(&support::WebUrl::from_server(&found.pr.html_url).segment("files"));
    }

    if args.filter.summary() == Summary::NameOnly && args.filter.filter().is_empty() {
        // Unfiltered, the names come from the files API, as they always have: the same list
        // `gea pr files` shows. A filtered list reads the diff, which carries both paths of a
        // rename for the filter to match.
        let query = gitea_client::query::RepoGetPullRequestFilesQuery::default();
        let mut stream = api.repo().get_pull_request_files(
            &found.slug.owner,
            &found.slug.name,
            found.index(),
            &query,
        );
        while let Some(item) = stream.next().await {
            let file = item?;
            // Sanitised as well: a *filename* can carry an escape sequence just as a hunk can,
            // and this is the path that would otherwise print it raw.
            emit.line(&sanitize(&file.filename, args.allow_escape_sequences))?;
        }
        return Ok(());
    }

    let mut query = gitea_client::query::RepoDownloadPullDiffOrPatchQuery::default();
    if args.binary {
        query = query.with_binary(true);
    }
    let kind = DiffKind::from_patch_flag(args.patch);
    let text = api
        .repo()
        .download_pull_diff_or_patch(
            &found.slug.owner,
            &found.slug.name,
            found.index(),
            kind.route(),
            &query,
        )
        .await?;

    emit.text(&diff_view::for_output(
        &text,
        &args.filter,
        rt.term(),
        kind,
        Dest::of(globals),
        args.allow_escape_sequences,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `--name-only` and `--patch` are two different outputs; accepting both would silently pick one.
    #[test]
    fn name_only_and_patch_are_mutually_exclusive() {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        assert!(
            <Harness as clap::Parser>::try_parse_from(["gea", "--name-only", "--patch"]).is_err()
        );
    }

    /// A pull request whose diff touches `a.rs`, `docs/x.md` and `b.txt`.
    fn forge() -> std::sync::Arc<gitea_core::http::FakeTransport> {
        use crate::cmd::support::testing as t;
        use gitea_core::http::transport::Canned;
        let pr = r#"{"number":7,"state":"open","html_url":"https://forge.test/o/r/pulls/7"}"#;
        let diff = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-x\n+y\n\
                    diff --git a/docs/x.md b/docs/x.md\n--- a/docs/x.md\n+++ b/docs/x.md\n@@ -1 +1,2 @@\n x\n+z\n\
                    diff --git a/b.txt b/b.txt\nnew file mode 100644\n--- /dev/null\n+++ b/b.txt\n@@ -0,0 +1 @@\n+b\n";
        let fake = t::on(t::transport(), "GET", "/api/v1/repos/o/r/pulls/7", Canned::json(200, pr));
        std::sync::Arc::new(t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/pulls/7.diff",
            Canned::text(200, diff),
        ))
    }

    #[test]
    fn path_exclude_and_summaries_reach_the_pr_diff() {
        use crate::cmd::support::testing as t;
        let run = |extra: &[&str]| {
            let mut argv = vec!["pr", "diff", "7", "-R", "o/r"];
            argv.extend_from_slice(extra);
            let (result, out) = t::run_captured(&argv, forge(), t::checkout);
            result.unwrap_or_else(|e| panic!("{extra:?}: {e}"));
            out
        };
        assert_eq!(run(&["--path", "*.rs", "--name-only"]), "a.rs\n");
        assert_eq!(run(&["--exclude", "docs/", "--name-status"]), "M\ta.rs\nA\tb.txt\n");
        assert!(run(&["--path", "docs/"]).starts_with("diff --git a/docs/x.md"));
        assert!(run(&["--stat"]).ends_with(" 3 files changed, 3 insertions(+), 1 deletion(-)\n"));
    }

    #[test]
    fn a_filter_does_not_apply_to_a_patch() {
        let err = crate::cli::command()
            .try_get_matches_from(["gea", "pr", "diff", "7", "--patch", "--path", "a.rs"])
            .expect_err("filters apply to diffs");
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }
}
