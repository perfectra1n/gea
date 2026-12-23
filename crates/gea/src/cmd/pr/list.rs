//! `gea pr list` — the table people will look at most.
//!
//! Two filters are done here rather than by the server, and both for the same reason: the endpoint
//! does not have them.
//!
//! * **`-s merged`.** Gitea's `state` is `open`/`closed`/`all` and nothing else; a merged pull
//!   request is a *closed* one with `merged: true`. So `merged` asks the server for `closed` and
//!   keeps the merged ones, and `closed` asks for `closed` and keeps the rest. Passing `merged`
//!   through to the API would return an empty list with no error.
//! * **`-a/--assignee` and `-S/--search`.** `GET /repos/{owner}/{repo}/pulls` has neither. The
//!   issue endpoint does, but it answers with `Issue` objects rather than `PullRequest` ones, which
//!   would change every `--json` field name for one filter — see `docs/output.md` on never
//!   inventing field names.
//! * **`-d/--draft` and `--no-assignee`.** Neither is a parameter of that route either. They are
//!   kept here under the same scan bound as `-a` and `-S`.
//!
//! `-m/--milestone` and `--sort` are the server's own `milestone` and `sort` parameters. A
//! milestone is a title, and only `pr` also takes its id (as `pr edit -m` always has): `id:N`, or
//! digits no milestone has as its title.

use clap::Args as ClapArgs;
use futures::{StreamExt, TryStreamExt};
use gitea_client::Api;
use gitea_core::Result;
use gitea_core::types::RepoSlug;
use gitea_core::types::ids::LabelId;
use gitea_model::PullRequest;

use super::common;
use crate::args::{PrSort, PrState, PrStateFilter, UserArg, open_enum};
use crate::cmd::support::resolve::{IdFallback, same_name_ci};
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;
use crate::output::Term;
use crate::output::table::Table;
use crate::runtime::Runtime;

/// How many rows to look at per row kept, at most, when a client-side filter is in play.
///
/// Without a bound, `-a nobody -L 30` on a busy repository would walk every pull request ever
/// opened looking for a thirtieth match. Ten pages' worth of slack is generous for a real filter and
/// finite for an empty one.
const SCAN_FACTOR: usize = 10;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
List pull requests (open by default).

-s merged lists merged pull requests; -s closed lists closed, unmerged requests.
Piped output is tab-separated. Use -L or --limit to cap the result count.

  gea pr list
  gea pr list -s merged -L 10
  gea pr list -A @me --json number,title
  gea pr list -B main -l bug
  gea pr list -m v1.2 --draft --sort oldest")]
pub struct Args {
    /// open, closed, merged, or all
    #[arg(short = 's', long, value_name = "STATE", value_enum,
          default_value_t = PrStateFilter::Open)]
    pub state: PrStateFilter,

    /// Only pull requests targeting this branch
    #[arg(short = 'B', long, value_name = "BRANCH")]
    pub base: Option<String>,

    /// Only pull requests from this branch
    #[arg(short = 'H', long, value_name = "BRANCH")]
    pub head: Option<String>,

    /// Only pull requests assigned to this user; `@me` is you
    #[arg(short = 'a', long, value_name = "USER")]
    pub assignee: Option<UserArg>,

    /// Only pull requests opened by this user; `@me` is you
    #[arg(short = 'A', long, value_name = "USER")]
    pub author: Option<UserArg>,

    /// Only pull requests carrying this label. Repeatable
    #[arg(short = 'l', long, value_name = "NAME")]
    pub label: Vec<String>,

    /// Only pull requests whose title or body contains this text
    #[arg(short = 'S', long, value_name = "TEXT")]
    pub search: Option<String>,

    /// Only pull requests in this milestone (its title; or its id, as id:N)
    #[arg(short = 'm', long, value_name = "TITLE")]
    pub milestone: Option<String>,

    /// Only drafts
    #[arg(short = 'd', long, conflicts_with = "web")]
    pub draft: bool,

    /// Only pull requests nobody is assigned to
    #[arg(long, conflicts_with = "assignee")]
    pub no_assignee: bool,

    /// Order: oldest, recentupdate, recentclose, leastupdate, mostcomment, leastcomment or
    /// priority (default: newest first)
    #[arg(long, value_name = "ORDER", value_parser = open_enum::<PrSort>(),
          hide_possible_values = true)]
    pub sort: Option<PrSort>,

    /// Maximum number of pull requests. The long form is the global `--limit`
    #[arg(short = 'L', value_name = "N")]
    pub limit: Option<usize>,

    /// Open the pull request list in a browser
    #[arg(short = 'w', long)]
    pub web: bool,

    /// This clone's branches instead, each with its pull request and checks
    #[arg(long, conflicts_with_all = [
        "base", "head", "assignee", "author", "label", "search", "milestone", "draft",
        "no_assignee", "sort", "web",
    ])]
    pub local: bool,
}

