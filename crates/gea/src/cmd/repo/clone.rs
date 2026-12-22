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
use gitea_core::config::{GitProtocol, SshHost};
use gitea_core::context::git::{CloneSpec, FetchSpec, GitCtx};
use gitea_core::context::{RESOLVED_BASE, resolved_key};
use gitea_core::{Result, types::RepoSlug};
use gitea_model::Repository;

use super::protocol::{ProtocolArgs, remote_url};

use crate::args::{DefaultOwner, RepoArg};
use crate::cmd::support;
use crate::global::GlobalOpts;
use crate::output::Term;
use crate::output::table::defang_line;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Clone a repository.

Accepts owner/name, a name in your account, or a URL. For forks, adds the parent
as `upstream` and uses it as the default base for pull requests; --no-upstream
leaves the parent out.
Arguments after -- are passed to git clone.

  gea repo clone gitea/gitea
  gea repo clone my-thing ~/src/my-thing
  gea repo clone gitea/gitea -- --depth 1 --filter=blob:none
  gea repo clone me/fork --no-upstream")]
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

    /// Leave a fork's parent out: no remote for it, and the fork stays the base for gea commands
    #[arg(long, conflicts_with = "upstream_name")]
    pub no_upstream: bool,

    #[command(flatten)]
    pub protocol: ProtocolArgs,

    /// Extra arguments for `git clone`
    #[arg(last = true, value_name = "GIT-ARGS")]
    pub git_args: Vec<OsString>,
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, args: &Args) -> Result<()> {
    let api = support::api(rt);
    let slug = args
        .repo
        .complete(rt.certain_host(globals, args.repo.host())?, &api, DefaultOwner::Me)
        .await?;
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
    let remote = Remote { protocol, ssh_host };
    wire_parent(rt.git_in(&dir).as_ref(), rt.term(), args, remote, (slug, repo))
}

/// How a remote's URL is chosen: the protocol, and the host's `ssh_host` alias.
#[derive(Debug, Clone, Copy)]
struct Remote<'a> {
    protocol: GitProtocol,
    ssh_host: Option<&'a SshHost>,
}

/// For a fork, add its parent as a remote and make it the base for gea commands, unless
/// `--no-upstream` says to leave it out. `git` runs in the new clone.
fn wire_parent(
    git: &dyn GitCtx,
    term: &Term,
    args: &Args,
    remote: Remote<'_>,
    (slug, repo): (&RepoSlug, &Repository),
) -> Result<()> {
    if !repo.fork {
        return Ok(());
    }
    // `parent` is only populated on a single-repository GET, which is why this command fetches
    // the repository rather than trusting whatever the caller already had.
    let Some(parent) = repo.parent.as_deref() else {
        support::note(term, &format!("{slug} is a fork, but the API did not name its parent"));
        return Ok(());
    };

    if args.no_upstream {
        support::note(
            term,
            &format!("{slug} is a fork; leaving {} unconfigured", defang_line(&parent.full_name)),
        );
        return Ok(());
    }

    let upstream = &args.upstream_name;
    if git.remote_exists(upstream)? {
        support::note(term, &format!("remote {upstream} already exists; leaving it alone"));
    } else {
        git.remote_add(upstream, &remote_url(parent, remote.protocol, remote.ssh_host))?;
        // `--filter=blob:none` style clones do not want a full upstream fetch, and a `git fetch`
        // that fails must not fail the clone: the remote is configured either way, and the next
        // `git fetch upstream` will report the problem in context. Captured rather than shown,
        // because a progress meter followed by "could not fetch" reads as a crash.
        if git.fetch(&FetchSpec::new(upstream).quiet()).is_err() {
            support::note(term, &format!("could not fetch {upstream}; the remote is configured"));
        }
    }

    // The point of the whole exercise: pull requests belong to the parent.
    git.config_set_local(&resolved_key(upstream), RESOLVED_BASE)?;
    support::note(
        term,
        &format!(
            "{} added as {upstream}, and set as the base repository for gea commands",
            defang_line(&parent.full_name)
        ),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> Repository {
        Repository {
            name: "proj".to_owned(),
            clone_url: "https://git.example.org/them/proj.git".to_owned(),
            ssh_url: "git@git.example.org:them/proj.git".to_owned(),
            ..Repository::default()
        }
    }

    fn args(words: &[&str]) -> Args {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        <Harness as clap::Parser>::try_parse_from(words).expect("parses").args
    }

    fn fork() -> Repository {
        let parent = Repository { full_name: "them/proj".to_owned(), ..repo() };
        Repository { fork: true, parent: Some(Box::new(parent)), ..repo() }
    }

    #[test]
    fn a_fork_gets_its_parent_as_upstream_and_as_the_base() {
        let git = gitea_core::context::git::FakeGit::repo();
        let slug: RepoSlug = "me/proj".parse().unwrap();
        let https = Remote { protocol: GitProtocol::Https, ssh_host: None };
        let a = args(&["gea", "me/proj"]);
        wire_parent(&git, &Term::piped(), &a, https, (&slug, &fork())).unwrap();
        let lines = git.command_lines().join("\n");
        assert!(lines.contains("remote add upstream"), "{lines}");
        assert_eq!(
            git.config_snapshot().get(&resolved_key("upstream")).map(String::as_str),
            Some(RESOLVED_BASE)
        );
    }

    #[test]
    fn no_upstream_adds_no_remote_for_a_fork() {
        let git = gitea_core::context::git::FakeGit::repo();
        let slug: RepoSlug = "me/proj".parse().unwrap();
        let a = args(&["gea", "me/proj", "--no-upstream"]);
        let https = Remote { protocol: GitProtocol::Https, ssh_host: None };
        wire_parent(&git, &Term::piped(), &a, https, (&slug, &fork())).unwrap();
        assert!(git.command_lines().is_empty(), "{:?}", git.command_lines());
        assert!(git.config_snapshot().is_empty(), "{:?}", git.config_snapshot());
    }

    #[test]
    fn no_upstream_and_a_remote_name_contradict() {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        let both = ["gea", "o/r", "--no-upstream", "--upstream-name", "parent"];
        assert!(<Harness as clap::Parser>::try_parse_from(both).is_err());
    }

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
