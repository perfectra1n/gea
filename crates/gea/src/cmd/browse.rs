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
//!   down. The one exception is a file path or the history with no `-b`/`-c`: whether the
//!   checked-out branch exists on the browsed repository, or else its default branch, is asked.
//! * **A number opens `/issues/{n}`.** Gitea redirects that to `/pulls/{n}` when the index
//!   belongs to a pull request, so one flag-free form covers both — and it matches the fact that
//!   issues and pull requests share one numbering sequence.

use std::str::FromStr;

use clap::Args as ClapArgs;
use gitea_core::context::{GitCtx, RepoContext};
use gitea_core::error::Result;
use gitea_core::http::encode;
use gitea_core::types::AbbrevSha;
use gitea_core::types::ids::IssueIndex;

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
    #[arg(
        short = 'b',
        long,
        value_name = "BRANCH",
        conflicts_with = "commit",
        value_parser = crate::args::refusal::no_password
    )]
    pub branch: Option<String>,
    /// Browse one commit
    #[arg(short = 'c', long, value_name = "SHA", value_parser = crate::args::refusal::no_password)]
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
        // An address with an `@` after its `://` is refused unquoted: what it hides cannot be
        // told.
        if gitea_core::types::holds_unreadable_url(s) {
            return Err(Refusal::withholding(
                "that value is not a page of this repository: it holds an address with an '@', \
                 which may hide a password; open it as it is, or name a number, a commit id or a \
                 path",
            ));
        }
        // An address is already a page: read as a path in the repository, it would be printed
        // inside another one, password and all. Named masked.
        if gitea_core::types::written_as_address(s) {
            return Err(Refusal::new(format!(
                "{} is an address, not a page of this repository; open it as it is, or name a \
                 number, a commit id or a path",
                gitea_core::types::masked(s)
            )));
        }
        // `USER:PASS@HOST/path`, a sure credential or one with any host (one word included):
        // rare enough in a repository's path to refuse, with the way to name such a path
        // anyway: a leading `/`, which reads it from the repository's root wherever the shell
        // is (a leading `./` reads it from the shell's directory, and is taken too). A path may
        // hold `:` and `@` otherwise (`docs/a:b@c/d.md`).
        if !s.starts_with('/')
            && !s.starts_with("./")
            && (gitea_core::types::carries_credentials(gitea_core::types::unwrapped(s))
                || gitea_core::types::credentials_before_a_path(s))
        {
            return Err(Refusal::new(format!(
                "{} is an address, not a page of this repository; open it as it is, or name a \
                 number, a commit id or a path (a path from the repository's root that reads \
                 like this is written with a leading /)",
                gitea_core::types::masked(s)
            )));
        }
        // `#42` is the issue, as everywhere else in gea.
        let digits = s.strip_prefix('#').unwrap_or(s);
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            // The number's own reason when it is none: zero, or too large.
            return s
                .parse::<IssueIndex>()
                .map(Self::Number)
                .map_err(|e| Refusal::new(e.to_string()));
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

    if let Some(flag) = ref_flag(args)
        && !takes_ref(args)
    {
        return Err(support::usage(format!(
            "{flag} picks the branch or commit a file, the history or the code is shown at, and \
             this page is not about one; drop {flag}"
        )));
    }

    support::in_runtime(globals, emit, async |rt, emit| {
        let ctx = rt.repo(globals)?.clone();
        // Whether this is a checkout of the repository, decided once for the directory and the
        // branch alike ([`support::resolve::checkout_is_of`]).
        // Asked only where something rests on it: a ref the checkout picks (no `--branch` or
        // `--commit`), or a path from where the shell is (`./x.md`).
        let dotted =
            matches!(&args.target, Some(Target::Path { path, .. }) if starts_at_a_dot(path));
        let asks = needs_ref(args) && ref_flag(args).is_none() || dotted;
        let here = asks && support::resolve::checkout_is_of(rt, &ctx).await?;
        let cwd = working_dir(rt, here, args.target.as_ref())?;
        let root = WebUrl::root(rt).repo(&ctx.slug)?;
        let url = build_url(root, args, &resolve_ref(rt, args, &ctx, here).await?, &cwd)?;
        if args.no_browser {
            // On stdout, with a newline: this is the command's *result*, meant for `$(…)`.
            return emit.line(url.as_str());
        }
        support::Interact::of(rt).open(&url)
    })
}

