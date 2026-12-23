//! `gea repo list` — repositories for you, a user, or an organization.
//!
//! The context inference is the whole of it: no argument means *your* repositories, including the
//! private ones, which is `GET /user/repos` rather than `GET /users/{me}/repos` — the latter shows
//! only what a stranger could see, and a `repo list` that silently omitted your private work would
//! be worse than no command.
//!
//! Filtering is client-side, deliberately. `GET /repos/search` has server-side `archived`,
//! `is_private` and `mode=fork|source` parameters, but it is a **single page** whose size the
//! instance clamps to `max_response_items` — so `-L 200` against it would silently return 50.
//! Walking `ItemStream` and filtering here means `-L` is honoured exactly, at the cost of fetching
//! rows we then discard.

use crate::output::table::Cell;
use clap::Args as ClapArgs;
use futures::TryStreamExt;
use gitea_client::Api;
use gitea_core::Result;
use gitea_model::Repository;

use crate::args::{RepoKindArgs, UserArg, Visibility, VisibilityArgs};
use crate::cmd::support::render::Blank;
use crate::cmd::support::resolve::OwnerKind;
use crate::cmd::support::select::{self, Next, Picked, SelectArg, Selectable};
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;
use crate::output::Term;
use crate::output::table::Table;
use crate::output::table::{defang_line, defang_prose_line};
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
List repositories.

Without an owner, lists your repositories, including private ones. With a user
or organization, lists their repositories that you can access. --starred and
--watched list the repositories the owner (or you) starred or watch instead.
Columns: name, description, visibility, and last update. Piped output is TSV.
On a terminal, --select picks one, shows it, and offers to clone, fork or open it.

  gea repo list
  gea repo list gitea --source -L 100
  gea repo list --mirror --language go
  gea repo list --starred
  gea repo list acme --select
  gea repo list | cut -f1")]
// Named, not a struct-level `#[group]`: that would make every field of `Args` one of a kind.
pub struct Args {
    /// User or organization. Defaults to you
    #[arg(value_name = "OWNER")]
    pub owner: Option<UserArg>,

    #[command(flatten)]
    pub kind: RepoKindArgs,

    /// Only archived repositories
    #[arg(long, conflicts_with = "no_archived")]
    pub archived: bool,

    /// Skip archived repositories
    #[arg(long)]
    pub no_archived: bool,

    #[command(flatten)]
    pub visibility: VisibilityArgs,

    /// Only repositories carrying this topic
    #[arg(long, value_name = "TOPIC")]
    pub topic: Option<String>,

    /// Only repositories whose main language is this (case-insensitive)
    #[arg(long, value_name = "LANGUAGE")]
    pub language: Option<String>,

    /// Repositories OWNER (or you) starred, instead of the ones they own
    #[arg(long, conflicts_with = "watched")]
    pub starred: bool,

    /// Repositories OWNER (or you) watch, instead of the ones they own
    #[arg(long)]
    pub watched: bool,

    /// Maximum number of repositories. The long form is the global `--limit`
    #[arg(short = 'L', value_name = "N")]
    pub limit: Option<usize>,

    /// Open the owner's repository list in a browser (their stars with --starred)
    #[arg(short = 'w', long)]
    pub web: bool,

    #[command(flatten)]
    pub select: SelectArg,
}

/// Which of an account's collections is walked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    /// The repositories the account owns.
    Owned,
    /// The repositories it starred.
    Starred,
    /// The repositories it watches.
    Watched,
}

impl Args {
    fn source(&self) -> Source {
        match (self.starred, self.watched) {
            (true, _) => Source::Starred,
            (_, true) => Source::Watched,
            (false, false) => Source::Owned,
        }
    }
}

