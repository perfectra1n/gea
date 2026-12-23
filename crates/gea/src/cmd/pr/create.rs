//! `gea pr create` — including AGit, the thing `gh` structurally cannot do.
//!
//! # AGit
//!
//! Every forge in the GitHub lineage requires a *branch* to open a pull request from, and — if you
//! cannot push to the repository — a *fork* to put that branch in. Gitea also accepts pull
//! requests over **AGit**, which needs neither. You push your commits to a magic ref:
//!
//! ```text
//! git push origin HEAD:refs/for/main/my-topic
//! ```
//!
//! and the server creates a pull request against `main` from those commits. Nothing is added to the
//! repository's branch namespace, no fork exists, and a contributor with no write access can do it
//! against a repository that allows it. `git push` is the entire protocol, which is why this is
//! structural rather than a feature `gh` merely lacks: there is no GitHub API call that would do it.
//!
//! Three rules the implementation has to respect, because Gitea enforces them:
//!
//! 1. **A topic is mandatory.** `refs/for/<base>` with no topic is refused. `gea` defaults the
//!    topic to the current branch's name, which is both memorable and stable — and stability is what
//!    matters, because…
//! 2. **Updating means pushing the same topic again.** A different topic opens a *second* pull
//!    request. This is why the default is the branch name rather than, say, a timestamp.
//! 3. **An amended or rebased history needs `--force-push`,** since the update must otherwise be a
//!    fast-forward. That is the same rule as any other push, arriving in a place people do not
//!    expect it.
//!
//! Reference: <https://about.gitea.com/docs/latest/user/agit-support/>.
//!
//! The push itself — the refspec, the push options, and the advice a refusal carries — lives in
//! [`gitea_core::context::git::agit`], because `git push` *is* the protocol and there is no API
//! call to pair it with. This module supplies the title, the body and the topic, and reads back
//! the pull request the server says it created.
//!
//! ## Where a refusal is printed
//!
//! [`gitea_core::context::git::GitCtx::push_agit`] folds git's stderr into the error it returns
//! rather than letting this module `eprint!` it first. That is a deliberate choice between the two
//! shapes `push_agit`'s own documentation offers, and the reason is redaction: a remote URL can
//! carry an embedded credential, git repeats that URL verbatim in a push failure, and only
//! `gitea-core` can scrub it. Echoing the raw stderr here and *then* erroring would publish a
//! token into whatever the user pastes into a bug report. Nothing is lost — the error carries
//! every line git said, under `git says:` — and the successful path still relays git's stderr as
//! it arrives, which is where Gitea's `remote:` lines with the pull request URL show up.
//!
//! # `--recover`
//!
//! A `create` that fails after the user wrote three paragraphs in the editor has destroyed work. So
//! the title and body are written to a recovery file *before* the request goes out, the failure
//! message names it, and `--recover` replays it. Small feature; it is the difference between
//! shrugging and swearing.

use std::path::PathBuf;

use crate::cmd::issue::{meta, shared};
use crate::cmd::support::follow_ups::{self, FollowUps};
use crate::output::table::defang_line;
use clap::Args as ClapArgs;
use futures::StreamExt;
use gitea_client::Api;
use gitea_core::context::git::{AgitPush, AgitRef, FetchSpec, GitCtx};
use gitea_core::types::RepoSlug;
use gitea_core::types::ids::{IssueIndex, LabelId};
use gitea_core::{Error, ErrorKind, Result};
use gitea_model::{CreatePullRequestOption, PullRequest, PullReviewRequestOptions};

use super::common;
use crate::args::{Principal, StateFilter, UserArg, resolve_users};

use crate::cmd::support::resolve::IdFallback;
use crate::cmd::support::{self, BodyOpts, Emit, usage};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Create a pull request.

--base defaults to the repository's default branch; --head defaults to the current
branch. The server links references such as Fixes #123 in the body.

--agit pushes to refs/for/<base>/<topic> without creating a fork or branch.
The topic defaults to the current branch name. Reuse it to update the same pull
request; use --force-push after amending or rebasing commits.

Use --title for the title; -t is reserved for output templates.

--deadline is set through the pull request's issue route once it exists, so it needs
a token with write:issue as well as write:repository.

  gea pr create --fill
  gea pr create --title 'Fix the thing' -b 'Fixes #12' -l bug -r alice
  gea pr create -e --draft
  gea pr create --agit --topic fix-parser --fill
  gea pr create --agit --force-push        # after amending
  gea pr create --dry-run --fill")]
pub struct Args {
    /// Title. There is no `-t`: that is the global `--template`
    #[arg(long, value_name = "TEXT")]
    pub title: Option<String>,

    #[command(flatten)]
    pub body: BodyOpts,

    /// Open the compare page in a browser instead of creating anything
    #[arg(short = 'w', long)]
    pub web: bool,

    /// Take the title and body from the commits on this branch
    #[arg(short = 'f', long, conflicts_with = "fill_first")]
    pub fill: bool,

    /// Take the title and body from the first commit only
    #[arg(long)]
    pub fill_first: bool,

    /// Take the title from the first commit and the body from every commit's whole message
    #[arg(long, conflicts_with_all = ["fill", "fill_first"])]
    pub fill_verbose: bool,

    /// Open as a draft. Gitea marks drafts with a `WIP:` title prefix
    #[arg(short = 'd', long)]
    pub draft: bool,

    /// Branch to merge into. Defaults to the repository's default branch
    #[arg(short = 'B', long, value_name = "BRANCH", value_parser = crate::args::refname::branch)]
    pub base: Option<String>,

    /// Branch to merge from, or OWNER:BRANCH for a fork's. Defaults to the current branch
    #[arg(
        short = 'H',
        long,
        value_name = "BRANCH",
        conflicts_with = "agit",
        value_parser = crate::args::refname::head_branch
    )]
    pub head: Option<String>,

    /// Assign a user. Repeatable; `@me` is you
    #[arg(short = 'a', long, value_name = "USER")]
    pub assignee: Vec<UserArg>,

    /// Add a label by name. Repeatable
    #[arg(short = 'l', long, value_name = "NAME")]
    pub label: Vec<String>,

    /// Milestone, by title
    #[arg(short = 'm', long, value_name = "TITLE")]
    pub milestone: Option<String>,

    /// Request a review from a user or an ORG/TEAM team. Repeatable; `@me` is you
    #[arg(short = 'r', long, value_name = "USER|ORG/TEAM")]
    pub reviewer: Vec<Principal>,

    #[command(flatten)]
    pub deadline: meta::DeadlineArg,

    #[command(flatten)]
    pub projects: meta::ProjectsArg,
    /// Do not let the base repository's maintainers push to the head branch
    #[arg(long, conflicts_with = "agit")]
    pub no_maintainer_edit: bool,

    /// Reuse the title and body saved by a run that failed
    #[arg(long)]
    pub recover: bool,

    /// Open the pull request over AGit: no branch, no fork
    #[arg(long)]
    pub agit: bool,

    /// AGit topic. Defaults to the current branch name; the same topic updates the same pull request
    #[arg(long, value_name = "TOPIC", requires = "agit")]
    pub topic: Option<String>,

    /// Force the AGit push, for a history you amended or rebased
    #[arg(long, requires = "agit")]
    pub force_push: bool,

    /// Git remote to push through. Defaults to whichever remote names the base repository
    #[arg(long, value_name = "NAME")]
    pub remote: Option<String>,
}

