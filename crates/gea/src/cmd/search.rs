//! `gea search` — instance-wide search for repositories, issues, pull requests, users and topics.
//!
//! # Everything here works outside a checkout
//!
//! No subcommand resolves a repository, so nothing shells out to `git` and nothing fails in `/tmp`.
//! That is a requirement from `docs/porcelain-conventions.md` (`gea search` is named in it) and it
//! is asserted by a test that runs the binary with `--repo`-less arguments in an empty directory.
//!
//! `issues` and `prs` honour `-R owner/name` when it is **typed** (`globals.repo`), by searching
//! that one repository through its own issue route. Being inside a checkout never narrows a
//! search: the resolver is never asked, the same rule `notification list` follows. The filters
//! only the instance route has (`--team`, `--review-requested`, `--reviewed`) are refused with
//! `-R` rather than silently dropped.
//!
//! # `code` has no API
//!
//! Gitea 1.27.3 has no code-search endpoint at all (nor does Forgejo): the instance's `/explore/code` page is web
//! UI only. `search code` therefore exists to say so and to offer `-w/--web`, which opens exactly
//! that page with the query filled in. A subcommand that explains a gap and then does the next
//! best thing beats "unrecognized subcommand", which reads as a spelling mistake.

use crate::output::table::Cell;
use clap::{Args as ClapArgs, Subcommand};
use gitea_client::{Api, query};
use gitea_core::error::render::command_with;
use gitea_core::error::{Error, Result};
use gitea_core::types::{RepoSlug, same_name_ci};
use gitea_model::{Issue, Repository, TopicResponse, User};

use crate::args::{
    EndBound, RepoKindArgs, RepoSort, TimeBound, UserArg, VisibilityArgs, open_enum,
};
use crate::args::{SortOrder, StateFilter};
use crate::cmd::support;
use crate::cmd::support::render::Blank;
use crate::cmd::support::resolve;
use crate::cmd::support::usage;
use crate::cmd::support::{Emit, FieldTable, Prepared, Shown};
use crate::global::GlobalOpts;
use crate::output::project::{FieldKind, FieldSpec};
use crate::runtime::Runtime;

/// `TopicResponse`'s own field names. Hand-written because `topicSearch`'s generated table
/// describes the *envelope* (`{"topics": […]}`) and this command unwraps it, so the envelope's
/// single `topics` key would be the only thing `--json` could select.
pub(crate) const TOPIC_FIELDS: &[FieldSpec] = &[
    FieldSpec { name: "id", kind: FieldKind::Int, doc: "the topic's id" },
    FieldSpec { name: "topic_name", kind: FieldKind::Str, doc: "the topic" },
    FieldSpec { name: "repo_count", kind: FieldKind::Int, doc: "repositories carrying it" },
    FieldSpec { name: "created", kind: FieldKind::DateTime, doc: "when it first appeared" },
    FieldSpec { name: "updated", kind: FieldKind::DateTime, doc: "when it was last used" },
];

#[derive(Debug, ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// Search repositories
    Repos(ReposArgs),
    /// Search issues
    Issues(IssuesArgs),
    /// Search pull requests
    Prs(PrsArgs),
    /// Search users
    Users(QueryArgs),
    /// Search repository topics
    Topics(QueryArgs),
    /// Search code — no API exists; use -w to open the instance's code search
    Code(CodeArgs),
}

#[derive(Debug, ClapArgs)]
pub struct QueryArgs {
    /// What to look for
    #[arg(value_name = "QUERY", num_args = 0..)]
    pub query: Vec<String>,
}

#[derive(Debug, ClapArgs)]
pub struct ReposArgs {
    /// What to look for
    #[arg(value_name = "QUERY", num_args = 0..)]
    pub query: Vec<String>,
    /// Only repositories owned by this user or organization
    #[arg(long, value_name = "OWNER")]
    pub owner: Option<UserArg>,
    /// Treat the query as a topic name
    #[arg(long)]
    pub topic: bool,
    /// Include archived repositories, or only them
    #[arg(long, value_name = "BOOL", num_args = 0..=1, default_missing_value = "true")]
    pub archived: Option<bool>,
    #[command(flatten)]
    pub visibility: VisibilityArgs,
    #[command(flatten)]
    pub kind: RepoKindArgs,
    /// Sort by `alpha`, `created`, `updated`, `size`, `id`, or `stars`
    #[arg(long, value_name = "FIELD", value_parser = open_enum::<RepoSort>(), hide_possible_values = true)]
    pub sort: Option<RepoSort>,
    /// `asc` or `desc`
    #[arg(long, value_name = "ORDER", value_enum)]
    pub order: Option<SortOrder>,
}

#[derive(Debug, ClapArgs)]
#[command(after_long_help = ISSUES_HELP)]
pub struct IssuesArgs {
    /// What to look for
    #[arg(value_name = "QUERY", num_args = 0..)]
    pub query: Vec<String>,
    /// `open`, `closed`, or `all`
    #[arg(short = 's', long, value_name = "STATE", value_enum, default_value_t = StateFilter::Open)]
    pub state: StateFilter,
    /// Only issues carrying this label; repeatable
    #[arg(short = 'l', long = "label", value_name = "LABEL")]
    pub labels: Vec<String>,
    /// Only in repositories owned by this user or organization
    #[arg(long, value_name = "OWNER")]
    pub owner: Option<UserArg>,
    /// Only issues assigned to you
    #[arg(long)]
    pub assigned: bool,
    /// Only issues you created
    #[arg(long, conflicts_with = "author")]
    pub created: bool,
    /// Only issues that mention you
    #[arg(long)]
    pub mentioned: bool,
    /// Only issues in this milestone; repeatable
    #[arg(short = 'm', long = "milestone", value_name = "TITLE")]
    pub milestones: Vec<String>,
    /// Only items opened by this user; `@me` for you
    #[arg(short = 'A', long, value_name = "USER")]
    pub author: Option<UserArg>,
    /// Only in repositories this team of --owner can access
    #[arg(long, value_name = "TEAM", requires = "owner")]
    pub team: Option<String>,
    /// Only items updated at or after this time: a date, an RFC 3339 instant, or a duration ago (7d)
    #[arg(long, value_name = "WHEN")]
    pub since: Option<TimeBound>,
    /// Only items updated at or before this time: a date (through its end), an RFC 3339 instant,
    /// or a duration ago
    #[arg(long, value_name = "WHEN")]
    pub until: Option<EndBound>,
    /// Maximum number of results (default 30). The long form is the global `--limit`
    #[arg(short = 'L', value_name = "N")]
    pub limit: Option<usize>,
}

#[derive(Debug, ClapArgs)]
#[command(after_long_help = ISSUES_HELP)]
pub struct PrsArgs {
    #[command(flatten)]
    pub common: IssuesArgs,
    /// Only pull requests waiting for your review
    #[arg(long)]
    pub review_requested: bool,
    /// Only pull requests you reviewed
    #[arg(long)]
    pub reviewed: bool,
}

const ISSUES_HELP: &str = "\
Instance-wide by default: every repository you can see. -R owner/name, typed, searches that one
repository instead (being inside a checkout never narrows a search). --team, --review-requested
and --reviewed only work instance-wide.

Instance-wide, several -l labels match items carrying any of them; with -R, all of them, and
Gitea ignores a label name the repository itself does not have (a typo, or an organization
label), which widens the search rather than failing it.

  gea search issues crash --since 7d
  gea search issues -A @me -s all -L 100
  gea search prs --review-requested --owner my-org --team backend
  gea search issues -R owner/repo --until 2026-01-01 --json number,title";

/// Issue or pull request: the `type` both routes take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Issues,
    Pulls,
}

impl Kind {
    fn as_query(self) -> &'static str {
        match self {
            Self::Issues => "issues",
            Self::Pulls => "pulls",
        }
    }

    fn noun(self) -> &'static str {
        match self {
            Self::Issues => "issues",
            Self::Pulls => "pull requests",
        }
    }
}

/// The review filters `search prs` adds; both off for `search issues`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Review {
    requested: bool,
    reviewed: bool,
}

impl From<&PrsArgs> for Review {
    fn from(a: &PrsArgs) -> Self {
        Self { requested: a.review_requested, reviewed: a.reviewed }
    }
}

/// Where to search: the instance, or the one repository a typed `-R` named.
#[derive(Debug, Clone, Copy)]
enum Where<'a> {
    Instance,
    Repo(&'a RepoSlug),
}

impl<'a> Where<'a> {
    /// `-R` only when typed: `globals.repo` rather than the resolver, so a checkout never
    /// narrows a search (see the module docs).
    fn of(globals: &'a GlobalOpts) -> Self {
        globals.repo.as_ref().map_or(Self::Instance, |r| Self::Repo(&r.slug))
    }
}