/// Which branch or commit a file path, or the commit history, is relative to.
///
/// Order: `--commit`, `--branch`, the checked-out branch when the browsed repository has it, the
/// repository's default branch. The flags cost nothing; the rest asks the server, because only
/// it knows whether a local branch exists there (unpushed, deleted since, a fork's).
async fn resolve_ref(rt: &Runtime, args: &Args, ctx: &RepoContext, here: bool) -> Result<Ref> {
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
    let api = support::api(rt);
    // The checked-out branch says something only about the checkout's own repository: another
    // one's page is shown at its default branch.
    let candidates = if here { checkout_branches(rt.git()) } else { Vec::new() };
    for candidate in &candidates {
        match support::resolve::branch_exists(&api, &ctx.slug, candidate).await {
            Ok(true) => return Ok(Ref::Branch(candidate.clone())),
            Ok(false) => {}
            // The server cannot say (down, an expired token): the checked-out branch, as
            // before there was a question to ask, rather than no page at all. Only for the
            // checkout's own repository: one named by -R or the environment need not have it.
            // Asked no more: the server that cannot say this is the one a fork would be
            // checked against.
            Err(_) if here => {
                return Ok(Ref::Branch(candidate.clone()));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(Ref::Branch(support::resolve::default_branch(&api, &ctx.slug).await?))
}

/// The names the checked-out branch may have on the server, in order: its own (what `git push
/// origin <b>` creates), then the branch it tracks (`branch.<b>.merge`) when that differs. A
/// branch started from `upstream/main` tracks `main`, so its own name has to come first.
fn checkout_branches(git: &dyn GitCtx) -> Vec<String> {
    let Some(branch) = git.current_branch().ok().flatten() else { return Vec::new() };
    let tracked = git
        .config_get(&format!("branch.{branch}.merge"))
        .ok()
        .flatten()
        .map(|merge| merge.strip_prefix("refs/heads/").unwrap_or(&merge).to_owned())
        .filter(|tracked| *tracked != branch);
    std::iter::once(branch).chain(tracked).collect()
}

/// `--commit` or `--branch`, whichever was given (clap admits at most one).
fn ref_flag(args: &Args) -> Option<&'static str> {
    match (&args.commit, &args.branch) {
        (Some(_), _) => Some("--commit"),
        (None, Some(_)) => Some("--branch"),
        (None, None) => None,
    }
}

/// Whether `-b`/`-c` mean anything for the destination: a file path, the history, or the
/// repository's code with no target at all. Anywhere else they would be dropped unseen.
fn takes_ref(args: &Args) -> bool {
    needs_ref(args) || (args.target.is_none() && args.sections.section().is_none())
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

/// Where a path that starts at `.` or `..` starts: the working directory's place in the
/// checkout (`docs/`), as `git rev-parse --show-prefix` says and as `gh browse` reads it. Empty
/// — the repository root — for any other target, and when this is no checkout of the
/// repository (`here`, the run's one verdict from [`support::resolve::checkout_is_of`]), where
/// the working directory is no place in it.
fn working_dir(rt: &Runtime, here: bool, target: Option<&Target>) -> Result<String> {
    let dotted = matches!(target, Some(Target::Path { path, .. }) if starts_at_a_dot(path));
    if !dotted || !here {
        return Ok(String::new());
    }
    Ok(rt.git().show_prefix()?.unwrap_or_default())
}

/// Whether `path`'s first segment is `.` or `..`: a path from where the shell is.
fn starts_at_a_dot(path: &str) -> bool {
    matches!(path.split('/').next(), Some("." | ".."))
}

/// What a file path is anchored to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Ref {
    Branch(String),
    Commit(String),
    None,
}

/// Build the URL. Pure, so every route below is covered by a test rather than by clicking.
/// `cwd` is where a file path starting at `.` or `..` starts, from [`working_dir`].
pub(crate) fn build_url(root: WebUrl, args: &Args, at: &Ref, cwd: &str) -> Result<WebUrl> {
    if let Some(section) = args.sections.section() {
        let page = root.segment(section.route())?;
        if !section.needs_ref() {
            return Ok(page);
        }
        return match at {
            Ref::Branch(b) => page.path("branch").segment(b),
            Ref::Commit(sha) => page.path("commit").segment(sha),
            // Unreachable from `run`, which resolves a ref for a ref-relative page; a direct
            // caller gets the branchless route rather than a panic.
            Ref::None => Ok(page),
        };
    }

    match &args.target {
        // Issues and pull requests share one numbering sequence, and Gitea redirects
        // `/issues/{n}` to the pull request when that is what `n` is.
        Some(Target::Number(n)) => root.segment("issues")?.segment(&n.to_string()),
        Some(Target::Commit(sha)) => root.segment("commit")?.segment(sha.as_str()),
        Some(Target::Path { path, line }) => {
            let tree = match at {
                Ref::Commit(sha) => root.path("src/commit").segment(sha)?,
                Ref::Branch(b) => root.path("src/branch").segment(b)?,
                // Unreachable from `run`, which always resolves a ref for a path; a direct
                // caller gets the branchless route rather than a panic.
                Ref::None => root.segment("src")?,
            };
            let page = tree.path(&tree_path(path, cwd)?);
            Ok(match line {
                Some(l) => page.fragment(&format!("L{l}")),
                None => page,
            })
        }
        None => match at {
            Ref::Commit(sha) => root.segment("commit")?.segment(sha),
            Ref::Branch(b) => root.path("src/branch").segment(b),
            Ref::None => Ok(root),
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
            // Lines are numbered from 1: `:0` names no line, so it stays part of the path.
            match line.parse() {
                Ok(0) | Err(_) => (target, None),
                Ok(n) => (path, Some(n)),
            }
        }
        _ => (target, None),
    }
}

/// A file path as typed, encoded as a path from the repository root: `.` and empty segments
/// dropped, and each `..` taking away the segment before it. `./README.md` and `docs/./x` name files
/// as plainly as `README.md` and `docs/x` do, and `browse` sends no request that a dot segment
/// could redirect, so they are resolved here rather than refused as a request path is.
///
/// A path that starts at `.` or `..` is read from `cwd`, the working directory's place in the
/// checkout ([`working_dir`]); any other path is from the repository root.
///
/// # Errors
///
/// A usage error for a path whose `..` climbs above the repository root, where no file of the
/// repository is.
fn tree_path(path: &str, cwd: &str) -> Result<String> {
    let base = if starts_at_a_dot(path) { cwd } else { "" };
    let mut kept: Vec<&str> = Vec::new();
    for seg in base.split('/').chain(path.split('/')) {
        match seg {
            "" | "." => {}
            ".." => {
                if kept.pop().is_none() {
                    return Err(support::usage(format!(
                        "{path:?} climbs above the repository root with `..`; name a file or \
                         directory inside the repository"
                    )));
                }
            }
            name => kept.push(name),
        }
    }
    Ok(encode::path_like(&kept.join("/"))?.into_owned())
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
        build_url(WebUrl::from_server(ROOT), a, at, "").unwrap().to_string()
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
        assert_eq!("#42".parse::<Target>().unwrap(), Target::Number(IssueIndex::new(42)));
        assert!("0".parse::<Target>().is_err());
        assert!("#0".parse::<Target>().is_err());
        // Bug this prevents: an address read as a path in the repository, so `browse -n URL`
        // printed a page whose path held the address's password.
        for url in [
            "https://ada:s3cret@forge.test/o/r",
            "//ada:s3cret@forge.test/o/r",
            "ada:s3cret@forge.test/o/r",
            "ada:p@ss@forge.test/o/r",
        ] {
            let e = url.parse::<Target>().unwrap_err().to_string();
            assert!(e.contains("not a page"), "{e}");
            assert!(!e.contains("s3cret") && !e.contains("p@ss"), "{e}");
        }
        assert!(matches!("docs/a@b.md".parse::<Target>(), Ok(Target::Path { .. })));
        // A path has no `:` but a :LINE on the end.
        assert!(matches!(
            "src/main.rs:120".parse::<Target>(),
            Ok(Target::Path { line: Some(120), .. })
        ));
        // A `:` in a path is a path's, unless the whole looks like an address.
        assert!(matches!(
            "notes/2024-01-01T10:30.md".parse::<Target>(),
            Ok(Target::Path { line: None, .. })
        ));
        assert!(matches!("a:b/c.rs".parse::<Target>(), Ok(Target::Path { .. })));
        assert!(matches!("docs/a:b@c/d.md".parse::<Target>(), Ok(Target::Path { .. })));
        // A one-word host before a path too: a browse target is a path in the repository, and
        // a `USER:PASS@` in front of one is not, unless written as one, with a leading `./`.
        let e = "ada:s3cret@gitea/o/r".parse::<super::Target>().unwrap_err().to_string();
        assert!(e.contains("leading /") && !e.contains("s3cret"), "{e}");
        assert!(matches!("/ada:s3cret@gitea/o/r".parse::<Target>(), Ok(Target::Path { .. })));
        for refused in [
            "ada:s3cret@forge.test:3000/o/r",
            "ada:s3cret@10.0.0.1/o/r",
            "ada:s3cret@forge.test/o/r/@x",
        ] {
            let e = refused.parse::<Target>().unwrap_err().to_string();
            assert!(!e.contains("s3cret"), "{e}");
        }
        // A number that is none says why, in the number's own words.
        let e = "0".parse::<Target>().unwrap_err().to_string();
        assert!(e.contains("numbered from 1") && e.contains("is not an issue"), "{e}");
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
        assert_eq!(split_line("a/b.rs:0"), ("a/b.rs:0", None));
    }

    /// Bug this prevents: `gea browse ./README.md`, `.` and `docs/./x` refused as if they were
    /// request paths. Nothing is sent, so the path is resolved, not refused, unless it leaves
    /// the repository.
    #[test]
    fn a_dot_segment_in_a_path_is_resolved_locally() {
        let main = Ref::Branch("main".into());
        let tree = format!("{ROOT}/src/branch/main");
        assert_eq!(url(&args(Some("./README.md")), &main), format!("{tree}/README.md"));
        assert_eq!(url(&args(Some("docs/./x")), &main), format!("{tree}/docs/x"));
        assert_eq!(url(&args(Some("docs//x/")), &main), format!("{tree}/docs/x"));
        assert_eq!(url(&args(Some("docs/a/../x.md:3")), &main), format!("{tree}/docs/x.md#L3"));
        assert_eq!(url(&args(Some(".")), &main), tree);
        assert_eq!(tree_path("a/b/../../c", "").unwrap(), "c");
        // Only a path that starts at a dot is read from the working directory.
        assert_eq!(tree_path("./x", "docs/").unwrap(), "docs/x");
        assert_eq!(tree_path("..", "docs/a/").unwrap(), "docs");
        assert_eq!(tree_path("x", "docs/").unwrap(), "x");
        assert_eq!(tree_path("a/../x", "docs/").unwrap(), "x");
        for climbs in ["..", "../x", "a/../../x", "./.."] {
            let e = tree_path(climbs, "").expect_err(climbs);
            assert_eq!(e.exit_code(), 2, "{climbs}");
            assert!(e.to_string().contains("repository root"), "{climbs}: {e}");
        }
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

    /// Bug this prevents: the checkout's branch used for a repository that does not have it
    /// (another one named with `-R`, the parent of a fork clone, a branch deleted after merge),
    /// which opens a 404.
    #[test]
    fn the_checked_out_branch_is_used_only_where_it_exists() {
        use gitea_core::http::transport::Canned;
        let other = t::on(
            t::transport(),
            "GET",
            "/api/v1/repos/acme/other/branches/feature",
            Canned::json(
                404,
                r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
            ),
        );
        let fake = Arc::new(t::on(
            other,
            "GET",
            "/api/v1/repos/acme/other",
            Canned::json(200, r#"{"default_branch":"trunk"}"#),
        ));
        let argv = ["browse", "-n", "--commits", "-R", "acme/other"];
        let (result, printed) = t::run_captured(&argv, Arc::clone(&fake), t::checkout);
        result.expect("browse");
        assert_eq!(printed, "https://forge.test/acme/other/commits/branch/trunk\n");

        // Its own name is not on the server, the branch it tracks is: that one opens.
        fn tracking() -> gitea_core::context::git::FakeGit {
            t::checkout()
                .with_config("branch.feature.remote", "origin")
                .with_config("branch.feature.merge", "refs/heads/feat/x")
        }
        let fake = Arc::new(t::on(
            t::on(
                t::on(
                    t::transport(),
                    "GET",
                    "/api/v1/repos/o/r/branches/feature",
                    Canned::json(
                        404,
                        r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
                    ),
                ),
                "GET",
                "/api/v1/repos/o/r",
                Canned::json(200, r#"{"default_branch":"main"}"#),
            ),
            "GET",
            "/api/v1/repos/o/r/branches/feat%2Fx",
            Canned::json(200, r#"{"name":"feat/x"}"#),
        ));
        let (result, printed) = t::run_captured(&["browse", "-n", "--commits"], fake, tracking);
        result.expect("browse");
        assert_eq!(printed, "https://forge.test/o/r/commits/branch/feat%2Fx\n");

        // A server that cannot answer leaves the checked-out branch, as offline.
        let (result, printed) =
            t::run_captured(&["browse", "-n", "--commits"], Arc::new(t::transport()), t::checkout);
        result.expect("browse");
        assert_eq!(printed, "https://forge.test/o/r/commits/branch/feature\n");

        // Not for a repository named with -R, which need not have it: the failure is reported.
        let argv = ["browse", "-n", "--commits", "-R", "acme/other"];
        let (result, printed) = t::run_captured(&argv, Arc::new(t::transport()), t::checkout);
        assert!(result.is_err(), "{printed}");
        assert_eq!(printed, "");
    }

    /// Bug this prevents: a private repository read without a token (Gitea answers 404 for the
    /// branch and the repository alike) taken as "no such branch", so `browse` asked for the
    /// default branch and failed where it used to print the checked-out branch's address.
    #[test]
    fn a_repository_the_server_will_not_show_is_not_a_missing_branch() {
        use gitea_core::http::transport::Canned;
        let hidden = || {
            let gone = || {
                Canned::json(
                    404,
                    r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
                )
            };
            let fake = t::on(t::transport(), "GET", "/api/v1/repos/o/r/branches/feature", gone());
            let fake = t::on(fake, "GET", "/api/v1/repos/o/r", gone());
            let fake = t::on(fake, "GET", "/api/v1/repos/acme/other/branches/feature", gone());
            Arc::new(t::on(fake, "GET", "/api/v1/repos/acme/other", gone()))
        };
        let fake = hidden();
        let (result, printed) =
            t::run_captured(&["browse", "-n", "--commits"], Arc::clone(&fake), t::checkout);
        result.expect("the checkout's repository falls back to its branch");
        assert_eq!(printed, "https://forge.test/o/r/commits/branch/feature\n");
        assert!(
            t::calls(&fake, "GET", "/api/v1/repos/o/r/branches/main").is_empty(),
            "{:?}",
            t::requests(&fake)
        );

        // One named with -R need not have the checkout's branch: the failure is reported.
        let argv = ["browse", "-n", "--commits", "-R", "acme/other"];
        let (result, printed) = t::run_captured(&argv, hidden(), t::checkout);
        let e = result.expect_err("a repository it cannot see");
        assert!(e.to_string().contains("could not find the repository acme/other"), "{e}");
        assert_eq!(printed, "");
    }

    /// Bug this prevents: `-b`/`-c` dropped without a word on a page that is not about a ref, so
    /// the user believes they got that branch's view.
    #[test]
    fn a_ref_flag_on_a_page_that_ignores_it_is_refused() {
        for argv in [
            &["browse", "--labels", "-b", "release"][..],
            &["browse", "42", "--branch", "release"],
            &["browse", "3f2a9c1", "--commit", "abc123"],
            &["browse", "--settings", "-c", "abc123"],
        ] {
            let fake = Arc::new(t::transport());
            let (result, printed) = t::run_captured(argv, Arc::clone(&fake), t::checkout);
            let e = result.expect_err("refused");
            assert_eq!(e.exit_code(), 2, "{argv:?}: {e}");
            assert!(e.to_string().contains("drop --"), "{argv:?}: {e}");
            assert_eq!(printed, "", "{argv:?}");
            assert!(fake.calls().is_empty(), "{argv:?}");
        }
        for argv in [
            &["browse", "-n", "-b", "release"][..],
            &["browse", "-n", "--commits", "-b", "release"],
            &["browse", "-n", "src/a.rs", "-c", "abc123"],
        ] {
            let (result, _) = t::run_captured(argv, Arc::new(t::transport()), t::checkout);
            result.unwrap_or_else(|e| panic!("{argv:?}: {e}"));
        }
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

    /// Bug this prevents: `browse` and `-w/--web` with no browser to open writing the address on
    /// stdout when `--output` names a file, as if the flag were not there.
    #[test]
    fn without_a_terminal_the_address_honours_output() {
        let pr = r#"{"number":5,"title":"t","state":"open","html_url":"https://forge.test/o/r/pulls/5"}"#;
        let fake = Arc::new(t::on(
            t::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/5",
            gitea_core::http::transport::Canned::json(200, pr),
        ));
        for (argv, url) in [
            (&["browse", "42"][..], "https://forge.test/o/r/issues/42\n"),
            (
                &["search", "code", "fn main", "--web"][..],
                "https://forge.test/explore/code?q=fn%20main\n",
            ),
            (&["pr", "view", "5", "--web"][..], "https://forge.test/o/r/pulls/5\n"),
        ] {
            let dir = tempfile::tempdir().expect("a temporary directory");
            let path = dir.path().join("out");
            let path_arg = path.display().to_string();
            let mut with = argv.to_vec();
            with.extend(["--output", path_arg.as_str()]);
            let (result, printed) = t::run_captured(&with, Arc::clone(&fake), t::checkout);
            result.expect("nothing to open");
            assert_eq!(printed, "", "{argv:?}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), url, "{argv:?}");
        }
    }

    /// Bug this prevents: `gea browse .` run in `docs/` of a checkout opening the repository
    /// root. A path that starts at `.` or `..` is where the shell is, as `gh browse` reads it;
    /// any other path is from the repository root, as before.
    #[test]
    fn a_dot_path_is_read_from_the_working_directory_in_a_checkout() {
        fn in_docs() -> gitea_core::context::git::FakeGit {
            t::checkout().with_prefix("docs/")
        }
        let tree = "https://forge.test/o/r/src/branch/feature";
        for (target, opened) in [
            (".", format!("{tree}/docs\n")),
            ("./x.md", format!("{tree}/docs/x.md\n")),
            ("./x.md:3", format!("{tree}/docs/x.md#L3\n")),
            ("..", format!("{tree}\n")),
            ("../src/a.rs", format!("{tree}/src/a.rs\n")),
            ("x.md", format!("{tree}/x.md\n")),
        ] {
            let (result, printed) =
                t::run_captured(&["browse", "-n", target], Arc::new(t::transport()), in_docs);
            result.unwrap_or_else(|e| panic!("{target}: {e}"));
            assert_eq!(printed, opened, "{target}");
        }
        // The way out the address refusal names opens the root-level path from here too.
        let e = "ada:s3cret@gitea/o/r".parse::<super::Target>().unwrap_err().to_string();
        assert!(e.contains("leading /") && !e.contains("s3cret"), "{e}");
        let (result, printed) = t::run_captured(
            &["browse", "-n", "/ada:s3cret@gitea/o/r"],
            Arc::new(t::transport()),
            in_docs,
        );
        result.unwrap();
        assert!(printed.starts_with(&format!("{tree}/ada")), "{printed}");
        let (result, _) =
            t::run_captured(&["browse", "-n", "../.."], Arc::new(t::transport()), in_docs);
        let e = result.expect_err("climbs above the root");
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("repository root"), "{e}");

        // At the root of the checkout, `.` is the repository root.
        let (result, printed) =
            t::run_captured(&["browse", "-n", "."], Arc::new(t::transport()), t::checkout);
        result.expect("at the root");
        assert_eq!(printed, format!("{tree}\n"));
        // `-R` naming this checkout's repository is about this checkout; naming another, the
        // working directory is no place in it, and `.` is that one's root.
        let (result, printed) = t::run_captured(
            &["browse", "-n", "./x.md", "-R", "o/r", "--branch", "feature"],
            Arc::new(t::transport()),
            in_docs,
        );
        result.expect("-R o/r");
        assert_eq!(printed, format!("{tree}/docs/x.md\n"));
        let (result, printed) = t::run_captured(
            &["browse", "-n", "./x.md", "-R", "x/y", "--branch", "feature"],
            Arc::new(t::transport()),
            in_docs,
        );
        result.expect("-R x/y");
        assert_eq!(printed, "https://forge.test/x/y/src/branch/feature/x.md\n");
    }

    /// Bug this prevents: `browse` in a fork pinned to its upstream, with the server unable to
    /// say whether the branch is there, asking that same server whether the checkout is a fork
    /// of the pin, and failing. Offline, the pin is taken for the checkout's.
    #[test]
    fn a_server_that_cannot_say_is_not_asked_again() {
        let fork = || {
            gitea_core::context::git::FakeGit::repo()
                .with_branch("feature")
                .with_remote("origin", "https://forge.test/me/r.git")
                .with_config("remote.origin.gea-resolved", "o/r")
        };
        let fake = Arc::new(t::transport());
        let (result, printed) = t::run_captured(&["browse", "-n", "x.md"], fake.clone(), fork);
        result.expect("the checked-out branch");
        assert_eq!(printed, "https://forge.test/o/r/src/branch/feature/x.md\n");
        // Asked once at most, for the one verdict; never again once the server could not say.
        let asked: Vec<String> = fake.calls().iter().map(|c| c.path.clone()).collect();
        assert!(asked.iter().filter(|p| p.contains("/repos/me/r")).count() <= 1, "{asked:?}");
    }

    /// Bug this prevents: browse failing for a pinned fork whose own repository the server will
    /// not show (403) on the question of whether the fork is its upstream's checkout: an answer
    /// that says no more than a 404, so the pin counts, as it does for every command.
    #[test]
    fn a_refused_question_about_the_checkout_still_browses() {
        let fork = || {
            gitea_core::context::git::FakeGit::repo()
                .with_branch("feature")
                .with_remote("origin", "https://forge.test/me/r.git")
                .with_config("remote.origin.gea-resolved", "o/r")
        };
        let fake = Arc::new(t::on(
            t::transport(),
            "GET",
            "/api/v1/repos/me/r",
            gitea_core::http::transport::Canned::json(403, r#"{"message":"forbidden"}"#),
        ));
        let (result, printed) = t::run_captured(&["browse", "-n", "./x.md"], fake, fork);
        result.expect("browsed");
        assert!(printed.ends_with("/x.md\n"), "{printed}");
    }

    /// Bug this prevents: `browse x.md -R x/y` in a checkout of another repository asking x/y
    /// for the checked-out branch, which says nothing about x/y and may well be one of its own
    /// by chance: the page shown at a branch nobody meant. Outside a checkout of the
    /// repository, its default branch is the answer.
    #[test]
    fn another_repositorys_page_is_not_shown_at_the_checkouts_branch() {
        let checkout = || {
            gitea_core::context::git::FakeGit::repo()
                .with_branch("feature")
                .with_remote("origin", "https://forge.test/o/r.git")
        };
        let fake = Arc::new(t::on(
            t::transport(),
            "GET",
            "/api/v1/repos/x/y",
            gitea_core::http::transport::Canned::json(200, r#"{"default_branch":"main"}"#),
        ));
        let (result, printed) =
            t::run_captured(&["browse", "-n", "x.md", "-R", "x/y"], fake.clone(), checkout);
        result.expect("browsed");
        assert!(printed.contains("/src/branch/main/x.md"), "{printed}");
        let asked = fake.calls().iter().filter(|c| c.path.contains("/branches/feature")).count();
        assert_eq!(asked, 0);
    }

    /// Bug this prevents: browse asking the server whether a pinned fork is a checkout of its
    /// upstream for a page that does not rest on it: a file at `--branch main`, a path from the
    /// repository's root. The question is asked only for a ref the checkout picks, or a path
    /// from where the shell is.
    #[test]
    fn nothing_is_asked_about_the_checkout_that_no_answer_changes() {
        let fork = || {
            gitea_core::context::git::FakeGit::repo()
                .with_branch("feature")
                .with_remote("origin", "https://forge.test/me/r.git")
                .with_config("remote.origin.gea-resolved", "o/r")
        };
        for argv in [
            &["browse", "-n", "x.md", "--branch", "main"][..],
            &["browse", "-n", "--commit", "abc123", "x.md"],
        ] {
            let fake = Arc::new(t::transport());
            let (result, _) = t::run_captured(argv, fake.clone(), fork);
            result.unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            let asked = fake.calls().iter().filter(|c| c.path.contains("/repos/me/r")).count();
            assert_eq!(asked, 0, "{argv:?}");
        }
    }

    /// Bug this prevents: browse deciding twice whether a fork pinned to its upstream is a
    /// checkout of it, the second time offline because the server could not say: the branch
    /// taken from the checkout, the working directory not, so `./x.md` in `docs/` pointed at the
    /// root's `x.md`. One verdict serves both, and the server is asked once at most.
    #[test]
    fn one_verdict_on_the_checkout_serves_the_branch_and_the_directory() {
        let fork = || {
            gitea_core::context::git::FakeGit::repo()
                .with_branch("feature")
                .with_prefix("docs/")
                .with_remote("origin", "https://forge.test/me/r.git")
                .with_config("remote.origin.gea-resolved", "o/r")
        };
        let fake = Arc::new(t::transport());
        let (result, printed) = t::run_captured(&["browse", "-n", "./x.md"], fake.clone(), fork);
        result.expect("browsed");
        assert_eq!(printed, "https://forge.test/o/r/src/branch/feature/docs/x.md\n");
        let asked = fake.calls().iter().filter(|c| c.path.contains("/repos/me/r")).count();
        assert!(asked <= 1, "{asked}");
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
            &["pr", "create", "--web", "-B", "main", "-H", "feat/x"],
            &["pr", "create", "--web", "-B", "main", "-H", "feat/x", "--title", "t", "-b", "b"],
            &["repo", "view", "--web"],
            &["repo", "list", "acme", "--web"],
            &["repo", "list", "--web"],
            &["search", "code", "c++ & go", "--web"],
        ];
        insta::assert_snapshot!(t::output_report(runs, &fake, t::checkout));
    }
}
