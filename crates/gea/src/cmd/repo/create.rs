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

use crate::output::table::Cell;
use std::path::PathBuf;

use clap::Args as ClapArgs;
use gitea_client::Api;
use gitea_core::Result;
use gitea_core::config::HostKey;
use gitea_core::context::git::{CloneSpec, GitCtx, PushSpec};
use gitea_core::context::remote_url::RemoteTarget;
use gitea_core::dry_run::shell_word;
use gitea_core::error::render::{Carried, Command};
use gitea_core::types::RepoSlug;
use gitea_model::{
    CreateRepoOption, CreateRepoOptionTrustModel, EditRepoOption, GenerateRepoOption,
    MigrateRepoOptionsService, ObjectFormatName, Repository, Team,
};

use super::migrate;
use super::protocol::{ProtocolArgs, remote_url};
use crate::args::{CloneUrl, DefaultOwner, RepoArg, known_enum};
use crate::cmd::support::follow_ups::FollowUps;
use crate::cmd::support::resolve::same_name_ci;
use crate::cmd::support::usage;
use crate::cmd::support::{self, Compare, Emit, SetEdit};
use crate::global::GlobalOpts;
use crate::output::table::defang_line;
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
    /// `owner/name`, or a bare name in your own account; a URL names its repository on this
    /// instance
    #[arg(value_name = "OWNER/NAME", value_parser = repo_name_arg)]
    pub name: Option<RepoArg>,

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
    // A pull mirror refuses pushes.
    #[arg(long, requires = "source", conflicts_with = "mirror_from")]
    pub push: bool,

    /// Name for the git remote that is added to --source
    #[arg(short = 'r', long, value_name = "NAME", default_value = "origin")]
    pub remote: String,

    #[command(flatten)]
    pub protocol: ProtocolArgs,

    /// Add a README, so the repository is not empty
    #[arg(long, conflicts_with_all = ["source", "mirror_from", "from_template"])]
    pub add_readme: bool,

    /// Gitignore template(s) to seed, comma-separated (`gea repo gitignore list`)
    #[arg(long, value_name = "NAME", conflicts_with_all = ["source", "mirror_from", "from_template"])]
    pub gitignore: Option<String>,

    /// Licence template to seed (`gea repo license list`)
    #[arg(long, value_name = "NAME", conflicts_with_all = ["source", "mirror_from", "from_template"])]
    pub license: Option<String>,

    /// Create from a template repository. Spelled `--from-template` because `--template` is the
    /// global Go-template flag
    #[arg(
        long = "from-template",
        value_name = "OWNER/NAME",
        conflicts_with = "mirror_from",
        value_parser = repo_name_arg
    )]
    pub from_template: Option<RepoArg>,

    /// Create as a pull mirror of this URL. Only possible at creation time — Gitea cannot
    /// convert an existing repository into a pull mirror
    #[arg(long, value_name = "URL", value_parser = mirror_source)]
    pub mirror_from: Option<CloneUrl>,

    /// Git object format. Gitea-only, and permanent
    #[arg(
        long,
        value_name = "FORMAT",
        value_parser = known_enum::<ObjectFormatName>(),
        conflicts_with_all = ["mirror_from", "from_template"]
    )]
    pub object_format: Option<ObjectFormatName>,

    /// Signature trust model. Gitea-only, and permanent
    #[arg(
        long,
        value_name = "MODEL",
        value_parser = known_enum::<CreateRepoOptionTrustModel>(),
        conflicts_with_all = ["mirror_from", "from_template"]
    )]
    pub trust_model: Option<CreateRepoOptionTrustModel>,

    /// Name of the initial branch
    #[arg(long, value_name = "BRANCH", conflicts_with = "mirror_from")]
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

