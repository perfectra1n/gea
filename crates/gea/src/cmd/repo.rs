//! `gea repo` — repositories: create, clone, fork, view, list, edit, archive, sync.
//!
//! Every command here earns its place by one of the four tests in
//! `docs/porcelain-conventions.md`, and most of them by *orchestration*: `repo create --clone
//! --push` is an API call plus four `git` invocations, `repo fork --clone` is a fork plus a clone
//! plus a remote rename plus a `set-default`, and neither is something anybody should have to
//! type out of `gea raw`.
//!
//! Two Gitea-specific things live here and nowhere else:
//!
//! * **`create --mirror-from <url>`.** A *pull* mirror can only be established when the
//!   repository is created — `PATCH /repos/{owner}/{repo}` cannot turn an ordinary repository
//!   into one. So the flag belongs on `create`, and `gea mirror` (a different group) covers push
//!   mirrors and syncing, which *are* editable afterwards.
//! * **`create --object-format sha256`,** likewise irreversible, and `--trust-model`.
//!
//! # Flag names that differ from `gh`, and why
//!
//! The global flags in [`crate::global`] are `clap` globals: they are propagated into every
//! subcommand, and clap answers a duplicate long or short name with a **panic**. So a layer-3
//! command may not declare `--template`, `--force`, `--color`, `--limit`, `--repo`, `--json`, …
//! nor the shorts `-R`, `-q`, `-t`. Where that collides with a `gh` name it is called out in the
//! flag's own help text, so the difference is discoverable at the point of use rather than only
//! in a changelog. `repo create --from-template` and `repo sync -f` are the two here.

pub mod activity;
pub mod archive;
pub mod clone;
pub mod create;
pub mod edit;
pub mod fork;
pub mod list;
pub mod migrate;
pub mod protocol;
pub mod set_default;
pub mod sync;
pub mod templates;
pub mod view;

use clap::{Args as ClapArgs, Subcommand};
use gitea_client::Api;
use gitea_core::Result;
use gitea_core::context::git::GitCtx;
use gitea_core::types::RepoSlug;

use crate::args::{DefaultOwner, RepoArg};
use crate::cmd::support::{Emit, FieldTable, Prepared, in_runtime};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// Create a new repository
    // Boxed: the largest `Args` in the tree, and every command line is one of these enums.
    Create(Box<create::Args>),
    /// Clone a repository locally, wiring up `upstream` for a fork
    Clone(clone::Args),
    /// Fork a repository, and optionally clone it
    Fork(fork::Args),
    /// Import a repository from another forge or a git address
    Migrate(migrate::Args),
    /// Show a repository, with its README on a terminal
    View(view::Args),
    /// List repositories for a user or organization
    List(list::Args),
    /// Delete a repository
    Delete(archive::DeleteArgs),
    /// Rename a repository
    Rename(edit::RenameArgs),
    /// Change a repository's settings
    Edit(edit::Args),
    /// Archive a repository, making it read-only
    Archive(archive::Args),
    /// Un-archive a repository
    Unarchive(archive::Args),
    /// Bring a fork's branch up to date with its upstream
    Sync(sync::Args),
    /// Record which remote `gea` should treat as the repository
    #[command(name = "set-default")]
    SetDefault(set_default::Args),
    /// Show what happened in a repository: pushes, issues, reviews, releases
    Activity(activity::Args),
    /// List and view the licence templates `repo create --license` takes
    License {
        #[command(subcommand)]
        command: templates::LicenseCmd,
    },
    /// List and view the .gitignore templates `repo create --gitignore` takes
    Gitignore {
        #[command(subcommand)]
        command: templates::GitignoreCmd,
    },
    /// List and view the label sets `repo create --label-set` takes
    #[command(name = "label-set")]
    LabelSet {
        #[command(subcommand)]
        command: templates::LabelSetCmd,
    },
}