/// `create -w` opens the compare page for `-B` and `-H` (`compare/{base}...{head}`, no query):
/// the title and body are typed there, so every other flag would be lost and is refused.
pub fn validate(args: &Args) -> Result<()> {
    if !args.web {
        return Ok(());
    }
    support::refuse_uncarried(
        "the compare page, where only the branches carry over",
        &[
            ("--title", args.title.is_some()),
            ("-b/--body, -F/--body-file or -e/--editor", args.body.given()),
            (
                "-f/--fill, --fill-first or --fill-verbose",
                args.fill || args.fill_first || args.fill_verbose,
            ),
            ("--no-maintainer-edit", args.no_maintainer_edit),
            ("-d/--draft", args.draft),
            ("-a/--assignee", !args.assignee.is_empty()),
            ("-l/--label", !args.label.is_empty()),
            ("-m/--milestone", args.milestone.is_some()),
            ("-r/--reviewer", !args.reviewer.is_empty()),
            ("--deadline", args.deadline.deadline.is_some()),
            ("-p/--project", !args.projects.projects.is_empty()),
            ("--recover", args.recover),
            ("--agit", args.agit),
            ("--remote", args.remote.is_some()),
        ],
    )
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, args: &Args, emit: &mut Emit) -> Result<()> {
    let api = support::api(rt);
    let slug = rt.repo(globals)?.slug.clone();
    // Before any request: the head is the branch checked out here only in a checkout of the
    // repository, and a command told otherwise sends nothing. AGit names no head: it pushes
    // what is checked out.
    let head = if args.agit && !args.web { None } else { Some(head_for(rt, globals, args).await?) };
    // The base branch falls back to the repository's own default, which is one request and
    // the difference between `gea pr create --fill` working and needing `-B main` every
    // time. Asked for only when it is actually the answer: this used to be unconditional,
    // and `--base` did not save the request, so `gea pr create --agit --dry-run --base main`
    // — a command that changes nothing and was told the one thing the request would have
    // told it — still needed the network and a working token, and exited 6 without one.
    //
    // It is `?`, and it is the FIRST thing the command does, which is why it is worth being
    // careful about. For `--agit` the push is the whole protocol; a hard failure here means
    // no push happened at all, so the visible result is a pull request that never appeared
    // with nothing on stdout to say why. That is exactly how a scheme-guessing bug in the
    // integration harness read as "AGit is broken" for a full CI round trip.
    let base = match args.base.clone() {
        Some(base) => base,
        None => support::resolve::default_branch(&api, &slug).await?,
    };
    // Resolved once: `--fill` needs it (fetched from) to find the base's remote-tracking ref.
    let remote = args.remote.clone().or(crate::cmd::repo::remote_for(rt, &slug)?);
    // `--agit` pushes: through the remote whose push URL names the repository, unless one is
    // named, found (or said why there is none) before the editor takes a description.
    let push_to = match (&head, &args.remote) {
        (Some(_), _) => None,
        (None, Some(named)) => Some(named.clone()),
        (None, None) => Some(crate::cmd::repo::push_remote_or_explain(
            rt.git(),
            rt.remote_target(),
            &slug,
            || {
                usage(format!(
                    "an AGit pull request is created by pushing, and no git remote in this \
                     checkout points at {slug}; add one, or pass --remote"
                ))
            },
        )?),
    };
    // `--fill` measures "my commits" against the base *as the server has it*. A local
    // remote-tracking ref can be any amount behind, and every commit it is missing used to
    // end up in the title and body (gea#2). Asked for only when filling, for the same reason
    // the default branch is only asked for when `--base` is missing.
    let server_base = if args.fill_mode().is_some() {
        api.repo()
            .get_branch(&slug.owner, &slug.name, &base)
            .await?
            .commit
            .map(|commit| commit.id)
            .filter(|id| !id.is_empty())
    } else {
        None
    };

    // Found before the title and body are assembled (which may open the editor), so a typo is
    // refused before anyone types a description, and no pull request is opened.
    // `-w` needs only the branches: the title and body are typed on the page, so nothing is
    // assembled for it (and `validate` refused every flag it could not carry).
    if args.web
        && let Some(head) = &head
    {
        return open_compare(rt, &slug, &base, head);
    }
    let boards = meta::find_boards(&api, &slug, &args.projects.projects).await?;
    // A team that cannot review here is refused before the editor opens and before anything is
    // sent, and the users are looked up (`@me` is a request), so a failed lookup opens no pull
    // request and loses no typed description.
    super::reviewers::check(&api, &slug, &args.reviewer.iter().collect::<Vec<_>>()).await?;
    let reviewers = super::reviewers::options(&api, &args.reviewer).await?;
    let draft = Draft::assemble(rt, args, &slug, &base, remote.as_deref(), server_base.as_deref())?;

    // Written before anything is sent, so a 422 five lines below cannot destroy an editor
    // session. Removed again on success. A dry run sends nothing and so has nothing to lose.
    let recovery = match crate::session::dry_run() {
        Some(_) => None,
        None => draft.save(rt, &slug),
    };

    // Whether the AGit push was made, or withheld by a dry run: set just before it.
    let pushing = std::cell::Cell::new(false);
    let created = match head {
        None => agit(rt, &api, args, (&slug, &base), &draft, push_to.as_deref(), &pushing).await,
        Some(head) => classic(&api, args, &slug, &base, head, &draft).await.map(|pr| (pr, None)),
    };

    // Flags an AGit push cannot carry, said whether or not the push is made.
    let leftovers = args.agit
        && (!args.assignee.is_empty() || !args.label.is_empty() || args.milestone.is_some());
    let (pr, pushed_as) = match created {
        Ok(made) => made,
        Err(e) => {
            // A dry run's withheld push, or one that failed: said all the same, so the run
            // that makes it is not the first to learn the flags go nowhere. Not for a refusal
            // before any push (no remote, an empty topic): nothing was about to carry them.
            if leftovers && pushing.get() {
                let identity = support::Identity::of(globals);
                let said = agit_leftovers(rt.host(), &slug, None, &identity);
                support::warn(&format!("{said}, once the push has made the pull request"));
            }
            if let Some(path) = &recovery {
                support::warn(&format!(
                    "your title and body were saved; re-run with --recover to reuse them ({})",
                    path.display()
                ));
            }
            return Err(e);
        }
    };
    if let Some(path) = recovery {
        let _ = std::fs::remove_file(path);
    }
    if leftovers {
        // Said once the pull request exists, plainly, rather than silently dropping the flags:
        // AGit carries only the title and description, and the rest have to be applied to it
        // afterwards, as the caller who opened it.
        let identity = support::Identity::of(globals);
        let n = known_number(&pr, pushed_as);
        support::note(rt.term(), &agit_leftovers(rt.host(), &slug, n, &identity));
    }

    let carried = follow_ups::carried(rt, globals, &slug);
    let n = known_number(&pr, pushed_as);
    let mut steps = FollowUps::new(opened(n), carried);
    let after = After { boards: &boards, reviewers: reviewers.as_ref() };
    let pr = match n {
        Some(n) => finish(rt, &api, args, &slug, (pr, n), after, &mut steps).await?,
        None => {
            unidentified(args, &boards, &mut steps)?;
            pr
        }
    };
    emit.one_text(&pr, |_| format!("{}\n", defang_line(&pr.html_url)))?;
    steps.finish()
}

// -------------------------------------------------------------------------------- title and body

/// Which of the `--fill` flags was given: what the commits on the branch become.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fill {
    /// `-f/--fill`: one commit's message, or several commits' subjects as a list.
    Subjects,
    /// `--fill-first`: the first commit's message.
    First,
    /// `--fill-verbose`: every commit's whole message.
    Verbose,
}

impl Args {
    /// The `--fill` flavour asked for; clap keeps the three flags apart.
    fn fill_mode(&self) -> Option<Fill> {
        if self.fill_verbose {
            Some(Fill::Verbose)
        } else if self.fill_first {
            Some(Fill::First)
        } else if self.fill {
            Some(Fill::Subjects)
        } else {
            None
        }
    }
}

/// What the pull request will say.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Draft {
    pub title: String,
    pub body: String,
}

