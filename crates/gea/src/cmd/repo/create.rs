//! `gea repo create` — the only place three irreversible Gitea choices can be made.
//!
//! `--mirror-from`, `--object-format` and `--trust-model` are all **creation-time only**:
//! `PATCH /repos/{owner}/{repo}` cannot turn an ordinary repository into a pull mirror, cannot
//! rewrite its object format, and cannot change its trust model. Putting them anywhere else would
//! be offering the user a flag that silently does nothing, so they live here and the module doc
//! says why.
//!
//! Everything else this command does is orchestration: one API call, then up to four `git`
//! invocations for `--source`, `--push` and `--clone`.

use std::path::PathBuf;

use clap::Args as ClapArgs;
use gitea_client::Api;
use gitea_core::context::git::{CloneSpec, GitCtx, PushSpec};
use gitea_core::types::{RepoSlug, same_name};
use gitea_core::{ErrorKind, Result};
use gitea_model::{
    CreateRepoOption, CreateRepoOptionTrustModel, EditRepoOption, GenerateRepoOption,
    MigrateRepoOptionsService, ObjectFormatName, Repository, Team,
};

use super::migrate;
use crate::args::{CloneUrl, known_enum};
use crate::cmd::support::usage;
use crate::cmd::support::{self, Compare, Emit, SetEdit};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

/// The visibility values the interactive picker offers, in the order it offers them.
const VISIBILITY: &[&str] = &["Public", "Private"];

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Create a repository.

Choose --public or --private, or answer the visibility prompt.
--mirror-from, --object-format, and --trust-model can only be set at creation.

  gea repo create my-thing --private --add-readme --license MIT
  gea repo create acme/service --public --clone
  gea repo create --source . --push --private
  gea repo create backup --private --mirror-from https://github.com/o/r
  gea repo create acme/service --private --team developers --label-set Default
  gea repo create svc --private --from-template acme/tmpl --no-copy labels --copy webhooks")]
pub struct Args {
    /// `owner/name`, or a bare name in your own account
    #[arg(value_name = "OWNER/NAME")]
    pub name: Option<String>,

    /// Anyone can read it
    #[arg(long, conflicts_with = "private")]
    pub public: bool,

    /// Only you and your collaborators can read it
    #[arg(long)]
    pub private: bool,

    /// One-line description
    #[arg(long, value_name = "TEXT")]
    pub description: Option<String>,

    /// Clone the new repository into the current directory
    #[arg(long, conflicts_with = "source")]
    pub clone: bool,

    /// Use this existing local repository as the source, adding a remote for the new one
    #[arg(short = 's', long, value_name = "PATH")]
    pub source: Option<PathBuf>,

    /// Push the source repository's current branch after creating
    #[arg(long, requires = "source")]
    pub push: bool,

    /// Name for the git remote that is added to --source
    #[arg(short = 'r', long, value_name = "NAME", default_value = "origin")]
    pub remote: String,

    /// Add a README, so the repository is not empty
    #[arg(long, conflicts_with_all = ["source", "mirror_from"])]
    pub add_readme: bool,

    /// Gitignore template(s) to seed, comma-separated (`gea repo gitignore list`)
    #[arg(long, value_name = "NAME", conflicts_with_all = ["source", "mirror_from"])]
    pub gitignore: Option<String>,

    /// Licence template to seed (`gea repo license list`)
    #[arg(long, value_name = "NAME", conflicts_with_all = ["source", "mirror_from"])]
    pub license: Option<String>,

    /// Create from a template repository. Spelled `--from-template` because `--template` is the
    /// global Go-template flag
    #[arg(long = "from-template", value_name = "OWNER/NAME", conflicts_with = "mirror_from")]
    pub from_template: Option<String>,

    /// Create as a pull mirror of this URL. Only possible at creation time — Gitea cannot
    /// convert an existing repository into a pull mirror
    #[arg(long, value_name = "URL", value_parser = mirror_source)]
    pub mirror_from: Option<CloneUrl>,

    /// Git object format. Gitea-only, and permanent
    #[arg(long, value_name = "FORMAT", value_parser = known_enum::<ObjectFormatName>())]
    pub object_format: Option<ObjectFormatName>,

    /// Signature trust model. Gitea-only, and permanent
    #[arg(long, value_name = "MODEL", value_parser = known_enum::<CreateRepoOptionTrustModel>())]
    pub trust_model: Option<CreateRepoOptionTrustModel>,

    /// Name of the initial branch
    #[arg(long, value_name = "BRANCH")]
    pub default_branch: Option<String>,

    /// Seed the issue labels from this label set (`gea repo label-set list`)
    #[arg(long = "label-set", value_name = "NAME", conflicts_with_all = ["mirror_from", "from_template"])]
    pub label_set: Option<String>,

    /// Give this team of the owning organization access (the owner must be an organization)
    #[arg(long, value_name = "TEAM", conflicts_with = "mirror_from")]
    pub team: Option<String>,

    /// Make the new repository a template. Spelled `--as-template` because `--template` is the
    /// global Go-template flag
    #[arg(long = "as-template", conflicts_with = "mirror_from")]
    pub as_template: bool,

    /// Also copy this from the template (content, labels and topics are copied by default);
    /// repeatable
    #[arg(long = "copy", value_name = "ITEM", value_enum, requires = "from_template")]
    pub copy: Vec<TemplateItem>,

    /// Do not copy this from the template; repeatable
    #[arg(long = "no-copy", value_name = "ITEM", value_enum, requires = "from_template")]
    pub no_copy: Vec<TemplateItem>,
}

/// What `--from-template` copies into the new repository: one `GenerateRepoOption` switch each.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, clap::ValueEnum)]
pub enum TemplateItem {
    // The files: the default branch's tree (Gitea's `git_content`).
    Content,
    Labels,
    Topics,
    GitHooks,
    Avatar,
    Webhooks,
    ProtectedBranches,
}