/// Refusals that need no runtime: Gitea has a page for an account's stars, and none for what it
/// watches; and that page cannot apply a filter.
pub fn check(args: &Args, globals: &GlobalOpts) -> Result<()> {
    if !args.web {
        return Ok(());
    }
    if args.watched {
        return Err(support::usage(
            "Gitea has no web page listing the repositories someone watches; drop --web to \
             list them here",
        ));
    }
    // The page shows the whole list: a filter given with --web would be dropped unseen.
    let filter = [
        (args.kind.given(), "--fork, --source, --mirror or --no-mirrors"),
        (args.archived, "--archived"),
        (args.no_archived, "--no-archived"),
        (args.visibility.given(), "--public, --private or --visibility"),
        (args.topic.is_some(), "--topic"),
        (args.language.is_some(), "--language"),
        (args.limit.is_some() || globals.limit.is_some(), "-L/--limit"),
        (globals.page.is_some(), "--page"),
        (globals.paginate, "--paginate"),
    ]
    .into_iter()
    .find_map(|(given, flag)| given.then_some(flag));
    match filter {
        Some(flag) => Err(support::usage(format!(
            "--web opens the owner's whole repository page, which cannot apply {flag}; drop \
             --web to list the matches here"
        ))),
        None => Ok(()),
    }
}

/// List, or with `--select` pick one: the [`Picked`] is run by the caller once the runtime has
/// ended.
pub async fn run(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &Args,
    emit: &mut Emit,
) -> Result<Option<Picked>> {
    let api = support::api(rt);
    let owner = UserArg::resolve_opt(args.owner.as_ref(), &api).await?;

    if args.web {
        let who = match &owner {
            Some(o) => o.clone(),
            None => crate::args::user::me(&api).await?,
        };
        // Only a user's profile has a stars tab; an organization's page would show its own
        // repositories under that address, which look like the stars and are not. Only an owner
        // named by login is asked about: you (`@me`, or no owner) are a user.
        if args.starred && args.owner.as_ref().and_then(UserArg::login).is_some() {
            match support::resolve::owner_kind(&api, &who).await? {
                OwnerKind::Org(org) => {
                    return Err(support::usage(format!(
                        "{org} is an organization, and Gitea has a stars page only for users; \
                         drop --web to list what it starred here"
                    )));
                }
                OwnerKind::Unknown(e) => {
                    return Err(e.with_hint(format!(
                        "could not tell whether {who} is a user or an organization, which has \
                         no stars page: use a token that may read organizations \
                         (read:organization), or drop --web to list what it starred here"
                    )));
                }
                OwnerKind::User => {}
            }
        }
        let tab = if args.starred { "stars" } else { "repositories" };
        let url = support::WebUrl::root(rt).segment(&who)?.query(&[("tab", tab)]);
        support::Interact::of(rt).open(&url)?;
        return Ok(None);
    }
    if args.select.select {
        select::ensure_can_pick(rt)?;
    }

    let window = support::Window::new(args.limit, globals);
    let repos = fetch(&api, owner.as_deref(), args, window).await?;

    if args.select.select {
        if repos.is_empty() {
            emit.empty(&window.empty_note(None, "no repositories matched".to_owned()))?;
            return Ok(None);
        }
        let me = whoami(rt, &api).await?;
        let rows: Vec<Row<'_>> = repos
            .iter()
            .map(|repo| Row { repo, mine: me.as_deref().is_some_and(|me| owned_by(repo, me)) })
            .collect();
        return select::pick(rt, &rows, "repository", window, select::carry_globals(rt, globals));
    }

    if emit.machine() {
        emit.json(&repos)?;
        return Ok(None);
    }
    if repos.is_empty() {
        support::note(rt.term(), &window.empty_note(None, "no repositories matched".to_owned()));
    }
    let drawn = *emit.term();
    emit.text(&table(&repos, &drawn))?;
    Ok(None)
}

/// A repository as `--select` offers it: whether it is yours decides whether forking is offered.
struct Row<'a> {
    repo: &'a Repository,
    mine: bool,
}

/// Who you are, to tell your own repositories (which cannot be forked into your account) from
/// the rest. Unknown when there is no credential (no request is made) or the server will not say
/// (401/403): then nothing counts as yours, and forking is offered, for the server to refuse if
/// it must.
async fn whoami(rt: &Runtime, api: &Api) -> Result<Option<String>> {
    me_or_none(api, rt.client().is_authenticated()).await
}

async fn me_or_none(api: &Api, authenticated: bool) -> Result<Option<String>> {
    if !authenticated {
        return Ok(None);
    }
    match crate::args::user::me(api).await {
        Ok(login) => Ok(Some(login)),
        Err(e) if e.exit_code() == 4 => Ok(None),
        Err(e) => Err(e),
    }
}