impl Cmd {
    /// What the verb's `--json` selects from, answered before anything is built.
    fn fields(&self) -> FieldTable {
        match self {
            Self::Create(_)
            | Self::Fork(_)
            | Self::Migrate(_)
            | Self::View(_)
            | Self::List(_)
            | Self::Edit(_) => FieldTable::Model(gitea_client::fields::FIELDS_REPOSITORY),
            // Notes on stderr, a URL or a slug: these have never read the output flags.
            Self::Clone(_)
            | Self::Delete(_)
            | Self::Rename(_)
            | Self::Archive(_)
            | Self::Unarchive(_)
            | Self::Sync(_)
            | Self::SetDefault(_) => FieldTable::Ignored,
            Self::Activity(_) => FieldTable::Model(gitea_client::fields::FIELDS_ACTIVITY),
            Self::License { command } => command.fields(),
            Self::Gitignore { command } => command.fields(),
            Self::LabelSet { command } => command.fields(),
        }
    }
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    // Before the runtime, so a bad `--json` or `--jq` is a usage error rather than a
    // configuration complaint, and bare `--json` needs neither token nor network.
    let Prepared::Ready(emit) = Emit::prepare(globals, args.command.fields())? else {
        return Ok(());
    };
    // The checks below read only the command line, and run before the runtime exists.
    match &args.command {
        Cmd::Create(a) => {
            create::check(a)?;
            in_runtime(globals, emit, async |rt, out| create::run(rt, globals, a, out).await)
        }
        Cmd::Clone(a) => in_runtime(globals, emit, async |rt, _| clone::run(rt, globals, a).await),
        Cmd::Fork(a) => {
            in_runtime(globals, emit, async |rt, out| fork::run(rt, globals, a, out).await)
        }
        Cmd::Migrate(a) => {
            let target = migrate::validate(a)?;
            in_runtime(globals, emit, async |rt, out| {
                migrate::run(rt, globals, a, &target, out).await
            })
        }
        Cmd::View(a) => {
            in_runtime(globals, emit, async |rt, out| view::run(rt, globals, a, out).await)
        }
        Cmd::List(a) => {
            list::check(a, globals)?;
            let mut picked = None;
            in_runtime(globals, emit, async |rt, out| {
                picked = list::run(rt, globals, a, out).await?;
                Ok(())
            })?;
            // After the list's runtime has ended: each follow-up builds its own.
            picked.map_or(Ok(()), crate::cmd::support::select::Picked::run)
        }
        Cmd::Delete(a) => {
            in_runtime(globals, emit, async |rt, _| archive::run_delete(rt, globals, a).await)
        }
        Cmd::Rename(a) => {
            let target = edit::rename_target(a)?;
            in_runtime(globals, emit, async |rt, out| {
                edit::run_rename(rt, globals, target, out).await
            })
        }
        Cmd::Edit(a) => {
            let body = edit::build(a)?;
            in_runtime(globals, emit, async |rt, out| edit::run(rt, globals, a, &body, out).await)
        }
        Cmd::Archive(a) => {
            in_runtime(globals, emit, async |rt, _| archive::run(rt, globals, a, true).await)
        }
        Cmd::Unarchive(a) => {
            in_runtime(globals, emit, async |rt, _| archive::run(rt, globals, a, false).await)
        }
        Cmd::Sync(a) => in_runtime(globals, emit, async |rt, _| sync::run(rt, globals, a).await),
        Cmd::SetDefault(a) => {
            // The way out of the refusal of a guessed host: it refuses one itself, unnamed.
            crate::cmd::support::in_runtime_deciding_for_itself(globals, emit, async |rt, out| {
                set_default::run(rt, globals, a, out).await
            })
        }
        Cmd::Activity(a) => {
            in_runtime(globals, emit, async |rt, out| activity::run(rt, globals, a, out).await)
        }
        Cmd::License { command } => in_runtime(globals, emit, async |rt, out| {
            templates::run_license(rt, globals, command, out).await
        }),
        Cmd::Gitignore { command } => in_runtime(globals, emit, async |rt, out| {
            templates::run_gitignore(rt, globals, command, out).await
        }),
        Cmd::LabelSet { command } => in_runtime(globals, emit, async |rt, out| {
            templates::run_label_set(rt, globals, command, out).await
        }),
    }
}

// --------------------------------------------------------------------------------- shared helpers

/// The repository a command is about: an argument if given, otherwise resolved context.
///
/// A bare `name` with no `/` is resolved against the authenticated user, which is what makes
/// `gea repo view gea` work — and is the one case that costs an extra request, so it is only
/// paid when the argument really has no owner.
pub async fn target(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    arg: Option<&RepoArg>,
) -> Result<RepoSlug> {
    match arg {
        Some(arg) => {
            arg.complete(rt.certain_host(globals, arg.host())?, api, DefaultOwner::Me).await
        }
        None => Ok(rt.repo(globals)?.slug.clone()),
    }
}

/// The name of the git remote that points at `slug`, if this checkout has one.
///
/// Used by `repo set-default`, `pr create --agit` and `pr checkout`: all three need to talk to the
/// *repository the command is about* through git, and guessing `origin` is wrong in exactly the
/// fork workflow those commands exist for.
pub fn remote_for(rt: &Runtime, slug: &RepoSlug) -> Result<Option<String>> {
    remote_in(rt.git(), rt.remote_target(), slug, RemoteUse::Fetch)
}

