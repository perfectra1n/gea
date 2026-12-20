//! `--fork | --source | --mirror` and `--no-mirrors`: which kind of repository a listing or a
//! search keeps.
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