#[derive(Debug, ClapArgs)]
pub struct CodeArgs {
    /// What to look for
    #[arg(value_name = "QUERY", num_args = 0..)]
    pub query: Vec<String>,
    /// Open the instance's code search in a browser
    #[arg(short = 'w', long)]
    pub web: bool,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let Prepared::Ready(emit) = Emit::prepare(globals, fields_for(&args.command))? else {
        return Ok(());
    };
    match &args.command {
        Cmd::Issues(a) => check(a, Review::default(), Where::of(globals))?,
        Cmd::Prs(a) => check(&a.common, a.into(), Where::of(globals))?,
        Cmd::Repos(_) | Cmd::Users(_) | Cmd::Topics(_) | Cmd::Code(_) => {}
    }
    support::in_runtime(globals, emit, async |rt, emit| {
        // A typed `-R` narrows the search as typed (see `Where`): with no host in it, its host is
        // this runtime's, which must be no guess.
        if let Some(r) = &globals.repo {
            rt.certain_host(globals, r.host.as_deref())?;
        }
        let api = support::api(rt);
        match &args.command {
            Cmd::Repos(a) => repos(emit, globals, &api, a).await,
            Cmd::Issues(a) => issues(emit, globals, &api, a, Review::default(), Kind::Issues).await,
            Cmd::Prs(a) => issues(emit, globals, &api, &a.common, a.into(), Kind::Pulls).await,
            Cmd::Users(a) => users(emit, globals, &api, a).await,
            Cmd::Topics(a) => topics(emit, globals, &api, a).await,
            Cmd::Code(a) => code(rt, a),
        }
    })
}

fn fields_for(cmd: &Cmd) -> FieldTable {
    match cmd {
        // `repoSearch`'s own table is the `{ok, data}` envelope, and this command unwraps it — so
        // the field table is `Repository`'s, which is what the rows actually are.
        Cmd::Repos(_) => FieldTable::Op("repoGet"),
        Cmd::Issues(_) | Cmd::Prs(_) => FieldTable::Op("issueSearchIssues"),
        Cmd::Users(_) => FieldTable::Op("userGet"),
        Cmd::Topics(_) => FieldTable::Local(TOPIC_FIELDS),
        Cmd::Code(_) => FieldTable::Prose("Gitea's code search is a web page, not a document"),
    }
}

/// The positional query words, joined.
///
/// Words rather than one string so `gea search repos anvil factory` works without quoting, which
/// is how people type a search. An empty query is legal and means "everything", which is the
/// natural reading of `gea search repos --owner acme`.
fn terms(words: &[String]) -> Option<String> {
    let joined = words.join(" ");
    (!joined.trim().is_empty()).then_some(joined)
}

async fn repos(emit: &mut Emit, globals: &GlobalOpts, api: &Api, args: &ReposArgs) -> Result<()> {
    let mut q = query::RepoSearchQuery {
        q: terms(&args.query),
        topic: args.topic.then_some(true),
        archived: args.archived,
        is_private: args.visibility.private.then_some(true),
        mode: args.kind.search_mode().map(str::to_owned),
        sort: args.sort.as_ref().map(|s| s.as_str().to_owned()),
        order: args.order.map(|o| o.as_query().to_owned()),
        ..Default::default()
    };
    // `/repos/search` takes an owner *id*, not a name — so a name has to be resolved first. This
    // is the kind of thing a porcelain command exists to hide.
    if let Some(owner) = UserArg::resolve_opt(args.owner.as_ref(), api).await? {
        q.uid = Some(api.user().get(&owner).await?.id.get());
    }
    // `mode` narrows on the server where it can; the kind flags finish the job here (`--source`
    // keeps mirrors, which the route's `mode=source` would drop).
    let (kind, visibility) = (args.kind, args.visibility);
    let (repos, _): (Vec<Repository>, _) = support::pages_where(
        globals,
        async |page, size| {
            let q = query::RepoSearchQuery { page: Some(page), limit: Some(size), ..q.clone() };
            Ok((api.repo().search(&q).await?.data, None))
        },
        |repo| kind.matches(repo) && visibility.matches(repo),
    )
    .await?;

    emit.list_value(
        support::to_value(&repos)?,
        repos.len(),
        Shown::truncated("repositories"),
        |t| {
            t.headers(["REPOSITORY", "VISIBILITY", "STARS", "DESCRIPTION", "UPDATED"]);
            for r in &repos {
                t.row([
                    Cell::name(r.full_name.clone()),
                    Cell::name(crate::cmd::repo::list::access(r).to_owned()),
                    Cell::name(r.stars_count.to_string()),
                    Cell::prose(r.description.clone()),
                    Cell::name(support::render::ago(r.updated_at.as_ref(), Blank::Empty)),
                ]);
            }
        },
    )
}

/// Refusals that need no runtime: instance-only filters with `-R`, and a `--since` after `--until`.
fn check(args: &IssuesArgs, review: Review, place: Where<'_>) -> Result<()> {
    crate::args::check_window(args.since.as_ref(), args.until.as_ref())?;
    let Where::Repo(slug) = place else { return Ok(()) };
    let instance_only = [
        ("--team", args.team.is_some()),
        ("--review-requested", review.requested),
        ("--reviewed", review.reviewed),
    ];
    if let Some((flag, _)) = instance_only.iter().find(|(_, given)| *given) {
        return Err(usage(format!("{flag} only works instance-wide; drop -R {slug}")));
    }
    // `--owner @me` is checked once the login is known, in `issues`.
    match &args.owner {
        Some(UserArg::Login(owner)) => same_owner(owner, slug),
        Some(UserArg::Me) | None => Ok(()),
    }
}

/// Refuse an `--owner` that is not the owner of the typed `-R`: nothing could match.
fn same_owner(owner: &str, slug: &RepoSlug) -> Result<()> {
    match same_name_ci(owner, &slug.owner) {
        true => Ok(()),
        false => Err(usage(format!(
            "--owner {owner} and -R {slug} name different owners; drop one of them"
        ))),
    }
}

/// The instance route's query (`GET /repos/issues/search`).
fn instance_query(
    args: &IssuesArgs,
    filters: &Filters,
    review: Review,
    kind: Kind,
    owner: Option<String>,
    author: Option<String>,
) -> query::IssueSearchIssuesQuery {
    query::IssueSearchIssuesQuery {
        q: terms(&args.query),
        state: Some(args.state.as_query().to_owned()),
        // The API takes one comma-separated list, not a repeated parameter.
        labels: filters.labels(),
        milestones: filters.milestones(),
        owner,
        team: args.team.clone(),
        assigned: args.assigned.then_some(true),
        created: args.created.then_some(true),
        mentioned: args.mentioned.then_some(true),
        review_requested: review.requested.then_some(true),
        reviewed: review.reviewed.then_some(true),
        created_by: author,
        since: args.since.map(|TimeBound(t)| t),
        before: args.until.map(|EndBound(t)| t),
        // `prs` and `issues` are one endpoint with a `type` filter, which is why they share these
        // arguments rather than being two half-identical commands.
        r#type: Some(kind.as_query().to_owned()),
        // The page size, not `-L`: the window decides how many are kept.
        limit: Some(support::PAGE_SIZE),
        ..Default::default()
    }
}

/// The repository route's query (`GET /repos/{owner}/{repo}/issues`). It has no `assigned`,
/// `created` or `mentioned` switches, so they become `*_by` the authenticated user, `me`.
fn repo_query(
    args: &IssuesArgs,
    filters: &Filters,
    kind: Kind,
    me: Option<&str>,
    author: Option<String>,
) -> query::IssueListIssuesQuery {
    let mine = |on: bool| on.then(|| me.map(str::to_owned)).flatten();
    query::IssueListIssuesQuery {
        q: terms(&args.query),
        state: Some(args.state.as_query().to_owned()),
        labels: filters.labels(),
        milestones: filters.milestones(),
        assigned_by: mine(args.assigned),
        created_by: author.or_else(|| mine(args.created)),
        mentioned_by: mine(args.mentioned),
        since: args.since.map(|TimeBound(t)| t),
        before: args.until.map(|EndBound(t)| t),
        r#type: Some(kind.as_query().to_owned()),
        limit: Some(support::PAGE_SIZE),
        ..Default::default()
    }
}

/// The `-l` and `-m` names of an issue search, split and trimmed
/// ([`resolve::filter_names`]).
struct Filters {
    labels: Vec<String>,
    milestones: Vec<String>,
}

impl Filters {
    fn labels(&self) -> Option<String> {
        (!self.labels.is_empty()).then(|| self.labels.join(","))
    }

    fn milestones(&self) -> Option<String> {
        (!self.milestones.is_empty()).then(|| self.milestones.join(","))
    }

