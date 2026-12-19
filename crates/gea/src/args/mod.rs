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
pub mod dotenv;
pub mod duration;
pub mod open_enum;
pub mod principal;
pub mod refname;
pub mod refusal;
pub mod repo;
pub mod rev;
pub mod scope;
pub mod select;
pub mod state;
pub mod switch;
pub mod user;
pub mod vocab;
pub mod when;
pub mod yes;

pub use actions::{ActionsOutcome, Conclusion, RunStatus, RunStatusFilter};
pub use color::ColorEdit;
pub use dotenv::{DotEnv, Entry, parse_dotenv};
pub use open_enum::{OpenEnumParser, known_enum, open_enum};
pub use principal::{Principal, TeamRef};
pub use refname::RefName;
pub use refusal::{Refusal, refusing};
pub use repo::{DefaultOwner, RepoArg, refuse_other_host};
pub use rev::RevArg;
pub use scope::OwnerScope;
pub use select::{PrRef, PrSelector};
pub use state::{OpenClosed, PrState, PrStateFilter, SortOrder, StateFilter, ThreadState};
pub use switch::Switch;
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

    /// Every argument of every command, with the path of subcommand names that reaches it.
    fn every_argument() -> Vec<(String, clap::Arg)> {
        fn walk(cmd: &clap::Command, path: &str, out: &mut Vec<(String, clap::Arg)>) {
            // A global argument is propagated to every subcommand: it is probed once, at the root.
            let root = path == "gea";
            for arg in cmd.get_arguments().filter(|a| root || !a.is_global_set()) {
                out.push((path.to_owned(), arg.clone()));
            }
            for sub in cmd.get_subcommands() {
                walk(sub, &format!("{path} {}", sub.get_name()), out);
            }
        }
        let mut cmd = crate::cli::command();
        cmd.build();
        let mut out = Vec::new();
        walk(&cmd, "gea", &mut out);
        out
    }

    /// Whether clap parses this argument with one of its own parsers, a number or a path, whose
    /// refusals are clap's to word.
    fn is_clap_builtin(parser: &clap::builder::ValueParser) -> bool {
        use std::any::TypeId;
        let id = parser.type_id();
        [
            TypeId::of::<String>(),
            TypeId::of::<std::ffi::OsString>(),
            TypeId::of::<std::path::PathBuf>(),
            TypeId::of::<bool>(),
            TypeId::of::<u8>(),
            TypeId::of::<u16>(),
            TypeId::of::<u32>(),
            TypeId::of::<u64>(),
            TypeId::of::<usize>(),
            TypeId::of::<i8>(),
            TypeId::of::<i16>(),
            TypeId::of::<i32>(),
            TypeId::of::<i64>(),
            TypeId::of::<isize>(),
            TypeId::of::<f64>(),
        ]
        .into_iter()
        .any(|builtin| id == builtin)
    }

    /// Bug this prevents: a typed value refused in clap's layout (`error: invalid value 'red' for
    /// '--hex <RRGGBB>'`) and outside `GEA_ERROR_FORMAT=json`, because its type's parse error was
    /// not a [`super::Refusal`]. Every argument is fed values some typed parser refuses; whatever
    /// a value parser of ours refuses must come back as `gea`'s own usage error, exit 2, in text
    /// and in JSON alike. clap's own refusals of a closed set (`[possible values: ..]`) are not
    /// value validation and keep clap's rendering.
    #[test]
    fn every_refused_value_is_a_gea_usage_error() {
        let invalid = [
            "",
            " ",
            "zz-unheard-of",
            "!!",
            "#",
            "-5",
            "0",
            "1.5",
            "a/b",
            "a/b/c/d/e/f",
            "/",
            "99999999999999999999999",
            "ggg",
            "@",
        ];
        let mut offenders = Vec::new();
        let mut refused = 0;
        for (path, arg) in every_argument() {
            if !arg.get_action().takes_values() || is_clap_builtin(arg.get_value_parser()) {
                continue;
            }
            let alone = clap::Arg::new("v")
                .long("v")
                .allow_hyphen_values(true)
                .value_parser(arg.get_value_parser().clone());
            let probe = clap::Command::new("t").arg(alone);
            for value in invalid {
                let Err(e) = probe.clone().try_get_matches_from(["t", "--v", value]) else {
                    continue;
                };
                if e.kind() != clap::error::ErrorKind::ValueValidation {
                    continue;
                }
                let name = format!(
                    "{path} {} {value:?} ({:?})",
                    arg.get_id(),
                    arg.get_value_parser().type_id()
                );
                match crate::exit::Fail::from(e) {
                    crate::exit::Fail::Run(err) => {
                        refused += 1;
                        assert_eq!(err.exit_code(), 2, "{name}: {err}");
                        let json = crate::exit::error_json(&err);
                        assert_eq!(json["error"]["code"], 2, "{name}: {json}");
                        assert_eq!(json["error"]["kind"], "usage", "{name}: {json}");
                        let message = json["error"]["message"].as_str().unwrap_or_default();
                        assert!(!message.contains("invalid value"), "{name}: {json}");
                    }
                    crate::exit::Fail::Clap(e) => offenders.push(format!("{name}: {e}")),
                }
            }
        }
        assert!(offenders.is_empty(), "refused in clap's layout:\n{}", offenders.join("\n"));
        assert!(refused > 0, "no typed parser refused anything; the probe values are stale");
    }
}