impl TemplateItem {
    /// What `create` copies when neither `--copy` nor `--no-copy` says otherwise: a template that
    /// copies nothing is a template nobody wanted, and `gh repo create --template` copies the
    /// content.
    pub const DEFAULT: &'static [Self] = &[Self::Content, Self::Labels, Self::Topics];

    /// Every item, so a body can say on or off for each.
    const ALL: &'static [Self] = &[
        Self::Content,
        Self::Labels,
        Self::Topics,
        Self::GitHooks,
        Self::Avatar,
        Self::Webhooks,
        Self::ProtectedBranches,
    ];

    /// The word on the command line.
    fn as_str(self) -> &'static str {
        match self {
            Self::Content => "content",
            Self::Labels => "labels",
            Self::Topics => "topics",
            Self::GitHooks => "git-hooks",
            Self::Avatar => "avatar",
            Self::Webhooks => "webhooks",
            Self::ProtectedBranches => "protected-branches",
        }
    }

    /// Set this item's switch on `body`. One exhaustive match: a new item is one arm.
    fn set(self, body: &mut GenerateRepoOption, on: bool) {
        let field = match self {
            Self::Content => &mut body.git_content,
            Self::Labels => &mut body.labels,
            Self::Topics => &mut body.topics,
            Self::GitHooks => &mut body.git_hooks,
            Self::Avatar => &mut body.avatar,
            Self::Webhooks => &mut body.webhooks,
            Self::ProtectedBranches => &mut body.protected_branch,
        };
        *field = Some(on);
    }
}

impl AsRef<str> for TemplateItem {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl std::fmt::Display for TemplateItem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The run-time-free checks: a contradictory `--copy`/`--no-copy` pair, and a `--team` with no
/// organization named to own the repository.
pub fn check(args: &Args) -> Result<()> {
    copy_switches(args).validate_flags("--copy", "--no-copy", Compare::Exact)?;
    if args.from_template.is_some() && template_items(args).is_empty() {
        return Err(usage(
            "--no-copy leaves nothing to copy from the template; keep at least one item, or add \
             one with --copy ITEM",
        ));
    }
    if args.team.is_some() && args.name.as_deref().and_then(owner_named).is_none() {
        return Err(team_needs_an_org());
    }
    Ok(())
}

fn copy_switches(args: &Args) -> SetEdit<'_, TemplateItem> {
    SetEdit::new(&args.copy, &args.no_copy)
}

/// The items `--from-template` copies: [`TemplateItem::DEFAULT`], edited by `--copy`/`--no-copy`.
fn template_items(args: &Args) -> Vec<TemplateItem> {
    copy_switches(args).apply(TemplateItem::DEFAULT.to_vec(), Compare::Exact)
}

/// A command line to paste, each word quoted for a POSIX shell.
fn command(words: &[&str]) -> String {
    words.iter().map(|w| support::shell_quote(w)).collect::<Vec<_>>().join(" ")
}

/// `--mirror-from`'s address. Credentials in it are refused like `repo migrate`'s, but this
/// command has no flags to carry them: an authenticated pull mirror is `repo migrate`'s job.
fn mirror_source(s: &str) -> std::result::Result<CloneUrl, crate::args::Refusal> {
    CloneUrl::parse_or(s, || {
        "--mirror-from's address carries credentials, which Gitea would store with it; for a \
         mirror that needs them, drop them from the address and run: gea repo migrate URL \
         OWNER/NAME --mirror --auth-user USER --auth-password-file FILE (a plain git source \
         takes a user and password; a token needs the forge named, e.g. --service \
         github|gitea|gitlab --auth-token-file FILE)"
            .to_owned()
    })
}

fn team_needs_an_org() -> gitea_core::Error {
    usage("--team needs an organization owner: gea repo create ORG/NAME --team TEAM")
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, args: &Args, emit: &mut Emit) -> Result<()> {
    let api = support::api(rt);
    // Before anything is created: a `--source` that is not a checkout would otherwise be found
    // out only after the repository exists.
    if let Some(source) = &args.source {
        ensure_checkout(rt, source)?;
    }
    let mut who = Me::default();
    let slug = name_for(rt, &api, args, &mut who).await?;
    // Before the repository exists, so a mistyped team creates nothing.
    let team = match &args.team {
        Some(name) => Some(team_for(&api, &slug, name, &mut who).await?),
        None => None,
    };
    let mut repo = create(rt, &api, args, &slug, &mut who).await?;

    // The repository exists from here on. The steps below are independent of each other, so a
    // failure in one does not stop the rest; what failed is reported at the end, with the
    // command that retries it.
    let retry = Retry::new(rt, globals);
    let mut steps = Aftermath::default();
    let RepoSlug { owner, name } = &slug;
    if let Some(team) = team {
        let granted = api.repo().add_team(owner, name, &team.name).await;
        steps.record(
            format!("give team {} access", team.name),
            retry.gea(&["raw", "repo", "add-team", owner, name, &team.name]),
            granted,
        )?;
    }
    if args.as_template && args.from_template.is_some() {
        // `GenerateRepoOption` has no `template` field, so a generated repository is made a
        // template by a second request.
        let mark = EditRepoOption { template: Some(true), ..EditRepoOption::default() };
        let marked = super::edit::patch_repo(rt, &api, &slug, &mark).await;
        let marked = marked.map(|edited| repo = edited);
        steps.record(
            "mark it a template".to_owned(),
            retry.gea(&["repo", "edit", &slug.to_string(), "--as-template"]),
            marked,
        )?;
    }
    after(rt, args, &repo, &retry, &mut steps)?;
    report(emit, &repo)?;
    steps.finish(&slug)
}

/// Who you are, asked at most once however many steps need it.
#[derive(Debug, Default)]
struct Me(Option<String>);

impl Me {
    async fn get(&mut self, api: &Api) -> Result<&str> {
        if self.0.is_none() {
            self.0 = Some(crate::args::user::me(api).await?);
        }
        Ok(self.0.as_deref().unwrap_or_default())
    }
}

/// The retry commands' words: a `gea` one carries this run's instance and identity globals (as
/// a `--select` follow-up does), so it reaches the same server as the same account.
struct Retry {
    carry: Vec<String>,
}

