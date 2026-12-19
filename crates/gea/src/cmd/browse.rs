//! `gea browse` — open the repository, or a thing in it, in a browser.
//!
//! Modelled on `gh browse`, and a real improvement on `tea open`, which takes no target flags at
//! all: it can open the repository and nothing else. Every flag here saves a round trip through
//! the web UI's navigation.
//!
//! Three decisions worth recording:
//!
//! * **`-n/--no-browser` prints the URL and opens nothing.** That is what makes the command
//!   usable over SSH, in a container, and in a script (`xdg-open $(gea browse -n)`), and it is
//!   the only mode a test can assert, so it is also how the URL builder is tested.
//! * **The URL is built from the client's web base**, not from a `html_url` we fetched. Every
//!   target below is a documented Gitea web route, so building them locally means `gea browse`
//!   makes **zero API requests** in the common case — instant, and it works while the API is
//!   down. The one exception is a file path with no branch given and no checkout to infer one
//!   from, which needs the repository's default branch.
//! * **A number opens `/issues/{n}`.** Gitea redirects that to `/pulls/{n}` when the index
//!   belongs to a pull request, so one flag-free form covers both — and it matches the fact that
//!   issues and pull requests share one numbering sequence.

use std::str::FromStr;

use clap::Args as ClapArgs;
use gitea_core::error::Result;
use gitea_core::http::encode;
use gitea_core::types::ids::IssueIndex;
use gitea_core::types::{AbbrevSha, RepoSlug};

use crate::args::Refusal;
use crate::cmd::support::{self, Emit, FieldTable, Prepared, WebUrl};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Open the repository, or a page or file in it, in a browser.

A target is an issue or pull request number (`42`), a commit id (`abc1234`), or
a file path (`src/main.rs`, `src/main.rs:120` for a line). A file whose name
looks like a commit id is reached as `./abc1234`. A flag opens one of the
repository's pages instead. -n prints the address and opens nothing.

  gea browse
  gea browse 42
  gea browse src/main.rs:120 -b release
  gea browse 3f2a9c1
  gea browse --commits -b main
  gea browse --labels -n")]
pub struct Args {
    /// An issue or pull request number (`42`), a commit id (`abc1234`), or a file path
    /// (`src/main.rs`, `src/main.rs:120`)
    #[arg(value_name = "NUMBER | SHA | PATH")]
    pub target: Option<Target>,

    #[command(flatten)]
    pub sections: Sections,

    /// Print the URL instead of opening it
    #[arg(short = 'n', long = "no-browser")]
    pub no_browser: bool,
    /// Browse a branch other than the current one
    #[arg(short = 'b', long, value_name = "BRANCH", conflicts_with = "commit")]
    pub branch: Option<String>,
    /// Browse one commit
    #[arg(short = 'c', long, value_name = "SHA")]
    pub commit: Option<String>,
}

/// Which page of the repository a target flag names. One enum, so the URL builder is a match and
/// a new page is one variant plus one route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Section {
    Settings,
    Wiki,
    Releases,
    Actions,
    Issues,
    Pulls,
    Commits,
    Branches,
    Activity,
    Labels,
    Milestones,
    Projects,
}

impl Section {
    /// The route under the repository, as Gitea's web router names it. Each one is asserted to
    /// answer `200` on a live instance (`live_local.rs`), so a wrong route fails a test.
    fn route(self) -> &'static str {
        match self {
            Self::Settings => "settings",
            Self::Wiki => "wiki",
            Self::Releases => "releases",
            Self::Actions => "actions",
            Self::Issues => "issues",
            Self::Pulls => "pulls",
            // Ref-relative: `commits/branch/{b}` or `commits/commit/{sha}`, see `build_url`.
            Self::Commits => "commits",
            Self::Branches => "branches",
            Self::Activity => "activity",
            Self::Labels => "labels",
            Self::Milestones => "milestones",
            Self::Projects => "projects",
        }
    }

    /// Whether the page is about one branch or commit, so a ref has to be resolved for it.
    fn needs_ref(self) -> bool {
        match self {
            Self::Commits => true,
            Self::Settings
            | Self::Wiki
            | Self::Releases
            | Self::Actions
            | Self::Issues
            | Self::Pulls
            | Self::Branches
            | Self::Activity
            | Self::Labels
            | Self::Milestones
            | Self::Projects => false,
        }
    }
}