/// The remote that pushes to `slug` (by push URL), or why there is none: with a remote that
/// fetches from `slug` but pushes elsewhere, that one is named, where it pushes, and how to push
/// there instead (with several push URLs, all unset first); with none at all, `no_remote`.
/// For the commands that push to a repository: `pr backport`, `pr create --agit`.
pub fn push_remote_or_explain(
    git: &dyn GitCtx,
    host: gitea_core::context::remote_url::RemoteTarget<'_>,
    slug: &RepoSlug,
    no_remote: impl FnOnce() -> gitea_core::Error,
) -> Result<String> {
    use crate::cmd::support;
    use crate::output::table::defang_line;
    if let Some(pushes) = remote_in(git, host, slug, RemoteUse::Push)? {
        return Ok(pushes);
    }
    let Some(fetches) = remote_in(git, host, slug, RemoteUse::Fetch)? else {
        return Err(no_remote());
    };
    use gitea_core::http::redact;
    let remote = git.remotes()?.into_iter().find(|r| r.name == fetches);
    // Every URL said redacted: a remote's can carry a credential (`https://ci:token@…`).
    let pushes: Vec<String> = remote
        .as_ref()
        .map(|r| r.push_urls.iter().map(|u| redact::url(u).into_owned()).collect())
        .unwrap_or_default();
    let url = remote.and_then(|r| r.fetch).unwrap_or_else(|| "URL".to_owned());
    let shown = redact::url(&url);
    // `set-url` needs the URL itself: one redacted is said so, to be put back by hand.
    let redacted = if shown != url {
        format!(" (its credential is shown as {}: put it back)", redact::MASK)
    } else {
        String::new()
    };
    let set = support::git_hint(&["remote", "set-url", "--push", &fetches, &shown]);
    // `set-url --push` changes one push URL: with several, they are all unset first.
    let fix = if pushes.len() > 1 {
        let key = format!("remote.{fetches}.pushurl");
        format!("{} && {set}", support::git_hint(&["config", "--unset-all", &key]))
    } else {
        set
    };
    Err(support::usage(defang_line(&format!(
        "{fetches} fetches from {slug} but pushes to {}, so no remote here pushes there; push it \
         there with `{fix}`{redacted}, or add a remote that does",
        pushes.join(", ")
    ))))
}

/// What a remote is wanted for, which decides the URL that has to name the repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteUse {
    /// Fetching: the fetch URL (`remote.<name>.url`).
    Fetch,
    /// Pushing: the push URL (`remote.<name>.pushurl`, else the URL), as git pushes to it.
    Push,
}

/// [`remote_for`] against an explicit git and host, so it can be tested without a runtime.
///
/// A remote names the repository by the URL git uses for `by`: its fetch URL to fetch, its push
/// URL to push. One that only pushes here fetches from another repository, and the other way
/// round.
///
/// When several remotes name the repository, the current branch's upstream wins over the first
/// one `git remote -v` lists. That order is alphabetical, and an `aaa` remote fetched once and
/// forgotten would otherwise be chosen over the `origin` the user pulls through — and its stale
/// remote-tracking refs are what `pr create --fill` once measured "my commits" against.
pub(crate) fn remote_in(
    git: &dyn GitCtx,
    host: gitea_core::context::remote_url::RemoteTarget<'_>,
    slug: &RepoSlug,
    by: RemoteUse,
) -> Result<Option<String>> {
    use gitea_core::context::remote_url;
    // A one-host key set: we only care whether the *path* names this repository, and which host
    // the command is about was already settled by resolution.
    let keys = [host];
    let names_it = |url: &str| {
        matches!(
            remote_url::resolve(url, &keys),
            remote_url::Resolution::Matched { slug: found, .. } if found.same_repo(slug)
        )
    };
    let matching: Vec<String> = git
        .remotes()?
        .into_iter()
        .filter(|remote| match by {
            RemoteUse::Fetch => remote.fetch.as_deref().is_some_and(names_it),
            // `git remote -v` shows each push URL as git pushes to it (every pushurl, else the
            // URL): one of them naming the repository is enough.
            RemoteUse::Push if remote.push_urls.is_empty() => {
                remote.fetch.as_deref().is_some_and(names_it)
            }
            RemoteUse::Push => remote.push_urls.iter().any(|url| names_it(url)),
        })
        .map(|remote| remote.name)
        .collect();
    if matching.len() > 1
        && let Some(branch) = git.current_branch()?
        && let Some(upstream) = git.config_get(&format!("branch.{branch}.remote"))?
        && matching.contains(&upstream)
    {
        return Ok(Some(upstream));
    }
    Ok(matching.into_iter().next())
}