impl Args {
    /// `--local` with `-s`, which has a default and so is not a clap conflict, or with a global
    /// it cannot honour: refused before the runtime.
    pub fn check(&self, globals: &GlobalOpts) -> Result<()> {
        if !self.local {
            return Ok(());
        }
        let refused = if self.state != PrStateFilter::Open {
            Some("-s/--state")
        } else if globals.page.is_some() {
            Some("--page")
        } else if globals.repo.is_some() {
            Some("-R/--repo (the branches are this clone's)")
        } else {
            None
        };
        match refused {
            Some(flag) => Err(support::usage(format!("--local does not take {flag}"))),
            None => Ok(()),
        }
    }
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, args: &Args, emit: &mut Emit) -> Result<()> {
    if args.local && !matches!(rt.git().git_dir(), Ok(Some(_))) {
        return Err(support::usage(
            "--local lists this clone's branches, and this is not a git checkout; run it inside \
             one, or drop --local",
        ));
    }
    let api = support::api(rt);
    let ctx = rt.repo(globals)?;
    if args.local {
        local_needs_the_checkout(rt, ctx).await?;
    }
    let slug = ctx.slug.clone();

    if args.web {
        // The web UI has no `merged` tab either; `closed` is where merged ones live.
        let mut query = vec![("state", args.state.server_state().as_query().to_owned())];
        if let Some(title) = &args.milestone {
            let id = support::resolve::milestone_id(&api, &slug, title, IdFallback::Accept).await?;
            query.push(("milestone", id.get().to_string()));
        }
        // The page reads `sort` with the API's values, and `assignee=(none)`; it has no draft
        // filter, which is why `--draft` conflicts with `--web`.
        if let Some(sort) = &args.sort {
            query.push(("sort", sort.as_str().to_owned()));
        }
        // `(none)` is "no assignee" to Gitea 28's page (`applyAssigneeCondition`, and the link
        // its own filter menu makes). Older releases read the parameter as a number, with `-1`
        // for none; on one of those the page opens unfiltered by assignee.
        if args.no_assignee {
            query.push(("assignee", "(none)".to_owned()));
        }
        let url = support::WebUrl::root(rt).repo(&slug)?.segment("pulls")?.query(&query);
        return support::Interact::of(rt).open(&url);
    }

    if args.local {
        // Every branch is here already: all of them, unless `-L` (or `--limit`) says otherwise,
        // at least 1, as every list reads it.
        let limit = args.limit.or(globals.limit).map(|n| n.max(1));
        return local(rt, &api, &slug, limit, emit).await;
    }
    let window = support::Window::new(args.limit, globals);
    let prs = fetch(&api, &slug, args, window).await?;

    if emit.machine() {
        return emit.json(&prs);
    }
    if prs.is_empty() {
        let otherwise = format!("no {} pull requests matched", args.state);
        support::note(rt.term(), &window.empty_note(None, otherwise));
    }
    let drawn = *emit.term();
    emit.text(&table(&prs, &drawn))
}

