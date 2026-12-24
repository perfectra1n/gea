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
pub mod glob;
pub mod merge_style;
pub mod open_enum;
pub mod principal;
pub mod refname;
pub mod refusal;
pub mod repo;
pub mod repo_kind;
pub mod rev;
pub mod scope;
pub mod select;
pub mod state;
pub mod switch;
pub mod team_unit;
pub mod url;
pub mod user;
pub mod vocab;
pub mod when;
pub mod yes;

pub use actions::{ActionsOutcome, Conclusion, RunStatus, RunStatusFilter, Verdict};
pub use color::ColorEdit;
pub use dotenv::{DotEnv, Entry, parse_dotenv};
pub use duration::MirrorInterval;
pub use glob::PathGlob;
pub use merge_style::MergeStyleUnit;
pub use open_enum::{OpenEnumParser, known_enum, open_enum};
pub use principal::{Principal, TeamRef};
pub use refname::RefName;
pub use refusal::{Refusal, refusing};
pub use repo::{DefaultOwner, RepoArg};
pub use repo_kind::{RepoKind, RepoKindArgs, Visibility, VisibilityArgs};
pub use rev::{LocalRev, RevArg};
pub use scope::OwnerScope;
pub use select::{PrRef, PrSelector};
pub use state::{
    IssueKind, OpenClosed, PrState, PrStateFilter, SortOrder, StateFilter, SubjectKind, ThreadState,
};
pub use switch::Switch;
pub use team_unit::{TeamUnit, UnitGrant, UnitLevel};
pub use url::{CloneUrl, CredentialRisk, credential_risks};
pub use user::{UserArg, resolve_users};
pub use vocab::{
    HookContentType, LockReason, PackageType, PrSort, RepoSort, RunnerStatus, UserSort,
};
pub use when::{CalendarDay, Deadline, DueDay, EndBound, TimeBound, check_window};
pub use yes::YesArg;

/// Text around and inside an address, with multi-byte characters (curly quotes, arrows, `é`,
/// an emoji) at every boundary, for the tests that no argument panics its parser.
#[cfg(test)]
pub(crate) fn unicode_samples() -> Vec<String> {
    let marks = ["", "\u{201c}", "\u{201d}", "\u{2192}", "\u{e9}", "\u{1f600}", "\u{2019}"];
    let shapes = [
        "https://ada:s3cret@forge.test/o/r/pulls/1#issuecomment-2",
        "x://y",
        "://",
        "a:b@c/d/e",
        "https://h/o/r/@x",
        "//ada:pw@h/o",
        "o/r:branch",
        "#3",
        "ci.yml",
    ];
    let mut out = Vec::new();
    for shape in shapes {
        for mark in marks {
            out.push(format!("{mark}{shape}{mark}"));
        }
        for (i, _) in shape.char_indices().chain([(shape.len(), ' ')]) {
            for mark in marks {
                out.push(format!("{}{mark}{}", &shape[..i], &shape[i..]));
            }
        }
    }
    out
}

/// A command-line value that names what a command acts on (a repository, a pull request, a run),
/// and with it, maybe, the instance it is on: what settles a host only guessed
/// ([`crate::runtime::Runtime::new`]). Every type a target is parsed into implements it, and
/// [`crate::cli`] reads the host of each value of such a type; free text never names one.
pub trait NamesATarget {
    /// The instance the value names (`HOST` of `HOST/owner/name`, a URL's `host[/subpath]`).
    fn named_host(&self) -> Option<String>;
}

impl NamesATarget for RepoArg {
    fn named_host(&self) -> Option<String> {
        self.host().map(str::to_owned)
    }
}