impl Retry {
    fn new(rt: &Runtime, globals: &GlobalOpts) -> Self {
        let mut carry = vec!["--host".to_owned(), support::WebUrl::root(rt).as_str().to_owned()];
        carry.extend(globals.carried().iter().map(|w| w.to_string_lossy().into_owned()));
        Self { carry }
    }

    /// `gea <words> <carried globals>`, quoted for the shell.
    fn gea(&self, words: &[&str]) -> String {
        let mut all = vec!["gea"];
        all.extend_from_slice(words);
        all.extend(self.carry.iter().map(String::as_str));
        command(&all)
    }
}

/// What the steps after the create did, and what they left undone.
#[derive(Debug, Default)]
struct Aftermath {
    done: Vec<String>,
    /// What failed, why, and the command that retries it.
    failed: Vec<(String, gitea_core::Error, String)>,
    /// What did not run because a step it needs failed, and the command that runs it.
    skipped: Vec<(String, String)>,
}

impl Aftermath {
    /// Note how `what` went. A write a dry run withheld ends the command as usual, so it is
    /// returned rather than recorded; anything else is recorded and the next step runs.
    /// `Ok(true)` when the step succeeded.
    fn record(&mut self, what: String, retry: String, result: Result<()>) -> Result<bool> {
        match result {
            Ok(()) => {
                self.done.push(what);
                Ok(true)
            }
            Err(e) if gitea_core::dry_run::withheld(&e) => Err(e),
            Err(e) => {
                self.failed.push((what, e, retry));
                Ok(false)
            }
        }
    }

    fn skip(&mut self, what: String, run: String) {
        self.skipped.push((what, run));
    }

    /// `Ok` when every step ran; otherwise a partial success (exit 1, not a usage error: the
    /// repository exists) naming what ran, what failed and why, and the commands that finish
    /// the job, in order.
    fn finish(self, slug: &RepoSlug) -> Result<()> {
        if self.failed.is_empty() {
            return Ok(());
        }
        let mut retry: Vec<String> = self.failed.iter().map(|(_, _, run)| run.clone()).collect();
        retry.extend(self.skipped.iter().map(|(_, run)| run.clone()));
        let mut failed: Vec<(String, String)> =
            self.failed.into_iter().map(|(what, e, _)| (what, e.to_string())).collect();
        failed.extend(
            self.skipped
                .into_iter()
                .map(|(what, _)| (what, "not run: it needs the step above".to_owned())),
        );
        Err(gitea_core::Error::new(ErrorKind::PartlyDone {
            what: format!("{slug} was created"),
            done: self.done,
            failed,
            retry,
        }))
    }
}

/// The team `--team` names, in the organization that will own the repository.
async fn team_for(api: &Api, slug: &RepoSlug, name: &str, who: &mut Me) -> Result<Team> {
    if same_name(&slug.owner, who.get(api).await?) {
        return Err(team_needs_an_org());
    }
    support::resolve::team(api, &slug.owner, name).await
}

/// The one API call, and the interaction that has to happen before it.
async fn create(
    rt: &Runtime,
    api: &Api,
    args: &Args,
    slug: &RepoSlug,
    who: &mut Me,
) -> Result<Repository> {
    let private = visibility(rt, args.public, args.private)?;

    if let Some(url) = &args.mirror_from {
        // A pull mirror is `POST /repos/migrate` with `mirror: true`, not `POST /user/repos`:
        // `gea repo migrate --mirror`'s body. Everything else here would be silently ignored by
        // that endpoint, so the flags that cannot apply are `conflicts_with`ed on the argument
        // instead of dropped quietly.
        let opts = migrate::MigrateOpts {
            service: &MigrateRepoOptionsService::Git,
            description: args.description.as_deref(),
            mirror: true,
            interval: None,
            items: migrate::Items::default(),
            lfs: false,
            lfs_endpoint: None,
            auth: &migrate::SourceAuth::None,
        };
        return migrate::post(api, &migrate::body(&slug.into(), url, private, &opts)).await;
    }

    if let Some(template) = &args.from_template {
        let template = template
            .parse::<RepoSlug>()
            .map_err(|_| usage(format!("--from-template wants owner/name, not {template:?}")))?;
        let mut body = GenerateRepoOption {
            name: slug.name.clone(),
            owner: slug.owner.clone(),
            description: args.description.clone(),
            default_branch: args.default_branch.clone(),
            private: Some(private),
            ..GenerateRepoOption::default()
        };
        let copied = template_items(args);
        for item in TemplateItem::ALL {
            item.set(&mut body, copied.contains(item));
        }
        return api.repo().generate_repo(&template.owner, &template.name, &body).await;
    }

    let body = repo_option(args, &slug.name, private);
    post(api, slug, who, &body).await
}

/// The owner an `owner/name` argument names; `None` for a bare name.
fn owner_named(arg: &str) -> Option<String> {
    arg.parse::<RepoSlug>().ok().map(|slug| slug.owner)
}

/// Create from scratch. The owner decides the endpoint: `POST /user/repos` for your own account,
/// `POST /orgs/{org}/repos` for anyone else's. The owner is the settled one, from the argument or
/// the prompt alike; who you are is asked once, and not again when the name already needed it.
///
/// Compared ignoring case, as Gitea compares user names: `Alice` is the account `alice`.
async fn post(
    api: &Api,
    slug: &RepoSlug,
    who: &mut Me,
    body: &CreateRepoOption,
) -> Result<Repository> {
    if same_name(&slug.owner, who.get(api).await?) {
        return api.repo().create_current_user_repo(body).await;
    }
    api.org().create_org_repo(&slug.owner, body).await
}