/// `--local` matches this clone's branches against the repository's pull requests, so the
/// repository must be one this is a checkout of ([`support::resolve::checkout_is_of`]): one
/// named by `$GEA_REPO` (or an alias of it) can be any repository, whose pull requests these
/// branches say nothing about, unless it is this checkout's. `-R` is refused before the
/// runtime, by [`Args::check`].
async fn local_needs_the_checkout(
    rt: &Runtime,
    ctx: &gitea_core::context::RepoContext,
) -> Result<()> {
    if support::resolve::checkout_is_of(rt, ctx).await? {
        return Ok(());
    }
    Err(support::usage(format!(
        "--local lists this clone's branches, but the repository came from {}, not this \
         checkout; unset it, or drop --local",
        ctx.source
    )))
}

/// `--local`: this clone's branches and their pull requests.
async fn local(
    rt: &Runtime,
    api: &Api,
    slug: &RepoSlug,
    limit: Option<usize>,
    emit: &mut Emit,
) -> Result<()> {
    let super::local::Listed { rows, notes, total } =
        super::local::rows(super::common::Clone::of(rt), api, slug, limit).await?;
    for note in &notes {
        support::note(rt.term(), note);
    }
    if emit.machine() {
        return emit.json(&rows);
    }
    if total == 0 {
        support::note(rt.term(), "this clone has no local branches");
    }
    emit.text(&super::local::table(&rows, rt.term()))?;
    // Only a limit leaves branches out, and then it says how many.
    if let Some(banner) =
        support::page::truncation_banner(rows.len(), Some(total), "local branches")
    {
        support::note(rt.term(), &banner);
    }
    Ok(())
}

async fn fetch(
    api: &Api,
    slug: &RepoSlug,
    args: &Args,
    window: support::Window,
) -> Result<Vec<PullRequest>> {
    let mut query = gitea_client::query::RepoListPullRequestsQuery::default()
        .with_state(args.state.server_state().as_query());
    if let Some(base) = &args.base {
        query = query.with_base_branch(base);
    }
    if let Some(sort) = &args.sort {
        query = query.with_sort(sort.as_str());
    }
    // There is no `head` filter on Gitea's list route; `--head` is applied in `keep`.
    // `--author @me --assignee @me` used to be two identical `GET /user` requests one after the
    // other, with the label lookup in between; all three depend on nothing but the command line,
    // so they run at the same time. `join!` with a fixed unwrap order rather than `try_join!`, so
    // a command with two bad names reports the same one it always did.
    let resolve_author = async {
        match &args.author {
            Some(a) => a.resolve(api).await.map(Some),
            None => Ok(None),
        }
    };
    let resolve_labels = async {
        if args.label.is_empty() {
            return Ok(None);
        }
        support::resolve::label_ids(api, slug, &args.label).await.map(Some)
    };
    let resolve_assignee = async {
        match &args.assignee {
            Some(a) => a.resolve(api).await.map(Some),
            None => Ok(None),
        }
    };
    let resolve_milestone = async {
        match &args.milestone {
            Some(title) => {
                support::resolve::milestone_id(api, slug, title, IdFallback::Accept).await.map(Some)
            }
            None => Ok(None),
        }
    };
    let resolved =
        futures::join!(resolve_author, resolve_labels, resolve_assignee, resolve_milestone);
    let author = resolved.0?;
    let labels = resolved.1?;
    let assignee = resolved.2?;
    if let Some(id) = resolved.3? {
        query = query.with_milestone(id.get());
    }

    // Applied in the order the serial version applied them, so the query string is unchanged.
    if let Some(poster) = &author {
        query = query.with_poster(poster);
    }
    if let Some(ids) = labels {
        query = query.with_labels(ids.into_iter().map(LabelId::get).collect());
    }
    let client_side = assignee.is_some()
        || args.no_assignee
        || args.draft
        || args.head.is_some()
        || args.search.is_some()
        || args.state.filters_locally();
    // The window counts *matching* pull requests, so the scan has to reach past the ones it
    // skips as well as the ones it shows.
    let reach = window.reach();
    let scan = if client_side { reach.saturating_mul(SCAN_FACTOR) } else { reach };

    let assignee = assignee.as_deref();
    let matching = api
        .repo()
        .list_pull_requests(&slug.owner, &slug.name, &query)
        .take(scan)
        .try_filter(|pr| std::future::ready(keep(pr, args, assignee)));
    window.drain(matching).await
}

