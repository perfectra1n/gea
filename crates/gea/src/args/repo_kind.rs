//! `--fork | --source | --mirror` and `--no-mirrors`: which kind of repository a listing or a
//! search keeps; and `--public | --private | --visibility`: which visibility.
//!
//! One set of flags, shared by `repo list` (which filters on the client) and `search repos`
//! (which narrows with the server's `mode` where that is exact, and filters the rest on the
//! client), so the two spell and mean the kinds the same way. `--source` keeps `gh`'s meaning,
//! "not a fork", so a script written for `gh` keeps working; `--no-mirrors` is the extra filter
//! that leaves pull mirrors out.

use gitea_model::Repository;

/// What kind of repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoKind {
    /// A fork of another repository.
    Fork,
    /// Not a fork (`gh`'s `--source`). A pull mirror counts; `--no-mirrors` leaves it out.
    Source,
    /// A pull mirror of a repository elsewhere.
    Mirror,
}

impl RepoKind {
    /// Whether `repo` is of this kind.
    pub fn matches(self, repo: &Repository) -> bool {
        match self {
            Self::Fork => repo.fork,
            Self::Source => !repo.fork,
            Self::Mirror => repo.mirror,
        }
    }
}

/// `--fork | --source | --mirror` (one of them) and `--no-mirrors`, flattened into every command
/// that filters by kind.
#[derive(Debug, Clone, Copy, Default, clap::Args)]
#[group(skip)]
pub struct RepoKindArgs {
    /// Only forks
    #[arg(long, conflicts_with_all = ["source", "mirror"])]
    pub fork: bool,
    /// Only repositories that are not forks
    #[arg(long, conflicts_with = "mirror")]
    pub source: bool,
    /// Only pull mirrors
    #[arg(long)]
    pub mirror: bool,
    /// Leave pull mirrors out (with --source: neither forks nor mirrors)
    #[arg(long, conflicts_with = "mirror")]
    pub no_mirrors: bool,
}

impl RepoKindArgs {
    /// The kind asked for, if any.
    pub fn kind(self) -> Option<RepoKind> {
        match (self.fork, self.source, self.mirror) {
            (true, _, _) => Some(RepoKind::Fork),
            (_, true, _) => Some(RepoKind::Source),
            (_, _, true) => Some(RepoKind::Mirror),
            (false, false, false) => None,
        }
    }

    /// Whether any of the flags was given.
    pub fn given(self) -> bool {
        self.kind().is_some() || self.no_mirrors
    }

    /// Whether `repo` passes every flag given.
    pub fn matches(self, repo: &Repository) -> bool {
        self.kind().is_none_or(|kind| kind.matches(repo)) && !(self.no_mirrors && repo.mirror)
    }

    /// `GET /repos/search`'s `mode` for these flags: one that keeps at least every repository
    /// [`RepoKindArgs::matches`] keeps, so the client filter can finish the job. The route's
    /// `source` is "neither a fork nor a mirror", which is exactly `--source --no-mirrors`;
    /// `--source` alone (mirrors included) and `--no-mirrors` alone have no `mode`.
    pub fn search_mode(self) -> Option<&'static str> {
        match (self.kind(), self.no_mirrors) {
            (Some(RepoKind::Fork), _) => Some("fork"),
            (Some(RepoKind::Mirror), _) => Some("mirror"),
            (Some(RepoKind::Source), true) => Some("source"),
            (Some(RepoKind::Source), false) | (None, _) => None,
        }
    }
}

/// `--visibility`: one of the three a repository has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Visibility {
    /// Visible to anyone, signed in or not.
    Public,
    /// Visible to its owner and collaborators.
    Private,
    /// Visible to every signed-in user.
    Internal,
}

impl Visibility {
    /// The visibility `repo` has; private outranks internal, as the server does.
    pub fn of(repo: &Repository) -> Self {
        match (repo.private, repo.internal) {
            (true, _) => Self::Private,
            (false, true) => Self::Internal,
            (false, false) => Self::Public,
        }
    }
}

/// `--public | --private | --visibility`, one of them, flattened into every command that
/// filters by visibility. `--public` keeps `gh`'s meaning, "not private" (internal included);
/// `--visibility` keeps exactly one.
#[derive(Debug, Clone, Copy, Default, clap::Args)]
#[group(id = "visibility_filter", multiple = false)]
pub struct VisibilityArgs {
    /// Only private repositories
    #[arg(long)]
    pub private: bool,

    /// Only repositories that are not private (internal ones included, as in `gh`)
    #[arg(long)]
    pub public: bool,

    /// Only repositories of exactly this visibility (`internal`: visible to every signed-in
    /// user)
    #[arg(long = "visibility", value_name = "VISIBILITY", value_enum)]
    pub only: Option<Visibility>,
}

impl VisibilityArgs {
    /// Whether any of the flags was given.
    pub fn given(self) -> bool {
        self.private || self.public || self.only.is_some()
    }