/// The `CreateRepoOption` for a from-scratch repository.
///
/// Split out and `pub(crate)` for its unit test: the `auto_init` coupling below is the kind of
/// thing that is easy to get wrong and impossible to notice, because the repository is created
/// either way — just empty.
pub(crate) fn repo_option(args: &Args, name: &str, private: bool) -> CreateRepoOption {
    // Gitea only writes a README, a .gitignore or a LICENSE when `auto_init` is set, and it
    // ignores those three fields entirely without it. So asking for any of them implies it;
    // otherwise `--license MIT` would be accepted and produce a repository with no licence.
    let seeded = args.add_readme || args.gitignore.is_some() || args.license.is_some();
    CreateRepoOption {
        name: name.to_owned(),
        description: args.description.clone(),
        private: Some(private),
        auto_init: Some(seeded),
        // The name of the README *template*, not a filename. Gitea rejects `auto_init` with an
        // empty one.
        readme: seeded.then(|| "Default".to_owned()),
        gitignores: args.gitignore.clone(),
        license: args.license.clone(),
        default_branch: args.default_branch.clone(),
        object_format_name: args.object_format.clone(),
        trust_model: args.trust_model.clone(),
        issue_labels: args.label_set.clone(),
        template: args.as_template.then_some(true),
    }
}

/// `--public` / `--private`, or the prompt, or an error naming both flags.
///
/// Deliberately no default. A default of public eventually publishes somebody's private work; a
/// default of private surprises the other half of users. `gh` prompts for exactly this reason and
/// refuses non-interactively, and so do we.
///
/// Shared with `repo migrate`, which takes the same `--public`/`--private` pair.
pub(crate) fn visibility(rt: &Runtime, public: bool, private: bool) -> Result<bool> {
    if private {
        return Ok(true);
    }
    if public {
        return Ok(false);
    }
    if !support::can_prompt(rt) {
        return Err(usage(format!(
            "visibility is not guessed, and gea cannot ask ({}); pass --public or --private",
            support::interact::why_not_asked_rt(rt)
        )));
    }
    let labels: Vec<String> = VISIBILITY.iter().map(|s| (*s).to_owned()).collect();
    Ok(support::interact::select(
        support::interact::Needed::Flag("--public or --private"),
        "Visibility",
        &labels,
    )? == 1)
}

/// The repository to create: the argument, the `--source` directory's name, or a prompt. A bare
/// name is in your account.
async fn name_for(rt: &Runtime, api: &Api, args: &Args, who: &mut Me) -> Result<RepoSlug> {
    let typed = match (&args.name, &args.source) {
        (Some(arg), _) => arg.clone(),
        // `--source .` is the common shape, and `.` has no useful basename, so the *canonical*
        // path is what gets read. Without this the repository would be called ".".
        (None, Some(source)) => match absolute(source).file_name().and_then(|s| s.to_str()) {
            Some(name) => name.to_owned(),
            None => return Err(support::missing("a name", "the repository name")),
        },
        (None, None) => {
            if !support::can_prompt(rt) {
                return Err(support::missing("a name (or -s/--source)", "the repository name"));
            }
            support::interact::ask(
                support::interact::Needed::Value("the repository name"),
                "Repository name",
                None,
            )?
        }
    };
    slug_for(api, &typed, who).await
}

/// `owner/name` as typed, or a bare name in your account.
async fn slug_for(api: &Api, typed: &str, who: &mut Me) -> Result<RepoSlug> {
    match typed.parse::<RepoSlug>() {
        Ok(slug) => Ok(slug),
        Err(_) => Ok(RepoSlug::new(who.get(api).await?, typed.trim())),
    }
}

/// `--source` as an absolute path: relative to `--cwd` like every path that names a checkout,
/// then canonical, so a retry printed with it works from any directory.
fn absolute(source: &std::path::Path) -> std::path::PathBuf {
    let source = crate::session::checkout_path(Some(source))
        .map_or_else(|| source.to_path_buf(), crate::session::ResolvedPath::into_path_buf);
    source.canonicalize().unwrap_or(source)
}

/// Refusing rather than running `git init`: `git init` in the wrong directory is a mess to undo,
/// and a directory the user believed was a repository not being one is worth knowing about.
fn ensure_checkout(rt: &Runtime, source: &std::path::Path) -> Result<()> {
    if rt.git_in(source).git_dir()?.is_none() {
        return Err(usage(format!(
            "{} is not a git repository; run `git init` and make a commit there first",
            source.display()
        )));
    }
    Ok(())
}

/// `--source`, `--push` and `--clone`, in the only order that works. Each step's outcome goes
/// into `steps`; a push needs the remote, so it is skipped when wiring the remote failed, and
/// never goes to a remote that names some other repository.
fn after(
    rt: &Runtime,
    args: &Args,
    repo: &Repository,
    retry: &Retry,
    steps: &mut Aftermath,
) -> Result<()> {
    rt.learn_instance_root(repo);
    if let Some(source) = &args.source {
        let abs = absolute(source);
        let path = abs.to_string_lossy();
        let remote = &args.remote;
        let git = rt.git_in(source);
        let exists = git.remote_exists(remote);
        let fix = if matches!(exists, Ok(true)) { "set-url" } else { "add" };
        let wired = exists.and_then(|exists| wire_source(rt, git.as_ref(), remote, repo, exists));
        let wired = steps.record(
            format!("add remote {remote} in {path}"),
            command(&["git", "-C", &path, "remote", fix, remote, &repo.clone_url]),
            wired,
        )?;
        if args.push {
            let what = format!("push {path} to {remote}");
            let run = command(&["git", "-C", &path, "push", "-u", remote, "HEAD"]);
            if wired {
                // `HEAD` rather than a branch name, so this works on a repository whose initial
                // branch is `master`, `main`, or anything else — and `-u` so the next bare
                // `git push` in that clone knows where to go.
                let pushed = git.push_or_fail(
                    &PushSpec::new(remote)
                        .with_refspec("HEAD")
                        .setting_upstream(true)
                        .with_progress(),
                );
                steps.record(what, run, pushed.map(drop))?;
            } else {
                steps.skip(what, run);
            }
        }
    }

    if args.clone {
        let cloned =
            rt.git().clone_repo(&CloneSpec::new(&repo.clone_url).into_dir(&repo.name)).map(drop);
        steps.record(
            format!("clone it into {}", repo.name),
            retry.gea(&["repo", "clone", &repo.full_name]),
            cloned,
        )?;
    }
    Ok(())
}