    /// Spell each name as the instance does, or refuse it, before an instance-wide search.
    ///
    /// Gitea drops a label or milestone name no repository on the instance has
    /// (`SearchIssues`, routers/api/v1/repo/issue.go), and with none left it lists every issue
    /// as if each matched. It looks names up exactly on PostgreSQL and SQLite, ignoring case on
    /// MySQL (`GetLabelIDsByNames`, `GetMilestoneIDsByNames`: `IN`). So each name is searched for
    /// alone, and the results say how to send it: as typed when one carries it so; as the one
    /// spelling in another case they carry; and otherwise refused. The search then goes out
    /// with these spellings, which Gitea knows, so it filters.
    async fn check(&mut self, api: &Api) -> Result<()> {
        for name in &mut self.labels {
            let q = query::IssueSearchIssuesQuery { labels: Some(name.clone()), ..unfiltered() };
            let names = |i: &Issue| i.labels.iter().map(|l| l.name.clone()).collect();
            *name = spelled(api, &q, "label", name, names).await?;
        }
        for name in &mut self.milestones {
            let q =
                query::IssueSearchIssuesQuery { milestones: Some(name.clone()), ..unfiltered() };
            let names = |i: &Issue| i.milestone.iter().map(|m| m.title.clone()).collect();
            *name = spelled(api, &q, "milestone", name, names).await?;
        }
        Ok(())
    }

    /// Whether `issue` carries one of the names, as a filtered search's result must: one that
    /// does not is a result of a search index that is out of date, and is left out before the
    /// window is counted.
    fn carries(&self, issue: &Issue) -> bool {
        let label = |n: &String| issue.labels.iter().any(|l| l.name == *n);
        let milestone = |n: &String| issue.milestone.as_ref().is_some_and(|m| m.title == *n);
        (self.labels.is_empty() || self.labels.iter().any(label))
            && (self.milestones.is_empty() || self.milestones.iter().any(milestone))
    }
}

/// How many results a search for one name alone looks at.
const PROBE: usize = 50;

/// A search of every issue and pull request, open or closed, for a page of results.
fn unfiltered() -> query::IssueSearchIssuesQuery {
    query::IssueSearchIssuesQuery {
        state: Some(StateFilter::All.as_query().to_owned()),
        limit: Some(PROBE as i32),
        ..Default::default()
    }
}

/// The spelling of the `noun` `name` to send, from `q`, a search for it alone, whose results
/// carry the `names` of that kind.
///
/// - Nothing found, or a result carries `name` as typed: `name`.
/// - Results carry it only in another case, one spelling: that spelling, said aside.
/// - Several spellings: refused, naming them.
/// - None carries it in any case: Gitea did not take it (a filtered search finds only what
///   carries it), so it would have listed issues without it; refused.
async fn spelled(
    api: &Api,
    q: &query::IssueSearchIssuesQuery,
    noun: &str,
    name: &str,
    names: impl Fn(&Issue) -> Vec<String>,
) -> Result<String> {
    let page = gitea_core::http::Paging::limit(PROBE);
    let (found, _) = api.issue().search_issues_page(q, page).await?;
    let carried: std::collections::BTreeSet<String> = found.iter().flat_map(names).collect();
    if found.is_empty() || carried.contains(name) {
        return Ok(name.to_owned());
    }
    let variants: Vec<&String> = carried.iter().filter(|c| same_name_ci(c, name)).collect();
    match variants.as_slice() {
        [one] => {
            // raw on purpose: quoted names, and `aside` makes its line inert
            support::aside(&format!("using {noun} {one:?} for {name:?}"));
            Ok((*one).clone())
        }
        // raw on purpose: the name the user typed, quoted
        [] => Err(usage(format!(
            "Gitea did not recognise {noun} {name:?}; a spelling in another case may exist, \
             which the first {PROBE} results did not carry. Gitea ignores a name it does not \
             know, and would have listed issues without it"
        ))),
        several => {
            let listed: Vec<String> = several.iter().map(|v| format!("{v:?}")).collect();
            // raw on purpose: quoted names; an error is made inert where it is printed
            Err(usage(format!(
                "there is no {noun} {name:?}; did you mean {}?",
                listed.join(" or ")
            )))
        }
    }
}

async fn issues(
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &IssuesArgs,
    review: Review,
    kind: Kind,
) -> Result<()> {
    let window = support::Window::new(args.limit, globals);
    let place = Where::of(globals);
    // `@me` is asked for once, however many flags mean it: `-A @me`, `--owner @me`, and on the
    // repository route `--assigned`/`--created`/`--mentioned`, which it spells as `*_by` the login.
    let flags_mean_me =
        matches!(place, Where::Repo(_)) && (args.assigned || args.created || args.mentioned);
    let me = match flags_mean_me
        || args.author == Some(UserArg::Me)
        || args.owner == Some(UserArg::Me)
    {
        true => Some(crate::args::user::me(api).await?),
        false => None,
    };
    let login_of = |user: &Option<UserArg>| match user {
        Some(UserArg::Me) => me.clone(),
        Some(UserArg::Login(login)) => Some(login.clone()),
        None => None,
    };
    let (owner, author) = (login_of(&args.owner), login_of(&args.author));
    if let (Where::Repo(slug), Some(UserArg::Me), Some(owner)) = (place, &args.owner, &owner) {
        same_owner(owner, slug)?;
    }
    let mut filters = Filters {
        labels: resolve::filter_names("-l/--label", &args.labels)?,
        milestones: resolve::filter_names("-m/--milestone", &args.milestones)?,
    };
    let found: Vec<Issue> = match place {
        Where::Instance => {
            if filters.labels.len() > 1 {
                support::note(
                    emit.console(),
                    "instance-wide search matches any of these labels; pass -R to require all",
                );
            }
            filters.check(api).await?;
            let q = instance_query(args, &filters, review, kind, owner, author);
            let found = api.issue().search_issues(&q);
            let passes = futures::TryStreamExt::try_filter(found, |i| {
                std::future::ready(filters.carries(i))
            });
            window.drain(passes).await?
        }
        Where::Repo(slug) => {
            filters.labels = resolve::listed_label_names(api, slug, &filters.labels).await?;
            filters.milestones =
                resolve::listed_milestone_names(api, slug, &filters.milestones).await?;
            let q = repo_query(args, &filters, kind, me.as_deref(), author);
            window.drain(api.issue().list_issues(&slug.owner, &slug.name, &q)).await?
        }
    };

    let shown = Shown::truncated(kind.noun()).paged(window);
    let drawn = *emit.term();
    emit.list_value(support::to_value(&found)?, found.len(), shown, |t| {
        t.headers(["REPOSITORY", "#", "STATE", "TITLE", "LABELS", "UPDATED"]);
        for i in &found {
            t.row([
                Cell::name(i.repository.as_ref().map(|r| r.full_name.clone()).unwrap_or_default()),
                Cell::name(i.number.to_string()),
                support::render::state_cell(&drawn, i.state.as_str()),
                Cell::prose(i.title.clone()),
                Cell::name(i.labels.iter().map(|l| l.name.clone()).collect::<Vec<_>>().join(", ")),
                Cell::name(support::render::ago(i.updated_at.as_ref(), Blank::Empty)),
            ]);
        }
    })
}

async fn users(emit: &mut Emit, globals: &GlobalOpts, api: &Api, args: &QueryArgs) -> Result<()> {
    let (found, _): (Vec<User>, _) = support::pages(globals, async |page, size| {
        let q = query::UserSearchQuery {
            q: terms(&args.query),
            page: Some(page),
            limit: Some(size),
            ..Default::default()
        };
        Ok((api.user().search(&q).await?.data, None))
    })
    .await?;

    emit.list_value(support::to_value(&found)?, found.len(), Shown::truncated("users"), |t| {
        t.headers(["LOGIN", "NAME", "LOCATION", "FOLLOWERS"]);
        for u in &found {
            t.row([
                Cell::name(u.login.clone()),
                Cell::prose(u.full_name.clone()),
                Cell::prose(u.location.clone()),
                Cell::name(u.followers_count.to_string()),
            ]);
        }
    })
}

async fn topics(emit: &mut Emit, globals: &GlobalOpts, api: &Api, args: &QueryArgs) -> Result<()> {
    let (found, _): (Vec<TopicResponse>, _) = support::pages(globals, async |page, size| {
        let q =
            query::TopicSearchQuery { q: terms(&args.query), page: Some(page), limit: Some(size) };
        Ok((api.topic().search(&q).await?.topics, None))
    })
    .await?;

    emit.list_value(support::to_value(&found)?, found.len(), Shown::truncated("topics"), |t| {
        t.headers(["TOPIC", "REPOSITORIES", "UPDATED"]);
        for topic in &found {
            t.row([
                Cell::name(topic.topic_name.clone()),
                Cell::name(topic.repo_count.to_string()),
                Cell::name(support::render::ago(topic.updated.as_ref(), Blank::Empty)),
            ]);
        }
    })
}

