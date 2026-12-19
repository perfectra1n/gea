//! `gea repo clone` — clone, then wire up the remotes a contributor actually needs.
//!
//! `git clone` on its own is one command and needs no wrapper. What earns this its place is the
//! part everybody does by hand afterwards, and half of them get wrong: when the thing you cloned
//! is a **fork**, add an `upstream` remote pointing at the parent and record that `upstream` — not
//! `origin` — is the repository `gea` commands are about.
//!
//! That last step is the one that matters. Without it `gea pr create` in a fresh fork clone
//! targets the fork, opening a pull request from a branch to itself; the resolver's remote-name
//! scoring (`upstream` 3, `origin` 1, see `gitea_core::context`) is what fixes it, and this
//! command is what puts the `upstream` remote there for it to score.

use std::ffi::OsString;
use std::path::PathBuf;

use clap::Args as ClapArgs;
use gitea_core::context::git::{CloneSpec, FetchSpec};
use gitea_core::context::{RESOLVED_BASE, resolved_key};
use gitea_core::{Result, types::RepoSlug};
use gitea_model::Repository;

use super::protocol::{ProtocolArgs, remote_url};

use crate::args::{DefaultOwner, RepoArg};
use crate::cmd::support;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Clone a repository.

Accepts owner/name, a name in your account, or a URL. For forks, adds the parent
as `upstream` and uses it as the default base for pull requests.
Arguments after -- are passed to git clone.

  gea repo clone gitea/gitea
  gea repo clone my-thing ~/src/my-thing
  gea repo clone gitea/gitea -- --depth 1 --filter=blob:none")]
pub struct Args {
    /// `owner/name`, a bare name in your own account, or a URL
    #[arg(value_name = "REPOSITORY")]
    pub repo: RepoArg,

    /// Directory to clone into. Defaults to the repository name
    #[arg(value_name = "DIRECTORY")]
    pub directory: Option<PathBuf>,

    /// Name for the remote added for a fork's parent
    #[arg(long, value_name = "NAME", default_value = "upstream")]
    pub upstream_name: String,

    #[command(flatten)]
    pub protocol: ProtocolArgs,

    /// Extra arguments for `git clone`
    #[arg(last = true, value_name = "GIT-ARGS")]
    pub git_args: Vec<OsString>,
}

pub async fn run(rt: &Runtime, args: &Args) -> Result<()> {
    let api = support::api(rt);
    let slug = args.repo.complete(rt.host(), &api, DefaultOwner::Me).await?;
    let repo = api.repo().get(&slug.owner, &slug.name).await?;
    clone(rt, args, &slug, &repo)
}

fn clone(rt: &Runtime, args: &Args, slug: &RepoSlug, repo: &Repository) -> Result<()> {
    // The directory is always passed to `git clone` explicitly, even when it is the one git
    // would have chosen anyway. That is what makes the work tree's location *known* rather than
    // guessed: `-- --bare` and `-- --separate-git-dir` move where a clone lands, and wiring
    // remotes into the wrong directory would be worse than not wiring them at all.
    let protocol = args.protocol.resolve(rt);
    let ssh_host = rt.remote_target().ssh_host;
    let url = remote_url(repo, protocol, ssh_host);
    let spec = CloneSpec::new(&url)
        .into_dir(args.directory.clone().unwrap_or_else(|| PathBuf::from(&repo.name)))
        .with_extra(args.git_args.iter().cloned());
    rt.learn_instance_root(repo);
    let dir = rt.git().clone_repo(&spec)?;
    let git = rt.git_in(&dir);

    if !repo.fork {
        return Ok(());
    }
    // `parent` is only populated on a single-repository GET, which is why this command fetches
    // the repository rather than trusting whatever the caller already had.
    let Some(parent) = repo.parent.as_deref() else {
        support::note(rt.term(), &format!("{slug} is a fork, but the API did not name its parent"));
        return Ok(());
    };

    let upstream = &args.upstream_name;
    if git.remote_exists(upstream)? {
        support::note(rt.term(), &format!("remote {upstream} already exists; leaving it alone"));
    } else {
        git.remote_add(upstream, &remote_url(parent, protocol, ssh_host))?;
        // `--filter=blob:none` style clones do not want a full upstream fetch, and a `git fetch`
        // that fails must not fail the clone: the remote is configured either way, and the next
        // `git fetch upstream` will report the problem in context. Captured rather than shown,
        // because a progress meter followed by "could not fetch" reads as a crash.
        if git.fetch(&FetchSpec::new(upstream).quiet()).is_err() {
            support::note(
                rt.term(),
                &format!("could not fetch {upstream}; the remote is configured"),
            );
        }
    }

    // The point of the whole exercise: pull requests belong to the parent.
    git.config_set_local(&resolved_key(upstream), RESOLVED_BASE)?;
    support::note(
        rt.term(),
        &format!(
            "{} added as {upstream}, and set as the base repository for gea commands",
            parent.full_name
        ),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: `gea repo clone o/r -- --depth 1` treating `--depth` as one of our own
    /// flags and failing with "unexpected argument".
    #[test]
    fn git_arguments_after_a_double_dash_are_passed_through() {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        let h = <Harness as clap::Parser>::try_parse_from([
            "gea",
            "o/r",
            "dir",
            "--",
            "--depth",
            "1",
            "--filter=blob:none",
        ])
        .expect("parses");
        assert_eq!(h.args.repo.to_string(), "o/r");
        assert_eq!(h.args.directory.as_deref(), Some(std::path::Path::new("dir")));
        assert_eq!(h.args.git_args, ["--depth", "1", "--filter=blob:none"]);
    }
}