/// The page flags: at most one, and never with a positional target.
#[derive(Debug, Default, ClapArgs)]
#[group(id = "where", multiple = false)]
pub struct Sections {
    /// Open the repository's settings
    #[arg(long)]
    pub settings: bool,
    /// Open the wiki
    #[arg(long)]
    pub wiki: bool,
    /// Open the releases
    #[arg(long)]
    pub releases: bool,
    /// Open the Actions runs
    #[arg(long)]
    pub actions: bool,
    /// Open the issues
    #[arg(long)]
    pub issues: bool,
    /// Open the pull requests
    #[arg(long)]
    pub pulls: bool,
    /// Open the commit history of the branch (-b, the current one, or the default), or of -c
    #[arg(long)]
    pub commits: bool,
    /// Open the branches
    #[arg(long)]
    pub branches: bool,
    /// Open the activity summary
    #[arg(long)]
    pub activity: bool,
    /// Open the labels
    #[arg(long)]
    pub labels: bool,
    /// Open the milestones
    #[arg(long)]
    pub milestones: bool,
    /// Open the project boards
    #[arg(long)]
    pub projects: bool,
}

impl Sections {
    /// The page asked for, if any. The group admits at most one flag.
    pub(crate) fn section(&self) -> Option<Section> {
        [
            (self.settings, Section::Settings),
            (self.wiki, Section::Wiki),
            (self.releases, Section::Releases),
            (self.actions, Section::Actions),
            (self.issues, Section::Issues),
            (self.pulls, Section::Pulls),
            (self.commits, Section::Commits),
            (self.branches, Section::Branches),
            (self.activity, Section::Activity),
            (self.labels, Section::Labels),
            (self.milestones, Section::Milestones),
            (self.projects, Section::Projects),
        ]
        .into_iter()
        .find_map(|(on, section)| on.then_some(section))
    }
}

/// A positional target, typed once rather than re-sniffed wherever it is used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// An issue or pull request: they share one numbering sequence.
    Number(IssueIndex),
    /// A commit id: hex with at least one letter, and no `/`, `.` or `:` a path would have.
    Commit(AbbrevSha),
    /// A file, and maybe a line in it (`src/main.rs:120`).
    Path { path: String, line: Option<u32> },
}

impl FromStr for Target {
    type Err = Refusal;

    fn from_str(s: &str) -> std::result::Result<Self, Refusal> {
        if s.is_empty() {
            return Err(Refusal::new(
                "an empty target names nothing; pass a number, a commit id or a path, or none",
            ));
        }
        if s.bytes().all(|b| b.is_ascii_digit()) {
            return s
                .parse()
                .map(Self::Number)
                .map_err(|_| Refusal::new(format!("{s} is too large to be an issue number")));
        }
        if AbbrevSha::looks_like(s)
            && let Ok(sha) = s.parse()
        {
            return Ok(Self::Commit(sha));
        }
        let (path, line) = split_line(s);
        Ok(Self::Path { path: path.to_owned(), line })
    }
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    // `--json` has nothing to select here, and saying so beats printing a URL the user then
    // cannot filter.
    let Prepared::Ready(emit) =
        Emit::prepare(globals, FieldTable::Prose("`browse` opens a page or prints its address"))?
    else {
        return Ok(());
    };
    if args.target.is_some() && args.sections.section().is_some() {
        return Err(support::usage(
            "a target and a page flag are two different destinations; pass one or the other",
        ));
    }

    support::in_runtime(globals, emit, async |rt, emit| {
        let slug = rt.repo(globals)?.slug.clone();
        let root = WebUrl::root(rt).repo(&slug);
        let url = build_url(root, args, &resolve_ref(rt, args, &slug).await?);
        if args.no_browser {
            // On stdout, with a newline: this is the command's *result*, meant for `$(…)`.
            return emit.line(url.as_str());
        }
        support::Interact::of(rt).open(&url)
    })
}