/// The client-side half of the filter.
pub(crate) fn keep(pr: &PullRequest, args: &Args, assignee: Option<&str>) -> bool {
    if !args.state.admits(PrState::from(pr)) {
        return false;
    }
    if let Some(who) = assignee {
        let assigned = pr.assignees.iter().any(|u| same_name_ci(&u.login, who))
            || pr.assignee.as_ref().is_some_and(|u| same_name_ci(&u.login, who));
        if !assigned {
            return false;
        }
    }
    if args.no_assignee && (pr.assignee.is_some() || !pr.assignees.is_empty()) {
        return false;
    }
    if args.draft && !(pr.draft || common::is_wip(&pr.title)) {
        return false;
    }
    if let Some(head) = &args.head
        && !support::resolve::head_matches(pr, head)
    {
        return false;
    }
    if let Some(text) = &args.search {
        let needle = text.to_lowercase();
        if !pr.title.to_lowercase().contains(&needle) && !pr.body.to_lowercase().contains(&needle) {
            return false;
        }
    }
    true
}

pub(crate) fn table(prs: &[PullRequest], term: &Term) -> String {
    let mut t = Table::new(term);
    t.headers(["NUMBER", "TITLE", "BRANCH", "STATE", "UPDATED"]);
    for pr in prs {
        t.row(common::row(pr, term));
    }
    t.render_to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: `GEA_REPO=other/repo gea pr list --local` matching this clone's
    /// branches against another repository's pull requests. A repository the variable names that
    /// this is no checkout of is refused, exit 2, naming the variable under whichever of its
    /// names was set.
    #[test]
    fn local_refuses_another_repository_the_environment_names() {
        for var in ["GEA_REPO", "GITEA_CLI_REPO"] {
            crate::env::testing::set(&[(var, "other/repo")]);
            let result = crate::cmd::support::testing::run_argv(
                &["pr", "list", "--local"],
                std::sync::Arc::new(crate::cmd::support::testing::transport()),
                crate::cmd::support::testing::checkout,
            );
            crate::env::testing::clear();
            let e = result.expect_err("another repository's");
            assert_eq!(e.exit_code(), 2, "{var}: {e}");
            assert!(e.to_string().contains(var), "{var}: {e}");
        }
    }

    /// Bug this prevents: `pr list --web --sort oldest --no-assignee` opening the default page
    /// as if it were the answer. Gitea's pull request page reads `sort` and `assignee=(none)`,
    /// so both are carried; it has no draft filter, so `--draft` with `--web` is refused.
    #[test]
    fn web_carries_the_sort_and_no_assignee_and_refuses_draft() {
        use crate::cmd::support::testing;
        let fake = std::sync::Arc::new(testing::transport());
        let (result, out) = testing::run_captured(
            &["pr", "list", "-w", "--sort", "oldest", "--no-assignee", "-R", "o/r"],
            fake.clone(),
            testing::checkout,
        );
        result.unwrap();
        assert_eq!(
            out,
            "https://forge.test/o/r/pulls?state=open&sort=oldest&assignee=%28none%29\n"
        );
        assert_eq!(fake.call_count(), 0);
        use clap::CommandFactory;
        let e = crate::cli::Cli::command()
            .try_get_matches_from(["gea", "pr", "list", "-w", "-d"])
            .expect_err("--draft cannot be carried");
        assert_eq!(e.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    /// Bug this prevents: `--sort`'s help naming `recentupdate` the default, when Gitea's pull
    /// request list, given no sort, orders newest first by creation (`applySorts`' default).
    #[test]
    fn the_sort_help_names_the_real_default() {
        use clap::CommandFactory;
        let root = crate::cli::Cli::command();
        let list = root.find_subcommand("pr").and_then(|pr| pr.find_subcommand("list")).unwrap();
        let sort = list.get_arguments().find(|a| a.get_id() == "sort").unwrap();
        let help = sort.get_help().map(ToString::to_string).unwrap_or_default();
        assert!(!help.contains("recentupdate (default)"), "{help}");
        assert!(help.contains("newest first"), "{help}");
    }

    use gitea_core::types::ids::IssueIndex;
    use gitea_model::{PrBranchInfo, StateType, User};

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

    fn pr(number: i64, state: &str, merged: bool) -> PullRequest {
        PullRequest {
            number: IssueIndex::new(number),
            title: format!("change {number}"),
            state: StateType::from(state),
            merged,
            head: Some(PrBranchInfo { label: "feature".to_owned(), ..PrBranchInfo::default() }),
            ..PullRequest::default()
        }
    }

    /// Bug this prevents: passing `-s merged` to the API, which answers with an empty list and no
    /// error — so the command reports "no pull requests matched" for a repository full of them.
    #[test]
    fn merged_is_translated_for_the_server_and_filtered_here() {
        let merged = pr(1, "closed", true);
        let abandoned = pr(2, "closed", false);
        assert!(keep(&merged, &args(&["gea", "-s", "merged"]), None));
        assert!(!keep(&abandoned, &args(&["gea", "-s", "merged"]), None));
        // ...and `closed` is the complement, so the two answers are disjoint.
        assert!(!keep(&merged, &args(&["gea", "-s", "closed"]), None));
        assert!(keep(&abandoned, &args(&["gea", "-s", "closed"]), None));
        // `all` keeps both.
        assert!(keep(&merged, &args(&["gea", "-s", "all"]), None));
        assert!(keep(&abandoned, &args(&["gea", "-s", "all"]), None));
    }

    #[test]
    fn the_assignee_filter_looks_at_both_shapes_the_api_sends() {
        let mut one = pr(1, "open", false);
        one.assignee = Some(User { login: "alice".to_owned(), ..User::default() });
        let mut many = pr(2, "open", false);
        many.assignees = vec![User { login: "Bob".to_owned(), ..User::default() }];

        assert!(keep(&one, &args(&["gea"]), Some("alice")));
        // Logins are compared case-insensitively, as Gitea treats them.
        assert!(keep(&many, &args(&["gea"]), Some("bob")));
        assert!(!keep(&one, &args(&["gea"]), Some("bob")));
    }

    #[test]
    fn the_search_filter_covers_the_title_and_the_body() {
        let mut p = pr(1, "open", false);
        p.body = "fixes the PARSER".to_owned();
        assert!(keep(&p, &args(&["gea", "-S", "parser"]), None));
        assert!(keep(&p, &args(&["gea", "-S", "change 1"]), None));
        assert!(!keep(&p, &args(&["gea", "-S", "unrelated"]), None));
    }

    #[test]
    fn table_snapshots_for_a_terminal_and_a_pipe() {
        let prs = vec![pr(3, "open", false), pr(1, "closed", true)];
        let mut report = String::from("== tty\n");
        report.push_str(&table(&prs, &Term::tty(80)));
        report.push_str("== piped\n");
        report.push_str(&table(&prs, &Term::piped()));
        insta::assert_snapshot!(report);
    }

    /// A repository of 60 pull requests where the even-numbered ones carry `wip` in the title.
    fn sixty_prs() -> std::sync::Arc<gitea_core::http::FakeTransport> {
        use crate::cmd::support::testing;
        let fake = testing::on_fn(testing::transport(), "GET", "/api/v1/repos/o/r/pulls", |call| {
            let page: i64 = call.query_param("page").and_then(|p| p.parse().ok()).unwrap_or(1);
            let prs: Vec<String> = (page * 50 - 49..=page * 50)
                .filter(|n| *n <= 60)
                .map(|n| {
                    let wip = if n % 2 == 0 { "wip " } else { "" };
                    format!(r#"{{"number":{n},"title":"{wip}change {n}","state":"open"}}"#)
                })
                .collect();
            gitea_core::http::transport::Canned::json(200, format!("[{}]", prs.join(",")))
        });
        std::sync::Arc::new(fake)
    }

    async fn numbers(words: &[&str], globals: GlobalOpts) -> Vec<i64> {
        let fake = sixty_prs();
        let api = crate::cmd::support::testing::api(fake);
        let args = args(words);
        let window = support::Window::new(args.limit, &globals);
        let prs = fetch(&api, &RepoSlug::new("o", "r"), &args, window).await.unwrap();
        prs.iter().map(|p| p.number.get()).collect()
    }

    /// `--page` counts the rows that match, so page 1 is what the list shows without `--page`
    /// and page 2 carries on from it, whatever the client-side filter skipped on the way.
    #[tokio::test]
    async fn page_two_is_the_next_slice_of_matching_pull_requests() {
        let page = |n: &str| GlobalOpts { page: n.parse().ok(), ..GlobalOpts::default() };
        assert_eq!(numbers(&["x", "-L", "5"], page("2")).await, [6, 7, 8, 9, 10]);
        assert_eq!(
            numbers(&["x", "-L", "5", "--search", "wip"], page("2")).await,
            [12, 14, 16, 18, 20],
            "the second five matches, not the matches among rows 6 to 10"
        );
        assert_eq!(
            numbers(&["x", "-L", "5", "--search", "wip"], GlobalOpts::default()).await,
            [2, 4, 6, 8, 10]
        );
        assert!(numbers(&["x", "-L", "5", "--search", "wip"], page("7")).await.is_empty());
    }

    /// Bug this prevents: `pr list --paginate` stopping at 30.
    #[tokio::test]
    async fn paginate_lists_every_pull_request() {
        let all = GlobalOpts { paginate: true, ..GlobalOpts::default() };
        assert_eq!(numbers(&["x"], all).await.len(), 60);
    }

    /// The pulls route, answering one page of `body`, plus a milestone list.
    fn serving(body: &str) -> std::sync::Arc<gitea_core::http::FakeTransport> {
        use crate::cmd::support::testing;
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls",
            testing::one_page(body),
        );
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/milestones",
            testing::one_page(r#"[{"id":41,"title":"v1.2"},{"id":42,"title":"v2"}]"#),
        );
        std::sync::Arc::new(fake)
    }

    async fn listed_with(
        fake: &std::sync::Arc<gitea_core::http::FakeTransport>,
        words: &[&str],
    ) -> (Vec<i64>, gitea_core::http::transport::RecordedCall) {
        use crate::cmd::support::testing;
        let api = testing::api(fake.clone());
        let args = args(words);
        let window = support::Window::new(args.limit, &GlobalOpts::default());
        let prs = fetch(&api, &RepoSlug::new("o", "r"), &args, window).await.unwrap();
        let call = testing::calls(fake, "GET", "/api/v1/repos/o/r/pulls")
            .into_iter()
            .next()
            .expect("the pulls route was asked");
        (prs.iter().map(|p| p.number.get()).collect(), call)
    }

    #[tokio::test]
    async fn milestone_title_becomes_the_milestone_id_query() {
        let fake = serving("[]");
        let (_, call) = listed_with(&fake, &["x", "-m", "v2"]).await;
        assert_eq!(call.query_param("milestone"), Some("42"));
    }

    /// `pr` is the one group that also takes a milestone's id: `id:N` always, and bare digits
    /// that no milestone has as its title.
    #[tokio::test]
    async fn numeric_milestone_is_accepted_on_pr_only() {
        use crate::cmd::support::testing;
        let fake = serving("[]");
        let (_, call) = listed_with(&fake, &["x", "--milestone", "7"]).await;
        assert_eq!(call.query_param("milestone"), Some("7"));
        let fake = serving("[]");
        let (_, call) = listed_with(&fake, &["x", "--milestone", "id:41"]).await;
        assert_eq!(call.query_param("milestone"), Some("41"));
        assert!(
            testing::calls(&fake, "GET", "/api/v1/repos/o/r/milestones").is_empty(),
            "id:N is not looked up"
        );
    }

    /// Bug this prevents: `-m 2025` read as the id 2025 when a milestone is titled `2025` (id
    /// 3), filtering on a milestone nobody meant. Digits are a title first, an id only when no
    /// title has them.
    #[tokio::test]
    async fn digits_that_are_a_title_name_that_milestone() {
        use crate::cmd::support::testing;
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls",
            testing::one_page("[]"),
        );
        let fake = std::sync::Arc::new(testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/milestones",
            testing::one_page(r#"[{"id":3,"title":"2025"}]"#),
        ));
        let (_, call) = listed_with(&fake, &["x", "-m", "2025"]).await;
        assert_eq!(call.query_param("milestone"), Some("3"));
    }

    #[tokio::test]
    async fn sort_reaches_the_server() {
        let fake = serving("[]");
        let (_, call) = listed_with(&fake, &["x", "--sort", "oldest"]).await;
        assert_eq!(call.query_param("sort"), Some("oldest"));
        let fake = serving("[]");
        let (_, call) = listed_with(&fake, &["x"]).await;
        assert_eq!(call.query_param("sort"), None, "no flag, no parameter");
    }

    #[tokio::test]
    async fn draft_and_no_assignee_filter_client_side_within_the_scan_bound() {
        let body = r#"[
            {"number":1,"title":"WIP: one","state":"open","draft":true},
            {"number":2,"title":"two","state":"open"},
            {"number":3,"title":"three","state":"open","assignees":[{"login":"bob"}]},
            {"number":4,"title":"WIP: four","state":"open","draft":true,"assignee":{"login":"al"}}
        ]"#;
        let fake = serving(body);
        let (got, _) = listed_with(&fake, &["x", "-d"]).await;
        assert_eq!(got, [1, 4]);
        let (got, _) = listed_with(&serving(body), &["x", "--no-assignee"]).await;
        assert_eq!(got, [1, 2]);
        let (got, _) = listed_with(&serving(body), &["x", "--no-assignee", "--draft"]).await;
        assert_eq!(got, [1]);

        // Sixty pull requests and no draft among them: `-L 1` scans ten rows, one page, and
        // stops, rather than walking every page looking for a draft that is not there.
        let fake = sixty_prs();
        let api = crate::cmd::support::testing::api(fake.clone());
        let args = args(&["x", "-L", "1", "--draft"]);
        let window = support::Window::new(args.limit, &GlobalOpts::default());
        let none = fetch(&api, &RepoSlug::new("o", "r"), &args, window).await.unwrap();
        assert!(none.is_empty());
        let pages = crate::cmd::support::testing::page_requests(&fake, "/api/v1/repos/o/r/pulls");
        assert_eq!(pages.len(), 1, "{pages:?}");
    }

    #[test]
    fn no_assignee_conflicts_with_assignee() {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        let err = <Harness as clap::Parser>::try_parse_from(["x", "--no-assignee", "-a", "bob"])
            .err()
            .expect("refused");
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn the_default_state_is_open() {
        assert_eq!(args(&["gea"]).state, PrStateFilter::Open);
    }
}
