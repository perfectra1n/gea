//! `gea repo set-default` — write down which remote is *the* repository.
//!
//! Repository resolution scores remote names (`upstream` 3, `gitea`/`codeberg` 2, `origin` 1) and
//! a tie at the top is [`ErrorKind::AmbiguousRemote`](gitea_core::ErrorKind::AmbiguousRemote), which names the candidates and stops. This
//! command is the answer to that error, and to its opposite: a checkout where the *highest*-scoring
//! remote is not the one you mean.
//!
//! What it writes is git config `remote.<name>.gea-resolved`, namespaced per remote exactly as
//! `gh` namespaces `gh-resolved`, so both tools live in one clone without fighting. Three values:
//!
//! | value | meaning |
//! | --- | --- |
//! | `base` | this remote's URL *is* the repository |
//! | `owner/name` or `host/owner/name` | the repository, named directly — no URL parsing at all |
//! | `NONE` | stop asking: this checkout has no Gitea repository |
//!
//! The middle form is the escape hatch that matters. A remote whose URL gea cannot place, such as
//! one written through an SSH alias no `ssh_host` names (`git@work-forge:whatever/thing.git`),
//! cannot be parsed into a host and a slug, and `set-default` is how such a checkout is made to
//! work without one — which is why the resolver reads that value *verbatim* rather than looking at
//! the URL again.

use crate::output::table::Cell;
use clap::Args as ClapArgs;
use gitea_core::Result;
use gitea_core::context::{
    RESOLVED_BASE, RESOLVED_NONE, RESOLVED_SUFFIX, remote_score, resolved_key,
};
use gitea_core::types::RepoSlug;

use crate::args::{DefaultOwner, RepoArg};
use crate::cmd::support::usage;
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Set the default repository for this checkout.

Overrides automatic remote selection. Without an argument, prompts for a
repository. The picker also lets you disable automatic selection for this checkout.

  gea repo set-default --view
  gea repo set-default gitea/gitea
  gea repo set-default --unset")]
pub struct Args {
    /// The repository to record. It should be one this checkout has a remote for
    #[arg(value_name = "REPOSITORY")]
    pub repo: Option<RepoArg>,

    /// Print what gea currently resolves, and why
    #[arg(long, conflicts_with_all = ["unset", "repo"])]
    pub view: bool,

    /// Forget every recorded choice in this checkout
    #[arg(long, conflicts_with = "repo")]
    pub unset: bool,
}

/// One remote, and what repository (if any) its URL names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Candidate {
    pub remote: String,
    pub slug: Option<RepoSlug>,
    pub url: String,
    /// Every URL of the remote (fetch and push), read as resolution reads them.
    pub urls: Vec<String>,
    pub score: u8,
}

impl Candidate {
    /// The picker line, built from defanged parts (the remote's name and URL are git config's,
    /// the slug the server's): the picker draws it as it is.
    fn label(&self) -> String {
        use crate::output::table::defang_line;
        let remote = defang_line(&self.remote);
        match &self.slug {
            Some(slug) => format!("{}  ({remote})", defang_line(&slug.to_string())),
            None => format!(
                "{}  ({remote} — not a repository URL on this host)",
                defang_line(&self.url)
            ),
        }
    }
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, args: &Args, emit: &mut Emit) -> Result<()> {
    // Every path here writes or reads git config in *this* checkout, so unlike the rest of the
    // group there is no `-R` shortcut: without a work tree there is nothing to configure.
    gitea_core::context::require_git_repo(rt.git())?;

    if args.view {
        return view(rt, globals, emit);
    }
    if args.unset {
        return unset(rt);
    }

    let candidates = candidates(rt)?;
    match &args.repo {
        // A host named, in the repository or with `--host`, is recorded with it: how a checkout
        // whose remote may be on either of two saved instances says which. Not `GEA_HOST`'s, an
        // environment's choice that a pin would outlive.
        Some(arg)
            if arg.owner().is_some()
                && (arg.host().is_some()
                    || matches!(rt.host_source(), crate::runtime::HostSource::Flag)) =>
        {
            let host = match arg.host() {
                Some(named) => {
                    // A host named twice, in the repository and with `--host`, is one host, as
                    // for every other repository argument.
                    if rt.host_named() {
                        gitea_core::types::refuse_other_host(&arg.to_string(), named, rt.host())?;
                    }
                    rt.saved_host(named)?
                }
                None => rt.host().clone(),
            };
            let slug = RepoSlug::new(arg.owner().unwrap_or_default(), arg.name());
            record_on(rt, &candidates, &host, &slug)
        }
        Some(arg) => {
            let api = support::api(rt);
            let host = rt.certain_host(globals, arg.host())?;
            let slug = arg.complete(host, &api, DefaultOwner::Me).await?;
            // A bare name `--host` completes on its instance is pinned with it, as
            // `HOST/OWNER/NAME` is.
            if matches!(rt.host_source(), crate::runtime::HostSource::Flag) {
                record_on(rt, &candidates, host, &slug)
            } else {
                record(rt, &candidates, &slug)
            }
        }
        None => pick(rt, &candidates),
    }
}

