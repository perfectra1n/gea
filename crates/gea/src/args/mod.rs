//! The command line's typed vocabulary.
//!
//! A flag whose value is one of a known set, or has a structure, is parsed here at the clap
//! boundary into a type, so code downstream matches on variants rather than comparing strings
//! and an invalid value never gets past `clap`. Each type keeps the command line exactly as it
//! was: the same `[possible values: ..]`, the same defaults, and the same leniency (a flag that
//! rejected an unknown value still does; one that passed it through to the server still does).
//!
//! Values that mean something to the API itself (ids, `RepoSlug`, `HexColor`) live in
//! `gitea_core::types` instead; this module holds the grammar of `gea`'s own flags.

pub mod actions;
pub mod color;
pub mod duration;
pub mod open_enum;
pub mod refusal;
pub mod repo;
pub mod scope;
pub mod select;
pub mod state;
pub mod user;
pub mod vocab;
pub mod when;
pub mod yes;

pub use actions::{ActionsOutcome, Conclusion, RunStatus, RunStatusFilter};
pub use color::ColorEdit;
pub use open_enum::{OpenEnumParser, known_enum, open_enum};
pub use refusal::Refusal;
pub use repo::{DefaultOwner, RepoArg, refuse_other_host};
pub use scope::OwnerScope;
pub use select::{PrRef, PrSelector};
pub use state::{OpenClosed, PrState, PrStateFilter, SortOrder, StateFilter, ThreadState};
pub use user::{UserArg, resolve_users};
pub use vocab::{HookContentType, PackageType, RepoSort, RunnerStatus, UserSort};
pub use when::{Deadline, TimeBound};
pub use yes::YesArg;

#[cfg(test)]
mod tests {
    /// Whether the flag `--long` on the leaf at `path` accepts a value nobody has heard of.
    fn accepts_unknown(path: &[&str], long: &str) -> bool {
        let mut cmd = crate::cli::command();
        cmd.build();
        let leaf = path.iter().fold(&cmd, |c, name| {
            c.find_subcommand(name).unwrap_or_else(|| panic!("no subcommand {name} in {path:?}"))
        });
        let arg = leaf
            .get_arguments()
            .find(|a| a.get_long() == Some(long))
            .unwrap_or_else(|| panic!("no --{long} on {path:?}"));
        // The flag's own parser, on its own: the leaf's required positionals and conflicts are
        // not what this is about.
        let alone = clap::Arg::new("v").long("v").value_parser(arg.get_value_parser().clone());
        clap::Command::new("t")
            .arg(alone)
            .try_get_matches_from(["t", "--v", "zz-unheard-of"])
            .is_ok()
    }

    /// Bug this prevents: typing a flag changing whether it rejects an unknown value. The lenient
    /// ones pass a value through to a server that may know it; the strict ones always refused.
    #[test]
    fn typed_flags_are_exactly_as_lenient_as_before() {
        let lenient: &[(&[&str], &str)] = &[
            (&["admin", "user", "create"], "visibility"),
            (&["admin", "user", "edit"], "visibility"),
            (&["admin", "user", "list"], "sort"),
            (&["admin", "org", "create"], "visibility"),
            (&["admin", "repo", "list"], "sort"),
            (&["admin", "runner", "list"], "status"),
            (&["webhook", "create"], "type"),
            (&["webhook", "create"], "content-type"),
            (&["webhook", "edit"], "content-type"),
            (&["package", "list"], "type"),
            (&["package", "view"], "type"),
            (&["package", "files"], "type"),
            (&["package", "delete"], "type"),
            (&["search", "repos"], "sort"),
        ];
        let strict: &[(&[&str], &str)] = &[
            (&["org", "create"], "visibility"),
            (&["org", "edit"], "visibility"),
            (&["team", "create"], "permission"),
            (&["team", "edit"], "permission"),
            (&["repo", "create"], "object-format"),
            (&["repo", "create"], "trust-model"),
            (&["repo", "edit"], "visibility"),
            (&["repo", "edit"], "default-merge-style"),
            (&["pr", "merge"], "style"),
            (&["pr", "list"], "state"),
            (&["run", "list"], "status"),
            (&["notification", "list"], "state"),
            (&["issue", "list"], "state"),
            (&["milestone", "list"], "state"),
            (&["milestone", "edit"], "state"),
            (&["project", "list"], "state"),
            (&["search", "issues"], "state"),
            (&["search", "repos"], "order"),
        ];
        for (path, long) in lenient {
            assert!(accepts_unknown(path, long), "{path:?} --{long} must accept any value");
        }
        for (path, long) in strict {
            assert!(!accepts_unknown(path, long), "{path:?} --{long} must reject an unknown value");
        }
    }
}