/// Whether the checkout `git` is in is one of `repo`, so that its branches and commits are that
/// repository's: it was resolved from a remote's URL (a `set-default` pin of `base` included),
/// or some remote points at it. A pin naming `owner/name` is no tie by itself: it counts only
/// when a remote here points at that repository, as a fork's `upstream` does (`gea repo fork`
/// and `gh repo fork` add one), since nothing offline says this checkout's repository is a fork
/// of the one pinned. Without a tie, what is checked out here is not inferred for `repo`.
///
/// An SSH remote whose host is none of the `saved` ones points at `repo` only when that host is
/// an alias ssh resolves to `repo`'s instance (`HostName` in `~/.ssh/config`, read with
/// `ssh -G`) and its `owner/name` is `repo`'s. A matching name on any other host
/// (`git@github.com:o/r`, a mirror) says nothing of the Gitea repository: its branch would pick
/// another repository's pull request.
pub(crate) fn is_checkout_of(
    git: &dyn GitCtx,
    host: gitea_core::context::remote_url::RemoteTarget<'_>,
    saved: &[gitea_core::context::remote_url::RemoteTarget<'_>],
    repo: &gitea_core::context::RepoContext,
) -> Result<bool> {
    use gitea_core::context::{RepoSource, remote_url};
    // Resolved from this checkout's remotes: by their URLs, or a pin of a remote's own URL.
    let resolved_here = match &repo.source {
        RepoSource::Remote { .. } => true,
        RepoSource::GitConfig { value, .. } => value == gitea_core::context::RESOLVED_BASE,
        _ => false,
    };
    if resolved_here || remote_in(git, host, &repo.slug, RemoteUse::Fetch)?.is_some() {
        return Ok(true);
    }
    let remotes = git.remotes()?;
    let urls = remotes.iter().flat_map(|r| r.urls());
    Ok(urls.map(|url| remote_url::resolve(url, saved)).any(|found| match found {
        remote_url::Resolution::UnknownHost { url } => {
            url.is_ssh_like()
                && url.path.parse::<RepoSlug>().is_ok_and(|there| there.same_repo(&repo.slug))
                && ssh_hostname(&url.host).is_some_and(|real| {
                    host.key.same_host(&real, gitea_core::config::HostPart::Hostname)
                })
        }
        _ => false,
    }))
}

/// The host ssh connects to for `alias`: its `HostName` in the user's ssh configuration, as
/// `ssh -G` prints it. `None` when ssh cannot say.
///
/// Asked only as a last resort, for a remote on a host gea does not know whose `owner/name` is
/// the repository's, and once per alias for a run: the answer is kept, so several remotes, or
/// several checks, naming one alias ask once. `ssh -G` connects to nothing, but evaluates the
/// configuration, a `Match exec` included, which runs a command: so it runs with no stdin, in
/// batch mode (it asks nothing), and is given [`SSH_CONFIG_TIMEOUT`] before it is killed and
/// taken for no answer.
#[cfg(not(test))]
fn ssh_hostname(alias: &str) -> Option<String> {
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    static ASKED: Mutex<BTreeMap<String, Option<String>>> = Mutex::new(BTreeMap::new());
    if let Some(known) = ASKED.lock().ok().and_then(|asked| asked.get(alias).cloned()) {
        return known;
    }
    let found = ask_ssh(alias);
    if let Ok(mut asked) = ASKED.lock() {
        asked.insert(alias.to_owned(), found.clone());
    }
    found
}

/// `ssh -G alias`, through `tokio::process` with a timeout, on a thread of its own: this is
/// asked from synchronous code that may be running on the command's runtime, which must not be
/// blocked from inside, and nothing polls. ssh still running at the deadline is killed (the
/// child is dropped with `kill_on_drop`).
#[cfg(not(test))]
fn ask_ssh(alias: &str) -> Option<String> {
    use std::process::Stdio;
    let alias = alias.to_owned();
    let asking = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().ok()?;
        rt.block_on(async {
            let child = tokio::process::Command::new("ssh")
                .args(["-o", "BatchMode=yes", "-G", "--", &alias])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .ok()?;
            let out = tokio::time::timeout(SSH_CONFIG_TIMEOUT, child.wait_with_output())
                .await
                .ok()?
                .ok()?;
            if !out.status.success() {
                return None;
            }
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .find_map(|l| l.strip_prefix("hostname ").map(|h| h.trim().to_owned()))
        })
    });
    asking.join().ok().flatten()
}

