//! Which global behaviours each command takes part in, decided before it runs.
//!
//! `--dry-run`, `--page` and `--no-input` are global flags, so clap accepts them on every
//! command. Most commands need nothing from this module — a dry run is enforced by the transport
//! and git seams, not by the command — but a few cannot honour a flag, and the answer to that
//! is a usage error naming why, never a flag that is silently ignored. Those answers are all
//! here, keyed by the leaf path a user types, so they can be read (and reviewed) as one table.
//!
//! # Adding a command
//!
//! - It changes things only through the API or `git`: nothing to do here.
//! - It changes something else — a file, `config.toml`, the keyring, a browser — add it to
//!   [`DRY_RUN_REFUSED`] with the reason.
//! - It is a list that drains through `support::page::Window`: add it to [`PAGED`].

use clap::ArgMatches;
use clap::parser::ValueSource;
use gitea_core::error::Result;

use super::support::usage;
use crate::global::GlobalOpts;

/// Leaves `--dry-run` refuses, and why: each changes something that is neither an HTTP request
/// nor a `git` command, so neither seam that withholds writes can see it happen.
pub const DRY_RUN_REFUSED: &[(&str, &str)] = &[
    ("alias delete", "it edits your aliases in config.toml"),
    ("alias import", "it edits your aliases in config.toml"),
    ("alias set", "it edits your aliases in config.toml"),
    ("auth git-credential", "it is a git credential helper; git runs it, not you"),
    ("auth import", "it stores a credential"),
    ("auth login", "it stores a credential"),
    ("auth logout", "it removes a stored credential"),
    ("auth switch", "it changes the active account in hosts.toml"),
    ("browse", "it opens a browser"),
    ("config set", "it edits config.toml"),
    ("config unset", "it edits config.toml"),
    ("release download", "it writes the assets to disk"),
    ("upgrade", "it replaces the gea executable"),
];

/// A per-command flag a global behaviour cannot coexist with.
///
/// Keyed by what the flag *means*, not only by its name: `--web` opens a browser on most
/// commands, but on `auth export` it picks which credential to export. `elsewhere` lists the
/// leaves where the same id means something else, and a test holds every other leaf with that
/// id to the meaning (`browser` in its help, for `--web`; see `MEANINGS` in the tests).
#[derive(Debug, Clone, Copy)]
struct Flag {
    /// The clap argument id, which for a derived `pub web: bool` is `web`.
    id: &'static str,
    spelled: &'static str,
    why: &'static str,
    /// Leaves where `id` means something else, and is not refused.
    elsewhere: &'static [&'static str],
}

impl Flag {
    fn applies_to(&self, leaf: &str, matches: &ArgMatches) -> bool {
        !self.elsewhere.contains(&leaf) && given(matches, self.id)
    }
}

/// Flags `--dry-run` refuses on any command: each hands control to something a dry run cannot
/// preview.
const DRY_RUN_REFUSED_FLAGS: &[Flag] = &[
    Flag {
        id: "web",
        spelled: "--web",
        why: "it opens a browser instead of sending anything",
        // A web *session*, on commands that refuse a dry run as a whole anyway.
        elsewhere: &["auth export", "auth import", "auth login"],
    },
    EDITOR,
    Flag {
        id: "follow",
        spelled: "--follow",
        why: "there would be nothing to follow",
        elsewhere: &[],
    },
];

/// `-e/--editor`, refused by a dry run and by `--no-input` alike.
const EDITOR: Flag = Flag {
    id: "editor",
    spelled: "--editor",
    why: "a dry run previews the command as typed",
    elsewhere: &[],
};

/// Leaves that honour `--page`. Anything else refuses it, because a list that ignored it would
/// print page 1 and let a script believe it had page 3.
pub const PAGED: &[&str] = &[
    "issue list",
    "label list",
    "milestone issues",
    "milestone list",
    "org list",
    "org member list",
    "release list",
];

/// Refuse what `globals` asks of `leaf` that it cannot do. Called once, before the command runs.
pub fn check(leaf: &str, matches: &ArgMatches, globals: &GlobalOpts) -> Result<()> {
    if globals.dry_run {
        if let Some((_, why)) = DRY_RUN_REFUSED.iter().find(|(l, _)| *l == leaf) {
            return Err(usage(format!(
                "--dry-run cannot preview `gea {leaf}`: {why}. Run it without --dry-run."
            )));
        }
        if let Some(flag) = DRY_RUN_REFUSED_FLAGS.iter().find(|f| f.applies_to(leaf, matches)) {
            return Err(usage(format!(
                "--dry-run cannot be combined with {}: {}",
                flag.spelled, flag.why
            )));
        }
    }
    if globals.no_input && EDITOR.applies_to(leaf, matches) {
        return Err(usage(
            "--no-input cannot be combined with --editor; pass the text with --body or \
             --body-file instead",
        ));
    }
    if globals.page.is_some() && !PAGED.contains(&leaf) {
        return Err(usage(format!(
            "`gea {leaf}` does not take --page; use --limit to choose how many items to show"
        )));
    }
    Ok(())
}