fn owned_by(repo: &Repository, login: &str) -> bool {
    repo.owner.as_ref().is_some_and(|o| o.login.eq_ignore_ascii_case(login))
}

impl Selectable for Row<'_> {
    fn label(&self) -> String {
        let about = self.repo.description.lines().next().unwrap_or_default().trim();
        if about.is_empty() {
            defang_line(&self.repo.full_name)
        } else {
            format!("{}  {}", defang_line(&self.repo.full_name), defang_prose_line(about))
        }
    }

    fn view(&self) -> Next {
        Next::new("View", ["repo", "view", self.repo.full_name.as_str()])
    }

    fn actions(&self) -> Vec<Next> {
        let name = self.repo.full_name.as_str();
        let mut next = vec![Next::new("Clone", ["repo", "clone", name])];
        if !self.mine {
            next.push(Next::new("Fork", ["repo", "fork", name]));
        }
        next.push(Next::new("Open in the browser", ["browse", "-R", name]));
        next
    }
}

/// Walk the right collection, filtering as we go, until the window's rows are in hand.
async fn fetch(
    api: &Api,
    owner: Option<&str>,
    args: &Args,
    window: support::Window,
) -> Result<Vec<Repository>> {
    match (args.source(), owner) {
        (Source::Owned, None) => {
            let query = gitea_client::query::UserCurrentListReposQuery::default();
            collect(api.user().current_list_repos(&query), args, window).await
        }
        (Source::Owned, Some(owner)) => {
            // `/users/{name}/repos` answers for organizations too on most instances, because an
            // organization *is* a user row. Where it does not, the fallback is the org endpoint —
            // tried only after a 404, so the ordinary case still costs one request. Any 404 is
            // the case the fallback is for, a missing user and a missing route alike, so the
            // client's probe of `/users/{name}`, which would only tell the two apart, is not
            // sent: the fallback costs one request more, not two.
            let query = gitea_client::query::UserListReposQuery::default();
            let as_user = collect(api.user().list_repos(owner, &query), args, window);
            match gitea_core::http::handling_404s(as_user).await {
                Err(e) if e.not_found().is_some() => {
                    let query = gitea_client::query::OrgListReposQuery::default();
                    collect(api.org().list_repos(owner, &query), args, window).await
                }
                found => found,
            }
        }
        (Source::Starred, None) => {
            let query = gitea_client::query::UserCurrentListStarredQuery::default();
            collect(api.user().current_list_starred(&query), args, window).await
        }
        (Source::Starred, Some(owner)) => {
            let query = gitea_client::query::UserListStarredQuery::default();
            collect(api.user().list_starred(owner, &query), args, window).await
        }
        (Source::Watched, None) => {
            let query = gitea_client::query::UserCurrentListSubscriptionsQuery::default();
            collect(api.user().current_list_subscriptions(&query), args, window).await
        }
        (Source::Watched, Some(owner)) => {
            let query = gitea_client::query::UserListSubscriptionsQuery::default();
            collect(api.user().list_subscriptions(owner, &query), args, window).await
        }
    }
}

/// The repositories `keep` admits, through the window: it counts matching rows, not rows read.
async fn collect(
    stream: gitea_core::http::ItemStream<Repository>,
    args: &Args,
    window: support::Window,
) -> Result<Vec<Repository>> {
    window.drain(stream.try_filter(|repo| std::future::ready(keep(repo, args)))).await
}

/// The filter predicate, pure so the flag combinations can be tested without a server.
pub(crate) fn keep(repo: &Repository, args: &Args) -> bool {
    if !args.kind.matches(repo) {
        return false;
    }
    if args.archived && !repo.archived {
        return false;
    }
    if args.no_archived && repo.archived {
        return false;
    }
    if !args.visibility.matches(repo) {
        return false;
    }
    if let Some(topic) = &args.topic
        && !repo.topics.iter().any(|t| crate::cmd::support::resolve::same_name_ci(t, topic))
    {
        return false;
    }
    if let Some(language) = &args.language
        && !repo.language.eq_ignore_ascii_case(language)
    {
        return false;
    }
    true
}