impl NamesATarget for PrSelector {
    fn named_host(&self) -> Option<String> {
        match self.named() {
            PrRef::Url(url) => url.site().map(str::to_owned),
            PrRef::Number(_) | PrRef::Branch(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    /// Bug this prevents: an address whose password holds spaces refused with the value quoted,
    /// the masking unable to tell where the password ends, so part of it was printed. A value
    /// holding an address that cannot be read safely is refused unquoted, by every parser.
    #[test]
    fn no_parser_quotes_an_address_it_cannot_read() {
        for text in [
            "https://ada:my long s3cret@forge.test/o/r/pulls/1",
            "o/r:https://ada:my long s3cret@forge.test/x",
            "see https://ada:my long s3cret@forge.test/o/r/ci.yml",
            "https://ada:my long s3cret@forge.test/o/r/pulls/1#issuecomment-2",
        ] {
            let said: Vec<String> = [
                text.parse::<super::PrSelector>().err().map(|e| e.to_string()),
                text.parse::<crate::cmd::ci::target::Target>().err().map(|e| e.to_string()),
                text.parse::<crate::cmd::browse::Target>().err().map(|e| e.to_string()),
                super::refname::head_branch(text).err().map(|e| e.to_string()),
                super::refname::branch(text).err().map(|e| e.to_string()),
                crate::cmd::workflow::workflow_arg(text).err().map(|e| e.to_string()),
                crate::cmd::workflow::workflow_file_arg(text).err().map(|e| e.to_string()),
                crate::cmd::pr::threads::CommentRef::parse(text).err().map(|e| e.to_string()),
            ]
            .into_iter()
            .flatten()
            .collect();
            assert!(!said.is_empty(), "{text}: nothing refused it");
            for e in said {
                assert!(!e.contains("s3cret") && !e.contains("long"), "{text}: {e}");
            }
        }
    }

    /// Bug this prevents: an address with an `@` after its `://` that a finer reading took for
    /// no userinfo (`https://ada:2024#Winter@…`, a fragment to a parser) or quoted in part. Any
    /// value with a `://` (or starting `//`) and an `@` after it is refused by every argument
    /// parser, unquoted, a pull request URL with a userinfo included.
    #[test]
    fn every_parser_refuses_an_address_with_an_at_unquoted() {
        for text in [
            "https://ada:my p/ss@forge.test/o/r",
            "x=https://ada:2024#Winter@forge.test/o/r",
            "https://ada:s3cret@forge.test/o/r/pulls/1",
            "//ada:s3cret@forge.test/o/r/pulls/1",
            "https://forge.test/o/r/pulls/1#issuecomment-2@x",
            "//ada:my p/ss@forge.test/o/r x://y",
            // Wherever the `//` stands: after `x=`, mid-text, in punctuation.
            "x=//ada:my p/ss@h/o",
            "see //ada:my long s3cret@forge.test/o/r",
            "o/r:(//ada:my p/ss@h/x)",
        ] {
            let said = [
                ("pr", text.parse::<super::PrSelector>().err().map(|e| e.to_string())),
                ("ci", text.parse::<crate::cmd::ci::target::Target>().err().map(|e| e.to_string())),
                ("browse", text.parse::<crate::cmd::browse::Target>().err().map(|e| e.to_string())),
                ("--head", super::refname::head_branch(text).err().map(|e| e.to_string())),
                (
                    "workflow file",
                    crate::cmd::workflow::workflow_file_arg(text).err().map(|e| e.to_string()),
                ),
                (
                    "comment",
                    crate::cmd::pr::threads::CommentRef::parse(text).err().map(|e| e.to_string()),
                ),
                ("--base", super::refname::branch(text).err().map(|e| e.to_string())),
                ("ref", text.parse::<super::RefName>().err().map(|e| e.to_string())),
                (
                    "an id",
                    super::refusing::<gitea_core::types::ids::IssueIndex>(text)
                        .err()
                        .map(|e| e.to_string()),
                ),
            ];
            for (parser, e) in said {
                let e = e.unwrap_or_else(|| panic!("{parser} took {text:?}"));
                assert!(e.contains("holds an address with an '@'"), "{parser} {text}: {e}");
                for secret in ["forge.test", "my p", "s3cret", "2024", "h/o", "h/x"] {
                    assert!(!e.contains(secret), "{parser} {text}: {e}");
                }
            }
        }
    }

    /// Bug this prevents: a value clap refused, through any parser, ours or clap's own, or as
    /// an argument no command takes, printed back with an address's password in it. Every such
    /// refusal of a value with an `@` after a `://` is unquoted.
    #[test]
    fn no_refused_command_line_quotes_an_address_with_an_at() {
        let text = "https://ada:my p/ss@forge.test/o/r";
        for argv in [
            &["pr", "create", "--base", text][..],
            &["issue", "list", "--limit", text],
            &["issue", "view", text],
            &["pr", "list", "--state", text],
            &["label", "create", "x", "--color", text],
            &["repo", "migrate", text],
            &["pr", "view", "1", text],
            &["release", "view", text],
            &["issue", "create", "--title", "t", "--deadline", text],
        ] {
            let words: Vec<std::ffi::OsString> =
                std::iter::once("gea").chain(argv.iter().copied()).map(Into::into).collect();
            let said = match crate::cli::Parsed::from_argv(&words) {
                Ok(_) => continue,
                Err(crate::exit::Fail::Run(e)) => {
                    gitea_core::error::render::render(&e, gitea_core::error::render::Color::Never)
                }
                Err(crate::exit::Fail::Clap(e)) => e.render().to_string(),
            };
            assert!(!said.contains("my p") && !said.contains("forge.test"), "{argv:?}: {said}");
        }
    }

    /// Bug this prevents: a multi-byte character just before a `://` in an argument
    /// (`\u{201c}https://…`) panicking the parser that read it. Every parser that reads an
    /// argument as a possible address takes every text without a panic.
    #[test]
    fn no_argument_text_panics_its_parser() {
        for text in super::unicode_samples() {
            let _ = text.parse::<super::PrSelector>();
            let _ = text.parse::<crate::cmd::ci::target::Target>();
            let _ = text.parse::<crate::cmd::browse::Target>();
            let _ = super::refname::head_branch(&text);
            let _ = super::refname::branch(&text);
            let _ = crate::cmd::workflow::workflow_arg(&text);
            let _ = crate::cmd::workflow::workflow_file_arg(&text);
            let _ = crate::cmd::pr::threads::CommentRef::parse(&text);
        }
    }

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

    /// Every argument of `cmd` and its subcommands, with the path of subcommand names that
    /// reaches it.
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

    /// Every argument of every command but `gea raw`'s generated leaves, which are built only
    /// when a command line names one.
    fn built_arguments() -> Vec<(String, clap::Arg)> {
        let mut out = Vec::new();
        let mut cmd = crate::cli::command();
        cmd.build();
        walk(&cmd, "gea", &mut out);
        out
    }

    /// Every argument of every command, `gea raw`'s generated leaves included, with the path of
    /// subcommand names that reaches it.
    fn every_argument() -> Vec<(String, clap::Arg)> {
        let mut out = built_arguments();
        // `gea raw` builds only the leaf a command line names, so each leaf is built on its own.
        for op in gitea_client::meta::OPS {
            let leaf = gea_raw::build::leaf_command(op);
            walk(&leaf, &format!("gea raw {} {}", op.group, op.command), &mut out);
        }
        out
    }

    /// Bug this prevents: a user-valued argument typed `String`, where `@me` reaches the server
    /// as a login called `@me` instead of the authenticated user. An argument whose value names
    /// or whose name says it holds a user must parse as [`super::UserArg`], which is what resolves
    /// `@me`; `gea raw` and `gea api` pass values through as the API spells them, so they are
    /// not held to it. An `OWNER` is held to it too: it may be an organization, but `@me` is a
    /// user, so it can always be the authenticated one. A [`super::Principal`] (a user or an
    /// `ORG/TEAM`, as a reviewer is) passes: its user half is a `UserArg`.
    #[test]
    fn every_user_valued_argument_is_a_user_arg() {
        const USER_VALUES: &[&str] = &["USER", "LOGIN", "USERNAME", "OWNER"];
        const USER_IDS: &[&str] = &[
            "user",
            "username",
            "login",
            "assignee",
            "assignees",
            "reviewer",
            "reviewers",
            "author",
            "actor",
        ];
        // Each with the reason it is not a `UserArg`.
        let allowed: &[(&str, &str)] = &[
            ("gea g:login", "picks a saved account before there is a token to ask who @me is"),
            ("gea g:sudo", "names someone else to act as; acting as yourself is no --sudo"),
            ("gea mirror add username", "a credential on the mirrored host, not on this one"),
            ("gea repo migrate auth_user", "a credential on the source forge, not on this one"),
            ("gea admin user create username", "names an account that does not exist yet"),
        ];
        let resolves_me =
            [std::any::TypeId::of::<super::UserArg>(), std::any::TypeId::of::<super::Principal>()];
        let mut offenders = Vec::new();
        for (path, arg) in built_arguments() {
            if path.starts_with("gea raw")
                || path.starts_with("gea api")
                || !arg.get_action().takes_values()
            {
                continue;
            }
            let id = arg.get_id().as_str();
            let user_valued = USER_IDS.contains(&id)
                || arg
                    .get_value_names()
                    .into_iter()
                    .flatten()
                    .any(|v| USER_VALUES.contains(&v.as_str()));
            let parsed = arg.get_value_parser().type_id();
            if !user_valued || resolves_me.iter().any(|t| parsed == *t) {
                continue;
            }
            let at = format!("{path} {id}");
            if !allowed.iter().any(|(a, _)| *a == at) {
                offenders.push(at);
            }
        }
        assert!(offenders.is_empty(), "user-valued arguments not typed UserArg: {offenders:#?}");
    }

    /// `arg` alone on a command of its own, named as it is on its command line, so a refusal of a
    /// value is all that can go wrong parsing it.
    fn probe(arg: &clap::Arg) -> (clap::Command, Vec<std::ffi::OsString>) {
        let mut alone = clap::Arg::new(arg.get_id().clone())
            .allow_hyphen_values(true)
            .num_args(1)
            .value_parser(arg.get_value_parser().clone());
        if let Some(names) = arg.get_value_names() {
            alone = alone.value_names(names.iter().cloned());
        }
        let flag = match (arg.get_long(), arg.get_short()) {
            (Some(long), _) => {
                alone = alone.long(long.to_owned());
                Some(format!("--{long}"))
            }
            (None, Some(short)) => {
                alone = alone.short(short);
                Some(format!("-{short}"))
            }
            (None, None) => None,
        };
        let cmd = clap::Command::new("t").arg(alone);
        (cmd, flag.into_iter().map(Into::into).collect())
    }

    /// Bug this prevents: a value refused in clap's layout (`error: invalid value 'x' for
    /// '--limit <N>': invalid digit found in string`) and outside `GEA_ERROR_FORMAT=json`, whether
    /// a parser of ours refused it or one of clap's own: a number, a path, a boolean, a closed set
    /// of possible values, or text that is not UTF-8. Every argument of every command, `gea api`'s
    /// and `gea raw`'s included, is fed values some parser refuses; each refusal must come back as
    /// `gea`'s own usage error, exit 2, in text and in JSON alike, and one clap worded names the
    /// argument it refused.
    #[test]
    fn every_refused_value_is_a_gea_usage_error() {
        let mut invalid: Vec<std::ffi::OsString> = [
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
            // Text that is not ASCII, at the start, in the middle and at the end of a value: a
            // parser that slices by byte offset panics on one of these instead of refusing it.
            "1\u{a0}h",
            "\u{a0}",
            "é",
            "1é",
            "é1",
            "#\u{a0}1",
            "1h\u{2009}25m",
            "日本/語",
            "10\u{a0}GiB",
        ]
        .into_iter()
        .map(Into::into)
        .collect();
        #[cfg(unix)]
        invalid.push(
            <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(b"\xff\xfe")
                .to_os_string(),
        );

        let mut offenders = Vec::new();
        let mut refused = 0;
        for (path, arg) in every_argument() {
            if !arg.get_action().takes_values() {
                continue;
            }
            let (cmd, flag) = probe(&arg);
            let shown = cmd.get_arguments().next().map(ToString::to_string).unwrap_or_default();
            for value in &invalid {
                let argv = std::iter::once("t".into()).chain(flag.iter().cloned());
                let Err(e) = cmd.clone().try_get_matches_from(argv.chain([value.clone()])) else {
                    continue;
                };
                let name = format!("{path} {shown} {value:?}");
                // A parser of ours words its own refusal; clap names no argument for text that is
                // not UTF-8, so neither can the rewording.
                let unnamed = super::Refusal::in_clap(&e).is_some()
                    || e.kind() == clap::error::ErrorKind::InvalidUtf8;
                match crate::exit::Fail::from(e) {
                    crate::exit::Fail::Run(err) => {
                        refused += 1;
                        assert_eq!(err.exit_code(), 2, "{name}: {err}");
                        let json = crate::exit::error_json(&err);
                        assert_eq!(json["error"]["code"], 2, "{name}: {json}");
                        assert_eq!(json["error"]["kind"], "usage", "{name}: {json}");
                        let message = json["error"]["message"].as_str().unwrap_or_default();
                        assert!(!message.contains("invalid value"), "{name}: {json}");
                        assert!(unnamed || message.contains(&shown), "{name} is not named: {json}");
                    }
                    crate::exit::Fail::Clap(e) => offenders.push(format!("{name}: {e}")),
                }
            }
        }
        assert!(offenders.is_empty(), "refused in clap's layout:\n{}", offenders.join("\n"));
        assert!(refused > 0, "no parser refused anything; the probe values are stale");
    }
}