    /// Whether `repo` passes the flag given, if any.
    pub fn matches(self, repo: &Repository) -> bool {
        match (self.public, self.private, self.only) {
            (true, _, _) => !repo.private,
            (_, true, _) => repo.private,
            (_, _, Some(v)) => Visibility::of(repo) == v,
            (false, false, None) => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[derive(Parser)]
    struct Harness {
        #[command(flatten)]
        kind: RepoKindArgs,
    }

    fn parsed(words: &[&str]) -> RepoKindArgs {
        let argv = std::iter::once("t").chain(words.iter().copied());
        Harness::try_parse_from(argv).unwrap_or_else(|e| panic!("{words:?}: {e}")).kind
    }

    #[derive(Parser)]
    struct Shown {
        #[command(flatten)]
        visibility: VisibilityArgs,
    }

    /// `--public` is `gh`'s "not private"; `--visibility` keeps one; the three are one choice.
    #[test]
    fn visibility_flags_keep_gh_meaning_and_are_one_choice() {
        let v = |words: &[&str]| {
            let argv = std::iter::once("t").chain(words.iter().copied());
            Shown::try_parse_from(argv).map(|s| s.visibility)
        };
        let internal = Repository { internal: true, ..Repository::default() };
        let hidden = Repository { private: true, ..Repository::default() };
        let open = Repository::default();
        assert!(v(&["--public"]).unwrap().matches(&internal));
        assert!(!v(&["--public"]).unwrap().matches(&hidden));
        assert!(!v(&["--visibility", "public"]).unwrap().matches(&internal));
        assert!(v(&["--visibility", "internal"]).unwrap().matches(&internal));
        assert!(v(&["--private"]).unwrap().matches(&hidden));
        assert!(v(&[]).unwrap().matches(&open) && !v(&[]).unwrap().given());
        assert!(v(&["--public", "--private"]).is_err());
        assert!(v(&["--private", "--visibility", "internal"]).is_err());
    }

    #[test]
    fn kind_flags_are_one_choice() {
        for bad in [&["--fork", "--mirror"][..], &["--fork", "--source"], &["--source", "--mirror"]]
        {
            let argv = std::iter::once("t").chain(bad.iter().copied());
            assert!(Harness::try_parse_from(argv).is_err(), "{bad:?}");
        }
        assert!(Harness::try_parse_from(["t", "--mirror", "--no-mirrors"]).is_err());
        assert_eq!(parsed(&["--fork"]).kind(), Some(RepoKind::Fork));
        assert_eq!(parsed(&["--source"]).kind(), Some(RepoKind::Source));
        assert_eq!(parsed(&["--mirror"]).kind(), Some(RepoKind::Mirror));
        assert_eq!(parsed(&[]).kind(), None);
        assert!(!parsed(&[]).given());
        assert!(parsed(&["--no-mirrors"]).given());
        assert_eq!(parsed(&["--source", "--no-mirrors"]).kind(), Some(RepoKind::Source));
    }

    /// Bug this prevents: `--source` meaning something narrower than `gh`'s "not a fork", so a
    /// script written for `gh` silently loses its mirrors.
    #[test]
    fn source_keeps_gh_meaning_and_no_mirrors_narrows_it() {
        let fork = Repository { fork: true, ..Repository::default() };
        let mirror = Repository { mirror: true, ..Repository::default() };
        let plain = Repository::default();
        let table: &[(&[&str], &Repository, bool)] = &[
            (&["--fork"], &fork, true),
            (&["--fork"], &plain, false),
            (&["--source"], &plain, true),
            (&["--source"], &fork, false),
            (&["--source"], &mirror, true),
            (&["--source", "--no-mirrors"], &mirror, false),
            (&["--source", "--no-mirrors"], &plain, true),
            (&["--no-mirrors"], &fork, true),
            (&["--no-mirrors"], &mirror, false),
            (&["--mirror"], &mirror, true),
            (&["--mirror"], &plain, false),
            (&[], &mirror, true),
        ];
        for (words, repo, kept) in table {
            assert_eq!(parsed(words).matches(repo), *kept, "{words:?} {repo:?}");
        }
    }

    /// The search route's `mode` is sent only where it keeps everything the flags keep.
    #[test]
    fn search_mode_is_sent_only_where_it_is_a_superset() {
        assert_eq!(parsed(&["--fork"]).search_mode(), Some("fork"));
        assert_eq!(parsed(&["--mirror"]).search_mode(), Some("mirror"));
        assert_eq!(parsed(&["--source", "--no-mirrors"]).search_mode(), Some("source"));
        assert_eq!(parsed(&["--source"]).search_mode(), None, "mode=source drops mirrors");
        assert_eq!(parsed(&["--no-mirrors"]).search_mode(), None, "mode=source drops forks");
        assert_eq!(parsed(&[]).search_mode(), None);
    }
}