/// Which branch or commit a file path, or the commit history, is relative to.
///
/// Order: `--commit`, `--branch`, the branch currently checked out, the repository's default
/// branch. Only the last of these costs a request, and it is reached only when someone browses a
/// file from outside a checkout — otherwise the command stays offline.
async fn resolve_ref(rt: &Runtime, args: &Args, slug: &RepoSlug) -> Result<Ref> {
    if let Some(sha) = &args.commit {
        return Ok(Ref::Commit(sha.clone()));
    }
    if let Some(b) = &args.branch {
        return Ok(Ref::Branch(b.clone()));
    }
    // Only a file path and the history are ref-relative; every other target is a
    // repository-level page, and shelling out to `git` for one would be pure cost.
    if !needs_ref(args) {
        return Ok(Ref::None);
    }
    let branch =
        support::resolve::current_or_default_branch(rt.git(), &support::api(rt), slug).await?;
    Ok(Ref::Branch(branch))
}

/// Whether the destination is relative to a branch or commit the flags did not name.
fn needs_ref(args: &Args) -> bool {
    match (&args.target, args.sections.section()) {
        (Some(Target::Path { .. }), _) => true,
        (Some(Target::Number(_) | Target::Commit(_)), _) => false,
        (None, Some(section)) => section.needs_ref(),
        (None, None) => false,
    }
}

/// What a file path is anchored to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Ref {
    Branch(String),
    Commit(String),
    None,
}

/// Build the URL. Pure, so every route below is covered by a test rather than by clicking.
pub(crate) fn build_url(root: WebUrl, args: &Args, at: &Ref) -> WebUrl {
    if let Some(section) = args.sections.section() {
        let page = root.segment(section.route());
        if !section.needs_ref() {
            return page;
        }
        return match at {
            Ref::Branch(b) => page.path("branch").segment(b),
            Ref::Commit(sha) => page.path("commit").segment(sha),
            // Unreachable from `run`, which resolves a ref for a ref-relative page; a direct
            // caller gets the branchless route rather than a panic.
            Ref::None => page,
        };
    }

    match &args.target {
        // Issues and pull requests share one numbering sequence, and Gitea redirects
        // `/issues/{n}` to the pull request when that is what `n` is.
        Some(Target::Number(n)) => root.segment("issues").segment(&n.to_string()),
        Some(Target::Commit(sha)) => root.segment("commit").segment(sha.as_str()),
        Some(Target::Path { path, line }) => {
            let tree = match at {
                Ref::Commit(sha) => root.path("src/commit").segment(sha),
                Ref::Branch(b) => root.path("src/branch").segment(b),
                // Unreachable from `run`, which always resolves a ref for a path; a direct
                // caller gets the branchless route rather than a panic.
                Ref::None => root.segment("src"),
            };
            let page = tree.path(&encode::path_like(path));
            match line {
                Some(l) => page.fragment(&format!("L{l}")),
                None => page,
            }
        }
        None => match at {
            Ref::Commit(sha) => root.segment("commit").segment(sha),
            Ref::Branch(b) => root.path("src/branch").segment(b),
            Ref::None => root,
        },
    }
}