/// Table on a terminal, TSV when piped — the split is `Table`'s, not ours.
pub(crate) fn table(repos: &[Repository], term: &Term) -> String {
    let mut t = Table::new(term);
    t.headers(["NAME", "DESCRIPTION", "VISIBILITY", "UPDATED"]);
    for repo in repos {
        t.row([
            Cell::name(repo.full_name.clone()),
            Cell::prose(repo.description.clone()),
            support::render::state_cell(term, visibility(repo)),
            Cell::name(support::render::ago(repo.updated_at.as_ref(), Blank::Empty)),
        ]);
    }
    t.render_to_string()
}

/// The VISIBILITY cell, shared with `search repos` so both rank the facts the same way.
pub(crate) fn visibility(repo: &Repository) -> &'static str {
    if repo.archived {
        // Archived is the more important fact: it is why a push will be refused, and it outranks
        // "public" in every list a human scans.
        "archived"
    } else {
        access(repo)
    }
}

/// Who can read `repo`: `private`, `internal` or `public`, whether or not it is archived.
pub(crate) fn access(repo: &Repository) -> &'static str {
    match Visibility::of(repo) {
        Visibility::Private => "private",
        Visibility::Internal => "internal",
        Visibility::Public => "public",
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    /// **Security.** Bug this prevents: a repository's name or description reaching the
    /// terminal raw as a `--select` choice. The picker draws its labels itself, past the output
    /// filter, so each label is defanged where it is built (and the picker defangs every choice
    /// again).
    #[test]
    fn a_select_label_is_defanged() {
        let h = crate::cmd::support::testing::HOSTILE;
        for description in [String::new(), format!("about{h}\nmore")] {
            let repo = Repository {
                full_name: format!("o/r{h}"),
                description: description.clone(),
                ..Repository::default()
            };
            let label = Row { repo: &repo, mine: false }.label();
            crate::cmd::support::testing::assert_inert(&label);
        }
    }

    /// Bug this prevents: a description in a `--select` label shown through the name filter,
    /// so an emoji joined with a zero-width joiner came out escaped. A description is prose.
    #[test]
    fn a_select_label_keeps_a_joined_emoji() {
        let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}";
        let repo = Repository {
            full_name: "o/r".to_owned(),
            description: format!("for the {family}"),
            ..Repository::default()
        };
        let label = Row { repo: &repo, mine: false }.label();
        assert!(label.contains(family), "{label:?}");
    }

    fn args(words: &[&str]) -> Args {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        <Harness as clap::Parser>::try_parse_from(words)
            .unwrap_or_else(|e| panic!("{words:?}: {e}"))
            .args
    }

    fn repo(name: &str, fork: bool, private: bool, archived: bool) -> Repository {
        Repository {
            full_name: format!("me/{name}"),
            description: "a thing".to_owned(),
            fork,
            private,
            archived,
            topics: vec!["cli".to_owned()],
            ..Repository::default()
        }
    }

    /// Bug this prevents: `gea repo list acme`, an organization, no longer falling back to its
    /// organization route: the user route 404s, the probe of `/users/acme` finds it (an
    /// organization is a user row), and the 404 then reads as a missing route, which the
    /// fallback did not take.
    #[test]
    fn an_organization_falls_back_to_its_own_route() {
        use crate::cmd::support::testing as t;
        use gitea_core::http::transport::Canned;
        for probe in [Canned::json(200, r#"{"id":3,"login":"acme"}"#), Canned::json(403, "{}")] {
            let fake = t::on(
                t::transport(),
                "GET",
                "/api/v1/users/acme/repos",
                Canned::json(
                    404,
                    r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
                ),
            );
            let fake = t::on(fake, "GET", "/api/v1/users/acme", probe);
            let fake = t::on_fn(fake, "GET", "/api/v1/orgs/acme/repos", |c| {
                t::paged(c, r#"[{"full_name":"acme/widget"}]"#)
            });
            let fake = Arc::new(fake);
            let (result, out) = t::run_captured(
                &["repo", "list", "acme", "--json", "full_name"],
                Arc::clone(&fake),
                t::checkout,
            );
            result.unwrap();
            assert!(out.contains("acme/widget"), "{out}");
        }
    }

    /// The same through the client every command builds (`runtime::client_builder`), whose
    /// 404 probe is on, as the test seam's is not: the probe of `/users/acme` runs, its 200 makes
    /// the user route's 404 a missing route, its 403 makes it either, and the listing falls back
    /// to the organization's route each time. The listing itself, which handles any 404 of the
    /// user route by falling back, sends no probe.
    #[tokio::test]
    async fn the_real_client_probes_the_holder_and_still_falls_back() {
        use crate::cmd::support::testing as t;
        use gitea_core::error::ErrorKind;
        use gitea_core::http::transport::Canned;
        use gitea_core::http::{Auth, RetryPolicy};
        for (probe, want_route) in [
            (Canned::json(200, r#"{"id":3,"login":"acme"}"#), true),
            (Canned::json(403, "{}"), false),
        ] {
            let fake = t::on(
                t::transport(),
                "GET",
                "/api/v1/users/acme/repos",
                Canned::json(
                    404,
                    r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
                ),
            );
            let fake = t::on(fake, "GET", "/api/v1/users/acme", probe);
            let fake = Arc::new(t::on_fn(fake, "GET", "/api/v1/orgs/acme/repos", |c| {
                t::paged(c, r#"[{"full_name":"acme/widget"}]"#)
            }));
            let client = crate::runtime::client_builder(
                t::BASE,
                gitea_core::http::Credentials::new(Auth::token("t")),
                &gitea_core::http::Connection::default(),
            )
            .transport(Arc::clone(&fake) as Arc<dyn gitea_core::http::Transport>)
            .retry(RetryPolicy::none())
            .build()
            .unwrap();
            let api = Api::new(client);
            let q = gitea_client::query::UserListReposQuery::default();
            let e = futures::TryStreamExt::try_collect::<Vec<_>>(api.user().list_repos("acme", &q))
                .await
                .unwrap_err();
            assert_eq!(fake.calls_to(&"GET".parse().unwrap(), "/api/v1/users/acme").len(), 1);
            if want_route {
                assert!(matches!(e.kind(), ErrorKind::RouteNotFound { .. }), "{:?}", e.kind());
            } else {
                let either = matches!(e.kind(), ErrorKind::HolderOrRouteNotFound { .. });
                assert!(either, "{:?}", e.kind());
            }
            let window = support::Window::new(None, &crate::global::GlobalOpts::default());
            let found = fetch(&api, Some("acme"), &args(&["t"]), window).await.unwrap();
            assert_eq!(
                found.iter().map(|r| r.full_name.as_str()).collect::<Vec<_>>(),
                ["acme/widget"]
            );
            // The listing takes any 404 of the user route as its cue to fall back, so it sends
            // no probe of its own: one GET of `/users/acme`, the direct call's above.
            assert_eq!(
                fake.calls_to(&"GET".parse().unwrap(), "/api/v1/users/acme").len(),
                1,
                "the listing probed the holder"
            );
        }
    }

    /// `--page` counts the repositories that pass the filters: page 2 of `--fork -L 2` is the
    /// third and fourth fork, wherever they sit in the listing.
    #[tokio::test]
    async fn a_page_is_a_slice_of_the_matching_repositories() {
        use crate::cmd::support::testing;
        // r1..r10; the even ones are forks.
        let body: Vec<String> = (1..=10)
            .map(|n| format!(r#"{{"full_name":"me/r{n}","fork":{}}}"#, n % 2 == 0))
            .collect();
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/user/repos",
            testing::one_page(&format!("[{}]", body.join(","))),
        );
        let api = testing::api(std::sync::Arc::new(fake));
        let names = async |words: &[&str], page: &str| {
            let args = args(words);
            let g = GlobalOpts { page: page.parse().ok(), ..GlobalOpts::default() };
            let window = support::Window::new(args.limit, &g);
            let repos = fetch(&api, None, &args, window).await.unwrap();
            repos.into_iter().map(|r| r.full_name).collect::<Vec<_>>()
        };
        assert_eq!(names(&["x", "--fork", "-L", "2"], "2").await, ["me/r6", "me/r8"]);
        assert_eq!(names(&["x", "-L", "2"], "2").await, ["me/r3", "me/r4"]);
        assert!(names(&["x", "--fork", "-L", "2"], "4").await.is_empty());
    }

    #[test]
    fn filters_are_independent_and_all_apply() {
        let plain = repo("a", false, false, false);
        let forked = repo("b", true, false, false);
        let hidden = repo("c", false, true, false);
        let old = repo("d", false, false, true);

        assert!(keep(&plain, &args(&["gea"])));
        assert!(!keep(&plain, &args(&["gea", "--fork"])));
        assert!(keep(&forked, &args(&["gea", "--fork"])));
        assert!(!keep(&forked, &args(&["gea", "--source"])));
        assert!(keep(&hidden, &args(&["gea", "--private"])));
        assert!(!keep(&hidden, &args(&["gea", "--public"])));
        assert!(!keep(&old, &args(&["gea", "--no-archived"])));
        assert!(keep(&old, &args(&["gea", "--archived"])));
        assert!(keep(&plain, &args(&["gea", "--topic", "CLI"])), "topics match case-insensitively");
        assert!(!keep(&plain, &args(&["gea", "--topic", "python"])));
    }

    /// Bug this prevents: an archived repository shown as merely `public`, so the reason a push
    /// will be refused is nowhere in the output.
    #[test]
    fn archived_outranks_visibility_in_the_column() {
        assert_eq!(visibility(&repo("a", false, true, true)), "archived");
        assert_eq!(visibility(&repo("a", false, true, false)), "private");
        assert_eq!(visibility(&repo("a", false, false, false)), "public");
    }

    #[test]
    fn keep_filters_mirror_internal_and_language() {
        let mirror = Repository { mirror: true, language: "Go".into(), ..Repository::default() };
        let internal =
            Repository { internal: true, language: "Rust".into(), ..Repository::default() };
        let public = Repository { language: "rust".into(), ..Repository::default() };
        let table: &[(&[&str], &Repository, bool)] = &[
            (&["gea", "--mirror"], &mirror, true),
            (&["gea", "--mirror"], &public, false),
            (&["gea", "--source"], &mirror, true),
            (&["gea", "--source", "--no-mirrors"], &mirror, false),
            (&["gea", "--visibility", "internal"], &internal, true),
            (&["gea", "--visibility", "internal"], &public, false),
            (&["gea", "--visibility", "public"], &internal, false),
            (&["gea", "--visibility", "public"], &public, true),
            (&["gea", "--public"], &internal, true),
            (&["gea", "--public"], &public, true),
            (&["gea", "--language", "RUST"], &internal, true),
            (&["gea", "--language", "rust"], &public, true),
            (&["gea", "--language", "go"], &public, false),
            (&["gea", "--mirror", "--language", "go"], &mirror, true),
        ];
        for (words, repo, kept) in table {
            assert_eq!(keep(repo, &args(words)), *kept, "{words:?}");
        }
    }

    #[test]
    fn visibility_flags_are_one_choice() {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        use clap::Parser;
        assert!(Harness::try_parse_from(["x", "--private", "--visibility", "internal"]).is_err());
        assert!(Harness::try_parse_from(["x", "--public", "--visibility", "public"]).is_err());
        assert!(Harness::try_parse_from(["x", "--public", "--private"]).is_err());
        assert!(Harness::try_parse_from(["x", "--fork", "--mirror"]).is_err());
        assert!(Harness::try_parse_from(["x", "--starred", "--watched"]).is_err());
        // The group holds the three visibility flags and nothing else.
        let ok = ["x", "acme", "--private", "--source", "--topic", "t", "--language", "go"];
        assert!(Harness::try_parse_from(ok).is_ok());
    }

    /// The collection each of `--starred` and `--watched` walks, for you and for another owner.
    #[test]
    fn starred_and_watched_walk_their_own_collections() {
        use crate::cmd::support::testing as t;
        let repos = r#"[{"full_name":"x/starred","language":"Go"}]"#;
        let fake = Arc::new(
            [
                "/api/v1/user/starred",
                "/api/v1/users/ann/starred",
                "/api/v1/user/subscriptions",
                "/api/v1/users/ann/subscriptions",
            ]
            .into_iter()
            .fold(t::transport(), |fake, path| t::on(fake, "GET", path, t::one_page(repos))),
        );
        for (argv, path) in [
            (&["repo", "list", "--starred"][..], "/api/v1/user/starred"),
            (&["repo", "list", "ann", "--starred"], "/api/v1/users/ann/starred"),
            (&["repo", "list", "--watched"], "/api/v1/user/subscriptions"),
            (&["repo", "list", "ann", "--watched"], "/api/v1/users/ann/subscriptions"),
        ] {
            let before = t::calls(&fake, "GET", path).len();
            let (r, out) = t::run_captured(argv, Arc::clone(&fake), t::checkout);
            r.unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            assert!(out.contains("x/starred"), "{argv:?}: {out}");
            assert_eq!(t::calls(&fake, "GET", path).len(), before + 1, "{argv:?}");
        }
    }

    /// Gitea has a stars tab on a profile, and no page for what someone watches.
    #[test]
    fn web_opens_the_stars_tab_and_refuses_watched() {
        use crate::cmd::support::testing as t;
        use gitea_core::http::transport::Canned;
        let probe = Arc::new(t::on(
            t::on(
                t::transport(),
                "GET",
                "/api/v1/orgs/ann",
                Canned::json(
                    404,
                    r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
                ),
            ),
            "GET",
            "/api/v1/orgs/acme",
            Canned::json(200, r#"{"id":3,"name":"acme"}"#),
        ));
        let (r, out) = t::run_captured(
            &["repo", "list", "ann", "--starred", "-w"],
            Arc::clone(&probe),
            t::checkout,
        );
        r.unwrap();
        assert_eq!(out.trim(), "https://forge.test/ann?tab=stars");
        // An organization's page has no stars tab.
        let (r, out) =
            t::run_captured(&["repo", "list", "acme", "--starred", "-w"], probe, t::checkout);
        let e = r.expect_err("no stars page for an organization");
        assert!(e.to_string().contains("is an organization"), "{e}");
        assert_eq!(out, "");
        // A token that may not read organizations cannot tell: refused, not guessed.
        let hidden = Arc::new(t::on(
            t::transport(),
            "GET",
            "/api/v1/orgs/acme",
            Canned::json(403, r#"{"message":"forbidden"}"#),
        ));
        let (r, out) =
            t::run_captured(&["repo", "list", "acme", "--starred", "-w"], hidden, t::checkout);
        let e = r.expect_err("cannot tell whether it has a stars page");
        let said = gitea_core::error::render::render(&e, gitea_core::error::render::Color::Never);
        assert!(said.contains("could not tell whether acme"), "{said}");
        assert_eq!(out, "");
        // `@me` is a user: no probe, so a token that may not read organizations still opens
        // your own stars.
        let me = Arc::new(t::on(
            t::on(t::transport(), "GET", "/api/v1/user", Canned::json(200, r#"{"login":"me"}"#)),
            "GET",
            "/api/v1/orgs/me",
            Canned::json(403, r#"{"message":"forbidden"}"#),
        ));
        let (r, out) = t::run_captured(
            &["repo", "list", "@me", "--starred", "-w"],
            Arc::clone(&me),
            t::checkout,
        );
        r.unwrap();
        assert_eq!(out.trim(), "https://forge.test/me?tab=stars");
        assert!(t::calls(&me, "GET", "/api/v1/orgs/me").is_empty(), "{:?}", t::requests(&me));
        let fake = Arc::new(t::transport());
        let (r, _) =
            t::run_captured(&["repo", "list", "--watched", "-w"], Arc::clone(&fake), t::checkout);
        assert_eq!(r.unwrap_err().exit_code(), 2);
        for filter in [
            &["--mirror"][..],
            &["--language", "go"],
            &["--private"],
            &["--topic", "x"],
            &["-L", "5"],
            &["--limit", "5"],
            &["--page", "2"],
            &["--paginate"],
        ] {
            let mut argv = vec!["repo", "list", "ann", "-w"];
            argv.extend_from_slice(filter);
            let (r, _) = t::run_captured(&argv, Arc::clone(&fake), t::checkout);
            let e = r.expect_err("a filter --web would drop is refused");
            assert_eq!(e.exit_code(), 2, "{argv:?}: {e}");
        }
        assert!(t::requests(&fake).is_empty(), "{:?}", t::requests(&fake));
    }

    /// `-L 1 --page 2` is the second *matching* repository, however many were read to find it.
    #[tokio::test]
    async fn the_window_counts_matching_rows_not_rows_read() {
        use crate::cmd::support::testing;
        let body = r#"[{"full_name":"me/a"},{"full_name":"me/m1","mirror":true},{"full_name":"me/b"},{"full_name":"me/c"},{"full_name":"me/m2","mirror":true}]"#;
        let fake =
            testing::on(testing::transport(), "GET", "/api/v1/user/repos", testing::one_page(body));
        let api = testing::api(Arc::new(fake));
        let args = args(&["x", "--mirror", "-L", "1"]);
        let g = GlobalOpts { page: "2".parse().ok(), ..GlobalOpts::default() };
        let window = support::Window::new(args.limit, &g);
        let repos = fetch(&api, None, &args, window).await.unwrap();
        let names: Vec<_> = repos.into_iter().map(|r| r.full_name).collect();
        assert_eq!(names, ["me/m2"]);
    }

    /// One rule for the VISIBILITY cell: archived beats private beats internal beats public.
    #[test]
    fn one_visibility_rule() {
        let r = |private, internal, archived| Repository {
            private,
            internal,
            archived,
            ..Repository::default()
        };
        assert_eq!(visibility(&r(true, true, true)), "archived");
        assert_eq!(visibility(&r(true, true, false)), "private");
        assert_eq!(visibility(&r(false, true, false)), "internal");
        assert_eq!(visibility(&r(false, false, false)), "public");
        // `search repos` shows who can read it, archived or not.
        assert_eq!(access(&r(true, false, true)), "private");
        assert_eq!(access(&r(false, true, true)), "internal");
    }

    fn row_repo(full_name: &str) -> Repository {
        Repository {
            full_name: full_name.into(),
            description: "Lib\nmore".into(),
            ..Repository::default()
        }
    }

    fn lines(next: &[Next]) -> Vec<String> {
        next.iter()
            .map(|n| {
                let words: Vec<_> =
                    n.argv.iter().map(|w| w.to_string_lossy().into_owned()).collect();
                format!("{}: {}", n.label, words.join(" "))
            })
            .collect()
    }

    #[test]
    fn repository_rows_offer_view_clone_fork_and_browse() {
        let repo = row_repo("acme/core");
        let row = Row { repo: &repo, mine: false };
        assert_eq!(row.label(), "acme/core  Lib");
        assert_eq!(lines(&[row.view()]), ["View: repo view acme/core"]);
        assert_eq!(
            lines(&row.actions()),
            [
                "Clone: repo clone acme/core",
                "Fork: repo fork acme/core",
                "Open in the browser: browse -R acme/core"
            ]
        );
    }

    /// Without a credential nobody is asked who you are; a server that will not say (401)
    /// leaves every row not yours, and the picker still runs.
    #[tokio::test]
    async fn who_you_are_is_unknown_without_a_login_or_on_a_401() {
        use crate::cmd::support::testing as t;
        use gitea_core::http::transport::Canned;
        let fake = Arc::new(t::on(
            t::transport(),
            "GET",
            "/api/v1/user",
            Canned::json(401, r#"{"message":"token is required"}"#),
        ));
        let api = t::api(Arc::clone(&fake));
        assert_eq!(me_or_none(&api, true).await.unwrap(), None);
        assert_eq!(t::calls(&fake, "GET", "/api/v1/user").len(), 1);
        assert_eq!(me_or_none(&api, false).await.unwrap(), None);
        assert_eq!(t::calls(&fake, "GET", "/api/v1/user").len(), 1, "no login, no request");
        let broken =
            Arc::new(t::on(t::transport(), "GET", "/api/v1/user", Canned::json(500, "{}")));
        assert!(me_or_none(&t::api(broken), true).await.is_err(), "a server error still fails");
    }

    #[test]
    fn fork_is_not_offered_for_your_own_repository() {
        let mut repo = row_repo("me/core");
        repo.owner = Some(gitea_model::User { login: "Me".into(), ..Default::default() });
        assert!(owned_by(&repo, "me"));
        let row = Row { repo: &repo, mine: owned_by(&repo, "me") };
        assert!(!lines(&row.actions()).iter().any(|l| l.starts_with("Fork")));
    }

    #[test]
    fn table_snapshots_for_a_terminal_and_a_pipe() {
        let repos = vec![repo("alpha", false, false, false), repo("beta", true, true, false)];
        let mut report = String::from("== tty\n");
        report.push_str(&table(&repos, &Term::tty(80)));
        report.push_str("== piped\n");
        report.push_str(&table(&repos, &Term::piped()));
        insta::assert_snapshot!(report);
    }
}