impl Draft {
    /// Resolve the title and body from every source, in precedence order.
    ///
    /// `--recover` first because it is a replay of a previous decision; then the explicit flags;
    /// then `--fill`; then a prompt. The editor is last among the flags because its *first line is
    /// the title* and that has to be able to override a `--fill`ed one.
    fn assemble(
        rt: &Runtime,
        args: &Args,
        slug: &RepoSlug,
        base: &str,
        remote: Option<&str>,
        server_base: Option<&str>,
    ) -> Result<Self> {
        let mut draft = if args.recover { load(rt, slug)? } else { Self::default() };

        if let Some(mode) = args.fill_mode() {
            let range = fill_range(rt.git(), base, remote, server_base)?;
            let filled = fill(rt.git(), mode, &range.revs)?;
            // Said out loud, so a fill that swept up commits the branch never had is visible
            // before it becomes a merge commit's title.
            let n = filled.commits;
            support::note(
                rt.term(),
                &format!(
                    "--fill: {n} commit{} in {}..HEAD, title {}",
                    if n == 1 { "" } else { "s" },
                    range.label,
                    crate::output::table::defang_quoted_prose(&filled.draft.title)
                ),
            );
            let filled = filled.draft;
            if draft.title.is_empty() {
                draft.title = filled.title;
            }
            if draft.body.is_empty() {
                draft.body = filled.body;
            }
        }

        let supplied = args.body.resolve(rt, &draft.body)?;
        if let Some(title) = supplied.title {
            draft.title = title;
        }
        if let Some(body) = supplied.body {
            draft.body = body;
        }
        // The explicit flag wins over everything, including the editor's first line: somebody who
        // passed both said the quiet part out loud.
        if let Some(title) = &args.title {
            draft.title = title.clone();
        }

        if draft.title.trim().is_empty() {
            if !support::can_prompt(rt) {
                return Err(support::missing(
                    "--title (or -f/--fill, or -e/--editor)",
                    "a pull request title",
                ));
            }
            draft.title =
                support::interact::ask(support::interact::Needed::Flag("--title"), "Title", None)?;
        }
        if draft.title.trim().is_empty() {
            return Err(Error::new(ErrorKind::Cancelled));
        }
        if args.draft {
            draft.title = common::add_wip(&draft.title);
        }
        Ok(draft)
    }

    /// Write the recovery file, returning where it went. Failure is not fatal.
    fn save(&self, rt: &Runtime, slug: &RepoSlug) -> Option<PathBuf> {
        let json = serde_json::to_vec_pretty(self).ok()?;
        support::fs::write_private(support::fs::Target::Replace(&recovery_path(rt, slug)), &json)
            .ok()
    }
}

/// One recovery file per repository, so two half-finished pull requests do not overwrite each
/// other. The slug is flattened rather than nested, so there are no stray directories to clean up.
fn recovery_path(rt: &Runtime, slug: &RepoSlug) -> PathBuf {
    let safe: String =
        slug.to_string().chars().map(|c| if c.is_alphanumeric() { c } else { '-' }).collect();
    rt.config().dir().join("recover").join(format!("pr-create-{safe}.json"))
}

fn load(rt: &Runtime, slug: &RepoSlug) -> Result<Draft> {
    let path = recovery_path(rt, slug);
    let text = std::fs::read_to_string(&path).map_err(|e| {
        usage(format!("--recover found nothing saved for {slug} at {}: {e}", path.display()))
    })?;
    serde_json::from_str(&text)
        .map_err(|e| usage(format!("{} is not a saved draft: {e}", path.display())))
}