/// `--view`: what is resolved, and which rule produced it.
///
/// The `source` line is the point. "gea is talking to them/proj" invites the question "why?", and
/// `RepoSource` already knows the answer — `-R`, an environment variable, this very config key, or
/// remote-name scoring with the score it won by.
fn view(rt: &Runtime, globals: &GlobalOpts, emit: &mut Emit) -> Result<()> {
    let ctx = rt.repo(globals)?;
    emit.line(&ctx.slug.to_string())?;
    support::note(rt.term(), &format!("resolved from {}", ctx.source));
    Ok(())
}

fn unset(rt: &Runtime) -> Result<()> {
    let existing = rt.git().config_get_regexp(&format!(r"^remote\..*\.{RESOLVED_SUFFIX}$"))?;
    if existing.is_empty() {
        support::note(rt.term(), "no default repository saved for this checkout");
        return Ok(());
    }
    for (key, _) in &existing {
        rt.git().config_unset_local(key)?;
        support::note(rt.term(), &format!("unset {key}"));
    }
    Ok(())
}

/// Pins `value` on `remote`, then clears every other remote's pin, as `--unset` clears them:
/// an older pin on a higher-ranked remote would otherwise win over this one. Set first, so a
/// pin git refuses to write leaves the checkout's old one in place, not none at all.
fn pin(git: &dyn gitea_core::context::GitCtx, remote: &str, value: &str) -> Result<()> {
    let mine = resolved_key(remote);
    git.config_set_local(&mine, value)?;
    let pins = format!(r"^remote\..*\.{RESOLVED_SUFFIX}$");
    for (key, _) in git.config_get_regexp(&pins)? {
        if key != mine {
            git.config_unset_local(&key)?;
        }
    }
    // A pin set outside the checkout (the global or system git config, an included file) is no
    // `--local` unset's to clear, and still wins where its remote ranks higher: said, naming
    // where git reads it from and how to clear it there.
    let left: Vec<String> =
        git.config_get_regexp(&pins)?.into_iter().map(|(k, _)| k).filter(|k| *k != mine).collect();
    if !left.is_empty() {
        let found = where_set(git, &pins);
        for key in &left {
            let at = found.iter().find(|(k, ..)| k == key);
            // A remote's name and a config file's path are the user's: shown defanged.
            let shown = crate::output::table::defang_line(key);
            // In the scope's own file, `--<scope> --unset` clears it; in a file that file
            // includes, only an edit does.
            let in_its_own_file = |scope: &str| {
                git.try_run(&["config", &format!("--{scope}"), "--no-includes", "--get", key])
                    .is_ok_and(|out| out.ok)
            };
            let remedy = match at {
                Some((_, scope, file)) => match scope.as_str() {
                    "global" | "system" | "worktree" if in_its_own_file(scope) => format!(
                        "set in {} ({scope}); unset it with `git config --{scope} --unset {shown}`",
                        crate::output::table::defang_line(file)
                    ),
                    _ => format!(
                        "set in {} ({scope} config, by an include); edit it there",
                        crate::output::table::defang_line(file)
                    ),
                },
                None => "unset it where it is set".to_owned(),
            };
            crate::cmd::support::warn(&format!(
                "warning: {shown} is set outside this checkout's own git config, where `repo \
                 set-default` cannot clear it, and still applies to its remote: {remedy}"
            ));
        }
    }
    Ok(())
}

