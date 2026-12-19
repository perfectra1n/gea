//! `--fork | --source | --mirror`: which kind of repository a listing or a search keeps.
//!
//! One flag trio, shared by `repo list` (which filters on the client) and `search repos` (which
//! sends the server's `mode`), so the two spell and mean the kinds the same way.

use gitea_model::Repository;

/// What kind of repository: the three the search route's `mode` and a listing's filter agree on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoKind {
    /// A fork of another repository.
    Fork,
    /// Neither a fork nor a pull mirror: what `GET /repos/search?mode=source` keeps (Gitea's
    /// `routers/api/v1/repo/repo.go` `Search` sets `Fork=false, Mirror=false` for it).
    Source,
    /// A pull mirror of a repository elsewhere.
    Mirror,
}

impl RepoKind {
    /// `GET /repos/search`'s `mode`.
    pub fn as_mode(self) -> &'static str {
        match self {
            Self::Fork => "fork",
            Self::Source => "source",
            Self::Mirror => "mirror",
        }
    }

    /// Whether `repo` is of this kind, for a listing that filters on the client.
    pub fn matches(self, repo: &Repository) -> bool {
        match self {
            Self::Fork => repo.fork,
            Self::Source => !repo.fork && !repo.mirror,
            Self::Mirror => repo.mirror,
        }
    }
}

/// `--fork | --source | --mirror`, mutually exclusive, flattened into every command that
/// filters by kind.
#[derive(Debug, Clone, Copy, Default, clap::Args)]
#[group(id = "repo_kind", multiple = false)]
pub struct RepoKindArgs {
    /// Only forks
    #[arg(long)]
    pub fork: bool,
    /// Only repositories that are neither forks nor mirrors
    #[arg(long)]
    pub source: bool,
    /// Only pull mirrors
    #[arg(long)]
    pub mirror: bool,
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

    #[test]
    fn kind_flags_are_one_choice() {
        assert!(Harness::try_parse_from(["t", "--fork", "--mirror"]).is_err());
        assert!(Harness::try_parse_from(["t", "--fork", "--source"]).is_err());
        let one = |flag| Harness::try_parse_from(["t", flag]).unwrap().kind.kind();
        assert_eq!(one("--fork"), Some(RepoKind::Fork));
        assert_eq!(one("--source"), Some(RepoKind::Source));
        assert_eq!(one("--mirror"), Some(RepoKind::Mirror));
        assert_eq!(Harness::try_parse_from(["t"]).unwrap().kind.kind(), None);
    }

    #[test]
    fn each_kind_matches_its_repositories() {
        let fork = Repository { fork: true, ..Repository::default() };
        let mirror = Repository { mirror: true, ..Repository::default() };
        let plain = Repository::default();
        assert!(RepoKind::Fork.matches(&fork) && !RepoKind::Fork.matches(&plain));
        assert!(RepoKind::Source.matches(&plain) && !RepoKind::Source.matches(&fork));
        assert!(!RepoKind::Source.matches(&mirror), "the search route's source excludes mirrors");
        assert!(RepoKind::Mirror.matches(&mirror) && !RepoKind::Mirror.matches(&plain));
        assert_eq!(RepoKind::Mirror.as_mode(), "mirror");
    }
}