/// `--fill` / `--fill-first` / `--fill-verbose`: a title and body from the commits on this branch.
///
/// One commit means the title is its subject and the body its message — which is what everybody
/// means by "just use my commit". Several commits mean the subjects become a list, because gluing
/// four commit messages together produces something no human would have written — unless that is
/// what was asked for: `--fill-verbose` keeps every message whole, oldest first, a blank line
/// between them. Every flavour takes its title from the first commit.
fn fill(git: &dyn GitCtx, mode: Fill, range: &str) -> Result<Filled> {
    if mode == Fill::Verbose {
        let messages = git.commit_messages(range)?;
        let first = messages.first().ok_or_else(|| empty_range(range))?;
        let title = first.subject.clone();
        let body = messages
            .iter()
            .map(|m| {
                if m.body.is_empty() {
                    m.subject.clone()
                } else {
                    // raw on purpose: the pull request's body, sent to the server and opened in the editor
                    format!("{}\n\n{}", m.subject, m.body)
                }
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        let commits = messages.len();
        return Ok(Filled { draft: Draft { title, body }, commits });
    }
    // Counted and chosen from the same records: the commits with a subject.
    let records = git.commit_records(range)?;
    let with_subject: Vec<&gitea_core::context::git::CommitMessage> =
        records.iter().filter(|m| !m.subject.is_empty()).collect();
    let commits = with_subject.len();
    let one = match mode {
        // The first commit with a subject: an empty-message commit has no title to give.
        Fill::First => Some(*with_subject.first().ok_or_else(|| empty_range(range))?),
        _ if commits == 1 => Some(with_subject[0]),
        _ => None,
    };
    if let Some(m) = one {
        let draft = Draft { title: m.subject.clone(), body: m.body.clone() };
        return Ok(Filled { draft, commits });
    }
    if commits == 0 {
        return Err(empty_range(range));
    }
    let body =
        // raw on purpose: the pull request's body, sent to the server and opened in the editor
        with_subject.iter().map(|m| format!("* {}", m.subject)).collect::<Vec<_>>().join("\n")
            + "\n";
    Ok(Filled { draft: Draft { title: with_subject[0].subject.clone(), body }, commits })
}

/// What [`fill`] produced, and from how many commits.
struct Filled {
    draft: Draft,
    commits: usize,
}

fn empty_range(range: &str) -> Error {
    usage(format!("no commits in {range} to use for --fill. Add a commit or pass --title."))
}

/// The revision range `--fill` reads: everything on HEAD that the base does not have.
#[derive(Debug, PartialEq, Eq)]
struct FillRange {
    /// What git is asked for: `<base>..HEAD`.
    revs: String,
    /// The same base, as a person would name it.
    label: String,
}

/// Where [`FillRange`] starts.
///
/// With the server's base commit known — the normal case — the range starts **there**, because
/// that is what the server will compare against. A remote-tracking ref is only a cache of it,
/// and a stale one used to put every commit it was missing into the title and body (gea#2,
/// fjo#30). If that commit is not in this checkout, the base is fetched once (and that is said
/// on stderr); if it still is not here, `--fill` refuses rather than guess.
///
/// Without it, `<remote>/<base>` and then a local `<base>` — the old order, kept for the case
/// the server did not report a commit.
fn fill_range(
    git: &dyn GitCtx,
    base: &str,
    remote: Option<&str>,
    server: Option<&str>,
) -> Result<FillRange> {
    if let Some(sha) = server {
        let short = &sha[..sha.len().min(10)];
        // `^{commit}`, not the bare SHA: `rev-parse --verify` accepts any 40 hex digits without
        // looking the object up, so the bare form would always say yes.
        let commit = format!("{sha}^{{commit}}");
        let found = FillRange { revs: format!("{sha}..HEAD"), label: format!("{base}@{short}") };
        if git.rev_exists(&commit)? {
            return Ok(found);
        }
        if let Some(remote) = remote {
            support::warn(&format!(
                "--fill: {base} is at {short} on the server and this checkout does not have it; \
                 fetching {base} from {remote}"
            ));
            let fetch = FetchSpec::new(remote).with_refspec(base).quiet();
            if git.fetch(&fetch).is_ok() && git.rev_exists(&commit)? {
                return Ok(found);
            }
        }
        return Err(usage(format!(
            "--fill needs {base} as the server has it ({short}) to know which commits are new, \
             and this checkout does not have that commit; fetch {base}, or pass --title"
        )));
    }

    let mut tried = Vec::new();
    if let Some(remote) = remote {
        tried.push(format!("{remote}/{base}"));
    }
    tried.push(base.to_owned());
    for candidate in &tried {
        if git.rev_exists(candidate)? {
            return Ok(FillRange { revs: format!("{candidate}..HEAD"), label: candidate.clone() });
        }
    }
    Err(usage(format!(
        "--fill needs to know which commits are new, and none of {} exists in this checkout; \
         fetch the base branch, or pass --title",
        tried.join(", ")
    )))
}

// ------------------------------------------------------------------------------- the classic path

async fn classic(
    api: &Api,
    args: &Args,
    slug: &RepoSlug,
    base: &str,
    head: String,
    draft: &Draft,
) -> Result<PullRequest> {
    let mut body = CreatePullRequestOption {
        title: Some(draft.title.clone()),
        body: Some(draft.body.clone()),
        base: Some(base.to_owned()),
        head: Some(head.clone()),
        // Set once the pull request exists, through the route that keeps it on its day: see
        // `meta::set_due`.
        due_date: None,
        // Sent only when asked: the server's default (allowed) is left to the server.
        allow_maintainer_edit: args.no_maintainer_edit.then_some(false),
        ..CreatePullRequestOption::default()
    };
    // Three read-only lookups that depend on nothing but the command line, so they run at the
    // same time instead of back to back.
    //
    // `join!` with a fixed unwrap order rather than `try_join!`, and that is a correctness
    // choice, not a stylistic one: `try_join!` returns the first error to *occur*, so
    // `-a nobody -l nope` would report a different problem depending on which response the
    // network delivered first. Unwrapped in the order the requests used to be made in, the
    // command reports exactly what it always reported.
    let resolve_assignees = resolve_users(api, &args.assignee);
    let resolve_labels = async {
        let written = support::resolve::labels_to_write(api, slug, (&args.label, &[]), false);
        written.await.map(|(ids, ..)| ids)
    };
    let resolve_milestone = async {
        match &args.milestone {
            Some(title) => {
                support::resolve::milestone_id(api, slug, title, IdFallback::Accept).await.map(Some)
            }
            None => Ok(None),
        }
    };
    let resolved = futures::join!(resolve_assignees, resolve_labels, resolve_milestone);
    body.assignees = Some(resolved.0?);
    body.labels = Some(resolved.1?.into_iter().map(LabelId::get).collect());
    if let Some(id) = resolved.2? {
        body.milestone = Some(id.get());
    }

    api.repo().create_pull_request(&slug.owner, &slug.name, &body).await
}

/// The head branch, as the API wants it.
///
/// Plain `branch` for a pull request inside one repository. `owner:branch` when the branch lives in
/// a *fork* — which is the normal contributor shape, and the one Gitea cannot infer, because the
/// request is made against the base repository and there may be many forks with that branch name.
///
/// The branch checked out here is one of the repository's only in a checkout of it.
async fn head_for(rt: &Runtime, globals: &GlobalOpts, args: &Args) -> Result<String> {
    if let Some(head) = &args.head {
        return Ok(head.clone());
    }
    support::resolve::current_branch_of(rt, rt.repo(globals)?, "-H/--head").await
}

/// What a create puts in place once the pull request exists, all found before it was opened.
#[derive(Debug, Clone, Copy)]
struct After<'a> {
    boards: &'a [meta::Board],
    /// The review request, users and teams, resolved before the create; `None` asks nobody.
    reviewers: Option<&'a PullReviewRequestOptions>,
}

/// What the create request could not carry, written once the pull request exists: its
/// reviewers, its project boards (the card routes need the pull request's issue id), and its due
/// date, which only the deadline route keeps on its day (`meta::set_due`; an AGit push has no
/// field for one at all). Each step is recorded in `steps`; a failure does not stop the rest.
async fn finish(
    rt: &Runtime,
    api: &Api,
    args: &Args,
    slug: &RepoSlug,
    (pr, n): (PullRequest, IssueIndex),
    After { boards, reviewers }: After<'_>,
    steps: &mut FollowUps,
) -> Result<PullRequest> {
    let ask = super::reviewers::Ask::Request;
    super::reviewers::step(api, slug, n, ask, reviewers, steps).await?;
    if !boards.is_empty() {
        match shared::get_issue(api, slug, n).await {
            Ok(issue) => {
                let extras = meta::Extras { boards, links: &[] };
                let at = meta::Steps { api, slug, term: rt.term(), group: "pr" };
                meta::after_create(steps, at, &issue, extras).await?;
            }
            Err(e) => {
                // Without its issue id no board can be written; every board is left to retry.
                steps.fail(format!("read pull request #{n} as an issue"), e)?;
                meta::EditExtras { add: boards, remove: &[], links: &[] }.skip(steps, "pr", n);
            }
        }
    }
    let Some(due) = args.deadline.deadline else {
        return Ok(pr);
    };
    let mut pr = pr;
    let retry = steps.gea(format_args!("pr edit {n} --deadline {due}"));
    let set = meta::set_due(api, slug, n, meta::DueDate::Set(due)).await;
    let set = set.map_err(|e| shared::needs_issue_scope(e, "pr create", "--deadline"));
    match set {
        Ok(stored) => {
            pr.due_date = stored;
            steps.record("set the due date".to_owned(), retry, Ok(()))?;
        }
        Err(e) => {
            steps.record("set the due date".to_owned(), retry, Err(e))?;
        }
    }
    Ok(pr)
}

/// The main write, said as done: `pull request #12 was opened`, or with no number when none is
/// known, never `#0`.
fn opened(n: Option<IssueIndex>) -> String {
    match n {
        Some(n) => format!("pull request #{n} was opened"),
        None => "a pull request was opened".to_owned(),
    }
}

/// An AGit push the server took whose pull request nobody could identify (not read back, and the
/// push's reply named no number): the steps [`finish`] takes cannot run, so each is left to its
/// own `gea pr edit NUMBER` command under that one failure. Nothing when no step was asked for.
fn unidentified(args: &Args, boards: &[meta::Board], steps: &mut FollowUps) -> Result<()> {
    let due = args.deadline.deadline.filter(|_| args.agit);
    let asked = !args.reviewer.is_empty() || !boards.is_empty() || due.is_some();
    // A dry run withholds the push, so it never gets here; if it did, it made nothing to finish.
    if !asked || crate::session::dry_run().is_some() {
        return Ok(());
    }
    steps.fail(
        "identify the pull request the push made".to_owned(),
        usage(
            "the push succeeded, but which pull request it made could not be told; find its \
             number with `gea pr list`",
        ),
    )?;
    for who in &args.reviewer {
        let retry = steps.gea("pr edit NUMBER").flag_value("--add-reviewer", who.as_ref());
        steps.skip(format!("ask {who} to review"), retry);
    }
    meta::EditExtras { add: boards, remove: &[], links: &[] }.skip(steps, "pr", "NUMBER");
    if let Some(due) = due {
        steps.skip(
            "set the due date".to_owned(),
            steps.gea(format_args!("pr edit NUMBER --deadline {due}")),
        );
    }
    Ok(())
}

// ------------------------------------------------------------------------------------------ AGit

/// The number of the pull request an AGit push made: the one read back, else the one the
/// server's reply to the push named. `None` when neither is known: a pull request that could not
/// be read back is a default one, numbered 0, which names nothing.
fn known_number(pr: &PullRequest, pushed_as: Option<IssueIndex>) -> Option<IssueIndex> {
    Some(pr.number).filter(|n| n.get() > 0).or(pushed_as)
}

/// The note for flags an AGit push cannot carry, once the push made pull request `n` (`NUMBER`
/// when its number is not known): what to run to apply them.
fn agit_leftovers(
    host: &gitea_core::config::HostKey,
    slug: &RepoSlug,
    n: Option<IssueIndex>,
    identity: &support::Identity,
) -> String {
    let number = n.map_or_else(|| "NUMBER".to_owned(), |n| n.to_string());
    let edit = identity.on(gitea_core::error::render::command_with(
        &format!("pr edit {number}"),
        &[],
        Some(&host.to_string()),
        Some(slug),
    ));
    format!(
        "AGit push options carry only the title and description; apply assignees, labels and \
         the milestone with `{edit}`"
    )
}

/// `pushing` is set just before the push is made (or withheld by a dry run).
async fn agit(
    rt: &Runtime,
    api: &Api,
    args: &Args,
    (slug, base): (&RepoSlug, &str),
    draft: &Draft,
    remote: Option<&str>,
    pushing: &std::cell::Cell<bool>,
) -> Result<(PullRequest, Option<IssueIndex>)> {
    let topic = topic_for(rt, args)?;
    let remote = remote.ok_or_else(|| {
        usage(format!(
            "an AGit pull request is created by pushing, and no git remote in this checkout points \
             at {slug}; add one, or pass --remote"
        ))
    })?;
    // The refspec, the push options and the three rules above all live in
    // `gitea_core::context::git::agit`, so the shape of an AGit push is described in one place
    // and a test can assert on the argv rather than on a real server's answer.
    let push = AgitPush::new(remote, AgitRef::new(base, &topic)?)
        .with_title(&draft.title)
        .with_body(&draft.body)
        .forced(args.force_push);

    // Under `--dry-run` the push below is withheld by `rt.git()` and reported with the rest.
    let argv = render_argv(&push.to_push_spec().argv());
    rt.trace(&format!("agit: git {argv}"));
    pushing.set(true);
    let outcome = rt.git().push_agit(&push)?;
    // Relayed verbatim on success. Gitea's answer to an accepted AGit push — the pull request
    // URL, the "Processed 1 references" line — arrives on git's stderr as `remote:` lines, and a
    // wrapper that swallowed them would be the `tea` bug in a new place. A *refusal* is relayed
    // too, but through the error `push_agit` returns rather than ahead of it, so that its text is
    // redacted first — see "Where a refusal is printed" in the module docs.
    if !outcome.stderr.trim().is_empty() {
        // Verbatim: `warn` supplies the newline git's own output already ends with.
        support::warn(outcome.stderr.strip_suffix('\n').unwrap_or(&outcome.stderr));
    }

    // Everything past this point is a READ, and the write already succeeded. Nothing here may
    // fail the command.
    //
    // `locate` used to be `?`, so any error reading the pull request back — a 401, a decode, a
    // dropped connection — exited non-zero for a push the server had already accepted. Measured
    // with an invalid API token against a live Gitea (git auth is separate, so the push still
    // lands): exit 4, "refused your token", and the caller above then printing "your title and
    // body were saved; re-run with --recover" — inviting a retry of work that was done. The
    // pull request URL is in git's own output three lines further up.
    //
    // This is the bug the AGit integration test's `#[ignore]` was originally about: a null
    // `merge_commit_sha` failed the decode of a pull request that had just been created
    // successfully. That was fixed in the decoder, and the same shape reappeared one call
    // further out, where every other possible error reaches it too. Fixing the decoder fixed one
    // error; this fixes the position.
    // The number the server's reply named, for whoever needs it when the read-back fails.
    let pushed_as = outcome.pull_index.filter(|n| *n > 0).map(IssueIndex::new);
    let pr = match locate(api, slug, outcome.pull_index, base, &topic).await {
        Ok(Some(pr)) => pr,
        // The push succeeded, so the pull request exists; we just could not identify which one.
        // Reporting that honestly beats failing a command that did what it was asked.
        Ok(None) => {
            support::warn("pushed; could not identify the pull request the server created");
            PullRequest::default()
        }
        // Distinct from the case above and worth its own words: there we could not work out
        // WHICH pull request, here we know which and could not read it. Neither fails.
        Err(e) => {
            support::warn(&match outcome.pull_index {
                Some(n) => format!(
                    "push succeeded and pull request #{n} was created, but fetching it failed. No result on stdout: {e}"
                ),
                None => format!(
                    "push succeeded and the pull request exists, but fetching it failed. No result on stdout: {e}"
                ),
            });
            PullRequest::default()
        }
    };
    Ok((pr, pushed_as))
}

/// An argv rendered for a human to read, which is all `--debug` needs.
///
/// Not shell-quoted: nothing here is ever run through a shell, and quoting it would suggest the
/// line could be pasted into one.
fn render_argv(argv: &[std::ffi::OsString]) -> String {
    argv.iter().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>().join(" ")
}

/// The topic: `--topic`, or the current branch's name.
///
/// The branch name is a deliberate default rather than a convenience. Pushing the *same* topic again
/// updates the same pull request and a different topic opens a second one, so the default has to be
/// stable across invocations — a branch name is, a timestamp or a random word would not be.
fn topic_for(rt: &Runtime, args: &Args) -> Result<String> {
    if let Some(topic) = &args.topic {
        let topic = topic.trim();
        if topic.is_empty() {
            return Err(usage(
                "an AGit topic cannot be empty: Gitea refuses refs/for/<base> with no topic"
                    .to_owned(),
            ));
        }
        return Ok(topic.to_owned());
    }
    support::resolve::current_branch(rt.git(), "--topic").map_err(|e| {
        e.with_hint(
            "an AGit pull request is named by its topic, which is the branch name unless --topic \
             says otherwise; use the same topic again to update the pull request",
        )
    })
}

/// Find the pull request an AGit push created.
///
/// The server tells us: it prints the URL as a `remote:` line, which
/// [`gitea_core::context::git::agit::pull_index`] reads back — far more reliable than guessing
/// from the topic. Listing is the fallback for an instance whose message differs from the one we
/// know.
async fn locate(
    api: &Api,
    slug: &RepoSlug,
    reported: Option<i64>,
    base: &str,
    topic: &str,
) -> Result<Option<PullRequest>> {
    if let Some(index) = reported {
        return api.repo().get_pull_request(&slug.owner, &slug.name, index).await.map(Some);
    }
    let query = gitea_client::query::RepoListPullRequestsQuery::default()
        .with_state(StateFilter::Open.as_query())
        .with_base_branch(base);
    let mut stream = api.repo().list_pull_requests(&slug.owner, &slug.name, &query).take(50);
    let mut best: Option<PullRequest> = None;
    while let Some(item) = stream.next().await {
        let pr = item?;
        let agit = common::is_agit(&pr);
        // Gitea blanks an AGit head's branch name in the API, so the topic is usually not there
        // to match on; an empty label is then the best evidence available, and the newest AGit
        // pull request against this base is the one the push just made.
        let matches_topic = pr.head.as_ref().is_some_and(|h| {
            h.label.is_empty() || h.r#ref.contains(topic) || h.label.contains(topic)
        });
        if agit && matches_topic && best.as_ref().is_none_or(|b| pr.number.get() > b.number.get()) {
            best = Some(pr);
        }
    }
    Ok(best)
}

// ------------------------------------------------------------------------------------------- misc

fn open_compare(rt: &Runtime, slug: &RepoSlug, base: &str, head: &str) -> Result<()> {
    let url = compare_url(support::WebUrl::root(rt), slug, base, head)?;
    support::Interact::of(rt).open(&url)
}

/// The compare page of `base...head`. `path`, not `segment`: the page wants a branch's `/` as
/// it is; encoded as a path, so a `..` in a branch typed on the command line cannot climb out
/// of the page.
fn compare_url(
    root: support::WebUrl,
    slug: &RepoSlug,
    base: &str,
    head: &str,
) -> Result<support::WebUrl> {
    let tail = format!("compare/{base}...{head}");
    Ok(root.repo(slug)?.path(&gitea_core::http::encode::path_like(&tail)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitea_core::ErrorKind;
    use gitea_core::context::git::{FakeGit, GitOutput, agit};

    /// Bug this prevents: an address given to `--base` or `--head` (`pr create`) or `pr edit
    /// --base` sent to the server as a branch name, password and all. An address is refused at
    /// the command line, named without its password; `owner:branch` still names a fork's.
    #[test]
    fn an_address_is_no_branch_and_its_password_is_not_shown() {
        let url = "https://ada:s3cret@forge.test/acme/widget";
        for argv in [
            &["pr", "create", "--base", url][..],
            &["pr", "create", "--head", url],
            &["pr", "edit", "3", "--base", url],
        ] {
            let mut words = vec!["gea"];
            words.extend(argv);
            let e = match crate::cli::Parsed::from_argv(
                &words.iter().map(std::ffi::OsString::from).collect::<Vec<_>>(),
            ) {
                Err(crate::exit::Fail::Run(e)) => e,
                Err(crate::exit::Fail::Clap(e)) => panic!("{argv:?}: clap's own error: {e}"),
                Ok(_) => panic!("{argv:?} was accepted"),
            };
            assert_eq!(e.exit_code(), 2, "{argv:?}: {e}");
            let said = e.to_string();
            assert!(
                said.contains("not a branch") || said.contains("not a valid branch"),
                "{argv:?}: {said}"
            );
            assert!(!said.contains("s3cret"), "{argv:?}: {said}");
        }
        let ok = |argv: &[&str]| {
            let words: Vec<std::ffi::OsString> =
                ["gea"].iter().chain(argv).map(std::ffi::OsString::from).collect();
            crate::cli::Parsed::from_argv(&words).is_ok()
        };
        assert!(ok(&["pr", "create", "--head", "ada:feature/x", "--base", "main"]));
        assert!(ok(&["pr", "create", "--head", "ada-b.c_d:x"]));
        // An scp address and a userinfo are no OWNER:BRANCH, and an owner is a name.
        assert!(ok(&["pr", "create", "--head", "ada/widget-fork:feature"]));
        for head in ["git@forge.test:o/r.git", "a/b/c:x", "a b:x", ":x", "é:x"] {
            assert!(!ok(&["pr", "create", "--head", head]), "{head:?} was accepted");
        }
        assert!(ok(&["pr", "edit", "3", "--base", "release/1.2"]));
    }

    /// Bug this prevents: `pr create -w --fill-verbose` (or `--no-maintainer-edit`) opening the
    /// compare page and dropping the flag. Every flag of `pr create` is tried with `-w`, read
    /// from its own definition so a new flag cannot slip by: only `-B` and `-H`, which the page
    /// carries, are accepted; every other is refused (by `-w`'s check, or by clap).
    #[test]
    fn web_refuses_every_flag_the_compare_page_cannot_carry() {
        use clap::{CommandFactory, FromArgMatches};
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        let carried = ["web", "base", "head"];
        let cmd = Harness::command();
        let mut tried = 0;
        for arg in cmd.get_arguments() {
            let id = arg.get_id().as_str();
            if carried.contains(&id) || arg.is_positional() {
                continue;
            }
            let flag = match (arg.get_long(), arg.get_short()) {
                (Some(long), _) => format!("--{long}"),
                (None, Some(short)) => format!("-{short}"),
                (None, None) => continue,
            };
            let mut argv = vec!["gea".to_owned(), "-w".to_owned(), flag.clone()];
            if arg.get_action().takes_values() {
                argv.push(if id == "deadline" { "2026-01-01".to_owned() } else { "x".to_owned() });
            }
            tried += 1;
            let Ok(matches) = Harness::command().try_get_matches_from(&argv) else {
                continue; // refused by clap itself
            };
            let parsed = Harness::from_arg_matches(&matches).expect("parsed").args;
            assert!(validate(&parsed).is_err(), "{flag} with -w was not refused");
        }
        assert!(tried > 15, "only {tried} flags tried");
    }

    /// A branch typed on the command line reaches the compare page as it is, `/` and all; one
    /// with a `..` segment would climb out of the page and is refused.
    #[test]
    fn the_compare_page_keeps_a_branchs_slash_and_refuses_a_climb() {
        let root = || support::WebUrl::from_server("https://h.example");
        let slug = RepoSlug::new("o", "r");
        let url = compare_url(root(), &slug, "main", "feat/x").unwrap();
        assert_eq!(url.as_str(), "https://h.example/o/r/compare/main...feat/x");
        let e = compare_url(root(), &slug, "main", "feat/../../../admin").unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
    }

    /// Bug this prevents: `pr create --deadline 2026-12-31` sent in the create as 23:59:59 at
    /// UTC+13, which Gitea keeps as sent, overdue at 11:00 on its day on a server at UTC. The
    /// date is set once the pull request exists, through the deadline route, which moves it to
    /// the end of the day in the server's zone, and the pull request shown carries it.
    #[test]
    fn the_due_date_is_set_through_the_deadline_route_once_it_exists() {
        use std::sync::Arc;

        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing as t;

        let pr = r#"{"id":50,"number":5,"title":"t","state":"open","html_url":"https://forge.test/o/r/pulls/5"}"#;
        let fake = t::on(t::transport(), "POST", "/api/v1/repos/o/r/pulls", Canned::json(201, pr));
        let deadline = "/api/v1/repos/o/r/issues/5/deadline";
        let stored = r#"{"due_date":"2026-12-31T23:59:59Z"}"#;
        let fake = Arc::new(t::on(fake, "POST", deadline, Canned::json(201, stored)));
        let argv = [
            "pr",
            "create",
            "--title",
            "t",
            "-b",
            "b",
            "-B",
            "main",
            "--deadline",
            "2026-12-31",
            "-R",
            "o/r",
            "--json",
            "due_date",
        ];
        let (result, out) = t::run_captured(&argv, fake.clone(), t::checkout);
        result.unwrap();
        let created = t::body(&fake, "POST", "/api/v1/repos/o/r/pulls");
        assert!(created.get("due_date").is_none(), "{created}");
        assert_eq!(
            t::body(&fake, "POST", deadline),
            serde_json::json!({"due_date": "2026-12-31T00:00:00Z"})
        );
        assert!(out.contains("2026-12-31T23:59:59Z"), "{out}");
    }

    /// Bug this prevents: a reviewer request that failed after the pull request was opened ending
    /// the command there, so its boards were never written and nothing said what was left. The
    /// request is a step like the others, retried by the `gea api` call that makes it.
    #[test]
    fn a_failed_reviewer_request_is_a_step_and_the_boards_still_follow() {
        use std::sync::Arc;

        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing as t;

        let pr = r#"{"id":50,"number":5,"title":"t","state":"open","html_url":"https://forge.test/o/r/pulls/5"}"#;
        let fake = t::on(t::transport(), "POST", "/api/v1/repos/o/r/pulls", Canned::json(201, pr));
        let fake = Arc::new(t::on(
            fake,
            "POST",
            "/api/v1/repos/o/r/pulls/5/requested_reviewers",
            Canned::json(422, r#"{"message":"no such user"}"#),
        ));
        let argv =
            ["pr", "create", "--title", "t", "-b", "b", "-B", "main", "-r", "nosuch", "-R", "o/r"];
        let (result, out) = t::run_captured(&argv, fake, t::checkout);
        let e = result.unwrap_err();
        let ErrorKind::PartlyDone { what, failed, retry, .. } = e.kind() else {
            panic!("{:?}", e.kind())
        };
        assert_eq!(what, "pull request #5 was opened");
        assert_eq!(failed[0].0, "ask nosuch to review");
        assert_eq!(
            retry.iter().map(ToString::to_string).collect::<Vec<_>>(),
            [
                "gea api repos/o/r/pulls/5/requested_reviewers --host forge.test -f 'reviewers[]=nosuch'"
            ]
        );
        assert!(out.contains("pulls/5"), "the pull request is still shown: {out}");
    }

    /// `locate` asks for the number the *push* reported, and this is the behaviour it depends on:
    /// the pull request URL wins over the compare URL Gitea prints before it. Reading the first
    /// match would fetch pull request 0.
    #[test]
    fn the_pull_request_number_is_read_out_of_gits_output() {
        let output = "remote: \n\
             remote: Create a new pull request for 'main':\n\
             remote:   http://localhost:3000/me/proj/compare/main...me/topic\n\
             remote: \n\
             remote: Processed 1 references in total\n\
             remote: http://localhost:3000/me/proj/pulls/7\n";
        assert_eq!(agit::pull_index(output), Some(7));
        assert_eq!(agit::pull_index("remote: https://x/o/r/pull/3."), Some(3));
        assert_eq!(agit::pull_index("nothing here"), None);
    }

    /// The argv an AGit push produces, asserted against a fake rather than a server. The refspec
    /// *is* the protocol: `refs/for/<base>/<topic>` with the title and description as push
    /// options, and `--force` when the history was amended.
    #[test]
    fn an_agit_push_is_a_push_to_the_magic_ref_with_the_title_as_a_push_option() {
        let git = FakeGit::repo();
        let push = AgitPush::new("origin", AgitRef::new("main", "fix-parser").unwrap())
            .with_title("Fix the parser")
            .with_body("Fixes #12")
            .forced(true);
        git.push_agit(&push).expect("the fake accepts the push");
        assert_eq!(
            git.command_lines(),
            [
                "push --force origin HEAD:refs/for/main/fix-parser -o title=Fix the parser -o description=Fixes #12"
            ]
        );
    }

    /// Bug this prevents: a refusal reaching the user as "push failed" with the server's reason —
    /// and the `--force-push` remedy — dropped. It arrives inside the error rather than on stderr
    /// ahead of it, so that `gitea-core` can redact a credential embedded in the remote URL.
    ///
    /// Asserted on the **variant** and on what `error::render` makes of it, not on
    /// `Display`. `push_agit` now returns `ErrorKind::AgitRefused { refspec, remedy, stderr }`
    /// rather than a pre-formatted `Usage` string, so `to_string()` is only the headline and the
    /// advice lives where every other error's advice lives. That is the point of the variant:
    /// the remedy is classified once, from the scrubbed stderr, and the two can never disagree.
    #[test]
    fn a_refused_agit_push_carries_both_the_advice_and_gits_own_words() {
        use gitea_core::error::{AgitRemedy, ErrorKind, render};

        let git = FakeGit::repo().with_response(GitOutput::failure(
            1,
            "! [remote rejected] HEAD -> refs/for/main/t (non-fast-forward)",
        ));
        let push = AgitPush::new("origin", AgitRef::new("main", "t").unwrap()).with_title("x");
        let err = git.push_agit(&push).unwrap_err();

        let ErrorKind::AgitRefused { refspec, remedy, stderr } = &*err.kind else {
            panic!("a refused AGit push must be AgitRefused, not {:?}", err.kind())
        };
        assert_eq!(refspec, "HEAD:refs/for/main/t");
        assert_eq!(*remedy, AgitRemedy::ForcePush);
        assert!(stderr.contains("non-fast-forward"), "the server's own words: {stderr}");

        // ...and the rendered diagnostic still names this command's own flag, which is the
        // contract between the two crates.
        let shown = render::render(&err, render::Color::Never);
        assert!(shown.contains("--force-push"), "{shown}");
        assert!(shown.contains("non-fast-forward"), "{shown}");
    }

    /// Bug this prevents: `pr edit 0` printed after an AGit push whose pull request could not be
    /// read back (a default one, numbered 0). The number the push's reply named is used, and
    /// with neither known the note says `NUMBER`.
    #[test]
    fn the_agit_note_never_names_pull_request_zero() {
        let read = |n: i64| PullRequest { number: n.into(), ..PullRequest::default() };
        assert_eq!(super::known_number(&read(12), Some(7.into())), Some(12.into()));
        assert_eq!(super::known_number(&read(0), Some(7.into())), Some(7.into()));
        assert_eq!(super::known_number(&read(0), None), None);
        let host = gitea_core::config::HostKey::parse("forge.test").unwrap();
        let identity = crate::cmd::support::Identity::default();
        let said = super::agit_leftovers(&host, &RepoSlug::new("o", "r"), None, &identity);
        assert!(said.contains("`gea pr edit NUMBER --host forge.test -R o/r`"), "{said}");
        crate::cmd::support::testing::assert_pasteable(&said);
    }

    /// Bug this prevents: `pr create --agit -l bug --dry-run`, or one whose push failed, saying
    /// nothing of the labels, assignees and milestone an AGit push cannot carry: only a push
    /// that made the pull request said it. Said either way.
    #[test]
    fn an_agit_push_not_made_still_says_what_it_cannot_carry() {
        let argv = [
            "pr", "create", "-R", "o/r", "--agit", "--title", "t", "--body", "b", "--base", "main",
            "-l", "bug",
        ];
        let refused = || {
            crate::cmd::support::testing::checkout().with_response(GitOutput::failure(
                1,
                "! [remote rejected] HEAD -> refs/for/main/t (non-fast-forward)",
            ))
        };
        let fake = std::sync::Arc::new(crate::cmd::support::testing::transport());
        let said = crate::cmd::support::testing::warnings(|| {
            let (result, _) =
                crate::cmd::support::testing::run_captured(&argv, fake.clone(), refused);
            assert!(result.is_err(), "the push failed");
        });
        assert!(
            said.iter().any(|w| w.contains("carry only the title and description")
                && w.contains("pr edit NUMBER")),
            "{said:?}"
        );
        // Bug this prevents: said for a refusal before any push (an empty topic), where
        // nothing was about to carry the flags.
        let mut blank = argv.to_vec();
        blank.extend(["--topic", " "]);
        let said = crate::cmd::support::testing::warnings(|| {
            let (result, _) = crate::cmd::support::testing::run_captured(
                &blank,
                fake.clone(),
                crate::cmd::support::testing::checkout,
            );
            let e = result.unwrap_err();
            assert!(e.to_string().contains("topic cannot be empty"), "{e}");
        });
        assert!(!said.iter().any(|w| w.contains("carry only")), "{said:?}");
    }

    /// The note names a command that pastes, as the caller who opened the pull request.
    #[test]
    fn agit_leftovers_say_a_command_that_pastes() {
        let host = gitea_core::config::HostKey::parse("forge.test").unwrap();
        let globals = GlobalOpts { login: Some("ops".into()), ..GlobalOpts::default() };
        let identity = crate::cmd::support::Identity::of(&globals);
        let said =
            super::agit_leftovers(&host, &RepoSlug::new("o", "r"), Some(12.into()), &identity);
        // As the caller who opened it, the pull request's author, and by the number the push
        // gave it: said only once the pull request exists.
        assert!(said.contains("`gea pr edit 12 --host forge.test -R o/r --login ops`"), "{said}");
        crate::cmd::support::testing::assert_pasteable(&said);
    }

    /// Bug this prevents: after an AGit push whose pull request nobody could identify, the
    /// reviewers and the due date asked for on pull request #0, and the success line saying
    /// "pull request #0 was opened". Each step is left to its own `pr edit NUMBER` command,
    /// under the one failure, and the line names no number.
    #[test]
    fn steps_after_an_unidentified_agit_push_are_left_to_pr_edit_number() {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        assert_eq!(super::opened(None), "a pull request was opened");
        assert_eq!(super::opened(Some(12.into())), "pull request #12 was opened");
        let argv = ["gea", "--agit", "-r", "alice", "--deadline", "2026-12-31"];
        let args = <Harness as clap::Parser>::try_parse_from(argv).unwrap().args;
        let mut steps =
            FollowUps::new(super::opened(None), crate::cmd::support::follow_ups::Carry::default());
        super::unidentified(&args, &[], &mut steps).unwrap();
        let e = steps.finish().unwrap_err();
        assert!(e.to_string().starts_with("a pull request was opened, but"), "{e}");
        assert!(!e.to_string().contains("#0"), "{e}");
        let gitea_core::ErrorKind::PartlyDone { failed, retry, .. } = e.kind() else {
            panic!("{e:?}")
        };
        assert_eq!(failed.len(), 1, "{failed:?}");
        assert!(failed[0].1.reason.contains("ask alice to review, set the due date"), "{failed:?}");
        assert_eq!(
            retry.iter().map(ToString::to_string).collect::<Vec<_>>(),
            ["gea pr edit NUMBER --add-reviewer alice", "gea pr edit NUMBER --deadline 2026-12-31"]
        );
        // Nothing asked for: nothing to leave.
        let plain = <Harness as clap::Parser>::try_parse_from(["gea", "--agit"]).unwrap().args;
        let mut steps =
            FollowUps::new(super::opened(None), crate::cmd::support::follow_ups::Carry::default());
        super::unidentified(&plain, &[], &mut steps).unwrap();
        assert!(steps.finish().is_ok());
    }

    /// `--head` and `--agit` are contradictory: AGit has no head branch at all.
    #[test]
    fn agit_and_an_explicit_head_are_mutually_exclusive() {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        assert!(
            <Harness as clap::Parser>::try_parse_from(["gea", "--agit", "-H", "branch"]).is_err()
        );
        // ...and --topic/--force-push are meaningless without it.
        assert!(<Harness as clap::Parser>::try_parse_from(["gea", "--topic", "t"]).is_err());
        assert!(<Harness as clap::Parser>::try_parse_from(["gea", "--force-push"]).is_err());
    }

    /// A draft is a title prefix on Gitea. If this stops holding, `--draft` silently creates a
    /// perfectly ordinary pull request.
    #[test]
    fn draft_is_expressed_as_a_title_prefix() {
        assert_eq!(common::add_wip("Add the thing"), "WIP: Add the thing");
        assert!(
            serde_json::to_value(CreatePullRequestOption::default())
                .expect("serialisable")
                .get("draft")
                .is_none(),
            "if CreatePullRequestOption gains a `draft` field, use it instead of the prefix"
        );
    }

    fn fill_args(extra: &[&str]) -> Args {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        let argv = ["gea", "--fill"].into_iter().chain(extra.iter().copied());
        <Harness as clap::Parser>::try_parse_from(argv).expect("valid flags").args
    }

    const SERVER: &str = "0123456789abcdef0123456789abcdef01234567";

    /// Bug this prevents (gea#2, fjo#30): `aaa/main` fetched once and 30 commits behind. The
    /// server's base commit is in the checkout (it arrived through `origin`), so the range starts
    /// there and the stale ref is never consulted.
    #[test]
    fn fill_starts_at_the_servers_base_commit_not_a_stale_remote_tracking_ref() {
        let git = FakeGit::repo().with_rev("aaa/main").with_rev(&format!("{SERVER}^{{commit}}"));
        let range = fill_range(&git, "main", Some("aaa"), Some(SERVER)).unwrap();
        assert_eq!(range.revs, format!("{SERVER}..HEAD"));
        assert!(git.action_starting_with(&["fetch"]).is_none(), "nothing to fetch");
    }

    /// The base advanced on the server and nothing here has seen it yet: fetch it once, then use it.
    #[test]
    fn fill_fetches_the_base_when_the_servers_commit_is_missing() {
        let git = FakeGit::repo().with_rev("origin/main");
        let err = fill_range(&git, "main", Some("origin"), Some(SERVER)).unwrap_err();
        // The fake's fetch cannot make the commit appear, so this is the refusal — and the
        // fetch was attempted first.
        assert!(matches!(err.kind(), ErrorKind::Usage(m) if m.contains("pass --title")), "{err}");
        let fetch = git.action_starting_with(&["fetch"]).expect("the base was fetched");
        assert!(fetch.line().ends_with("origin main"), "{}", fetch.line());
    }

    /// Without a server commit to anchor to, the old order stands: remote-tracking, then local.
    #[test]
    fn without_a_server_commit_the_remote_tracking_ref_is_used() {
        let git = FakeGit::repo().with_rev("origin/main").with_rev("main");
        let range = fill_range(&git, "main", Some("origin"), None).unwrap();
        assert_eq!(range.revs, "origin/main..HEAD");
    }

    /// End to end over the fake: a one-commit branch whose stale base ref sits 30 commits behind
    /// gets that one commit's subject as its title, not the oldest of 31.
    #[test]
    fn a_one_commit_branch_is_titled_by_its_commit_whatever_the_stale_ref_says() {
        let mut stale: Vec<(String, &str)> =
            (1..=30).map(|n| (format!("chore(deps): update thing {n}"), "")).collect();
        stale.push(("fix: the only commit".to_owned(), "the body"));
        let stale: Vec<(&str, &str)> = stale.iter().map(|(s, b)| (s.as_str(), *b)).collect();
        let git = FakeGit::repo()
            .with_rev("aaa/main")
            .with_rev(&format!("{SERVER}^{{commit}}"))
            .with_log("aaa/main..HEAD", &stale)
            .with_log(&format!("{SERVER}..HEAD"), &[("fix: the only commit", "the body")]);
        let range = fill_range(&git, "main", Some("aaa"), Some(SERVER)).unwrap();
        let filled = fill(&git, fill_args(&[]).fill_mode().unwrap(), &range.revs).unwrap();
        assert_eq!(filled.commits, 1);
        assert_eq!(filled.draft.title, "fix: the only commit");
        assert_eq!(filled.draft.body, "the body");
    }

    /// Bug this prevents: `--fill` on a branch of an empty-message commit and one real commit
    /// counted one commit (subjects drop the empty one) and then took the first record, the
    /// empty one, for the title. Counting and choosing read the same records: the one commit
    /// with a subject is the title and body.
    #[test]
    fn fill_with_one_real_commit_beside_an_empty_one_takes_the_real_one() {
        let git = FakeGit::repo().with_log("base..HEAD", &[("", ""), ("fix: real", "why")]);
        let filled = fill(&git, fill_args(&[]).fill_mode().unwrap(), "base..HEAD").unwrap();
        assert_eq!(filled.commits, 1);
        assert_eq!((filled.draft.title.as_str(), filled.draft.body.as_str()), ("fix: real", "why"));
    }

    /// `--fill-first` takes the first commit with a subject: an empty-message commit has no
    /// title to give. With none that has one, there is nothing to fill from.
    #[test]
    fn fill_first_skips_a_commit_with_no_subject() {
        let git = FakeGit::repo().with_log("base..HEAD", &[("", ""), ("fix: real", "why")]);
        let filled = fill(&git, Fill::First, "base..HEAD").unwrap();
        assert_eq!((filled.draft.title.as_str(), filled.draft.body.as_str()), ("fix: real", "why"));
        let empty = FakeGit::repo().with_log("base..HEAD", &[("", "")]);
        assert!(fill(&empty, Fill::First, "base..HEAD").is_err(), "nothing to fill from");
    }

    #[test]
    fn fill_verbose_body_is_every_commit_message_oldest_first() {
        let git = FakeGit::repo().with_log(
            "base..HEAD",
            &[("feat: one", "why one\nmatters"), ("fix: two", ""), ("docs: three", "words")],
        );
        let filled = fill(&git, Fill::Verbose, "base..HEAD").unwrap();
        assert_eq!(filled.commits, 3);
        assert_eq!(filled.draft.title, "feat: one");
        assert_eq!(
            filled.draft.body,
            "feat: one\n\nwhy one\nmatters\n\nfix: two\n\ndocs: three\n\nwords"
        );
        let none = FakeGit::repo().with_log("base..HEAD", &[]);
        assert!(fill(&none, Fill::Verbose, "base..HEAD").is_err(), "nothing to fill from");
    }

    #[test]
    fn fill_verbose_conflicts_with_the_other_fills() {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        for other in ["--fill", "--fill-first"] {
            let parsed = <Harness as clap::Parser>::try_parse_from(["x", "--fill-verbose", other]);
            assert!(parsed.is_err(), "--fill-verbose with {other}");
        }
    }

    /// E10: the create request carries `allow_maintainer_edit` only when a flag says so, and
    /// then only `false`; otherwise the server's own default applies.
    #[test]
    fn no_maintainer_edit_sends_false_and_default_sends_nothing() {
        use std::sync::Arc;

        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let pr = r#"{"number":7,"title":"t","state":"open","html_url":"https://forge.test/o/r/pulls/7"}"#;
        for (flag, want) in [(None, None), (Some("--no-maintainer-edit"), Some(false))] {
            let fake = Arc::new(testing::on(
                testing::transport(),
                "POST",
                "/api/v1/repos/o/r/pulls",
                Canned::json(201, pr),
            ));
            let mut argv =
                vec!["pr", "create", "-R", "o/r", "--title", "t", "-b", "b", "-B", "main"];
            argv.extend(flag);
            testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap();
            let sent = testing::body(&fake, "POST", "/api/v1/repos/o/r/pulls");
            assert_eq!(
                sent.get("allow_maintainer_edit").and_then(serde_json::Value::as_bool),
                want,
                "{flag:?}: {sent}"
            );
        }
    }

    /// Bug this prevents: `pr create --agit` in a clone whose remote fetches from the repository
    /// but pushes to a fork told that no remote points at the repository, and only after the
    /// editor had taken the description. The remote is found, by its push URL, before anything
    /// is typed, and one that only fetches from the repository is named, with how to push there.
    #[test]
    fn agit_names_a_remote_that_fetches_from_the_repository_but_pushes_elsewhere() {
        use crate::cmd::support::testing as t;
        use gitea_core::context::git::FakeGit;
        let fake = std::sync::Arc::new(t::transport());
        let git = || {
            FakeGit::repo().with_branch("topic").with_split_remote(
                "origin",
                "https://forge.test/o/r.git",
                "https://forge.test/me/fork.git",
            )
        };
        let argv = [
            "pr", "create", "--agit", "-R", "o/r", "--base", "main", "--title", "t", "--body", "b",
        ];
        let err = t::run_argv(&argv, fake.clone(), git).expect_err("no remote pushes there");
        let said = err.to_string();
        assert!(
            said.contains("origin fetches from o/r but pushes to https://forge.test/me/fork.git"),
            "{said}"
        );
        assert!(t::requests(&fake).iter().all(|r| r.starts_with("GET ")), "nothing sent");
    }
}