/// Where git reads each key matching `pattern` from: `(key, scope, file)`, from `git config
/// --show-scope --show-origin --get-regexp` (git 2.26 or later; empty where git cannot say).
fn where_set(
    git: &dyn gitea_core::context::GitCtx,
    pattern: &str,
) -> Vec<(String, String, String)> {
    let Ok(out) =
        git.try_run(&["config", "--show-scope", "--show-origin", "--get-regexp", pattern])
    else {
        return Vec::new();
    };
    if !out.ok {
        return Vec::new();
    }
    out.stdout
        .lines()
        .filter_map(|line| {
            let mut fields = line.splitn(3, '\t');
            let (scope, origin, rest) = (fields.next()?, fields.next()?, fields.next()?);
            let key = rest.split_once(' ').map_or(rest, |(k, _)| k);
            let file = origin.strip_prefix("file:").unwrap_or(origin);
            Some((key.to_owned(), scope.to_owned(), file.to_owned()))
        })
        .collect()
}

/// Every remote, with the repository its URL names, best-scoring first.
fn candidates(rt: &Runtime) -> Result<Vec<Candidate>> {
    use gitea_core::context::remote_url;
    let keys = [rt.remote_target()];
    let mut out: Vec<Candidate> = Vec::new();
    for remote in rt.git().remotes()? {
        let url = remote.fetch.clone().or_else(|| remote.push.clone()).unwrap_or_default();
        let slug = remote.urls().find_map(|u| match remote_url::resolve(u, &keys) {
            remote_url::Resolution::Matched { slug, .. } => Some(slug),
            _ => None,
        });
        let urls = remote.urls().map(str::to_owned).collect();
        out.push(Candidate {
            score: remote_score(&remote.name),
            remote: remote.name,
            slug,
            url,
            urls,
        });
    }
    // Same ordering as the resolver's, so the picker's first entry is the one that would have been
    // chosen automatically. A picker that offered them in a different order would quietly teach the
    // user the wrong mental model.
    out.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.remote.cmp(&b.remote)));
    Ok(out)
}

/// Records `slug` on `host` for this checkout: as the base repository of the remote whose URL is
/// it on that host, or else as `host/owner/name`, which names the host outright.
fn record_on(
    rt: &Runtime,
    candidates: &[Candidate],
    host: &gitea_core::config::HostKey,
    slug: &RepoSlug,
) -> Result<()> {
    // `base` on a remote whose URL names this repository on this instance and no other: one on
    // a hostname several saved instances share is on either, and `base` would settle nothing.
    let targets = rt.remote_targets();
    let plainly_here = |c: &Candidate| {
        c.urls.iter().any(|url| {
            matches!(
                gitea_core::context::remote_url::resolve(url, &targets),
                gitea_core::context::remote_url::Resolution::Matched { host: on, slug: named }
                    if on == host && named.same_repo(slug)
            )
        })
    };
    // On that remote itself: another naming the same repository may be the one on several.
    if let Some(c) = candidates.iter().find(|c| plainly_here(c)) {
        pin(rt.git(), &c.remote, RESOLVED_BASE)?;
        support::note(
            rt.term(),
            &format!("{host}/{slug} recorded: remote {} is the base repository", c.remote),
        );
        return Ok(());
    }
    let Some(remote) = candidates.first() else {
        return Err(usage(format!(
            "this checkout has no Git remotes. Add one or pass -R {host}/{slug} with each command."
        )));
    };
    let value = gitea_core::context::pin_value(host, &slug.owner, &slug.name)?;
    pin(rt.git(), &remote.remote, &value)?;
    support::note(rt.term(), &format!("{host}/{slug} saved for remote {}", remote.remote));
    Ok(())
}