/// Whether the argument `id` was typed on the command line (not defaulted, not absent).
fn given(matches: &ArgMatches, id: &str) -> bool {
    matches.ids().any(|i| i.as_str() == id)
        && matches.value_source(id) == Some(ValueSource::CommandLine)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Parsed;

    fn check_argv(words: &[&str]) -> Result<()> {
        let argv: Vec<std::ffi::OsString> = words.iter().map(Into::into).collect();
        let parsed = Parsed::from_argv(&argv).unwrap_or_else(|_| panic!("{words:?} parses"));
        let mut globals = parsed.globals();
        globals.validate()?;
        check(&parsed.leaf_path(), parsed.leaf(), &globals)
    }

    #[test]
    fn every_refused_leaf_exists_in_the_tree() {
        let mut leaves = Vec::new();
        collect(&crate::cli::command(), String::new(), &mut leaves);
        for (leaf, _) in DRY_RUN_REFUSED {
            assert!(leaves.iter().any(|l| l == leaf), "{leaf} is not a command");
        }
        for leaf in PAGED {
            assert!(leaves.iter().any(|l| l == leaf), "{leaf} is not a command");
        }
    }

    fn collect(cmd: &clap::Command, path: String, out: &mut Vec<String>) {
        let mut children = cmd.get_subcommands().peekable();
        if children.peek().is_none() {
            out.push(path);
            return;
        }
        for sub in children {
            let next = if path.is_empty() {
                sub.get_name().to_owned()
            } else {
                format!("{path} {}", sub.get_name())
            };
            collect(sub, next, out);
        }
    }

    #[test]
    fn a_dry_run_refuses_what_it_cannot_withhold_and_names_why() {
        let e = check_argv(&["gea", "config", "set", "editor", "vi", "--dry-run"]).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("config.toml"), "{e}");

        let e = check_argv(&["gea", "pr", "view", "1", "--web", "--dry-run"]).unwrap_err();
        assert!(e.to_string().contains("--web"), "{e}");

        check_argv(&["gea", "issue", "close", "4", "--dry-run"]).expect("an API write is fine");
        check_argv(&["gea", "pr", "view", "1", "--dry-run"]).expect("so is a read");
    }

    /// Bug this prevents: `gea auth export --web --dry-run` being refused for opening a browser
    /// it never opens. A refused flag is keyed by meaning, and every leaf carrying its id either
    /// has that meaning (its help says so) or is listed as meaning something else.
    #[test]
    fn a_refused_flag_is_refused_only_where_it_means_what_the_refusal_says() {
        let mut leaves = Vec::new();
        collect_commands(&crate::cli::command(), String::new(), &mut leaves);
        // A word a leaf's help for each flag contains when it has the meaning refused.
        const MEANINGS: &[(&str, &str)] =
            &[("web", "browser"), ("editor", "$EDITOR"), ("follow", "follow")];
        for flag in DRY_RUN_REFUSED_FLAGS {
            let meaning = MEANINGS.iter().find(|(id, _)| *id == flag.id).map(|(_, m)| *m);
            let meaning = meaning.unwrap_or_else(|| panic!("no meaning recorded for {}", flag.id));
            for (leaf, cmd) in &leaves {
                let Some(arg) = cmd.get_arguments().find(|a| a.get_id() == flag.id) else {
                    continue;
                };
                let help = arg.get_help().map(ToString::to_string).unwrap_or_default();
                assert!(
                    flag.elsewhere.contains(&leaf.as_str()) || help.contains(meaning),
                    "`gea {leaf}` has {} meaning {help:?}: list it in `elsewhere`, or rename it",
                    flag.spelled
                );
            }
        }
        check_argv(&["gea", "auth", "export", "--web", "--dry-run"])
            .expect("--web here is a session");
    }

    fn collect_commands(cmd: &clap::Command, path: String, out: &mut Vec<(String, clap::Command)>) {
        for sub in cmd.get_subcommands() {
            let next = if path.is_empty() {
                sub.get_name().to_owned()
            } else {
                format!("{path} {}", sub.get_name())
            };
            out.push((next.clone(), sub.clone()));
            collect_commands(sub, next, out);
        }
    }

    #[test]
    fn no_input_refuses_an_explicit_editor() {
        let e = check_argv(&["gea", "issue", "comment", "4", "-e", "--no-input"]).unwrap_err();
        assert!(e.to_string().contains("--editor"), "{e}");
    }

    #[test]
    fn page_is_refused_where_it_would_be_ignored() {
        let e = check_argv(&["gea", "pr", "view", "1", "--page", "2"]).unwrap_err();
        assert!(e.to_string().contains("--page"), "{e}");
    }
}
