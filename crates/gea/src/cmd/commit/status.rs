//! `gea commit status`.

use clap::Args as ClapArgs;
use gitea_core::error::{CheckSubject, Result};

use super::target;
use crate::args::RevArg;
use crate::cmd::status_checks::{self, Checked};
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show the CI checks on a commit: every status posted to it, by Gitea Actions or by external CI.

REF is a branch, a tag or a commit SHA. Without one, uses the tip of the branch you are on as
the server has it, or of the default branch outside a checkout.

Exit codes, as `gea pr checks`: 0 when every check passed or none reported, 1 when one failed,
8 while one is pending. It does not wait; use `gea ci watch` for Actions runs.

  gea commit status
  gea commit status main
  gea commit status f36d1a7 --json state,statuses
  gea commit status v1.2.0; case $? in 0) echo green;; 8) echo waiting;; *) echo red;; esac")]
pub struct Args {
    /// Branch, tag or commit. Defaults to the branch you are on
    #[arg(value_name = "REF")]
    pub rev: Option<RevArg>,
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, a: &Args, emit: &mut Emit) -> Result<()> {
    let api = support::api(rt);
    // Resolved first: the status route answers an unknown commit with "no checks", which would
    // turn a typo into a green exit.
    let rev = target::resolve(rt, globals, &api, a.rev.as_ref()).await?;
    let at = Checked {
        host: rt.host(),
        slug: &rev.slug,
        sha: &rev.sha,
        subject: CheckSubject::Commit { rev: rev.named(), sha: rev.sha.clone() },
        scoped: status_checks::needs_repo_flag(
            rt.repo(globals).ok(),
            &rev.slug,
            globals.host.is_some(),
        ),
    };
    status_checks::show(rt, emit, &api, at).await
}