/// How long `ssh -G` may take to print its configuration (see [`ssh_hostname`]).
#[cfg(not(test))]
const SSH_CONFIG_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// A unit test reads no ssh configuration: `work-forge` is an alias for `git.example.com`, and
/// every other host is itself.
#[cfg(test)]
fn ssh_hostname(alias: &str) -> Option<String> {
    Some(if alias == "work-forge" { "git.example.com".to_owned() } else { alias.to_owned() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host() -> gitea_core::config::HostKey {
        gitea_core::config::HostKey::parse("git.example.com").unwrap()
    }

    fn target(
        key: &gitea_core::config::HostKey,
    ) -> gitea_core::context::remote_url::RemoteTarget<'_> {
        gitea_core::context::remote_url::RemoteTarget { key, ssh_host: None }
    }

    /// Bug this prevents: `gea repo set-default p/q` in a checkout of o/r making the branch and
    /// the commits here p/q's, and `-R x/y` making them x/y's.
    #[test]
    fn a_checkout_is_of_what_its_remotes_name_not_of_what_was_saved_for_them() {
        let elsewhere = gitea_core::config::HostKey::parse("b.example").unwrap();
        use gitea_core::context::{FakeGit, RepoContext, RepoSource};
        let pinned = |value: &str| RepoSource::GitConfig {
            remote: "origin".to_owned(),
            value: value.to_owned(),
        };
        let remote = || RepoSource::Remote { remote: "origin".to_owned(), score: 1 };
        for (url, source, expected) in [
            ("https://git.example.com/o/r.git", pinned("base"), true),
            ("https://git.example.com/o/r.git", remote(), true),
            ("https://git.example.com/O/R.git", RepoSource::Flag, true),
            ("https://git.example.com/me/r.git", RepoSource::Flag, false),
            // A pin is this checkout's only when a remote here points at what it names: one of
            // me/r pinned to o/r, with no remote for o/r, is no checkout of o/r (a fork's
            // `upstream` remote ties it; see below).
            ("https://git.example.com/me/r.git", pinned("o/r"), false),
            ("https://git.example.com/o/r.git", pinned("o/r"), true),
            // An SSH alias ssh resolves to the instance ties a pin as a URL does.
            ("git@work-forge:o/r.git", pinned("o/r"), true),
            ("git@work-forge:me/r.git", pinned("o/r"), false),
            ("https://github.com/o/r.git", pinned("o/r"), false),
            // An SSH alias ssh resolves to the instance names its repository for `-R` and the
            // environment as a pin does; a matching name on another host (GitHub) does not.
            ("git@work-forge:o/r.git", RepoSource::Flag, true),
            ("git@work-forge:me/r.git", RepoSource::Flag, false),
            ("git@github.com:o/r.git", RepoSource::Env { var: "GEA_REPO".into() }, false),
            ("git@github.com:o/r.git", RepoSource::Flag, false),
            // An SSH remote on another saved host is that host's repository, whatever its name:
            // `-R o/r --host git.example.com` in a checkout of `b.example`'s `o/r`.
            ("git@b.example:o/r.git", RepoSource::Flag, false),
            ("ssh://git@b.example/o/r.git", RepoSource::Env { var: "GEA_REPO".into() }, false),
        ] {
            let git = FakeGit::repo().with_branch("feat").with_remote("origin", url);
            let repo = RepoContext {
                host: host(),
                login: None,
                slug: RepoSlug::new("o", "r"),
                source: source.clone(),
            };
            let here = host();
            let saved = [target(&here), target(&elsewhere)];
            let got = is_checkout_of(&git, target(&here), &saved, &repo).unwrap();
            assert_eq!(got, expected, "{url} {source:?}");
        }
        // A fork, `origin` me/r, pinned to its upstream o/r, which its `upstream` remote names.
        let git = FakeGit::repo()
            .with_branch("feat")
            .with_remote("origin", "https://git.example.com/me/r.git")
            .with_remote("upstream", "https://git.example.com/o/r.git");
        let repo = RepoContext {
            host: host(),
            login: None,
            slug: RepoSlug::new("o", "r"),
            source: pinned("o/r"),
        };
        let here = host();
        assert!(is_checkout_of(&git, target(&here), &[target(&here)], &repo).unwrap());
    }

    /// Bug this prevents: a run URL of the checkout's own repository taking the URL for its only
    /// source, so `run watch <url> --expect-head HEAD` refused `HEAD` as revision syntax only a
    /// checkout resolves, in that very checkout. The checkout's source is kept; another
    /// repository's URL is still the URL's.
    #[test]
    fn a_url_for_the_checkouts_own_repository_keeps_the_checkout() {
        use crate::cmd::support::testing;
        use gitea_core::context::RepoSource;
        crate::runtime::testing::install(crate::runtime::testing::Seam {
            transport: std::sync::Arc::new(testing::transport()),
            git: testing::checkout,
        });
        let globals = crate::global::GlobalOpts::default();
        let rt = crate::runtime::Runtime::new(&globals).unwrap();
        let url = "https://forge.test/o/r/actions/runs/5";
        let here = crate::cmd::support::resolve::repo_for_url(
            &rt,
            &globals,
            url,
            &RepoSlug::new("o", "r"),
        )
        .unwrap();
        assert!(matches!(here.source, RepoSource::Remote { .. }), "{:?}", here.source);
        let there = crate::cmd::support::resolve::repo_for_url(
            &rt,
            &globals,
            url,
            &RepoSlug::new("x", "y"),
        )
        .unwrap();
        assert_eq!(there.source, RepoSource::Url);
        crate::runtime::testing::clear();
    }

    /// Bug this prevents: the usual fork, whose `origin` is the user's `me/r` and which
    /// `gea repo set-default o/r` pinned to the upstream, refused `pr view` and `ci` on the
    /// checked-out branch as "not a checkout of o/r"; and a pin of a repository this checkout's
    /// is no fork of (`set-default p/q` in a checkout of `me/r`) taking the branch here for
    /// p/q's. The pin counts when the server says the remote's repository is a fork of it.
    #[test]
    fn a_fork_pinned_to_its_upstream_is_a_checkout_of_it() {
        use crate::cmd::support::testing;
        use gitea_core::http::transport::Canned;
        let fork = || {
            gitea_core::context::git::FakeGit::repo()
                .with_branch("feature")
                .with_remote("origin", "https://forge.test/me/r.git")
                .with_config("remote.origin.gea-resolved", "o/r")
        };
        let me_r = |parent: &str| {
            testing::on(
                testing::transport(),
                "GET",
                "/api/v1/repos/me/r",
                Canned::json(200, format!(r#"{{"name":"r","owner":{{"login":"me"}}{parent}}}"#)),
            )
        };
        for (parent, tied) in [
            (r#","fork":true,"parent":{"name":"r","owner":{"login":"o"}}"#, true),
            (r#","fork":true,"parent":{"name":"q","owner":{"login":"p"}}"#, false),
            ("", false),
        ] {
            for argv in [&["pr", "view"][..], &["ci"]] {
                let fake = std::sync::Arc::new(me_r(parent));
                let e = testing::run_argv(argv, fake.clone(), fork).unwrap_err();
                let refused = e.to_string().contains("not a checkout of");
                assert_eq!(refused, !tied, "{argv:?} {parent}: {e}");
            }
        }
    }

    /// Bug this prevents: `gea pr merge -R x/y` in a checkout of o/r on `feature` merging x/y's
    /// pull request for its own `feature`; `pr view`, `pr create` and `ci` took the branch the
    /// same way.
    #[test]
    fn a_branch_checked_out_elsewhere_selects_nothing_in_the_repository_named() {
        use crate::cmd::support::testing;
        for argv in [
            &["pr", "merge", "-R", "x/y"][..],
            &["pr", "view", "-R", "x/y"],
            &["pr", "create", "-R", "x/y", "--title", "t", "--body", "b"],
            &["ci", "-R", "x/y"],
            &["api", "repos/{owner}/{repo}/branches/{branch}", "-R", "x/y"],
        ] {
            let fake = std::sync::Arc::new(testing::transport());
            let e = testing::run_argv(argv, fake.clone(), testing::checkout).unwrap_err();
            assert_eq!(e.exit_code(), 2, "{argv:?}: {e}");
            assert!(e.to_string().contains("not a checkout of x/y"), "{argv:?}: {e}");
            assert!(testing::requests(&fake).is_empty(), "{argv:?}");
        }
    }

    /// Bug this prevents (gea#2, fjo#30): two remotes on the same URL, and the alphabetically
    /// first one — fetched once, never again — chosen over the upstream the branch tracks.
    #[test]
    fn the_branchs_upstream_wins_when_several_remotes_name_the_repository() {
        let url = "https://git.example.com/me/proj.git";
        let slug: RepoSlug = "me/proj".parse().unwrap();
        let git = gitea_core::context::git::FakeGit::repo()
            .with_remote("aaa", url)
            .with_remote("origin", url)
            .with_branch("topic")
            .with_config("branch.topic.remote", "origin");
        assert_eq!(
            remote_in(&git, target(&host()), &slug, RemoteUse::Fetch).unwrap().as_deref(),
            Some("origin")
        );
    }

    /// Bug this prevents: a remote that fetches from another repository and only pushes to this
    /// one (`remote.<name>.pushurl`) taken for this repository's remote, so `pr checkout 7`
    /// fetched `refs/pull/7/head` from the other repository and checked out *its* #7. Every caller
    /// fetches through the remote it gets, so only the fetch URL names the repository.
    #[test]
    fn a_remote_that_only_pushes_to_the_repository_is_not_its_remote() {
        let slug: RepoSlug = "me/proj".parse().unwrap();
        let git = gitea_core::context::git::FakeGit::repo().with_split_remote(
            "mirror",
            "https://git.example.com/someone/else.git",
            "https://git.example.com/me/proj.git",
        );
        assert_eq!(remote_in(&git, target(&host()), &slug, RemoteUse::Fetch).unwrap(), None);
        let git = git.with_split_remote(
            "upstream",
            "https://git.example.com/me/proj.git",
            "https://git.example.com/me/fork.git",
        );
        assert_eq!(
            remote_in(&git, target(&host()), &slug, RemoteUse::Fetch).unwrap().as_deref(),
            Some("upstream")
        );
    }

    /// Bug this prevents: a push through the remote whose *fetch* URL names the repository,
    /// when its push URL (`remote.<name>.pushurl`) is another one, so `pr create --agit` and
    /// `pr backport` pushed elsewhere; and a remote that pushes here but fetches from elsewhere
    /// not found for a push at all. A push matches by push URL, a fetch by fetch URL.
    #[test]
    fn a_push_matches_a_remote_by_its_push_url() {
        let slug: RepoSlug = "me/proj".parse().unwrap();
        let git = gitea_core::context::git::FakeGit::repo()
            .with_split_remote(
                "fetches-here",
                "https://git.example.com/me/proj.git",
                "https://git.example.com/me/fork.git",
            )
            .with_split_remote(
                "pushes-here",
                "https://git.example.com/someone/else.git",
                "https://git.example.com/me/proj.git",
            );
        let at = |by| remote_in(&git, target(&host()), &slug, by).unwrap();
        assert_eq!(at(RemoteUse::Fetch).as_deref(), Some("fetches-here"));
        assert_eq!(at(RemoteUse::Push).as_deref(), Some("pushes-here"));
    }

    /// A remote that pushes to several URLs (`pushurl` set more than once) pushes to the
    /// repository when any of them names it.
    #[test]
    fn a_push_matches_any_of_a_remotes_push_urls() {
        let slug: RepoSlug = "me/proj".parse().unwrap();
        let git = gitea_core::context::git::FakeGit::repo().with_push_urls(
            "both",
            "https://git.example.com/someone/else.git",
            &["https://git.example.com/me/fork.git", "https://git.example.com/me/proj.git"],
        );
        let at = |by| remote_in(&git, target(&host()), &slug, by).unwrap();
        assert_eq!(at(RemoteUse::Push).as_deref(), Some("both"));
        assert_eq!(at(RemoteUse::Fetch), None);
    }

    /// An upstream that is some *other* repository — the fork a topic branch is pushed to —
    /// says nothing about which remote names this one, so the first match still stands.
    #[test]
    fn an_upstream_on_another_repository_does_not_override_the_match() {
        let slug: RepoSlug = "me/proj".parse().unwrap();
        let git = gitea_core::context::git::FakeGit::repo()
            .with_remote("fork", "https://git.example.com/you/proj.git")
            .with_remote("upstream", "https://git.example.com/me/proj.git")
            .with_branch("topic")
            .with_config("branch.topic.remote", "fork");
        assert_eq!(
            remote_in(&git, target(&host()), &slug, RemoteUse::Fetch).unwrap().as_deref(),
            Some("upstream")
        );
    }
}

#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use gitea_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const REPO: &str = r#"{"id":1,"name":"r","full_name":"o/r","description":"The thing","owner":{"login":"o"},"private":false,"fork":false,"archived":false,"stars_count":3,"forks_count":1,"open_issues_count":2,"open_pr_counter":1,"default_branch":"main","html_url":"https://forge.test/o/r","clone_url":"https://forge.test/o/r.git","ssh_url":"git@forge.test:o/r.git"}"#;
    const NEW: &str = r#"{"id":2,"name":"n","full_name":"me/n","owner":{"login":"me"},"default_branch":"main","html_url":"https://forge.test/me/n","clone_url":"https://forge.test/me/n.git"}"#;
    const FORK: &str = r#"{"id":3,"name":"r","full_name":"me/r","owner":{"login":"me"},"fork":true,"default_branch":"main","html_url":"https://forge.test/me/r","clone_url":"https://forge.test/me/r.git"}"#;

    fn fake() -> Arc<gitea_core::http::FakeTransport> {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake = t::on(fake, "GET", "/api/v1/user/repos", t::one_page(&format!("[{REPO}]")));
        let fake = t::on(fake, "GET", "/api/v1/users/nobody/repos", t::one_page("[]"));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r", Canned::json(200, REPO));
        let fake = t::on(fake, "PATCH", "/api/v1/repos/o/r", Canned::json(200, REPO));
        let fake = t::on(fake, "POST", "/api/v1/user/repos", Canned::json(201, NEW));
        let fake = t::on(fake, "POST", "/api/v1/repos/o/r/forks", Canned::json(202, FORK));
        let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r", t::empty());
        let fake =
            t::on(fake, "GET", "/api/v1/user", Canned::json(200, r#"{"id":7,"login":"me"}"#));
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/licenses",
            Canned::json(200, r#"[{"key":"MIT","name":"MIT License","url":"u"}]"#),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/licenses/MIT",
            Canned::json(
                200,
                r#"{"key":"MIT","name":"MIT License","url":"u","implementation":"","body":"MIT License\n"}"#,
            ),
        );
        let fake =
            t::on(fake, "GET", "/api/v1/gitignore/templates", Canned::json(200, r#"["Rust"]"#));
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/gitignore/templates/Rust",
            Canned::json(200, r#"{"name":"Rust","source":"/target\n"}"#),
        );
        let fake =
            t::on(fake, "GET", "/api/v1/label/templates", Canned::json(200, r#"["Default"]"#));
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/label/templates/Default",
            Canned::json(
                200,
                r#"[{"name":"Kind/Bug","color":"ee0701","exclusive":true,"description":"Broken"}]"#,
            ),
        );
        Arc::new(fake)
    }

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, and the empty list, per leaf
    /// that prints on stdout; and that the leaves which print nothing there still print nothing.
    #[test]
    fn every_leaf_in_every_output_mode() {
        let runs: &[&[&str]] = &[
            &["repo", "list"],
            &["repo", "list", "--json", "full_name,private"],
            &["repo", "list", "--jq", ".[].name"],
            &["repo", "list", "--json"],
            &["repo", "list", "nobody"],
            &["repo", "list", "nobody", "--json", "name"],
            &["repo", "view", "o/r"],
            &["repo", "view", "o/r", "--json", "full_name,stars_count"],
            &["repo", "view", "o/r", "--jq", ".default_branch"],
            &["repo", "view", "o/r", "--json"],
            &["repo", "create", "n", "--private"],
            &["repo", "create", "n", "--private", "--json", "full_name"],
            &["repo", "create", "n", "--private", "--jq", ".clone_url"],
            &["repo", "create", "n", "--private", "--json"],
            &["repo", "fork", "o/r"],
            &["repo", "fork", "o/r", "--json", "full_name,fork"],
            &["repo", "fork", "o/r", "--jq", ".html_url"],
            &["repo", "fork", "o/r", "--json"],
            &["repo", "edit", "o/r", "--description", "The thing"],
            &["repo", "edit", "o/r", "--description", "The thing", "--json", "description"],
            &["repo", "edit", "o/r", "--description", "The thing", "--jq", ".name"],
            &["repo", "edit", "o/r", "--json"],
            &["repo", "rename", "o/r", "r2"],
            &["repo", "rename", "o/r", "r2", "--json"],
            &["repo", "set-default", "--view"],
            &["repo", "set-default", "--view", "--json"],
            &["repo", "archive", "o/r", "--yes"],
            &["repo", "unarchive", "o/r", "--yes", "--json"],
            &["repo", "delete", "o/r", "--yes"],
            &["repo", "license", "list"],
            &["repo", "license", "list", "--json", "key"],
            &["repo", "license", "list", "--jq", ".[].name"],
            &["repo", "license", "list", "--json"],
            &["repo", "license", "view", "MIT"],
            &["repo", "license", "view", "MIT", "--json", "key,name"],
            &["repo", "gitignore", "list"],
            &["repo", "gitignore", "list", "--json", "name"],
            &["repo", "gitignore", "list", "--json"],
            &["repo", "gitignore", "view", "Rust"],
            &["repo", "gitignore", "view", "Rust", "--jq", ".source"],
            &["repo", "label-set", "list"],
            &["repo", "label-set", "list", "--jq", ".[].name"],
            &["repo", "label-set", "view", "Default"],
            &["repo", "label-set", "view", "Default", "--json", "name,exclusive"],
            &["repo", "label-set", "view", "Default", "--json"],
        ];
        insta::assert_snapshot!(t::output_report(runs, &fake(), t::checkout));
    }

    /// Bug this prevents: a licence or a `.gitignore` reaching a pipe altered, so
    /// `gea repo license view MIT > LICENSE` did not write the file the server holds. The body
    /// is written as it came; on a terminal it is still made inert.
    #[test]
    fn template_bodies_reach_a_pipe_byte_for_byte() {
        let body = "line\r\nx\u{1b}]0;t\u{7}y\rz\n";
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/licenses/MIT",
            Canned::json(200, serde_json::json!({"key": "MIT", "body": body}).to_string()),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/gitignore/templates/Rust",
            Canned::json(200, serde_json::json!({"name": "Rust", "source": body}).to_string()),
        );
        let fake = Arc::new(fake);
        for argv in [["repo", "license", "view", "MIT"], ["repo", "gitignore", "view", "Rust"]] {
            let (result, out) = t::run_captured(&argv, Arc::clone(&fake), t::checkout);
            result.unwrap();
            assert_eq!(out, body, "{argv:?}");
        }
    }

    /// Bug this prevents: the human view landing on stdout when `--output` named a file, so
    /// `--output` worked only for `--json`. Each leaf writes the file exactly what it would
    /// have printed.
    #[test]
    fn the_human_view_honours_output() {
        let fake = fake();
        let runs: &[&[&str]] = &[
            &["repo", "list"],
            &["repo", "view", "o/r"],
            &["repo", "create", "n", "--private"],
            &["repo", "fork", "o/r"],
            &["repo", "rename", "o/r", "r2"],
            &["repo", "set-default", "--view"],
        ];
        for argv in runs {
            let (printed, saved) = t::printed_and_saved(argv, &fake, t::checkout);
            assert!(!printed.is_empty(), "{argv:?} printed nothing to compare");
            assert_eq!(saved, printed, "{argv:?}");
        }
    }
}