/// `--source`'s remote for the new repository. One that is there already is kept only when it
/// names this repository (over https or ssh); one that names another is an error, so nothing
/// is ever pushed to it.
fn wire_source(
    rt: &Runtime,
    git: &dyn GitCtx,
    remote: &str,
    repo: &Repository,
    exists: bool,
) -> Result<()> {
    wire_source_with(git, remote, repo, rt.host(), exists)?;
    let said = if exists { "already names" } else { "added for" };
    support::note(rt.term(), &format!("remote {remote} {said} {}", repo.full_name));
    Ok(())
}

/// [`wire_source`] without the runtime: what it does to `git`, and whether it refuses.
fn wire_source_with(
    git: &dyn GitCtx,
    remote: &str,
    repo: &Repository,
    host: &gitea_core::config::HostKey,
    exists: bool,
) -> Result<()> {
    if !exists {
        return git.remote_add(remote, &repo.clone_url);
    }
    let urls: Vec<String> = git
        .remotes()?
        .into_iter()
        .filter(|r| r.name == remote)
        .flat_map(|r| r.urls().map(str::to_owned).collect::<Vec<_>>())
        .collect();
    match urls.iter().find(|url| !points_at(url, repo, host)) {
        None => Ok(()),
        Some(other) => Err(usage(format!(
            "remote {remote} already exists and points at {other}, not {}; it was left alone and \
             nothing was pushed",
            repo.full_name
        ))),
    }
}

/// Whether a remote's address names `repo`: its https or ssh address (ignoring a trailing `.git`
/// or `/` and case), or any address this instance resolves to the same repository.
fn points_at(url: &str, repo: &Repository, host: &gitea_core::config::HostKey) -> bool {
    let norm =
        |u: &str| u.trim().trim_end_matches('/').trim_end_matches(".git").to_ascii_lowercase();
    let wanted = norm(url);
    if [&repo.clone_url, &repo.ssh_url]
        .iter()
        .any(|known| !known.is_empty() && norm(known) == wanted)
    {
        return true;
    }
    let Ok(slug) = repo.full_name.parse::<RepoSlug>() else { return false };
    let hosts = [host.clone()];
    matches!(
        gitea_core::context::remote_url::resolve(url, &hosts),
        gitea_core::context::remote_url::Resolution::Matched { slug: found, .. } if found.same_repo(&slug)
    )
}