/// Write the choice for `slug`, using the narrowest form that works.
///
/// `base` when a remote's URL already names the repository — self-maintaining, because it keeps
/// working after `git remote set-url`. The literal `owner/name` only when no remote's URL parses,
/// which is the SSH-alias case; then it goes on the best-scoring remote, because the resolver walks
/// remotes in score order and would otherwise never reach it.
///
/// A remote whose URL is on a hostname several saved instances share names the repository on
/// either: `base` there would settle nothing (and would undo a pin that settled it). Recorded
/// with the host `--host` names, as [`record_on`] records it; refused when nothing on the
/// command line names one, as the instance in use (a pin's, `GEA_HOST`'s) is only a guess.
pub(crate) fn record(rt: &Runtime, candidates: &[Candidate], slug: &RepoSlug) -> Result<()> {
    use gitea_core::context::remote_url::{Resolution, resolve};
    let targets = rt.remote_targets();
    if let Some(c) = candidates.iter().find(|c| c.slug.as_ref() == Some(slug)) {
        // On several only when no URL of the remote names one instance plainly.
        let plain =
            c.urls.iter().any(|u| matches!(resolve(u, &targets), Resolution::Matched { .. }));
        let several = c.urls.iter().find_map(|u| match resolve(u, &targets) {
            Resolution::Ambiguous { url, hosts } => Some((url, hosts)),
            _ => None,
        });
        if let Some((url, hosts)) = several.filter(|_| !plain) {
            if !matches!(rt.host_source(), crate::runtime::HostSource::Flag) {
                return Err(gitea_core::context::ambiguous_remote(&c.remote, &url, &hosts));
            }
            return record_on(rt, candidates, rt.host(), slug);
        }
        pin(rt.git(), &c.remote, RESOLVED_BASE)?;
        support::note(
            rt.term(),
            &format!("{slug} recorded: remote {} is the base repository", c.remote),
        );
        return Ok(());
    }

    let Some(fallback) = candidates.first() else {
        return Err(usage(format!(
            "this checkout has no Git remotes. Add one or pass -R {slug} with each command."
        )));
    };
    pin(rt.git(), &fallback.remote, &slug.to_string())?;
    support::note(
        rt.term(),
        &format!(
            "{slug} saved for remote {}.\n\
             The repository name is stored explicitly because the remote URL could not be resolved.",
            fallback.remote
        ),
    );
    Ok(())
}

