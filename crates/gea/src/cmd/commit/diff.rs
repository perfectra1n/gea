//! `gea commit diff`.

use clap::Args as ClapArgs;
use gitea_core::error::Result;

use super::target;
use crate::args::RevArg;
use crate::cmd::diff_view::{self, Dest, DiffFilterArgs, DiffKind};
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show a commit's diff against its first parent, or its patch.

Terminal escape sequences are displayed as caret notation.
--allow-escape-sequences disables this protection; use it only for trusted content.
A --patch that is piped, redirected or saved with --output is written without caret notation
or color, so it applies with git am.
Color is controlled by the global --color option.

--path, --exclude, --name-only, --name-status and --stat work as in `gea pr diff`.

  gea commit diff
  gea commit diff f36d1a7
  gea commit diff f36d1a7 --path docs/ --name-status
  gea commit diff v1.2.0 --patch > v1.2.0.patch
  gea commit diff main --color always | less -R")]
pub struct Args {
    /// Branch, tag or commit. Defaults to the branch you are on
    #[arg(value_name = "REF")]
    pub rev: Option<RevArg>,

    /// Produce a `git am`-applicable patch rather than a diff
    #[arg(long)]
    pub patch: bool,

    #[command(flatten)]
    pub filter: DiffFilterArgs,

    /// Print escape sequences in the diff verbatim. See this command's help for why you would not
    #[arg(long)]
    pub allow_escape_sequences: bool,

    /// Open the commit in a browser
    #[arg(short = 'w', long)]
    pub web: bool,
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, a: &Args, emit: &mut Emit) -> Result<()> {
    let api = support::api(rt);
    // The diff route takes a commit id, so a branch or tag is resolved first.
    let rev = target::resolve(rt, globals, &api, a.rev.as_ref()).await?;
    if a.web {
        return support::Interact::of(rt).open(&target::web_page(rt, &rev));
    }
    let kind = DiffKind::from_patch_flag(a.patch);
    let text = api
        .repo()
        .download_commit_diff_or_patch(
            &rev.slug.owner,
            &rev.slug.name,
            rev.sha.as_str(),
            kind.route(),
        )
        .await?;
    emit.text(&diff_view::for_output(
        &text,
        &a.filter,
        rt.term(),
        kind,
        Dest::of(globals),
        a.allow_escape_sequences,
    ))
}