/// Code search: explain the gap, and open the web UI if asked.
fn code(rt: &Runtime, args: &CodeArgs) -> Result<()> {
    if args.web {
        let query = terms(&args.query).unwrap_or_default();
        let url = support::WebUrl::root(rt).path("explore/code").query(&[("q", &query)]);
        return support::Interact::of(rt).open(&url);
    }
    Err(no_code_api(&args.query, crate::session::instance().as_deref()))
}

/// Why `search code` cannot search, with the two commands that can, for the same `words` on
/// `host`: each word one quoted operand, behind `--` when one starts with `-`.
fn no_code_api(words: &[String], host: Option<&str>) -> Error {
    let operands: Vec<&str> = words.iter().map(String::as_str).collect();
    let web = command_with("search code", &operands, host, None).flag("--web");
    let repos = command_with("search repos", &operands, host, None);
    usage(format!(
        "Gitea code search is only available in the web interface. Open it with:\n  {web}\nor search repository names and descriptions:\n  {repos}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing as t;
    use crate::output::Term;
    use futures::TryStreamExt;
    use gitea_core::http::transport::Canned;
    use gitea_core::http::{Auth, Client, FakeTransport, RetryPolicy};
    use std::sync::Arc;

    fn api_for(fake: Arc<FakeTransport>) -> Api {
        Api::new(
            Client::builder("https://git.example.org", Auth::token("t"))
                .transport(fake)
                .retry(RetryPolicy { max: 1, ..RetryPolicy::default() })
                .probe_404(false)
                .build()
                .expect("a well-formed base URL"),
        )
    }

    #[test]
    fn query_words_are_joined_and_an_empty_query_is_legal() {
        assert_eq!(terms(&["anvil".into(), "factory".into()]).as_deref(), Some("anvil factory"));
        assert_eq!(terms(&[]), None);
        assert_eq!(terms(&["   ".into()]), None);
    }

    /// `--owner` is a *name* and `/repos/search` wants a numeric `uid`, so the name is resolved
    /// first. Bug this prevents: sending `uid=acme`, which Gitea answers with an empty result set
    /// rather than an error — a filter that silently matches nothing.
    #[tokio::test]
    async fn an_owner_name_is_resolved_to_a_uid() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    "GET".parse().unwrap(),
                    "/api/v1/users/acme",
                    Canned::json(200, r#"{"id":42,"login":"acme"}"#),
                )
                .on(
                    "GET".parse().unwrap(),
                    "/api/v1/repos/search",
                    Canned::json(200, r#"{"ok":true,"data":[]}"#),
                ),
        );
        let api = api_for(fake.clone());
        let uid = api.user().get("acme").await.unwrap().id.get();
        let q = query::RepoSearchQuery { uid: Some(uid), ..Default::default() };
        api.repo().search(&q).await.unwrap();
        let search = fake.calls().last().unwrap().query.clone();
        assert!(search.contains("uid=42"), "{search}");
    }

    /// The kind flags are `repo list`'s: sent as the route's `mode` where that keeps everything
    /// they keep, and applied to the rows here. `--source` is `gh`'s "not a fork", so a mirror
    /// stays; the route's own `mode=source` would drop it.
    #[test]
    fn search_repos_filters_by_kind_with_gh_meanings() {
        use crate::cmd::support::testing as t;
        let fake = Arc::new(FakeTransport::new().on_fn(
            "GET".parse().unwrap(),
            "/api/v1/repos/search",
            |call| {
                let data = if call.query_param("page").unwrap_or("1") == "1" {
                    r#"[{"full_name":"o/plain"},{"full_name":"o/fork","fork":true},
                        {"full_name":"o/mirror","mirror":true}]"#
                } else {
                    "[]"
                };
                Canned::json(200, format!(r#"{{"ok":true,"data":{data}}}"#))
            },
        ));
        for (flags, mode, want) in [
            (&["--mirror"][..], Some("mirror"), &["o/mirror"][..]),
            (&["--source"], None, &["o/plain", "o/mirror"]),
            (&["--source", "--no-mirrors"], Some("source"), &["o/plain"]),
            (&["--no-mirrors"], None, &["o/plain", "o/fork"]),
        ] {
            let before = fake.calls().len();
            let argv: Vec<&str> = ["search", "repos"]
                .into_iter()
                .chain(flags.iter().copied())
                .chain(["--json", "full_name"])
                .collect();
            let (r, out) = t::run_captured(&argv, Arc::clone(&fake), t::checkout);
            r.unwrap_or_else(|e| panic!("{flags:?}: {e}"));
            let sent = fake.calls();
            assert_eq!(sent[before].query_param("mode"), mode, "{flags:?}");
            let got: Vec<String> = serde_json::from_str::<serde_json::Value>(&out)
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["full_name"].as_str().unwrap().to_owned())
                .collect();
            assert_eq!(got, want, "{flags:?}");
        }
    }

    /// The visibility flags are `repo list`'s: `--public` is `gh`'s "not private", internal
    /// included; `--visibility` keeps exactly one.
    #[test]
    fn search_repos_filters_by_visibility_like_repo_list() {
        use crate::cmd::support::testing as t;
        let fake = Arc::new(FakeTransport::new().on_fn(
            "GET".parse().unwrap(),
            "/api/v1/repos/search",
            |call| {
                let data = if call.query_param("page").unwrap_or("1") == "1" {
                    r#"[{"full_name":"o/open"},{"full_name":"o/inside","internal":true},
                        {"full_name":"o/closed","private":true}]"#
                } else {
                    "[]"
                };
                Canned::json(200, format!(r#"{{"ok":true,"data":{data}}}"#))
            },
        ));
        for (flags, want) in [
            (&["--public"][..], &["o/open", "o/inside"][..]),
            (&["--visibility", "public"], &["o/open"]),
            (&["--visibility", "internal"], &["o/inside"]),
            (&["--private"], &["o/closed"]),
        ] {
            let argv: Vec<&str> = ["search", "repos"]
                .into_iter()
                .chain(flags.iter().copied())
                .chain(["--json", "full_name"])
                .collect();
            let (r, out) = t::run_captured(&argv, Arc::clone(&fake), t::checkout);
            r.unwrap_or_else(|e| panic!("{flags:?}: {e}"));
            let got: Vec<String> = serde_json::from_str::<serde_json::Value>(&out)
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["full_name"].as_str().unwrap().to_owned())
                .collect();
            assert_eq!(got, want, "{flags:?}");
        }
    }

    /// `issues` and `prs` are the same endpoint with `type=`. Bug this prevents: `search prs`
    /// returning issues, which is what happens when the filter is forgotten.
    #[tokio::test]
    async fn prs_and_issues_differ_only_by_the_type_filter() {
        let fake = Arc::new(FakeTransport::new().on(
            "GET".parse().unwrap(),
            "/api/v1/repos/issues/search",
            Canned::json(200, "[]"),
        ));
        let api = api_for(fake.clone());
        for kind in ["issues", "pulls"] {
            let q = query::IssueSearchIssuesQuery {
                r#type: Some(kind.to_owned()),
                state: Some("open".to_owned()),
                labels: Some("bug,ci".to_owned()),
                ..Default::default()
            };
            let _: Vec<Issue> = api.issue().search_issues(&q).try_collect().await.unwrap();
        }
        let queries: Vec<String> = fake
            .calls()
            .iter()
            .filter(|c| c.path.ends_with("/issues/search"))
            .map(|c| c.query.clone())
            .collect();
        assert!(queries[0].contains("type=issues"), "{queries:?}");
        assert!(queries[1].contains("type=pulls"), "{queries:?}");
        // Labels are one comma-separated parameter rather than a repeated one; percent-encoded
        // (`%2C`) is fine, since the server decodes before splitting.
        assert!(
            queries[0].contains("labels=bug,ci") || queries[0].contains("labels=bug%2Cci"),
            "{queries:?}"
        );
    }

    /// Bug this prevents: `-L 5` sent as `limit=5`, the page size. The search asks for full pages
    /// and stops reading once it has five, so a server that clamps the page size loses nothing
    /// and `-L` means the same on every instance.
    #[tokio::test]
    async fn a_limit_stops_the_walk_and_is_never_the_page_size() {
        use crate::cmd::support::testing;
        // Fifty users, all on page 1.
        let fifty = || {
            Arc::new(FakeTransport::new().on_fn(
                "GET".parse().unwrap(),
                "/api/v1/users/search",
                |call| {
                    let first = matches!(call.query_param("page"), None | Some("1"));
                    let users: Vec<String> = (1..=50)
                        .filter(|_| first)
                        .map(|n| format!(r#"{{"login":"u{n}"}}"#))
                        .collect();
                    Canned::json(200, format!(r#"{{"ok":true,"data":[{}]}}"#, users.join(",")))
                },
            ))
        };
        for (limit, rows, asked) in [
            (5, 5, &["page=1 limit=50"][..]),
            (60, 50, &["page=1 limit=50", "page=2 limit=50"][..]),
        ] {
            let fake = fifty();
            let globals = GlobalOpts { limit: Some(limit), ..GlobalOpts::default() };
            let out = testing::emitted(
                &globals,
                crate::cmd::support::FieldTable::Ignored,
                &crate::output::Term::piped(),
                |e| {
                    futures::executor::block_on(users(
                        e,
                        &globals,
                        &api_for(fake.clone()),
                        &QueryArgs { query: vec!["u".into()] },
                    ))
                },
            );
            assert_eq!(out.lines().count(), rows, "-L {limit}: {out}");
            assert_eq!(testing::page_requests(&fake, "/api/v1/users/search"), asked, "-L {limit}");
        }
    }

    /// Bug this prevents: `search users --paginate` printing the first page and stopping, because
    /// the search routes answer an envelope the `Link`-following paginator never sees.
    #[tokio::test]
    async fn paginate_walks_a_search_route_page_by_page() {
        let fake = Arc::new(FakeTransport::new().on_fn(
            "GET".parse().unwrap(),
            "/api/v1/users/search",
            |call| {
                let page: u32 = call.query_param("page").and_then(|p| p.parse().ok()).unwrap_or(1);
                let data =
                    if page <= 2 { format!(r#"[{{"login":"u{page}"}}]"#) } else { "[]".into() };
                Canned::json(200, format!(r#"{{"ok":true,"data":{data}}}"#))
            },
        ));
        let globals = GlobalOpts { paginate: true, ..GlobalOpts::default() };
        let out = crate::cmd::support::testing::emitted(
            &globals,
            crate::cmd::support::FieldTable::Ignored,
            &crate::output::Term::piped(),
            |e| {
                futures::executor::block_on(users(
                    e,
                    &globals,
                    &api_for(fake.clone()),
                    &QueryArgs { query: vec!["u".into()] },
                ))
            },
        );
        assert_eq!(
            out.lines().map(|l| l.split('\t').next().unwrap()).collect::<Vec<_>>(),
            ["u1", "u2"]
        );
        let pages: Vec<String> =
            fake.calls().iter().filter_map(|c| c.query_param("page").map(str::to_owned)).collect();
        assert_eq!(pages, ["1", "2", "3"]);
    }

    /// A server for the issue routes: the search and the repository list answer one page each,
    /// and `/user` says who `@me` is.
    fn issue_server() -> Arc<FakeTransport> {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let page = |c: &gitea_core::http::transport::RecordedCall| {
            t::paged(
                c,
                r#"[{"id":1,"number":4,"title":"Too heavy","state":"open","repository":{"id":9,"full_name":"o/r"}},{"id":2,"number":5,"title":"Too light","state":"open","repository":{"id":9,"full_name":"o/r"}}]"#,
            )
        };
        let fake = t::on_fn(fake, "GET", "/api/v1/repos/issues/search", page);
        let fake = t::on_fn(fake, "GET", "/api/v1/repos/o/r/issues", page);
        Arc::new(t::on(fake, "GET", "/api/v1/user", Canned::json(200, r#"{"id":1,"login":"ada"}"#)))
    }

    fn search(argv: &[&str]) -> (Result<()>, Arc<FakeTransport>) {
        let fake = issue_server();
        let (result, _) = t::run_captured(argv, Arc::clone(&fake), t::checkout);
        (result, fake)
    }

    /// The one request to `path`, as its decoded query parameters.
    fn sent(fake: &FakeTransport, path: &str) -> Vec<(String, String)> {
        let calls = t::calls(fake, "GET", path);
        let call = calls
            .first()
            .unwrap_or_else(|| panic!("no request to {path}: {:?}", t::requests(fake)));
        call.query
            .split('&')
            .filter_map(|p| p.split_once('='))
            .map(|(k, v)| (k.to_owned(), decode(v)))
            .collect()
    }

    /// `%XX` escapes undone, which is all a query value here carries.
    fn decode(v: &str) -> String {
        let mut out = Vec::new();
        let mut bytes = v.bytes();
        while let Some(b) = bytes.next() {
            match b {
                b'%' => {
                    let hex: String = bytes.by_ref().take(2).map(char::from).collect();
                    out.push(u8::from_str_radix(&hex, 16).expect("a percent escape"));
                }
                b'+' => out.push(b' '),
                other => out.push(other),
            }
        }
        String::from_utf8(out).expect("UTF-8")
    }

    fn param<'a>(q: &'a [(String, String)], key: &str) -> Option<&'a str> {
        q.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    #[test]
    fn author_at_me_becomes_created_by_after_one_user_lookup() {
        let (result, fake) = search(&["search", "issues", "-A", "@me"]);
        result.unwrap();
        assert_eq!(t::calls(&fake, "GET", "/api/v1/user").len(), 1);
        let q = sent(&fake, "/api/v1/repos/issues/search");
        assert_eq!(param(&q, "created_by"), Some("ada"), "{q:?}");
        // A login is passed through with no lookup.
        let (result, fake) = search(&["search", "issues", "--author", "bob"]);
        result.unwrap();
        assert!(t::calls(&fake, "GET", "/api/v1/user").is_empty());
        assert_eq!(param(&sent(&fake, "/api/v1/repos/issues/search"), "created_by"), Some("bob"));
    }

    fn parses(words: &[&str]) -> std::result::Result<(), String> {
        let argv: Vec<std::ffi::OsString> =
            std::iter::once("gea").chain(words.iter().copied()).map(Into::into).collect();
        crate::cli::Parsed::from_argv(&argv).map(|_| ()).map_err(|e| format!("{e:?}"))
    }

    #[test]
    fn team_needs_owner() {
        assert!(parses(&["search", "issues", "--team", "core"]).is_err());
        assert!(parses(&["search", "issues", "--team", "core", "--owner", "acme"]).is_ok());
    }

    /// `--reviewed` means nothing for an issue, so `search issues` does not take it.
    #[test]
    fn review_flags_exist_only_on_prs() {
        assert!(parses(&["search", "issues", "--reviewed"]).is_err());
        assert!(parses(&["search", "issues", "--review-requested"]).is_err());
        assert!(parses(&["search", "prs", "--reviewed", "--review-requested"]).is_ok());
        // `--created` (you) and `--author` (anyone) are the same filter; both is a contradiction.
        assert!(parses(&["search", "issues", "--created", "-A", "bob"]).is_err());
    }

    #[test]
    fn since_until_reach_both_routes() {
        let window = ["--since", "2026-01-01T00:00:00Z", "--until", "2026-02-01T00:00:00Z"];
        for (route, path) in
            [(None, "/api/v1/repos/issues/search"), (Some("o/r"), "/api/v1/repos/o/r/issues")]
        {
            let mut argv = vec!["search", "issues"];
            argv.extend(window);
            if let Some(slug) = route {
                argv.extend(["-R", slug]);
            }
            let (result, fake) = search(&argv);
            result.unwrap();
            let q = sent(&fake, path);
            assert_eq!(param(&q, "since"), Some("2026-01-01T00:00:00Z"), "{path}: {q:?}");
            assert_eq!(param(&q, "before"), Some("2026-02-01T00:00:00Z"), "{path}: {q:?}");
        }
    }

    #[test]
    fn since_after_until_is_refused() {
        let (result, fake) =
            search(&["search", "issues", "--since", "2026-02-01", "--until", "2026-01-01"]);
        let e = result.unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("--since"), "{e}");
        assert!(t::requests(&fake).is_empty(), "{:?}", t::requests(&fake));
    }

    #[test]
    fn review_flags_reach_the_query() {
        let (result, fake) = search(&["search", "prs", "--review-requested", "--reviewed"]);
        result.unwrap();
        let q = sent(&fake, "/api/v1/repos/issues/search");
        assert_eq!(param(&q, "review_requested"), Some("true"), "{q:?}");
        assert_eq!(param(&q, "reviewed"), Some("true"), "{q:?}");
        assert_eq!(param(&q, "type"), Some("pulls"), "{q:?}");
    }

    #[test]
    fn a_typed_repo_switches_to_the_repository_route() {
        let fake = Arc::into_inner(issue_server()).expect("not shared yet");
        let labels = r#"[{"id": 1, "name": "a"}, {"id": 2, "name": "b"}]"#;
        let fake = Arc::new(t::on(fake, "GET", "/api/v1/repos/o/r/labels", t::one_page(labels)));
        let argv = ["search", "prs", "heavy", "-R", "o/r", "-l", "a", "-l", "b"];
        let (result, _) = t::run_captured(&argv, Arc::clone(&fake), t::checkout);
        result.unwrap();
        assert!(t::calls(&fake, "GET", "/api/v1/repos/issues/search").is_empty());
        let q = sent(&fake, "/api/v1/repos/o/r/issues");
        assert_eq!(param(&q, "type"), Some("pulls"), "{q:?}");
        assert_eq!(param(&q, "q"), Some("heavy"), "{q:?}");
        assert_eq!(param(&q, "labels"), Some("a,b"), "{q:?}");
    }

    /// Bug this prevents: `--team` (or a review filter) silently dropped because the repository
    /// route has no such parameter, so the results look filtered and are not.
    #[test]
    fn instance_only_filters_are_refused_with_repo() {
        let refused: [&[&str]; 4] = [
            &["search", "issues", "-R", "o/r", "--owner", "o", "--team", "core"],
            &["search", "prs", "-R", "o/r", "--review-requested"],
            &["search", "prs", "-R", "o/r", "--reviewed"],
            &["search", "issues", "-R", "o/r", "--owner", "someone-else"],
        ];
        for argv in refused {
            let (result, fake) = search(argv);
            let e = result.expect_err(&argv.join(" "));
            assert_eq!(e.exit_code(), 2, "{}: {e}", argv.join(" "));
            assert!(fake.calls().is_empty(), "{}: {:?}", argv.join(" "), t::requests(&fake));
        }
        // The same owner, in any case, is not a contradiction.
        search(&["search", "issues", "-R", "o/r", "--owner", "O"]).0.unwrap();
        // `--owner @me` is checked once the login is known: the fake's `@me` is `ada`.
        let (result, fake) = search(&["search", "issues", "-R", "o/r", "--owner", "@me"]);
        assert_eq!(result.expect_err("@me is not o").exit_code(), 2);
        assert!(t::calls(&fake, "GET", "/api/v1/repos/o/r/issues").is_empty());
        let (_, fake) = search(&["search", "issues", "-R", "ada/r", "--owner", "@me"]);
        assert_eq!(t::calls(&fake, "GET", "/api/v1/repos/ada/r/issues").len(), 1, "not refused");
    }

    /// `--owner @me` on the instance route is sent as the login, not as `@me`.
    #[test]
    fn owner_me_is_sent_as_the_login() {
        let (result, fake) = search(&["search", "issues", "--owner", "@me"]);
        result.unwrap();
        assert_eq!(param(&sent(&fake, "/api/v1/repos/issues/search"), "owner"), Some("ada"));
    }

    #[test]
    fn assigned_with_repo_becomes_assigned_by_me() {
        let (result, fake) =
            search(&["search", "issues", "-R", "o/r", "--assigned", "--mentioned", "-A", "@me"]);
        result.unwrap();
        assert_eq!(t::calls(&fake, "GET", "/api/v1/user").len(), 1, "one lookup for every @me");
        let q = sent(&fake, "/api/v1/repos/o/r/issues");
        for key in ["assigned_by", "created_by", "mentioned_by"] {
            assert_eq!(param(&q, key), Some("ada"), "{key}: {q:?}");
        }
        // `--created` is `created_by` you, as `-A @me` is.
        let (result, fake) = search(&["search", "issues", "-R", "o/r", "--created"]);
        result.unwrap();
        assert_eq!(param(&sent(&fake, "/api/v1/repos/o/r/issues"), "created_by"), Some("ada"));
    }

    /// The module's promise: standing in a checkout does not narrow a search.
    #[test]
    fn a_checkout_does_not_narrow_search() {
        let (result, fake) = search(&["search", "issues", "heavy"]);
        result.unwrap();
        assert!(t::calls(&fake, "GET", "/api/v1/repos/o/r/issues").is_empty());
        assert!(!t::calls(&fake, "GET", "/api/v1/repos/issues/search").is_empty());
    }

    #[test]
    fn page_two_skips_the_first_window() {
        let fake = issue_server();
        let (result, out) = t::run_captured(
            &["search", "issues", "-L", "1", "--page", "2", "--json", "number"],
            Arc::clone(&fake),
            t::checkout,
        );
        result.unwrap();
        let got: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(got, serde_json::json!([{ "number": 5 }]));
        let (result, out) =
            t::run_captured(&["search", "prs", "-L", "1", "--json", "number"], fake, t::checkout);
        result.unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&out).unwrap(),
            serde_json::json!([{ "number": 4 }])
        );
    }

    /// Code search has no endpoint, and the refusal has to name the two things that do work.
    #[test]
    fn code_search_explains_the_missing_api() {
        let e = no_code_api(&["anvil".to_owned()], None);
        assert_eq!(e.exit_code(), 2);
        let msg = e.to_string();
        assert!(msg.contains("code search is only available in the web interface"), "{msg}");
        assert!(msg.contains("--web"), "{msg}");
        assert!(msg.contains("gea search repos"), "{msg}");
    }

    /// Bug this prevents: `gea search code -- -x 'a b'` advising `gea search code -x a b --web`,
    /// where `-x` is read as a flag and `a b` as two words. Each suggestion, pasted, searches
    /// for exactly what was asked.
    #[test]
    fn code_search_suggestions_parse_back_to_the_same_query() {
        let words = vec!["-x".to_owned(), "a b".to_owned(), "it's".to_owned()];
        let msg = no_code_api(&words, Some("h.example")).to_string();
        let suggested: Vec<&str> =
            msg.lines().map(str::trim).filter(|l| l.starts_with("gea ")).collect();
        assert_eq!(suggested.len(), 2, "{msg}");
        for (line, leaf) in suggested.into_iter().zip(["code", "repos"]) {
            let m = crate::cmd::support::testing::parse_back(line)
                .unwrap_or_else(|e| panic!("{line}: {e}"));
            assert_eq!(
                crate::cmd::support::testing::leaf_values(&m, &["search", leaf], "query"),
                words,
                "{line}"
            );
        }
    }

    #[test]
    fn search_repos_output_goldens() {
        let repos = vec![
            Repository {
                full_name: "acme/anvil".into(),
                description: "heavy things".into(),
                stars_count: 12,
                ..Default::default()
            },
            Repository { full_name: "acme/secret".into(), private: true, ..Default::default() },
        ];
        let mut report = String::new();
        for (label, term, globals) in [
            ("human/tty", Term::tty(90), GlobalOpts::default()),
            ("human/piped", Term::piped(), GlobalOpts::default()),
            (
                "json/piped",
                Term::piped(),
                GlobalOpts { json: Some("full_name,private".into()), ..Default::default() },
            ),
        ] {
            let out = crate::cmd::support::testing::emitted(
                &globals,
                FieldTable::Op("repoGet"),
                &term,
                |e| {
                    e.list_value(
                        serde_json::to_value(&repos).unwrap(),
                        repos.len(),
                        Shown::truncated("repositories"),
                        |t| {
                            t.headers([
                                "REPOSITORY",
                                "VISIBILITY",
                                "STARS",
                                "DESCRIPTION",
                                "UPDATED",
                            ]);
                            for r in &repos {
                                t.row([
                                    Cell::name(r.full_name.clone()),
                                    Cell::name(crate::cmd::repo::list::access(r).to_owned()),
                                    Cell::name(r.stars_count.to_string()),
                                    Cell::prose(r.description.clone()),
                                    Cell::name(String::new()),
                                ]);
                            }
                        },
                    )
                },
            );
            report.push_str(&format!("== {label}\n{}", out));
        }
        insta::assert_snapshot!(report);
    }
    // ------------------------------------------------ label and milestone names Gitea ignores

    /// Issues #4 (label `a`, milestone `v1`), #5 (`b`) and #6 (`a`, `b`). The repository has the
    /// labels `a`, `b` and `rare` (on no issue) and the milestones `v1` (7) and `V2` (8); its
    /// organization the label `org-only`.
    type Held = (i64, &'static [&'static str], Option<(i64, &'static str)>);
    const HELD: &[Held] =
        &[(4, &["a"], Some((7, "v1"))), (5, &["b"], None), (6, &["a", "b"], None)];
    /// `b` twice: Gitea lets two labels of a repository share a name.
    const REPO_LABELS: &[&str] = &["a", "b", "rare", "b"];
    /// `v1` twice: Gitea lets two milestones share a title.
    const REPO_MILESTONES: &[(i64, &str)] = &[(7, "v1"), (8, "V2"), (9, "v1")];

    fn issue_json(
        number: i64,
        labels: &[&str],
        milestone: Option<(i64, &str)>,
    ) -> serde_json::Value {
        let labels: Vec<_> =
            labels.iter().map(|l| serde_json::json!({"id": 1, "name": l})).collect();
        serde_json::json!({
            "id": number, "number": number, "title": "t", "state": "open", "labels": labels,
            "milestone": milestone.map(|(id, title)| serde_json::json!({"id": id, "title": title})),
            "repository": {"id": 9, "full_name": "o/r"},
        })
    }

    /// The names of the comma-separated `key` of `c`'s query.
    fn names_in(c: &gitea_core::http::transport::RecordedCall, key: &str) -> Vec<String> {
        let q: Vec<(String, String)> = c
            .query
            .split('&')
            .filter_map(|p| p.split_once('='))
            .map(|(k, v)| (k.to_owned(), decode(v)))
            .collect();
        param(&q, key).map(|v| v.split(',').map(str::to_owned).collect()).unwrap_or_default()
    }

    /// A Gitea that drops a name it does not know, as `SearchIssues` and `ListIssues` do:
    /// instance-wide any label of the instance and any of the names, in a repository its own
    /// labels only and all of them.
    fn gitea_filtering() -> Arc<FakeTransport> {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let answer = |c: &gitea_core::http::transport::RecordedCall, instance: bool| {
            let known: &[&str] =
                if instance { &["a", "b", "rare", "org-only"] } else { REPO_LABELS };
            let labels: Vec<String> =
                names_in(c, "labels").into_iter().filter(|l| known.contains(&l.as_str())).collect();
            // In a repository Gitea takes every label of a name (`GetLabelIDsInRepoByNames`) and
            // lists the issues that carry all of them (`applyLabelsCondition`). An issue here
            // carries the first label of each name it holds.
            let label_id = |name: &str| REPO_LABELS.iter().position(|l| *l == name);
            let required: Vec<usize> = (0..REPO_LABELS.len())
                .filter(|i| labels.iter().any(|l| REPO_LABELS[*i] == l.as_str()))
                .collect();
            let milestones: Vec<String> = names_in(c, "milestones")
                .into_iter()
                .filter(|m| ["v1", "V2", "7", "8", "9"].contains(&m.as_str()))
                .collect();
            // In a repository a title is one milestone of it (`GetMilestoneByRepoIDANDName`):
            // here the last; and a name that is no title an id.
            let in_repo: Vec<i64> = milestones
                .iter()
                .filter_map(|n| match REPO_MILESTONES.iter().rev().find(|(_, t)| t == n) {
                    Some((id, _)) => Some(*id),
                    None => n.parse().ok(),
                })
                .collect();
            let page: Vec<_> = HELD
                .iter()
                .filter(|(_, held, _)| {
                    labels.is_empty()
                        || match instance {
                            true => labels.iter().any(|l| held.contains(&l.as_str())),
                            false => required
                                .iter()
                                .all(|i| held.iter().any(|h| label_id(h) == Some(*i))),
                        }
                })
                .filter(|(_, _, m)| {
                    milestones.is_empty()
                        || m.is_some_and(|(id, title)| match instance {
                            true => milestones.iter().any(|n| *n == title || *n == id.to_string()),
                            false => in_repo.contains(&id),
                        })
                })
                .map(|(n, l, m)| issue_json(*n, l, *m))
                .collect();
            t::paged(c, &serde_json::Value::from(page).to_string())
        };
        let fake = t::on_fn(fake, "GET", "/api/v1/repos/issues/search", move |c| answer(c, true));
        let fake = t::on_fn(fake, "GET", "/api/v1/repos/o/r/issues", move |c| answer(c, false));
        let labels: Vec<_> = REPO_LABELS
            .iter()
            .enumerate()
            .map(|(i, l)| serde_json::json!({"id": i + 1, "name": l}))
            .collect();
        let labels = serde_json::Value::from(labels).to_string();
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/labels", t::one_page(&labels));
        let org = r#"[{"id": 20, "name": "org-only"}]"#;
        let fake = t::on(fake, "GET", "/api/v1/orgs/o/labels", t::one_page(org));
        // `v1` twice: Gitea lets two milestones share a title.
        let milestones =
            r#"[{"id": 7, "title": "v1"}, {"id": 8, "title": "V2"}, {"id": 9, "title": "v1"}]"#;
        Arc::new(t::on(fake, "GET", "/api/v1/repos/o/r/milestones", t::one_page(milestones)))
    }

    /// The issue numbers `gea <argv>` lists, by `--json number`.
    fn listed(argv: &[&str]) -> (Result<Vec<i64>>, Arc<FakeTransport>) {
        let fake = gitea_filtering();
        let argv = [argv, &["--json", "number"]].concat();
        let (result, out) = t::run_captured(&argv, Arc::clone(&fake), t::checkout);
        let numbers = result.map(|()| {
            let rows: Vec<serde_json::Value> = serde_json::from_str(&out).expect("a JSON array");
            rows.iter().map(|r| r["number"].as_i64().unwrap()).collect()
        });
        (numbers, fake)
    }

    /// Bug this prevents: a label or milestone name Gitea does not know dropped from the search,
    /// which then listed every issue, exit 0, as if each carried it.
    #[test]
    fn a_name_gitea_would_ignore_is_refused() {
        for argv in [
            &["search", "issues", "-l", "typo"][..],
            &["search", "issues", "-l", "a,typo"],
            &["search", "issues", "-m", "v9"],
            &["search", "issues", "-R", "o/r", "-l", "typo"],
            &["search", "issues", "-R", "o/r", "-l", "a", "-l", "typo"],
            &["search", "issues", "-R", "o/r", "-m", "v9"],
            &["issue", "list", "-R", "o/r", "-l", "typo"],
            &["issue", "list", "-R", "o/r", "-m", "v9"],
        ] {
            let (result, _) = listed(argv);
            let e = result.expect_err(&argv.join(" "));
            assert_eq!(e.exit_code(), 2, "{argv:?}: {e}");
            let named = ["typo", "v9"].iter().any(|n| e.to_string().contains(&format!("\"{n}\"")));
            assert!(named, "{argv:?}: {e}");
            // Instance-wide, a search that was not filtered cannot tell a name no repository
            // has from one Gitea did not take: it says what it knows.
            if argv[2] != "-R" && argv[0] == "search" {
                let said = e.to_string();
                assert!(said.contains("Gitea did not recognise"), "{argv:?}: {e}");
                // Bug this prevents: a search that was not filtered taken as proof there is no
                // such name, where only a spelling in another case may be there.
                assert!(said.contains("a spelling in another case may exist"), "{argv:?}: {e}");
            }
        }
        // Instance-wide Gitea matches a name exactly on PostgreSQL and SQLite: another case is
        // another name, dropped, and every issue listed. The one spelling the results carry is
        // sent instead, so Gitea filters, and gea never reads the whole instance.
        for (argv, key, want, sent) in [
            (&["search", "issues", "-l", "A"][..], "labels", &[4, 6][..], "a"),
            (&["search", "issues", "-m", "V1"], "milestones", &[4], "v1"),
        ] {
            let mut out = None;
            let said = t::asides(|| out = Some(listed(argv)));
            let (result, fake) = out.unwrap();
            assert_eq!(result.unwrap_or_else(|e| panic!("{argv:?}: {e}")), want, "{argv:?}");
            let calls =
                fake.calls_to(&gitea_core::http::Method::GET, "/api/v1/repos/issues/search");
            let (probe, last) = (calls.first().unwrap(), calls.last().unwrap());
            assert_eq!(probe.query_param("limit"), Some("50"), "{argv:?}");
            assert_eq!(names_in(last, key), [sent], "{argv:?}");
            let noun = &key[..key.len() - 1];
            let typed = argv[3];
            assert!(
                said.iter()
                    .any(|l| l.contains(&format!("using {noun} \"{sent}\" for \"{typed}\""))),
                "{said:?}"
            );
        }
        // Bug this prevents: a name two labels of a repository share sent, which Gitea reads as
        // both, listing only the issues that carry both: none here.
        for argv in [
            &["issue", "list", "-R", "o/r", "-l", "b"][..],
            &["issue", "list", "-R", "o/r", "-l", "B"],
            &["search", "issues", "-R", "o/r", "-l", "a,b"],
        ] {
            let (result, _) = listed(argv);
            let e = result.expect_err(&argv.join(" "));
            assert_eq!(e.exit_code(), 2, "{argv:?}: {e}");
            let said = e.to_string();
            assert!(said.contains("2") && said.contains("4") && said.contains("\"b\""), "{said}");
        }
        // An organization's label: Gitea filters a repository's issues by its own alone.
        let (result, _) = listed(&["issue", "list", "-R", "o/r", "-l", "org-only"]);
        let e = result.expect_err("an organization's label");
        assert!(e.to_string().contains("organization o"), "{e}");
    }

    /// Bug this prevents: an organization's labels that the token may not read (a 403, or a
    /// scope it lacks) reported as that refusal, where the answer is that the repository has no
    /// such label.
    #[test]
    fn unreadable_organization_labels_leave_the_label_missing() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/labels",
            t::one_page(r#"[{"id": 1, "name": "a"}]"#),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/orgs/o/labels",
            Canned::json(
                403,
                r#"{"message":"token does not have at least one of required scope(s): [read:organization]"}"#,
            ),
        );
        let argv = ["issue", "list", "-R", "o/r", "-l", "typo"];
        let (result, _) = t::run_captured(&argv, Arc::new(fake), t::checkout);
        let e = result.expect_err("no such label");
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("typo"), "{e}");
    }

    /// Labels whose names differ in case alone (`Bug`, `bug`) are one name on MySQL, whose
    /// collation ignores case, and two elsewhere. The spelling typed exactly is sent, with a
    /// warning; only labels that share the exact spelling are refused.
    #[test]
    fn labels_that_differ_in_case_alone_share_their_name() {
        let issues = |c: &gitea_core::http::transport::RecordedCall| {
            assert_eq!(names_in(c, "labels"), ["bug"]);
            t::paged(c, &serde_json::json!([issue_json(4, &["bug"], None)]).to_string())
        };
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/repos/o/r/labels",
            t::one_page(r#"[{"id": 1, "name": "Bug"}, {"id": 2, "name": "bug"}]"#),
        );
        let fake = t::on_fn(fake, "GET", "/api/v1/repos/o/r/issues", issues);
        let argv = ["issue", "list", "-R", "o/r", "-l", "bug", "--json", "number"];
        let (result, out) = t::run_captured(&argv, Arc::new(fake), t::checkout);
        result.expect("the exact spelling, with a warning");
        assert!(out.contains("4"), "{out}");
        // Bug this prevents: two labels of one exact name taken as one.
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/repos/o/r/labels",
            t::one_page(r#"[{"id": 1, "name": "bug"}, {"id": 2, "name": "bug"}]"#),
        );
        let (result, _) = t::run_captured(&argv, Arc::new(fake), t::checkout);
        let e = result.expect_err("a shared name");
        assert!(e.to_string().contains("ids 1, 2"), "{e}");
    }

    /// Bug this prevents: a label that exists refused on MySQL, whose collation ignores case:
    /// Gitea filtered by `bug` for `-l Bug`, and the first result, carrying `bug`, was taken for
    /// one the filter let through unasked.
    #[test]
    fn a_name_matched_ignoring_case_is_a_filter_applied() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake = t::on_fn(fake, "GET", "/api/v1/repos/issues/search", |c| {
            // MySQL: `IN` ignores case, so `Bug` finds the label `bug`.
            let asked = names_in(c, "labels");
            let page: Vec<_> = HELD
                .iter()
                .filter(|(_, held, _)| {
                    asked.iter().all(|a| held.iter().any(|l| l.eq_ignore_ascii_case(a)))
                })
                .map(|(n, l, m)| issue_json(*n, l, *m))
                .collect();
            t::paged(c, &serde_json::Value::from(page).to_string())
        });
        let argv = ["search", "issues", "-l", "A", "--json", "number"];
        let (result, out) = t::run_captured(&argv, Arc::new(fake), t::checkout);
        result.expect("the label is there, in another case");
        let rows: Vec<serde_json::Value> = serde_json::from_str(&out).unwrap();
        let numbers: Vec<i64> = rows.iter().map(|r| r["number"].as_i64().unwrap()).collect();
        assert_eq!(numbers, [4, 6]);
    }

    /// Bug this prevents: a name several labels carry in other cases (`Bug`, `BUG`) taken for
    /// any of them, where only the user can say which they meant.
    #[test]
    fn a_name_several_spellings_answer_is_refused_with_them() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        // PostgreSQL: `bug` is no label, so the search is not filtered.
        let fake = t::on_fn(fake, "GET", "/api/v1/repos/issues/search", |c| {
            let page =
                serde_json::json!([issue_json(4, &["Bug"], None), issue_json(5, &["BUG"], None)]);
            t::paged(c, &page.to_string())
        });
        let argv = ["search", "issues", "-l", "bug", "--json", "number"];
        let (result, _) = t::run_captured(&argv, Arc::new(fake), t::checkout);
        let e = result.expect_err("two spellings");
        assert_eq!(e.exit_code(), 2, "{e}");
        let said = e.to_string();
        assert!(said.contains("did you mean"), "{said}");
        assert!(said.contains("\"BUG\"") && said.contains("\"Bug\""), "{said}");
    }

    /// Bug this prevents: `-L 2` cut before the results of an out-of-date search index were
    /// left out, so fewer were listed than there are. The window is filled from what passes.
    #[test]
    fn the_limit_counts_what_passes_the_filter() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake = t::on_fn(fake, "GET", "/api/v1/repos/issues/search", |c| {
            // Without words the database answers, which is never out of date.
            if c.query_param("q").is_none() {
                return Canned::json(
                    200,
                    serde_json::json!([issue_json(4, &["a"], None)]).to_string(),
                );
            }
            let page: Vec<_> = match c.query_param("page").unwrap_or("1") {
                // #5 is a stale result of the index: it no longer carries `a`.
                "1" => vec![issue_json(4, &["a"], None), issue_json(5, &["b"], None)],
                "2" => vec![issue_json(6, &["a"], None)],
                _ => Vec::new(),
            };
            Canned::json(200, serde_json::Value::from(page).to_string())
        });
        let argv = ["search", "issues", "heavy", "-l", "a", "-L", "2", "--json", "number"];
        let (result, out) = t::run_captured(&argv, Arc::new(fake), t::checkout);
        result.unwrap();
        let rows: Vec<serde_json::Value> = serde_json::from_str(&out).unwrap();
        let numbers: Vec<i64> = rows.iter().map(|r| r["number"].as_i64().unwrap()).collect();
        assert_eq!(numbers, [4, 6]);
    }

    /// The names that are there filter as Gitea does, spelled as the repository spells them.
    #[test]
    fn a_name_gitea_knows_filters() {
        for (argv, want) in [
            (&["search", "issues", "-l", "a"][..], &[4, 6][..]),
            (&["search", "issues", "-l", " b , a"], &[4, 5, 6]),
            (&["search", "issues", "-l", "rare"], &[]),
            (&["search", "issues", "-m", "v1"], &[4]),
            (&["search", "issues", "-R", "o/r", "-l", "A"], &[4, 6]),
            (&["search", "issues", "-R", "o/r", "-m", "V1"], &[4]),
            (&["issue", "list", "-R", "o/r", "-l", "A"], &[4, 6]),
            (&["issue", "list", "-R", "o/r", "-m", "7"], &[4]),
            (&["issue", "list", "-R", "o/r", "-l", "rare"], &[]),
            // Bug this prevents: a title two milestones share sent as it is, which Gitea reads
            // as one of them; their ids are sent.
            (&["issue", "list", "-R", "o/r", "-m", "v1"], &[4]),
        ] {
            let (result, _) = listed(argv);
            assert_eq!(result.unwrap_or_else(|e| panic!("{argv:?}: {e}")), want, "{argv:?}");
        }
    }
}

#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use gitea_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const REPO: &str = r#"{"id":9,"full_name":"acme/anvil","private":false,"internal":false,"stars_count":3,"description":"Heavy"}"#;
    const ISSUE: &str = r#"[{"id":1,"number":4,"title":"Too heavy","state":"open","labels":[{"id":2,"name":"bug"}],"repository":{"id":9,"full_name":"acme/anvil"}}]"#;
    const USER: &str =
        r#"{"id":1,"login":"ada","full_name":"Ada L","location":"London","followers_count":2}"#;
    const TOPICS: &str = r#"{"topics":[{"id":1,"topic_name":"rust","repo_count":5}]}"#;

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, the empty list, and the leaf
    /// that prints no document.
    #[test]
    fn every_leaf_in_every_output_mode() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let repos = format!(r#"{{"ok":true,"data":[{REPO}]}}"#);
        let fake = t::on_fn(fake, "GET", "/api/v1/repos/search", move |c| {
            t::numbered(c, &repos, r#"{"ok":true,"data":[]}"#)
        });
        let fake = t::on(fake, "GET", "/api/v1/repos/issues/search", t::one_page(ISSUE));
        let users = format!(r#"{{"ok":true,"data":[{USER}]}}"#);
        let fake = t::on_fn(fake, "GET", "/api/v1/users/search", move |c| {
            t::numbered(c, &users, r#"{"ok":true,"data":[]}"#)
        });
        let fake = t::on_fn(fake, "GET", "/api/v1/topics/search", |c| {
            t::numbered(c, TOPICS, r#"{"topics":[]}"#)
        });

        let runs: [&[&str]; 14] = [
            &["search", "repos", "anvil"],
            &["search", "repos", "anvil", "--json", "full_name,stars_count"],
            &["search", "repos", "--json"],
            &["search", "issues", "heavy"],
            &["search", "issues", "heavy", "--jq", ".[].title"],
            &["search", "prs", "heavy", "--json", "number"],
            &["search", "users", "ada"],
            &["search", "users", "ada", "--json", "login"],
            &["search", "topics", "rust"],
            &["search", "topics", "rust", "--json", "topic_name,repo_count"],
            &["search", "topics", "--json"],
            &["search", "code", "fn"],
            &["search", "code", "fn", "--json"],
            &["search", "code", "fn", "--jq", "."],
        ];
        insta::assert_snapshot!(t::output_report(&runs, &Arc::new(fake), t::checkout));
    }
}