/// The run-time-free checks: a contradictory `--copy`/`--no-copy` pair, a `--push` into a
/// repository the template fills, and a `--team` with a bare NAME (owned by you, so no team can
/// be granted).
pub fn check(args: &Args) -> Result<()> {
    copy_switches(args).validate_flags("--copy", "--no-copy", Compare::Exact)?;
    if args.from_template.is_some() && template_items(args).is_empty() {
        return Err(usage(
            "--no-copy leaves nothing to copy from the template; keep at least one item, or add \
             one with --copy ITEM",
        ));
    }
    // A generated repository already has the template's history, which the local branch does
    // not share, so the push could only be refused.
    if args.push
        && template_items(args).contains(&TemplateItem::Content)
        && args.from_template.is_some()
    {
        return Err(usage(
            "--push sends your branch into a repository --from-template has already filled, which \
             git refuses as unrelated history; add --no-copy content, or drop --push",
        ));
    }
    // A bare NAME settles the owner as you, who cannot grant teams. With no name at all the
    // prompt may still settle an organization, and `team_for` checks the owner it settles.
    if args.team.is_some() && args.name.as_ref().is_some_and(|name| name.owner().is_none()) {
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

/// A `git` command line to paste, each word quoted for a POSIX shell.
fn git_command(words: &[&str]) -> Carried {
    Carried::Other(words.iter().map(|w| shell_word(w)).collect::<Vec<_>>().join(" "))
}

/// `--mirror-from`'s address. Credentials in it are refused like `repo migrate`'s, but this
/// command has no flags to carry them: an authenticated pull mirror is `repo migrate`'s job.
fn mirror_source(s: &str) -> std::result::Result<CloneUrl, crate::args::Refusal> {
    CloneUrl::parse_or(s, || {
        "--mirror-from's address carries credentials, which Gitea would store with it; for a \
         mirror that needs them, drop them from the address and import it with `gea repo \
         migrate` and --mirror, giving them as --auth-user and --auth-password-file (a plain \
         git source takes a user and password; a token needs the forge named, e.g. --service \
         github|gitea|gitlab, and --auth-token-file)"
            .to_owned()
    })
}

fn team_needs_an_org() -> gitea_core::Error {
    usage("--team needs an organization owner; name the repository ORG/NAME")
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, args: &Args, emit: &mut Emit) -> Result<()> {
    let api = support::api(rt);
    // Before anything is created: a `--source` that is not a checkout would otherwise be found
    // out only after the repository exists.
    // The checkout's object format: the new repository's when no `--object-format` says
    // otherwise, since its history is meant to go there and git refuses a push across formats.
    let source_format = match &args.source {
        Some(source) => {
            ensure_checkout(rt, source)?;
            Some(checkout_format(rt.git_in(source).as_ref())?)
        }
        None => None,
    };
    if let (Some(source), Some(local), true) = (&args.source, &source_format, args.push) {
        // A template's repository takes the template's format, which only the server knows.
        let target = match &args.from_template {
            Some(template) => {
                let template = template_slug(rt, globals, &api, template).await?;
                api.repo().get(&template.owner, &template.name).await?.object_format_name
            }
            None => args.object_format.clone().unwrap_or_else(|| local.clone()),
        };
        let advice = if args.from_template.is_some() {
            format!("drop --push, or use a {local} template")
        } else {
            format!("drop --push, or pass --object-format {local}")
        };
        same_object_format(source, local, &target, &advice)?;
    }
    let mut who = Me::default();
    let slug = name_for(rt, globals, &api, args, &mut who).await?;
    // Before the repository exists, so a mistyped team creates nothing.
    let team = match &args.team {
        Some(name) => Some(team_for(&api, &slug, name, &mut who).await?),
        None => None,
    };
    let mut repo = create(rt, globals, &api, args, &slug, &mut who, source_format).await?;

    // The repository exists from here on. The steps below are independent of each other, so a
    // failure in one does not stop the rest; what failed is reported at the end, with the
    // command that retries it.
    let retry = Retry::new(rt, globals);
    let mut steps = FollowUps::new(
        format!("{slug} was created"),
        crate::cmd::support::follow_ups::Carry::default(),
    );
    let RepoSlug { owner, name } = &slug;
    if let Some(team) = team {
        let granted = api.repo().add_team(owner, name, &team.name).await;
        steps.record(
            format!("give team {} access", defang_line(&team.name)),
            retry.gea(
                Command::new("raw repo add-team").operand(owner).operand(name).operand(&team.name),
            ),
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
            retry.gea(Command::new("repo edit").operand(&slug.to_string()).flag("--as-template")),
            marked,
        )?;
    }
    after(rt, args, &repo, &retry, &mut steps)?;
    report(emit, &repo)?;
    steps.finish()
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

/// The retry commands' globals: a `gea` one carries this run's identity and transport globals
/// (as a `--select` follow-up does) and the instance as saved, so it reaches the same server as
/// the same account.
struct Retry {
    host: String,
    carry: Vec<(String, Option<String>)>,
}

impl Retry {
    fn new(rt: &Runtime, globals: &GlobalOpts) -> Self {
        Self::on(rt.host().to_string(), globals)
    }

    /// Retries on `host` that carry `globals`.
    fn on(host: String, globals: &GlobalOpts) -> Self {
        let carry = globals
            .carried_flags()
            .into_iter()
            .map(|(flag, value)| (flag, value.map(|v| v.to_string_lossy().into_owned())))
            .collect();
        Self { host, carry }
    }

    /// `cmd --host <host> <carried globals>`, each value quoted for the shell.
    fn gea(&self, cmd: Command) -> Carried {
        let cmd =
            self.carry.iter().fold(cmd.with_host(&self.host), |cmd, (flag, value)| match value {
                Some(value) => cmd.flag_value(flag, value),
                None => cmd.flag(flag),
            });
        Carried::Gea(cmd)
    }
}

/// The team `--team` names, in the organization that will own the repository.
async fn team_for(api: &Api, slug: &RepoSlug, name: &str, who: &mut Me) -> Result<Team> {
    if same_name_ci(&slug.owner, who.get(api).await?) {
        return Err(team_needs_an_org());
    }
    support::resolve::team(api, &slug.owner, name).await
}

/// The one API call, and the interaction that has to happen before it.
async fn create(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    args: &Args,
    slug: &RepoSlug,
    who: &mut Me,
    source_format: Option<ObjectFormatName>,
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
        let template = template_slug(rt, globals, api, template).await?;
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

    let mut body = repo_option(args, &slug.name, private);
    if body.object_format_name.is_none() {
        body.object_format_name = source_format;
    }
    post(api, slug, who, &body).await
}

/// `--from-template`'s repository.
///
/// `owner/name`, or a URL of a repository on this instance, whose credentials are dropped; a
/// bare name says nothing about whose template it is, so it is refused.
async fn template_slug(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    template: &RepoArg,
) -> Result<RepoSlug> {
    if template.owner().is_none() {
        return Err(usage(format!("--from-template wants owner/name, not {template}")));
    }
    // A template named without its host is on this runtime's, which must be no guess.
    template.complete(rt.certain_host(globals, template.host())?, api, DefaultOwner::Me).await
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
    if same_name_ci(&slug.owner, who.get(api).await?) {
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
    let labels: Vec<Cell> = VISIBILITY.iter().map(|s| Cell::prose(*s)).collect();
    Ok(support::interact::select(
        support::interact::Needed::Flag("--public or --private"),
        "Visibility",
        &labels,
    )? == 1)
}

/// The repository to create: the argument, the `--source` directory's name, or a prompt. A bare
/// name is in your account.
async fn name_for(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    args: &Args,
    who: &mut Me,
) -> Result<RepoSlug> {
    let typed = match (&args.name, &args.source) {
        // Named without its host, it is made on this runtime's, which must be no guess.
        (Some(arg), _) => {
            return slug_for(rt.certain_host(globals, arg.host())?, api, arg, who).await;
        }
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
    slug_for(rt.certain_host(globals, None)?, api, &bare_name(&typed)?, who).await
}

/// A name from `--source`'s directory or the prompt: `owner/name`, or a bare name in your
/// account, which is held to Gitea's rules for a repository's name rather than read for an
/// address (`widget@2` is a name Gitea refuses, not credentials without a URL).
fn bare_name(typed: &str) -> Result<RepoArg> {
    repo_name_arg(typed).map_err(gitea_core::Error::from)
}

/// A repository argument (the name, `--from-template`): the name of a bare NAME or an
/// OWNER/NAME held to Gitea's rules for a repository's name, so `widget@2` hears which
/// characters a name may hold rather than that credentials need a URL; a URL, or anything once
/// it passes, read as a repository argument is.
fn repo_name_arg(typed: &str) -> std::result::Result<RepoArg, crate::args::Refusal> {
    // The name a bare NAME or an OWNER/NAME gives, not a URL's: held to Gitea's rules first, so
    // `widget@2` and `acme/widget@2` hear what a name may hold.
    let name = match typed.trim().split_once('/') {
        _ if gitea_core::types::written_as_url(typed) => None,
        None => Some(typed.trim()),
        Some((_, name)) if !name.contains('/') => Some(name),
        Some(_) => None,
    };
    // A clone URL's `.git` is dropped from a name, as the repository argument drops it.
    if name.is_some_and(|n| !crate::args::url::gitea_repo_name(n.trim_end_matches(".git"))) {
        return Err(crate::args::Refusal::quoting(typed, |shown| {
            format!(
                "{} is not a name Gitea takes for a repository: ASCII letters, digits, `-`, `_` \
                 and `.`, at most 100 bytes, no `..`, not ending .git, .wiki, .rss or .atom",
                shown.quoted(str::to_owned)
            )
        }));
    }
    typed.parse::<RepoArg>()
}

/// The repository `typed` names on `host`: `owner/name`, a URL of one on this instance (whose
/// credentials were dropped when it was read, and never reach the request), or a bare name in
/// your account.
async fn slug_for(host: &HostKey, api: &Api, typed: &RepoArg, who: &mut Me) -> Result<RepoSlug> {
    let me = match typed.owner() {
        Some(_) => String::new(),
        None => who.get(api).await?.to_owned(),
    };
    typed.complete(host, api, DefaultOwner::Owner(&me)).await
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

/// The object format of the checkout `git` runs in. git records `extensions.objectFormat` only
/// for a non-default (sha256) repository, so its absence is sha1.
fn checkout_format(git: &dyn GitCtx) -> Result<ObjectFormatName> {
    Ok(git
        .config_get("extensions.objectformat")?
        .map_or(ObjectFormatName::Sha1, |f| f.to_ascii_lowercase().as_str().into()))
}

/// A push of `source` (in `local` format) into a repository of another object format is refused
/// by git, and the format cannot change once the repository exists, so the mismatch is refused
/// before it does.
/// `advice` is what to do about it, which depends on where the target's format came from.
fn same_object_format(
    source: &std::path::Path,
    local: &ObjectFormatName,
    target: &ObjectFormatName,
    advice: &str,
) -> Result<()> {
    // Gitea writes the default (sha1) as an empty string.
    let effective = |f: &ObjectFormatName| match f.as_str() {
        "" => ObjectFormatName::Sha1,
        _ => f.clone(),
    };
    if effective(local) == effective(target) {
        return Ok(());
    }
    Err(usage(format!(
        "{} is a {local} repository, so --push cannot fill a {target} one; {advice}",
        source.display()
    )))
}

/// `--source`, `--push` and `--clone`, in the only order that works. Each step's outcome goes
/// into `steps`; a push needs the remote, so it is skipped when wiring the remote failed, and
/// never goes to a remote that names some other repository.
fn after(
    rt: &Runtime,
    args: &Args,
    repo: &Repository,
    retry: &Retry,
    steps: &mut FollowUps,
) -> Result<()> {
    rt.learn_instance_root(repo);
    let url = remote_url(repo, args.protocol.resolve(rt), rt.remote_target().ssh_host);
    if let Some(source) = &args.source {
        let abs = absolute(source);
        let path = abs.to_string_lossy();
        let remote = &args.remote;
        let git = rt.git_in(source);
        let exists = git.remote_exists(remote);
        // Taken, or not known to be free: either way it may name another repository.
        let unverified = !matches!(exists, Ok(false));
        let exists_now = exists.as_ref().ok().copied();
        let wired =
            exists.and_then(|exists| wire_source(rt, git.as_ref(), remote, &url, repo, exists));
        // A remote that may name another repository is the user's and is left alone, so the
        // retries add and push to this one under a free name (`gitea` when the remotes cannot
        // be read): replacing that remote, or pushing to it, is not what they asked for. The
        // push retry runs only once its `remote add` succeeded (see `FollowUps::skip`), so it
        // never reaches a remote that was there before.
        let (wired, retry_remote) = match wired {
            Err(e) if unverified && !gitea_core::dry_run::withheld(&e) => {
                let names: Vec<String> = git
                    .remotes()
                    .map(|rs| rs.into_iter().map(|r| r.name).collect())
                    .unwrap_or_default();
                let free = free_remote(&names, remote);
                let e = e.with_hint(format!("the retry adds it as remote {free} instead"));
                (Err(e), free)
            }
            wired => (wired, remote.clone()),
        };
        // Only a remote that was not there is added; one that already names this repository is
        // kept as it is.
        let verb = if wired.is_ok() && exists_now == Some(true) { "keep" } else { "add" };
        let wired = steps.record(
            format!("{verb} remote {retry_remote} in {path}"),
            git_command(&["git", "-C", &path, "remote", "add", &retry_remote, &url]),
            wired,
        )?;
        if args.push {
            let what = format!("push {path} to {retry_remote}");
            let run = git_command(&["git", "-C", &path, "push", "-u", &retry_remote, "HEAD"]);
            if wired {
                // The format the server actually made: an older Gitea ignores the one asked for,
                // and git would refuse the push.
                let same_format = checkout_format(git.as_ref()).and_then(|local| {
                    same_object_format(
                        source,
                        &local,
                        &repo.object_format_name,
                        "the server did not create it in the format asked for, so the push was \
                         not tried",
                    )
                });
                // `HEAD` rather than a branch name, so this works on a repository whose initial
                // branch is `master`, `main`, or anything else — and `-u` so the next bare
                // `git push` in that clone knows where to go.
                let pushed = same_format.and_then(|()| {
                    git.push_or_fail(
                        &PushSpec::new(remote)
                            .with_refspec("HEAD")
                            .setting_upstream(true)
                            .with_progress(),
                    )
                    .map(drop)
                });
                steps.record(what, run, pushed)?;
            } else {
                steps.skip(what, run);
            }
        }
    }

    if args.clone {
        let cloned = rt.git().clone_repo(&CloneSpec::new(&url).into_dir(&repo.name)).map(drop);
        steps.record(
            // raw on purpose: the repository the user just created, by the name the user gave it
            format!("clone it into {}", repo.name),
            retry.gea(args.protocol.carried(Command::new("repo clone").operand(&repo.full_name))),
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
    url: &str,
    repo: &Repository,
    exists: bool,
) -> Result<()> {
    wire_source_with(git, remote, url, repo, rt.remote_target(), exists)?;
    let said = if exists { "already names" } else { "added for" };
    support::note(rt.term(), &format!("remote {remote} {said} {}", defang_line(&repo.full_name)));
    Ok(())
}

/// A remote name not in `names` and not `taken`, for retries that must leave `taken` alone:
/// `gitea`, then `gitea-2`, `gitea-3`, ... With the remotes unreadable, `names` is empty and the
/// name is free as far as anyone can tell; a `remote add` of a taken name fails harmlessly.
fn free_remote(names: &[String], taken: &str) -> String {
    let used = |name: &str| name == taken || names.iter().any(|n| n == name);
    let mut n = 1;
    loop {
        let name = if n == 1 { "gitea".to_owned() } else { format!("gitea-{n}") };
        if !used(&name) {
            return name;
        }
        n += 1;
    }
}

/// [`wire_source`] without the runtime: what it does to `git`, and whether it refuses.
/// `url` is the address a new remote gets: https or ssh, as `--ssh`/`--https` and
/// `git_protocol` choose.
fn wire_source_with(
    git: &dyn GitCtx,
    remote: &str,
    url: &str,
    repo: &Repository,
    host: RemoteTarget<'_>,
    exists: bool,
) -> Result<()> {
    if !exists {
        return git.remote_add(remote, url);
    }
    let urls: Vec<String> = git
        .remotes()?
        .into_iter()
        .filter(|r| r.name == remote)
        .flat_map(|r| r.urls().map(str::to_owned).collect::<Vec<_>>())
        .collect();
    // A remote with no address names nothing, so it cannot be taken for this repository.
    if urls.is_empty() {
        return Err(usage(format!(
            "remote {remote} already exists with no address; it was left alone"
        )));
    }
    match urls.iter().find(|url| !points_at(url, repo, host)) {
        None => Ok(()),
        Some(other) => Err(usage(format!(
            "remote {remote} already exists and points at {other}, which gea cannot confirm is \
             {}; it was left alone",
            defang_line(&repo.full_name)
        ))),
    }
}

/// Whether a remote's address names `repo`: its https or ssh address (ignoring a trailing `.git`
/// or `/` and case), or any address this instance resolves to the same repository.
fn points_at(url: &str, repo: &Repository, host: RemoteTarget<'_>) -> bool {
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
    let hosts = [host];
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
    use gitea_core::ErrorKind;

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
        let host = HostKey::parse("forge.test").unwrap();
        let typed_at_the_prompt =
            slug_for(&host, &api, &"acme/x".parse().unwrap(), &mut who).await.unwrap();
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
        let bare = slug_for(&host, &api2, &"y".parse().unwrap(), &mut who).await.unwrap();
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
            gitea_core::context::git::FakeGit::not_a_repo,
        );
        let e = r.unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(t::requests(&fake).is_empty(), "{:?}", t::requests(&fake));
    }

    /// Bug this prevents: a setting the chosen route has no field for (a template's generate
    /// body, a migration's) accepted and dropped, leaving a permanent setting not as asked.
    #[test]
    fn a_setting_the_route_cannot_carry_is_refused() {
        let mirror = ["--mirror-from", "https://h/o/r"];
        let template = ["--from-template", "acme/tmpl"];
        for (route, extra) in [
            (&template, &["--license", "MIT"][..]),
            (&template, &["--gitignore", "Rust"]),
            (&template, &["--add-readme"]),
            (&template, &["--object-format", "sha256"]),
            (&template, &["--trust-model", "committer"]),
            (&mirror, &["--object-format", "sha256"]),
            (&mirror, &["--trust-model", "committer"]),
            (&mirror, &["--default-branch", "dev"]),
            (&mirror, &["--source", ".", "--push"]),
        ] {
            let mut argv = vec!["gea", "repo", "create", "x", "--private"];
            argv.extend_from_slice(route);
            argv.extend_from_slice(extra);
            let words: Vec<std::ffi::OsString> = argv.iter().map(Into::into).collect();
            let refused = crate::cli::Parsed::from_argv(&words);
            assert!(matches!(refused, Err(crate::exit::Fail::Clap(_))), "{argv:?} parsed");
        }
    }

    /// Bug this prevents: a create that fills the repository from a template and then pushes
    /// unrelated history into it, failing after the repository exists.
    #[test]
    fn pushing_into_a_template_filled_repository_is_refused_first() {
        use crate::cmd::support::testing as t;
        let fake = server();
        let argv = [
            "repo",
            "create",
            "x",
            "--private",
            "--from-template",
            "acme/tmpl",
            "--source",
            ".",
            "--push",
        ];
        let (r, _) = t::run_captured(&argv, std::sync::Arc::clone(&fake), t::checkout);
        let e = r.expect_err("refused");
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("--no-copy content"), "{e}");
        assert!(t::requests(&fake).is_empty(), "{:?}", t::requests(&fake));
    }

    /// Bug this prevents: a permanent sha256 repository created for a sha1 checkout's push,
    /// which git then refuses every time.
    #[test]
    fn a_push_across_object_formats_is_refused_first() {
        use ObjectFormatName::{Sha1, Sha256};
        let path = std::path::Path::new("src");
        let sha1 = gitea_core::context::git::FakeGit::repo();
        assert_eq!(checkout_format(&sha1).unwrap(), Sha1);
        let sha256 = gitea_core::context::git::FakeGit::repo()
            .with_config("extensions.objectformat", "SHA256");
        assert_eq!(checkout_format(&sha256).unwrap(), Sha256);
        let e = same_object_format(path, &Sha1, &Sha256, "drop --push").unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(
            e.to_string().contains("sha1 repository") && e.to_string().ends_with("drop --push")
        );
        same_object_format(path, &Sha1, &Sha1, "").unwrap();
        same_object_format(path, &Sha256, &Sha256, "").unwrap();
        same_object_format(path, &Sha1, &ObjectFormatName::from(""), "").unwrap();
    }

    /// An existing remote is kept only when it names the new repository, over https or ssh.
    #[test]
    fn an_existing_remote_must_name_the_new_repository() {
        let host = gitea_core::config::HostKey::parse("git.example.org").unwrap();
        let target = RemoteTarget { key: &host, ssh_host: None };
        let repo = Repository {
            full_name: "acme/x".into(),
            clone_url: "https://git.example.org/acme/x.git".into(),
            ssh_url: "git@git.example.org:acme/x.git".into(),
            ..Repository::default()
        };
        assert!(points_at("https://git.example.org/acme/x.git", &repo, target));
        assert!(points_at("https://git.example.org/ACME/x/", &repo, target));
        assert!(points_at("git@git.example.org:acme/x.git", &repo, target));
        assert!(points_at("ssh://git@git.example.org/acme/x", &repo, target));
        assert!(!points_at("https://github.com/acme/x.git", &repo, target));
        assert!(!points_at("https://git.example.org/acme/other.git", &repo, target));

        let foreign = gitea_core::context::git::FakeGit::repo()
            .with_remote("origin", "https://github.com/someone/else.git");
        let refused =
            wire_source_with(&foreign, "origin", &repo.clone_url, &repo, target, true).unwrap_err();
        assert!(refused.to_string().contains("it was left alone"), "{refused}");
        assert!(foreign.command_lines().is_empty(), "{:?}", foreign.command_lines());
        let ours = gitea_core::context::git::FakeGit::repo()
            .with_remote("origin", "git@git.example.org:acme/x.git");
        wire_source_with(&ours, "origin", &repo.clone_url, &repo, target, true).unwrap();
        // Only the address counts: `gea repo set-default`'s record names the checkout's base
        // repository, not where this remote pushes, so a push could reach another one.
        let recorded = gitea_core::context::git::FakeGit::repo()
            .with_remote("origin", "https://github.com/me/proj.git")
            .with_config("remote.origin.gea-resolved", "acme/x");
        assert!(
            wire_source_with(&recorded, "origin", &repo.clone_url, &repo, target, true).is_err()
        );
        // A remote that exists with no address names nothing, so it is not taken as ours.
        let bare = gitea_core::context::git::FakeGit::repo();
        let refused =
            wire_source_with(&bare, "origin", &repo.clone_url, &repo, target, true).unwrap_err();
        assert!(refused.to_string().contains("no address"), "{refused}");
    }

    /// Bug this prevents: the retry for a remote that names another repository replacing that
    /// remote (`set-url`), or pushing the new repository's history to it.
    #[test]
    fn a_retry_never_reuses_a_remote_left_alone() {
        let names = |n: &[&str]| n.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(free_remote(&names(&["origin", "gitea"]), "origin"), "gitea-2");
        assert_eq!(free_remote(&[], "origin"), "gitea");
        // Unreadable remotes leave only `taken` known, and it is never the answer.
        assert_eq!(free_remote(&[], "gitea"), "gitea-2");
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
        let retry: Vec<String> = retry.iter().map(ToString::to_string).collect();
        assert_eq!(retry, ["gea raw repo add-team acme x devs --host forge.test --sudo bob"]);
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
        assert!(retry[0].to_string().starts_with("gea raw repo add-team acme x devs"), "{retry:?}");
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

    /// Bug this prevents: `repo create https://user:PASSWORD@host/acme/x` posting the whole
    /// address, password and all, as the new repository's name, and `--from-template` refusing a
    /// template's URL while printing the password in the refusal. A URL is read as the
    /// repository it names, on this instance, its credentials dropped and never shown.
    #[test]
    fn a_url_names_the_repository_and_its_password_goes_nowhere() {
        use crate::cmd::support::testing as t;
        let (result, fake) = created(&["https://me:s3cret@forge.test/acme/x.git", "--private"]);
        result.unwrap();
        let body = t::body(&fake, "POST", "/api/v1/orgs/acme/repos");
        assert_eq!(body["name"], "x");
        let (result, fake) = created(&[
            "acme/x",
            "--private",
            "--from-template",
            "https://me:s3cret@forge.test/acme/tmpl",
        ]);
        result.unwrap();
        assert_eq!(t::calls(&fake, "POST", "/api/v1/repos/acme/tmpl/generate").len(), 1);
        for sent in fake.calls() {
            let body = sent.body.map(|b| String::from_utf8_lossy(&b).into_owned());
            assert!(!body.unwrap_or_default().contains("s3cret"), "{}", sent.url);
        }
        // Another instance's repository is refused, naming the address without its password.
        let (result, fake) = created(&[
            "acme/x",
            "--private",
            "--from-template",
            "https://me:s3cret@other.test/a/t",
        ]);
        let e = result.unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(!e.to_string().contains("s3cret"), "{e}");
        assert!(
            t::requests(&fake).iter().all(|r| !r.starts_with("POST")),
            "{:?}",
            t::requests(&fake)
        );
        let (result, _) = created(&["https://me:s3cret@other.test/acme/x", "--private"]);
        let e = result.unwrap_err();
        assert!(!e.to_string().contains("s3cret"), "{e}");
    }

    /// Bug this prevents: a directory called `widget@2` given to --source, with no name,
    /// refused as "credentials need a URL" when its name is what Gitea would not take.
    #[test]
    fn a_bare_name_gitea_will_not_take_is_refused_by_the_name_rules() {
        let e = bare_name("widget@2").unwrap_err().to_string();
        assert!(e.contains("letters, digits") && !e.contains("credentials"), "{e}");
        assert_eq!(bare_name("widget-2").unwrap().name(), "widget-2");
        assert_eq!(bare_name("widget.git").unwrap().name(), "widget");
        assert_eq!(bare_name("acme/widget").unwrap().owner(), Some("acme"));
        // The argument too.
        let words: Vec<std::ffi::OsString> =
            ["gea", "repo", "create", "widget@2"].into_iter().map(Into::into).collect();
        let Err(crate::exit::Fail::Run(e)) = crate::cli::Parsed::from_argv(&words) else {
            panic!("widget@2 was not refused as gea's usage error");
        };
        assert!(e.to_string().contains("letters, digits"), "{e}");
        // The name part of OWNER/NAME, and --from-template's, the same.
        for argv in [
            &["gea", "repo", "create", "acme/widget@2"][..],
            &["gea", "repo", "create", "x", "--from-template", "acme/t@2"],
        ] {
            let words: Vec<std::ffi::OsString> = argv.iter().map(Into::into).collect();
            let Err(crate::exit::Fail::Run(e)) = crate::cli::Parsed::from_argv(&words) else {
                panic!("{argv:?} was not refused as gea's usage error");
            };
            let said = e.to_string();
            assert!(said.contains("letters, digits") && !said.contains("credentials"), "{said}");
        }
    }

    /// No repository argument, multi-byte characters anywhere in it, panics its parser.
    #[test]
    fn no_repository_argument_text_panics_its_parser() {
        for text in crate::args::unicode_samples() {
            let _ = repo_name_arg(&text);
        }
    }

    /// A repository argument quoted in the punctuation a URL was pasted with is refused with its
    /// password masked.
    #[test]
    fn a_wrapped_url_with_credentials_is_refused_masked() {
        for typed in ["<https://u:s3cret@h.example/o/r>", "\"//u:s3cret@h/o/r\""] {
            let e = repo_name_arg(typed).unwrap_err().to_string();
            assert!(!e.contains("s3cret"), "{typed}: {e}");
        }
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
            git_command(&["git", "-C", "my src", "remote", "add", "origin", "https://h/o/r.git"])
                .to_string(),
            "git -C 'my src' remote add origin https://h/o/r.git"
        );
        let globals = GlobalOpts { sudo: Some("-x y".into()), ..GlobalOpts::default() };
        let retry = Retry::on("h".into(), &globals);
        let cmd = Command::new("raw repo add-team").operand("o").operand("r").operand("Dev Team");
        assert_eq!(
            retry.gea(cmd).to_string(),
            "gea raw repo add-team o r 'Dev Team' --host h --sudo='-x y'"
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