/// Split `src/main.rs:120` into its path and line number.
///
/// A colon that is not followed by digits is left in the path: Windows-style `C:` cannot appear
/// in a repository path, but a file legitimately can be called `notes:draft.md`.
fn split_line(target: &str) -> (&str, Option<u32>) {
    match target.rsplit_once(':') {
        Some((path, line))
            if !line.is_empty() && line.bytes().all(|b| b.is_ascii_digit()) && !path.is_empty() =>
        {
            match line.parse() {
                Ok(n) => (path, Some(n)),
                Err(_) => (target, None),
            }
        }
        _ => (target, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: &str = "https://git.example.org/perf3ct/gea";

    fn args(target: Option<&str>) -> Args {
        Args {
            target: target.map(|t| t.parse().unwrap()),
            sections: Sections::default(),
            no_browser: true,
            branch: None,
            commit: None,
        }
    }

    fn url(a: &Args, at: &Ref) -> String {
        build_url(WebUrl::from_server(ROOT), a, at).to_string()
    }

    /// Every documented target, in one table. Bug this prevents: a flag that parses and then
    /// opens the repository root, which looks like it worked.
    #[test]
    fn every_target_flag_has_its_own_route() {
        /// One `--flag` setter, so the table below is readable at a glance.
        type SetFlag = fn(&mut Sections);

        assert_eq!(url(&args(None), &Ref::None), ROOT);
        let flags: [(SetFlag, &str); 12] = [
            (|s| s.settings = true, "/settings"),
            (|s| s.wiki = true, "/wiki"),
            (|s| s.releases = true, "/releases"),
            (|s| s.actions = true, "/actions"),
            (|s| s.issues = true, "/issues"),
            (|s| s.pulls = true, "/pulls"),
            (|s| s.commits = true, "/commits/branch/main"),
            (|s| s.branches = true, "/branches"),
            (|s| s.activity = true, "/activity"),
            (|s| s.labels = true, "/labels"),
            (|s| s.milestones = true, "/milestones"),
            (|s| s.projects = true, "/projects"),
        ];
        for (set, suffix) in flags {
            let mut one = args(None);
            set(&mut one.sections);
            assert_eq!(url(&one, &Ref::Branch("main".into())), format!("{ROOT}{suffix}"));
        }
    }

    #[test]
    fn commits_follow_the_branch_flag() {
        let mut a = args(None);
        a.sections.commits = true;
        assert!(needs_ref(&a), "the history is a branch's or a commit's");
        assert_eq!(
            url(&a, &Ref::Branch("feat/x".into())),
            format!("{ROOT}/commits/branch/feat%2Fx")
        );
        assert_eq!(
            url(&a, &Ref::Commit("abc1234".into())),
            format!("{ROOT}/commits/commit/abc1234")
        );
    }

    /// A bare number is an issue *or* a pull request: Gitea redirects, and the two share one
    /// numbering sequence. Bug this prevents: guessing `/pulls/42` for a number that is an issue,
    /// which 404s.
    #[test]
    fn a_number_opens_the_shared_issue_route() {
        assert_eq!(url(&args(Some("42")), &Ref::None), format!("{ROOT}/issues/42"));
    }

    #[test]
    fn an_all_digit_target_is_still_a_number() {
        assert_eq!("1234567".parse::<Target>().unwrap(), Target::Number(IssueIndex::new(1234567)));
        assert!(!needs_ref(&args(Some("1234567"))));
    }

    #[test]
    fn a_bare_sha_opens_the_commit() {
        let a = args(Some("3F2a9c1"));
        assert!(!needs_ref(&a), "a commit needs no branch");
        assert_eq!(url(&a, &Ref::None), format!("{ROOT}/commit/3f2a9c1"));
    }

    /// A file named like a commit id is reachable, as `./abc1234`, and a name with a dot is a
    /// path however hex it looks.
    #[test]
    fn a_dotted_hex_name_is_a_path() {
        for (typed, path) in
            [("cafe.babe", "cafe.babe"), ("./abc1234", "./abc1234"), ("dead", "dead")]
        {
            assert_eq!(
                typed.parse::<Target>().unwrap(),
                Target::Path { path: path.to_owned(), line: None },
                "{typed}"
            );
        }
        assert!("".parse::<Target>().is_err());
    }

    #[test]
    fn a_path_is_anchored_to_a_branch_a_commit_and_a_line() {
        let a = args(Some("crates/gea/src/main.rs"));
        assert_eq!(
            url(&a, &Ref::Branch("main".into())),
            format!("{ROOT}/src/branch/main/crates/gea/src/main.rs")
        );
        assert_eq!(
            url(&a, &Ref::Commit("deadbeef".into())),
            format!("{ROOT}/src/commit/deadbeef/crates/gea/src/main.rs")
        );
        let a = args(Some("src/main.rs:120"));
        assert_eq!(
            url(&a, &Ref::Branch("main".into())),
            format!("{ROOT}/src/branch/main/src/main.rs#L120")
        );
    }

    /// Bug this prevents: percent-encoding a path's slashes (which turns a file URL into a 404),
    /// or *not* encoding a space or `#` in a branch or file name (which truncates the URL).
    #[test]
    fn slashes_survive_encoding_but_spaces_do_not() {
        let a = args(Some("docs/release notes.md"));
        assert_eq!(
            url(&a, &Ref::Branch("feature/new thing".into())),
            format!("{ROOT}/src/branch/feature%2Fnew%20thing/docs/release%20notes.md")
        );
    }

    #[test]
    fn a_line_suffix_is_only_a_line_when_it_is_digits() {
        assert_eq!(split_line("a/b.rs:12"), ("a/b.rs", Some(12)));
        assert_eq!(split_line("notes:draft.md"), ("notes:draft.md", None));
        assert_eq!(split_line("a/b.rs:"), ("a/b.rs:", None));
    }

    /// Bug this prevents: resolving a branch (a `git` subprocess, or an API call for the default
    /// branch) for a target that does not need one — `gea browse --releases` must be offline.
    #[test]
    fn only_a_file_path_and_the_history_need_a_ref() {
        assert!(needs_ref(&args(Some("src/main.rs"))));
        assert!(!needs_ref(&args(Some("42"))));
        assert!(!needs_ref(&args(None)));
        let mut releases = args(None);
        releases.sections.releases = true;
        assert!(!needs_ref(&releases));
    }

    /// `-n` prints a URL to stdout and opens nothing. The "opens nothing" half cannot be asserted
    /// from in-process (there is no browser to observe), so it is asserted in
    /// `tests/porcelain.rs`, which runs the binary with `BROWSER` pointed at a script that would
    /// leave a file behind.
    #[test]
    fn no_browser_is_the_default_for_these_tests() {
        assert!(args(None).no_browser);
    }
}

#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use crate::cmd::support::testing as t;

    /// What `-n` prints, and what the output flags do to it.
    #[test]
    fn the_address_in_every_output_mode() {
        let runs: [&[&str]; 9] = [
            &["browse", "-n"],
            &["browse", "-n", "42"],
            &["browse", "-n", "--releases"],
            &["browse", "-n", "--labels"],
            &["browse", "-n", "abc1234"],
            &["browse", "-n", "--commits", "-b", "main"],
            &["browse", "-n", "--json"],
            &["browse", "-n", "--json", "url"],
            &["browse", "-n", "--jq", "."],
        ];
        insta::assert_snapshot!(t::output_report(&runs, &Arc::new(t::transport()), t::checkout));
    }

    /// Bug this prevents: `-n --output FILE` printing the address on stdout and leaving the file
    /// alone, unlike every other command's result.
    #[test]
    fn the_address_honours_output() {
        let (printed, saved) =
            t::printed_and_saved(&["browse", "-n", "42"], &Arc::new(t::transport()), t::checkout);
        assert_eq!(printed, "https://forge.test/o/r/issues/42\n");
        assert_eq!(saved, printed);
    }

    /// Bug this prevents: `gea browse` in a pipe (or a script) launching a browser nobody sees
    /// and blocking until it exits, where every other `--web` prints the address instead.
    #[test]
    fn without_a_terminal_the_address_is_printed_rather_than_opened() {
        let (result, printed) =
            t::run_captured(&["browse", "42"], Arc::new(t::transport()), t::checkout);
        result.expect("nothing to open");
        assert_eq!(printed, "https://forge.test/o/r/issues/42\n");
        let (result, printed) = t::run_captured(
            &["search", "code", "fn main", "--web"],
            Arc::new(t::transport()),
            t::checkout,
        );
        result.expect("nothing to open");
        assert_eq!(printed, "https://forge.test/explore/code?q=fn%20main\n");
    }

    /// The address every `--web` prints in a pipe, pinned before their URLs were built from parts.
    #[test]
    fn every_web_flag_prints_the_address_it_would_open() {
        let fake = Arc::new(t::on(
            t::transport(),
            "GET",
            "/api/v1/user",
            gitea_core::http::transport::Canned::json(200, r#"{"login":"me"}"#),
        ));
        let runs: &[&[&str]] = &[
            &["browse", "--settings"],
            &["browse", "src/main.rs:12", "--branch", "feat/a b"],
            &["browse", "src/a b#c.rs", "--commit", "abc123"],
            &["issue", "create", "--web", "--title", "a title & more", "-b", "x#y"],
            &["issue", "create", "--web"],
            &["issue", "list", "--web", "-s", "closed"],
            &["pr", "list", "--web", "-s", "merged"],
            &["pr", "create", "--web", "-B", "main", "-H", "feat/x", "--title", "t", "-b", "b"],
            &["repo", "view", "--web"],
            &["repo", "list", "acme", "--web"],
            &["repo", "list", "--web"],
            &["search", "code", "c++ & go", "--web"],
        ];
        insta::assert_snapshot!(t::output_report(runs, &fake, t::checkout));
    }
}