/// The new repository: its document under `--json`, otherwise its URL on stdout. Shared with
/// `repo migrate`.
pub(crate) fn report(emit: &mut Emit, repo: &Repository) -> Result<()> {
    if emit.machine() {
        return emit.json(repo);
    }
    // The URL and nothing else, on stdout: it is the one piece of output a script wants to
    // capture, and `gh repo create` prints the same thing.
    emit.line(&repo.html_url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Harness {
        #[command(flatten)]
        args: Args,
    }

    fn parse(words: &[&str]) -> Args {
        Harness::try_parse_from(words).unwrap_or_else(|e| panic!("{words:?}: {e}")).args
    }

    /// Bug this prevents: `gea repo create Alice/thing`, signed in as `alice`, going to the
    /// organisation endpoint and failing, because the owner differed from the login only in
    /// case. Gitea's user names are case-insensitive.
    #[tokio::test]
    async fn your_own_name_in_another_case_creates_in_your_account() {
        use crate::cmd::support::testing;
        let repo = r#"{"id":1,"name":"thing","full_name":"alice/thing"}"#;
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/user",
            gitea_core::http::transport::Canned::json(200, r#"{"id":1,"login":"alice"}"#),
        );
        let fake = testing::on(
            fake,
            "POST",
            "/api/v1/user/repos",
            gitea_core::http::transport::Canned::json(201, repo),
        );
        let api = testing::api(std::sync::Arc::new(fake));
        let body = repo_option(&parse(&["gea", "Alice/thing"]), "thing", false);
        let slug: RepoSlug = "Alice/thing".parse().unwrap();
        let made =
            post(&api, &slug, &mut Me::default(), &body).await.expect("created in the account");
        assert_eq!(made.full_name, "alice/thing");
    }

    /// Bug this prevents: an `owner/name` answered at the prompt (no argument) created in your
    /// account, because the endpoint was chosen from the argument rather than the settled name.
    /// The prompt itself needs a terminal, so this drives the step after it with what it
    /// returns.
    #[tokio::test]
    async fn the_settled_owner_decides_the_endpoint_whatever_named_it() {
        use crate::cmd::support::testing;
        use gitea_core::http::transport::Canned;
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/user",
            Canned::json(200, r#"{"id":1,"login":"me"}"#),
        );
        let fake = testing::on(
            fake,
            "POST",
            "/api/v1/orgs/acme/repos",
            Canned::json(201, r#"{"id":2,"name":"x","full_name":"acme/x"}"#),
        );
        let fake = std::sync::Arc::new(fake);
        let api = testing::api(std::sync::Arc::clone(&fake));
        let mut who = Me::default();
        let typed_at_the_prompt = slug_for(&api, "acme/x", &mut who).await.unwrap();
        let body = repo_option(&parse(&["gea"]), "x", true);
        let made = post(&api, &typed_at_the_prompt, &mut who, &body).await.unwrap();
        assert_eq!(made.full_name, "acme/x");
        // A bare name already asked who you are; the post does not ask again.
        let mut who = Me(Some("me".into()));
        let fake2 = std::sync::Arc::new(testing::on(
            testing::transport(),
            "POST",
            "/api/v1/user/repos",
            Canned::json(201, r#"{"id":3,"name":"y","full_name":"me/y"}"#),
        ));
        let api2 = testing::api(std::sync::Arc::clone(&fake2));
        let bare = slug_for(&api2, "y", &mut who).await.unwrap();
        post(&api2, &bare, &mut who, &body).await.unwrap();
        assert_eq!(testing::requests(&fake2), ["POST /api/v1/user/repos"]);
    }

    /// A `--source` that is not a checkout is refused before the repository is created.
    #[test]
    fn a_source_that_is_not_a_checkout_creates_nothing() {
        use crate::cmd::support::testing as t;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().display().to_string();
        let fake = server();
        let (r, _) = t::run_captured(
            &["repo", "create", "x", "--private", "--source", &path],
            std::sync::Arc::clone(&fake),
            t::checkout,
        );
        let e = r.unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(t::requests(&fake).is_empty(), "{:?}", t::requests(&fake));
    }

    /// An existing remote is kept only when it names the new repository, over https or ssh.
    #[test]
    fn an_existing_remote_must_name_the_new_repository() {
        let host = gitea_core::config::HostKey::parse("git.example.org").unwrap();
        let repo = Repository {
            full_name: "acme/x".into(),
            clone_url: "https://git.example.org/acme/x.git".into(),
            ssh_url: "git@git.example.org:acme/x.git".into(),
            ..Repository::default()
        };
        assert!(points_at("https://git.example.org/acme/x.git", &repo, &host));
        assert!(points_at("https://git.example.org/ACME/x/", &repo, &host));
        assert!(points_at("git@git.example.org:acme/x.git", &repo, &host));
        assert!(points_at("ssh://git@git.example.org/acme/x", &repo, &host));
        assert!(!points_at("https://github.com/acme/x.git", &repo, &host));
        assert!(!points_at("https://git.example.org/acme/other.git", &repo, &host));

        let foreign = gitea_core::context::git::FakeGit::repo()
            .with_remote("origin", "https://github.com/someone/else.git");
        let refused = wire_source_with(&foreign, "origin", &repo, &host, true).unwrap_err();
        assert!(refused.to_string().contains("nothing was pushed"), "{refused}");
        assert!(foreign.command_lines().is_empty(), "{:?}", foreign.command_lines());
        let ours = gitea_core::context::git::FakeGit::repo()
            .with_remote("origin", "git@git.example.org:acme/x.git");
        wire_source_with(&ours, "origin", &repo, &host, true).unwrap();
    }

    /// A step failing after the create is a partial success: exit 1, never the usage error 2,
    /// with every retry carrying the globals that reach the same server as the same account.
    #[test]
    fn a_partial_success_exits_1_and_its_retries_carry_the_globals() {
        use crate::cmd::support::testing as t;
        use gitea_core::http::transport::Canned;
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/user",
            Canned::json(200, r#"{"id":1,"login":"me"}"#),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/orgs/acme/teams",
            t::one_page(r#"[{"id":9,"name":"devs"}]"#),
        );
        let fake = t::on(fake, "POST", "/api/v1/orgs/acme/repos", Canned::json(201, MADE));
        let fake = t::on(
            fake,
            "PUT",
            "/api/v1/repos/acme/x/teams/devs",
            Canned::json(403, r#"{"message":"forbidden"}"#),
        );
        let argv = ["repo", "create", "acme/x", "--private", "--team", "devs", "--sudo", "bob"];
        let (r, _) = t::run_captured(&argv, std::sync::Arc::new(fake), t::checkout);
        let e = r.unwrap_err();
        assert_eq!(e.exit_code(), 1, "{e}");
        let ErrorKind::PartlyDone { retry, .. } = e.kind() else { panic!("{e:?}") };
        assert_eq!(
            retry,
            &["gea raw repo add-team acme x devs --host https://forge.test --sudo bob".to_owned()]
        );
    }

    /// Bug this prevents: `--license MIT` being accepted and producing a repository with no
    /// LICENSE file, because Gitea ignores `license` unless `auto_init` is also set. The
    /// repository is created either way, so nothing fails — the licence is just missing.
    #[test]
    fn asking_for_a_licence_turns_on_auto_init() {
        let args = parse(&["gea", "thing", "--private", "--license", "MIT"]);
        let body = repo_option(&args, "thing", true);
        assert_eq!(
            body.auto_init,
            Some(true),
            "license without auto_init is silently dropped by Gitea"
        );
        assert_eq!(body.license.as_deref(), Some("MIT"));
        assert_eq!(
            body.readme.as_deref(),
            Some("Default"),
            "auto_init with an empty readme template is rejected"
        );

        // ...and a plain create stays empty, which is what `gh repo create` does. The field is
        // *omitted* rather than sent as `""`: an unset flag is not a value, and every
        // `Some(String::new())` in a request body is one more way to overwrite something by
        // accident — the whole point of the `skip_serializing_if` the model already carries.
        let args = parse(&["gea", "thing", "--private"]);
        let body = repo_option(&args, "thing", true);
        assert_eq!(body.auto_init, Some(false));
        assert_eq!(body.readme, None);
    }

    #[test]
    fn a_gitignore_or_readme_also_turns_on_auto_init() {
        for words in [
            &["gea", "t", "--public", "--add-readme"][..],
            &["gea", "t", "--public", "--gitignore", "Rust"][..],
        ] {
            assert_eq!(repo_option(&parse(words), "t", false).auto_init, Some(true), "{words:?}");
        }
    }

    /// The two Gitea-only permanent choices must reach the wire as the API's own strings.
    #[test]
    fn object_format_and_trust_model_round_trip() {
        let args = parse(&[
            "gea",
            "t",
            "--public",
            "--object-format",
            "sha256",
            "--trust-model",
            "committer",
        ]);
        let body = repo_option(&args, "t", false);
        let json = serde_json::to_value(&body).expect("serialisable");
        assert_eq!(json["object_format_name"], "sha256");
        assert_eq!(json["trust_model"], "committer");
    }

    /// Bug this prevents: `--mirror-from` quietly co-existing with flags `POST /repos/migrate`
    /// does not implement, so `--license MIT --mirror-from …` looks accepted and does nothing.
    #[test]
    fn mirror_from_refuses_the_flags_it_cannot_honour() {
        for words in [
            &["gea", "t", "--public", "--mirror-from", "https://x/y", "--license", "MIT"][..],
            &["gea", "t", "--public", "--mirror-from", "https://x/y", "--add-readme"][..],
            &["gea", "t", "--public", "--mirror-from", "https://x/y", "--from-template", "a/b"][..],
        ] {
            assert!(Harness::try_parse_from(words).is_err(), "{words:?} should be refused");
        }
    }

    const MADE: &str = r#"{"id":2,"name":"x","full_name":"acme/x","owner":{"login":"acme"},"html_url":"https://forge.test/acme/x","clone_url":"https://forge.test/acme/x.git"}"#;
    const MINE: &str = r#"{"id":3,"name":"x","full_name":"me/x","owner":{"login":"me"},"html_url":"https://forge.test/me/x","clone_url":"https://forge.test/me/x.git"}"#;

    /// A server that knows who you are (`me`), the organization `acme` with team `devs`, and
    /// answers every create and the template routes.
    fn server() -> std::sync::Arc<gitea_core::http::FakeTransport> {
        use crate::cmd::support::testing as t;
        use gitea_core::http::transport::Canned;
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/user",
            Canned::json(200, r#"{"id":1,"login":"me"}"#),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/orgs/acme/teams",
            t::one_page(r#"[{"id":9,"name":"devs"}]"#),
        );
        let fake = t::on(fake, "GET", "/api/v1/orgs/nope/teams", t::one_page("[]"));
        let fake = t::on(fake, "POST", "/api/v1/orgs/acme/repos", Canned::json(201, MADE));
        let fake = t::on(fake, "POST", "/api/v1/orgs/nope/repos", Canned::json(201, MADE));
        let fake = t::on(fake, "PUT", "/api/v1/repos/acme/x/teams/devs", t::empty());
        let fake = t::on(fake, "POST", "/api/v1/user/repos", Canned::json(201, MINE));
        let fake = t::on(fake, "POST", "/api/v1/repos/acme/tmpl/generate", Canned::json(201, MINE));
        let fake = t::on(fake, "PATCH", "/api/v1/repos/me/x", Canned::json(200, MINE));
        std::sync::Arc::new(fake)
    }

    /// `gea repo create <argv>` against [`server`], and the requests it made.
    fn created(
        argv: &[&str],
    ) -> (gitea_core::Result<()>, std::sync::Arc<gitea_core::http::FakeTransport>) {
        use crate::cmd::support::testing as t;
        let fake = server();
        let mut words = vec!["repo", "create"];
        words.extend(argv);
        let (result, _) = t::run_captured(&words, std::sync::Arc::clone(&fake), t::checkout);
        (result, fake)
    }

    #[test]
    fn label_set_is_sent_as_issue_labels() {
        use crate::cmd::support::testing as t;
        let (result, fake) = created(&["x", "--private", "--label-set", "Default"]);
        result.unwrap();
        let body = t::body(&fake, "POST", "/api/v1/user/repos");
        assert_eq!(body["issue_labels"], "Default");
        assert_eq!(body["auto_init"], false, "a label set does not need a first commit");
    }

    #[test]
    fn team_is_granted_after_the_repository_is_created() {
        use crate::cmd::support::testing as t;
        let (result, fake) = created(&["acme/x", "--private", "--team", "DEVS"]);
        result.unwrap();
        assert_eq!(
            t::requests(&fake),
            [
                "GET /api/v1/user",
                "GET /api/v1/orgs/acme/teams",
                // Who you are is asked once, for the team check and the endpoint alike.
                "POST /api/v1/orgs/acme/repos",
                "PUT /api/v1/repos/acme/x/teams/devs",
            ]
        );
    }

    /// Bug this prevents: a mistyped team discovered only after the repository exists.
    #[test]
    fn team_is_resolved_before_the_repository_is_created() {
        use crate::cmd::support::testing as t;
        let (result, fake) = created(&["nope/x", "--private", "--team", "devs"]);
        let e = result.unwrap_err();
        assert!(e.to_string().contains("devs"), "{e}");
        assert!(t::calls(&fake, "POST", "/api/v1/orgs/nope/repos").is_empty(), "created anyway");
    }

    #[test]
    fn team_with_your_own_account_is_refused() {
        use crate::cmd::support::testing as t;
        let (result, fake) = created(&["me/x", "--private", "--team", "devs"]);
        let e = result.unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("--team needs an organization owner"), "{e}");
        assert!(t::calls(&fake, "POST", "/api/v1/user/repos").is_empty());
        // A bare name is your own account, refused before any request.
        let (result, fake) = created(&["x", "--private", "--team", "devs"]);
        assert_eq!(result.unwrap_err().exit_code(), 2);
        assert!(t::requests(&fake).is_empty());
    }

    /// A failed grant does not stop the clone, and the error says what was done and how to
    /// finish.
    #[test]
    fn a_failed_step_still_runs_the_rest_and_names_each_retry() {
        use crate::cmd::support::testing as t;
        use gitea_core::http::transport::Canned;
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/user",
            Canned::json(200, r#"{"id":1,"login":"me"}"#),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/orgs/acme/teams",
            t::one_page(r#"[{"id":9,"name":"devs"}]"#),
        );
        let fake = t::on(fake, "POST", "/api/v1/orgs/acme/repos", Canned::json(201, MADE));
        let fake = t::on(
            fake,
            "PUT",
            "/api/v1/repos/acme/x/teams/devs",
            Canned::json(403, r#"{"message":"forbidden"}"#),
        );
        let fake = std::sync::Arc::new(fake);
        let argv = ["repo", "create", "acme/x", "--private", "--team", "devs", "--clone"];
        let (result, out) = t::run_captured(&argv, std::sync::Arc::clone(&fake), t::checkout);
        assert!(
            out.contains("https://forge.test/acme/x"),
            "the repository is still reported: {out}"
        );
        let e = result.unwrap_err();
        assert_eq!(e.to_string(), "acme/x was created, but 1 step after it failed");
        let ErrorKind::PartlyDone { done, failed, retry, .. } = e.kind() else { panic!("{e:?}") };
        assert_eq!(done, &["clone it into x".to_owned()]);
        assert_eq!(failed[0].0, "give team devs access");
        assert!(retry[0].starts_with("gea raw repo add-team acme x devs"), "{retry:?}");
    }

    #[test]
    fn a_step_that_needs_a_failed_one_is_named_as_not_run() {
        let mut steps = Aftermath::default();
        let failed = steps
            .record(
                "add remote origin in src".into(),
                "git -C src remote add origin u".into(),
                Err(usage("boom")),
            )
            .unwrap();
        assert!(!failed);
        steps.skip("push src to origin".into(), "git -C src push -u origin HEAD".into());
        let slug: RepoSlug = "o/r".parse().unwrap();
        let e = steps.finish(&slug).unwrap_err();
        let ErrorKind::PartlyDone { failed, retry, .. } = e.kind() else { panic!("{e:?}") };
        assert_eq!(
            failed[1],
            ("push src to origin".to_owned(), "not run: it needs the step above".to_owned())
        );
        assert_eq!(retry, &["git -C src remote add origin u", "git -C src push -u origin HEAD"]);
        assert!(Aftermath::default().finish(&slug).is_ok());
    }

    /// `repo create` has no flags for source credentials, so the refusal points at the command
    /// that has them.
    #[test]
    fn mirror_from_with_credentials_points_at_repo_migrate() {
        use crate::cmd::support::testing as t;
        let fake = std::sync::Arc::new(t::transport());
        let argv = ["repo", "create", "x", "--private", "--mirror-from", "https://u:p@h/o/r.git"];
        let parsed = crate::cli::Parsed::from_argv(
            &std::iter::once("gea").chain(argv).map(std::ffi::OsString::from).collect::<Vec<_>>(),
        );
        let Err(crate::exit::Fail::Run(e)) = parsed else { panic!("refused at parse time") };
        let said = e.to_string();
        assert!(
            said.contains("gea repo migrate") && said.contains("--auth-password-file"),
            "{said}"
        );
        assert!(!said.contains("pass --auth-user or"), "{said}");
        assert!(fake.calls().is_empty());
    }

    #[test]
    fn no_copy_that_leaves_nothing_is_refused() {
        use crate::cmd::support::testing as t;
        let (result, fake) = created(&[
            "x",
            "--private",
            "--from-template",
            "acme/tmpl",
            "--no-copy",
            "content",
            "--no-copy",
            "labels",
            "--no-copy",
            "topics",
        ]);
        let e = result.unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("--copy"), "{e}");
        assert!(t::requests(&fake).is_empty());
    }

    /// Every word of a retry is quoted for the shell: a path with a space survives a paste.
    #[test]
    fn retry_commands_quote_each_word() {
        assert_eq!(
            command(&["git", "-C", "my src", "remote", "add", "origin", "https://h/o/r.git"]),
            "git -C 'my src' remote add origin https://h/o/r.git"
        );
        assert_eq!(
            command(&["gea", "raw", "repo", "add-team", "o", "r", "Dev Team"]),
            "gea raw repo add-team o r 'Dev Team'"
        );
    }

    #[test]
    fn as_template_from_scratch_sets_template() {
        use crate::cmd::support::testing as t;
        let (result, fake) = created(&["x", "--private", "--as-template"]);
        result.unwrap();
        assert_eq!(t::body(&fake, "POST", "/api/v1/user/repos")["template"], true);
        assert!(t::calls(&fake, "PATCH", "/api/v1/repos/me/x").is_empty());
    }

    #[test]
    fn as_template_from_a_template_patches_after_generating() {
        use crate::cmd::support::testing as t;
        let (result, fake) =
            created(&["x", "--private", "--from-template", "acme/tmpl", "--as-template"]);
        result.unwrap();
        assert_eq!(
            t::body(&fake, "PATCH", "/api/v1/repos/me/x"),
            serde_json::json!({"template": true})
        );
    }

    #[test]
    fn copy_switches_edit_the_default_set() {
        use crate::cmd::support::testing as t;
        let (result, fake) = created(&[
            "x",
            "--private",
            "--from-template",
            "acme/tmpl",
            "--no-copy",
            "topics",
            "--copy",
            "webhooks",
        ]);
        result.unwrap();
        let body = t::body(&fake, "POST", "/api/v1/repos/acme/tmpl/generate");
        assert_eq!(body["git_content"], true);
        assert_eq!(body["labels"], true);
        assert_eq!(body["topics"], false);
        assert_eq!(body["webhooks"], true);
        assert_eq!(body["avatar"], false);
        assert_eq!(body["git_hooks"], false);
        assert_eq!(body["protected_branch"], false);
    }

    #[test]
    fn copy_and_no_copy_of_the_same_item_is_refused() {
        use crate::cmd::support::testing as t;
        let (result, fake) = created(&[
            "x",
            "--private",
            "--from-template",
            "acme/tmpl",
            "--copy",
            "labels",
            "--no-copy",
            "labels",
        ]);
        let e = result.unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("`--copy labels` and `--no-copy labels`"), "{e}");
        assert!(t::requests(&fake).is_empty());
    }

    #[test]
    fn copy_switches_need_a_template_and_a_label_set_refuses_one() {
        assert!(Harness::try_parse_from(["gea", "x", "--public", "--copy", "labels"]).is_err());
        assert!(
            Harness::try_parse_from([
                "gea",
                "x",
                "--public",
                "--from-template",
                "a/b",
                "--label-set",
                "Default"
            ])
            .is_err()
        );
    }

    /// `--push` without `--source` has nothing to push, and accepting it would do nothing.
    #[test]
    fn push_requires_a_source() {
        assert!(Harness::try_parse_from(["gea", "t", "--public", "--push"]).is_err());
    }

    #[test]
    fn public_and_private_are_mutually_exclusive() {
        assert!(Harness::try_parse_from(["gea", "t", "--public", "--private"]).is_err());
    }
}