/// The picker. The last entry is `NONE`, which is not padding.
///
/// Without it, a user in a checkout with no Gitea remote is asked the same unanswerable question
/// on every command. `NONE` is a real answer, the resolver honours it by stopping rather than
/// falling through to scoring, and its error then says "you opted out for this remote" instead of
/// re-listing the same candidates.
fn pick(rt: &Runtime, candidates: &[Candidate]) -> Result<()> {
    if !support::can_prompt(rt) {
        return Err(usage(format!(
            "gea cannot show a picker ({}); name the repository \
             (`gea repo set-default owner/name`), or use --view / --unset",
            support::interact::why_not_asked_rt(rt)
        )));
    }
    if candidates.is_empty() {
        return Err(usage("this checkout has no Git remotes".to_owned()));
    }

    // Each label is built from defanged parts: drawn as it is.
    let mut labels: Vec<Cell> = candidates.iter().map(|c| Cell::drawn(c.label())).collect();
    labels.push(Cell::prose("none (disable automatic repository selection)"));

    let chosen = support::interact::select(
        support::interact::Needed::Value("the repository to use (pass it as `owner/name`)"),
        "Which repository should gea commands act on?",
        &labels,
    )?;
    if chosen == candidates.len() {
        // On the best-scoring remote, because that is the first one the resolver looks at, and an
        // opt-out the resolver reaches only after scoring would not stop anything.
        pin(rt.git(), &candidates[0].remote, RESOLVED_NONE)?;
        support::note(
            rt.term(),
            &format!(
                "recorded {RESOLVED_NONE} on remote {}; gea will stop guessing here",
                candidates[0].remote
            ),
        );
        return Ok(());
    }
    match &candidates[chosen].slug {
        Some(slug) => record(rt, candidates, slug),
        None => Err(usage(format!(
            "remote {} ({}) does not identify a repository on {}. Run `gea repo set-default owner/name`.",
            candidates[chosen].remote,
            candidates[chosen].url,
            rt.host()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: a pin git refused to write (a locked config) leaving the checkout
    /// with no pin at all, the one it had cleared first. The new pin is set first; only then
    /// are the others cleared.
    #[test]
    fn a_pin_git_refuses_leaves_the_old_one() {
        use gitea_core::context::git::FakeGit;
        let git = FakeGit::repo()
            .with_config("remote.upstream.gea-resolved", "base")
            .with_refused_config("origin.gea-resolved");
        assert!(pin(&git, "origin", "o/r").is_err());
        assert_eq!(
            git.config_snapshot().get("remote.upstream.gea-resolved").map(String::as_str),
            Some("base")
        );
    }

    /// **Security.** Bug this prevents: a picker label built from a remote's name and URL as
    /// git config holds them, so an escape or a zero-width space in either reached the picker,
    /// which draws past the output filter. The label is built from defanged parts.
    #[test]
    fn a_candidate_label_is_built_defanged() {
        let c = Candidate {
            remote: "orig\u{200b}in".to_owned(),
            slug: None,
            url: "https://git.example.org/x\u{1b}]0;t\u{7}".to_owned(),
            urls: Vec::new(),
            score: 0,
        };
        let label = c.label();
        assert!(label.contains("orig\\u{200b}in"), "{label:?}");
        assert!(!label.contains('\u{1b}') && label.contains("^[]0;t^G"), "{label:?}");
    }

    fn candidate(remote: &str, slug: Option<&str>) -> Candidate {
        Candidate {
            remote: remote.to_owned(),
            slug: slug.map(|s| s.parse().expect("a slug")),
            url: format!("https://git.example.org/{}", slug.unwrap_or("weird/thing")),
            urls: Vec::new(),
            score: remote_score(remote),
        }
    }

    /// Bug this prevents: a picker whose first entry is not the choice the resolver would have made
    /// on its own, which teaches the user a wrong model of how resolution works.
    #[test]
    fn candidates_are_ordered_the_way_the_resolver_walks_remotes() {
        let mut cs = [
            candidate("origin", Some("me/fork")),
            candidate("zzz", Some("other/thing")),
            candidate("upstream", Some("them/proj")),
        ];
        cs.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.remote.cmp(&b.remote)));
        assert_eq!(
            cs.iter().map(|c| c.remote.as_str()).collect::<Vec<_>>(),
            ["upstream", "origin", "zzz"]
        );
    }

    /// The label has to say *why* an entry cannot be chosen, or the picker looks broken.
    #[test]
    fn an_unparseable_remote_says_so_in_the_picker() {
        let label = candidate("weird", None).label();
        assert!(label.contains("not a repository URL"), "{label}");
        assert!(label.contains("weird"), "{label}");
    }

    #[test]
    fn a_parseable_remote_is_labelled_by_its_repository() {
        assert_eq!(candidate("upstream", Some("them/proj")).label(), "them/proj  (upstream)");
    }

    /// `--view` and `--unset` and a repository argument are three different requests; accepting two
    /// at once would make one of them silently win.
    #[test]
    fn the_three_modes_are_mutually_exclusive() {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        for words in [
            &["gea", "--view", "--unset"][..],
            &["gea", "--view", "o/r"][..],
            &["gea", "--unset", "o/r"][..],
        ] {
            assert!(<Harness as clap::Parser>::try_parse_from(words).is_err(), "{words:?}");
        }
    }
}
