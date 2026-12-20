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
use crate::cmd::diff_view::{Dest, DiffKind, for_output, sanitize_line};
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show a pull request diff.

Terminal escape sequences are displayed as caret notation.
--allow-escape-sequences disables this protection; use it only for trusted content.
A --patch saved with --output (or given --allow-escape-sequences) is the server's exact bytes,
without caret notation or color, so it applies with git am. A piped --patch is defanged like
a diff, because a pipe often ends on a terminal.
Color is controlled by the global --color option.

  gea pr diff
  gea pr diff 42 --name-only
  gea pr diff --patch --output change.patch
  gea pr diff --color always | less -R")]
pub struct Args {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// List the changed file names instead of the diff
    #[arg(long, conflicts_with = "patch")]
    pub name_only: bool,

    /// Produce a patch rather than a diff. Its exact bytes, for `git am`, come with --output FILE
    /// or --allow-escape-sequences; elsewhere it is defanged
    #[arg(long)]
    pub patch: bool,

    /// Include binary file changes, so the diff applies with `git apply`
    #[arg(long)]
    pub binary: bool,

    /// Print escape sequences in the diff verbatim. See this command's help for why you would not
    #[arg(long)]
    pub allow_escape_sequences: bool,
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, args: &Args, emit: &mut Emit) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;

    if args.name_only {
        // Opened before the first name: a pull request that changes no file still replaces
        // `--output`'s file with its empty list.
        emit.nothing()?;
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
            emit.line(&sanitize_line(&file.filename, args.allow_escape_sequences))?;
        }
        return Ok(());
    }

    let mut query = gitea_client::query::RepoDownloadPullDiffOrPatchQuery::default();
    if args.binary {
        query = query.with_binary(true);
    }
    let kind = DiffKind::from_patch_flag(args.patch);
    // As bytes: a patch is written as the server sent it (see `diff_view::for_output`).
    let body = api
        .pull_diff_bytes(&found.slug.owner, &found.slug.name, found.index(), kind.route(), &query)
        .await?;
    let out = for_output(&body, rt.term(), kind, Dest::of(globals), args.allow_escape_sequences);
    emit.render_text(|w| w.write_all(&out))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// **Security.** Bug this prevents: a file name holding a newline printing as two names, one
    /// of them a file the pull request does not touch.
    #[test]
    fn a_name_only_line_is_one_file() {
        use crate::cmd::support::testing;
        use gitea_core::http::transport::Canned;
        let fake = testing::on(
            testing::on(
                testing::transport(),
                "GET",
                "/api/v1/repos/o/r/pulls/5",
                Canned::json(200, r#"{"number":5}"#),
            ),
            "GET",
            "/api/v1/repos/o/r/pulls/5/files",
            testing::one_page(r#"[{"filename":"a.txt\nevil.rs"}]"#),
        );
        let argv = ["pr", "diff", "5", "--name-only", "-R", "o/r"];
        let (result, out) =
            testing::run_captured(&argv, std::sync::Arc::new(fake), testing::checkout);
        result.unwrap();
        assert_eq!(out, "a.txt^Jevil.rs\n");
    }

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
}
