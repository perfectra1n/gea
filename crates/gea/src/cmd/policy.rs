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
//!   [`DRY_RUN_REFUSED`] with the reason, and any flag under which it only reads.
//! - It is a list that drains through `support::page::Window`: add it to [`PAGED`].
//! - It waits for something behind a flag: `--follow` (id `follow`) is refused already; a flag
//!   with another id (`--watch`) gets its own `DRY_RUN_REFUSED_FLAGS` entry. A dry run of a
//!   write withholds what the wait would watch, so it would never finish;
//!   `support::poll::Ticker::start` refuses as a backstop. A leaf that only reads and watches
//!   (`run watch`) needs nothing: its dry run is the read.

use clap::ArgMatches;
use clap::parser::ValueSource;
use gitea_core::error::Result;

use super::support::usage;
use crate::global::GlobalOpts;

/// A leaf `--dry-run` refuses, and why: it changes something that is neither an HTTP request
/// nor a `git` command, so neither seam that withholds writes can see it happen — unless one of
/// `unless` (clap argument ids) is given, which makes it a read.
#[derive(Debug, Clone, Copy)]
pub struct Refused {
    pub leaf: &'static str,
    /// Flags under which the leaf only reads: `browse -n`, `upgrade --check`.
    pub unless: &'static [&'static str],
    pub why: &'static str,
}

impl Refused {
    const fn always(leaf: &'static str, why: &'static str) -> Self {
        Self { leaf, unless: &[], why }
    }

    /// Whether this refusal is lifted by one of its `unless` flags.
    fn lifted(&self, matches: &ArgMatches) -> bool {
        self.unless.iter().any(|id| given(matches, id))
    }
}

/// Leaves `--dry-run` refuses. See [`Refused`].
pub const DRY_RUN_REFUSED: &[Refused] = &[
    Refused::always("alias delete", "it edits your aliases in config.toml"),
    Refused::always("alias import", "it edits your aliases in config.toml"),
    Refused::always("alias set", "it edits your aliases in config.toml"),
    Refused::always("auth git-credential", "it is a git credential helper; git runs it, not you"),
    Refused::always("auth import", "it stores a credential"),
    Refused::always("auth login", "it stores a credential"),
    Refused::always("auth logout", "it removes a stored credential"),
    Refused::always("auth switch", "it changes the active account in hosts.toml"),
    // `-n/--no-browser` only prints the URL.
    Refused { leaf: "browse", unless: &["no_browser"], why: "it opens a browser" },
    Refused::always("config set", "it edits config.toml"),
    Refused::always("config unset", "it edits config.toml"),
    Refused::always("issue attachment download", "it writes the attachments to disk"),
    Refused::always("pr attachment download", "it writes the attachments to disk"),
    Refused::always("release download", "it writes the assets to disk"),
    Refused::always("run download", "it writes the artifacts or the log archive to disk"),
    // `--check` only asks GitHub for the newest release.
    Refused { leaf: "upgrade", unless: &["check"], why: "it replaces the gea executable" },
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
    SELECT,
    Flag {
        id: "follow",
        spelled: "--follow",
        // Refused on reads too (`run logs --follow`): a follow is a stream that lasts as long as
        // the run, not a preview, and a dry run of `workflow run --follow` withholds the run.
        why: "a follow streams for as long as the run lasts, which a preview does not",
        elsewhere: &[],
    },
    IN_EDITOR,
];

/// `--select`, refused by a dry run and by `--no-input` alike: it asks which row to act on.
const SELECT: Flag = Flag {
    id: "select",
    spelled: "--select",
    why: "it asks which item to act on, and runs what you pick",
    elsewhere: &[],
};

/// `-e/--editor`, refused by a dry run and by `--no-input` alike.
const EDITOR: Flag = Flag {
    id: "editor",
    spelled: "--editor",
    why: "a dry run previews the command as typed",
    elsewhere: &[],
};

/// `pr review --in-editor`, which writes inline comments on the diff in an editor: refused by a
/// dry run and by `--no-input`, like [`EDITOR`].
const IN_EDITOR: Flag = Flag {
    id: "in_editor",
    spelled: "--in-editor",
    why: "a dry run previews the command as typed",
    elsewhere: &[],
};

/// The flags that open an editor, which `--no-input` refuses, each with what to pass instead.
const EDITORS: &[(Flag, &str)] = &[
    (EDITOR, "pass the text with --body or --body-file instead"),
    (IN_EDITOR, "pass inline comments with --line or --comments-file instead"),
];

/// A leaf that only reads, unless one of `writes_with` (clap argument ids) is given.
#[derive(Debug, Clone, Copy)]
pub struct Reads {
    pub leaf: &'static str,
    /// Flags that turn the read into a write: `notification list --mark-read`.
    pub writes_with: &'static [&'static str],
}

impl Reads {
    const fn only(leaf: &'static str) -> Self {
        Self { leaf, writes_with: &[] }
    }
}

/// Leaves that read, and the flags that make each one write. Read, there is nothing for a dry
/// run to withhold, so `--dry-run` leaves the globals as it found them — a bare `--json` still
/// lists fields. Every other leaf (and every leaf given one of its `writes_with` flags) either
/// writes, with a case in the dry-run tests, or is refused; a test holds the whole command tree
/// to that.
pub const READ_ONLY: &[Reads] = &[
    Reads::only("activity"),
    Reads::only("admin adopt list"),
    Reads::only("admin cron list"),
    Reads::only("admin email search"),
    Reads::only("admin org list"),
    Reads::only("admin repo list"),
    Reads::only("admin runner list"),
    Reads::only("admin user badge list"),
    Reads::only("admin user key list"),
    Reads::only("admin user list"),
    Reads::only("admin user view"),
    Reads::only("alias list"),
    Reads::only("auth export"),
    Reads::only("auth status"),
    Reads::only("auth token"),
    Reads::only("block list"),
    Reads::only("branch list"),
    Reads::only("branch protection list"),
    Reads::only("branch protection view"),
    Reads::only("branch view"),
    // Bare `gea ci [TARGET]` is `gea ci status`.
    Reads::only("ci"),
    Reads::only("ci logs"),
    Reads::only("ci status"),
    Reads::only("ci watch"),
    Reads::only("commit compare"),
    Reads::only("commit diff"),
    Reads::only("commit list"),
    Reads::only("commit pr"),
    Reads::only("commit status"),
    Reads::only("commit view"),
    Reads::only("completion"),
    Reads::only("config get"),
    Reads::only("config list"),
    Reads::only("config path"),
    Reads::only("deploy-key list"),
    Reads::only("deploy-key view"),
    Reads::only("doctor"),
    // A hidden spelling that only explains why there is no delete, then fails.
    Reads::only("git-hook delete"),
    Reads::only("git-hook list"),
    Reads::only("git-hook view"),
    // `gea help <topic>`: prints a page.
    Reads::only("help"),
    Reads::only("issue attachment list"),
    Reads::only("issue depends list"),
    Reads::only("issue list"),
    Reads::only("issue timeline"),
    Reads::only("issue view"),
    Reads::only("label export"),
    Reads::only("label list"),
    // `man --dir` writes files, and refuses a dry run itself; without it, it only prints.
    Reads { leaf: "man", writes_with: &["dir"] },
    Reads::only("milestone issues"),
    Reads::only("milestone list"),
    Reads::only("milestone view"),
    Reads::only("mirror list"),
    Reads::only("mirror status"),
    Reads::only("nodeinfo limits"),
    // `--mark-read` marks the listed threads read, one PATCH each.
    Reads { leaf: "notification list", writes_with: &["mark_read"] },
    // `--mark-read` marks the viewed thread read.
    Reads { leaf: "notification view", writes_with: &["mark_read"] },
    Reads::only("notification watch"),
    Reads::only("org list"),
    Reads::only("org member list"),
    Reads::only("org view"),
    Reads::only("package files"),
    Reads::only("package list"),
    Reads::only("package versions"),
    Reads::only("package view"),
    Reads::only("pr attachment list"),
    Reads::only("pr checks"),
    Reads::only("pr diff"),
    Reads::only("pr files"),
    Reads::only("pr list"),
    Reads::only("pr review list"),
    Reads::only("pr review view"),
    Reads::only("pr status"),
    Reads::only("pr threads"),
    Reads::only("pr timeline"),
    Reads::only("pr view"),
    Reads::only("project list"),
    Reads::only("project view"),
    Reads::only("reaction list"),
    Reads::only("release list"),
    Reads::only("release view"),
    Reads::only("repo activity"),
    Reads::only("repo gitignore list"),
    Reads::only("repo gitignore view"),
    Reads::only("repo label-set list"),
    Reads::only("repo label-set view"),
    Reads::only("repo license list"),
    Reads::only("repo license view"),
    Reads::only("repo list"),
    Reads::only("repo view"),
    Reads::only("run artifacts"),
    Reads::only("run jobs"),
    Reads::only("run list"),
    Reads::only("run logs"),
    Reads::only("run runners"),
    Reads::only("run view"),
    Reads::only("run watch"),
    Reads::only("runner list"),
    Reads::only("runner view"),
    Reads::only("schema"),
    Reads::only("search code"),
    Reads::only("search issues"),
    Reads::only("search prs"),
    Reads::only("search repos"),
    Reads::only("search topics"),
    Reads::only("search users"),
    // Always refuses: the API cannot return a secret's value.
    Reads::only("secret get"),
    Reads::only("secret list"),
    Reads::only("status"),
    Reads::only("stopwatch status"),
    Reads::only("tag list"),
    Reads::only("tag protection list"),
    Reads::only("tag view"),
    Reads::only("team list"),
    Reads::only("team member list"),
    Reads::only("team repo list"),
    Reads::only("team view"),
    Reads::only("times list"),
    Reads::only("topic list"),
    Reads::only("transfer status"),
    Reads::only("user gpg-key list"),
    Reads::only("user gpg-key token"),
    Reads::only("user gpg-key view"),
    Reads::only("user list"),
    Reads::only("user ssh-key list"),
    Reads::only("user ssh-key view"),
    Reads::only("user stars"),
    Reads::only("user token list"),
    Reads::only("user view"),
    Reads::only("variable get"),
    Reads::only("variable list"),
    Reads::only("variable view"),
    Reads::only("webhook list"),
    Reads::only("webhook view"),
    Reads::only("wiki list"),
    Reads::only("wiki revisions"),
    Reads::only("wiki view"),
    Reads::only("workflow list"),
    Reads::only("workflow view"),
];

/// What a leaf does, as far as a dry run is concerned. A leaf not yet classified is taken to
/// write, the side on which a mistake costs a preview rather than a promise.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Effect {
    /// Listed in [`READ_ONLY`] and given none of its writing flags, or `gea api`/`gea web` with
    /// a reading method.
    ReadOnly,
    /// Anything else: a porcelain write, a write through `api` or `web`, a raw operation.
    #[default]
    MayWrite,
}

impl Effect {
    /// The one classification, from the leaf's path, the flags [`READ_ONLY`] says turn a read
    /// into a write, and, for `api` and `web`, their own arguments: those two are reads or writes by their method, which is decided by the very
    /// function each uses to send the request (`-X`, a positional method, or `-f`/`-F`/`--input`
    /// implying POST). A method that does not parse counts as a write; the command refuses it.
    pub fn of(leaf: &str, matches: &ArgMatches, globals: &GlobalOpts) -> Self {
        use clap::FromArgMatches;
        let method = match leaf {
            "api" => crate::api::ApiArgs::from_arg_matches(matches)
                .ok()
                .and_then(|a| crate::api::method(&a, globals).ok()),
            "web" => crate::web::WebArgs::from_arg_matches(matches)
                .ok()
                .and_then(|a| crate::web::method(&a).ok()),
            _ => {
                // A read, or a refused leaf whose flag makes it one (`browse -n`).
                let reads = READ_ONLY
                    .iter()
                    .find(|r| r.leaf == leaf)
                    .is_some_and(|r| !r.writes_with.iter().any(|id| given(matches, id)))
                    || DRY_RUN_REFUSED.iter().any(|r| r.leaf == leaf && r.lifted(matches));
                return if reads { Self::ReadOnly } else { Self::MayWrite };
            }
        };
        let reads = method
            .and_then(|m| m.parse::<gitea_core::http::Method>().ok())
            .is_some_and(|m| gitea_core::dry_run::is_read(&m));
        if reads { Self::ReadOnly } else { Self::MayWrite }
    }
}

/// Leaves that honour `--page`. Anything else refuses it, because a list that ignored it would
/// print page 1 and let a script believe it had page 3.
pub const PAGED: &[&str] = &[
    "activity",
    "admin adopt list",
    "admin cron list",
    "admin email search",
    "admin org list",
    "admin runner list",
    "admin user key list",
    "admin user list",
    "block list",
    "branch list",
    "commit list",
    "deploy-key list",
    "issue list",
    "issue timeline",
    "label list",
    "milestone issues",
    "milestone list",
    "notification list",
    "org list",
    "org member list",
    "package versions",
    "pr list",
    "pr review list",
    "pr timeline",
    "release list",
    "reaction list",
    "repo activity",
    "repo gitignore list",
    "repo label-set list",
    "repo license list",
    "repo list",
    "run artifacts",
    "run list",
    "run runners",
    "runner list",
    "search issues",
    "search prs",
    "tag list",
    "webhook list",
];

/// `--select` with what it replaces or cannot work with: a picker is a person choosing, so
/// machine output (a bare `--json` included), a browser and "every page" have nothing to give it.
fn select_conflicts(matches: &ArgMatches, globals: &GlobalOpts) -> Result<()> {
    let clash = [
        // `--csv` is `--json` encoded differently; name whichever was typed.
        (globals.json.is_some(), globals.fields_flag()),
        (globals.jq.is_some(), "--jq"),
        (globals.template.is_some(), "--template"),
        (given(matches, "web"), "--web"),
        (globals.paginate, "--paginate"),
        // The list prints nothing to the file, and a follow-up does not write there either.
        (globals.output.is_some(), "--output"),
    ]
    .into_iter()
    .find_map(|(on, flag)| on.then_some(flag));
    match clash {
        Some(flag) => Err(usage(format!(
            "--select asks you to pick a row, so it cannot be combined with {flag}; drop one"
        ))),
        None => Ok(()),
    }
}

/// Refuse what `globals` asks of `leaf` that it cannot do. Called once, before the command runs.
pub fn check(leaf: &str, matches: &ArgMatches, globals: &GlobalOpts) -> Result<()> {
    if globals.dry_run {
        if let Some(refused) = DRY_RUN_REFUSED.iter().find(|r| r.leaf == leaf && !r.lifted(matches))
        {
            return Err(usage(format!(
                "--dry-run cannot preview `gea {leaf}`: {}. Run it without --dry-run.",
                refused.why
            )));
        }
        if let Some(flag) = DRY_RUN_REFUSED_FLAGS.iter().find(|f| f.applies_to(leaf, matches)) {
            return Err(usage(format!(
                "--dry-run cannot be combined with {}: {}",
                flag.spelled, flag.why
            )));
        }
    }
    if globals.no_input
        && let Some((flag, instead)) = EDITORS.iter().find(|(f, _)| f.applies_to(leaf, matches))
    {
        return Err(usage(format!(
            "--no-input cannot be combined with {}; {instead}",
            flag.spelled
        )));
    }
    if SELECT.applies_to(leaf, matches) {
        select_conflicts(matches, globals)?;
    }
    if globals.no_input && SELECT.applies_to(leaf, matches) {
        return Err(usage(
            "--no-input cannot be combined with --select, which asks you to pick; drop --select \
             to list, or name the item on the command line",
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
        globals.validate(Effect::of(&parsed.leaf_path(), parsed.leaf(), &globals))?;
        check(&parsed.leaf_path(), parsed.leaf(), &globals)
    }

    #[test]
    fn every_refused_leaf_exists_in_the_tree() {
        let leaves = crate::cli::leaf_paths(&crate::cli::command());
        for refused in DRY_RUN_REFUSED {
            assert!(leaves.iter().any(|l| l == refused.leaf), "{} is not a command", refused.leaf);
        }
        for leaf in PAGED {
            assert!(leaves.iter().any(|l| l == leaf), "{leaf} is not a command");
        }
    }

    /// Bug this prevents: a list in [`PAGED`] that accepts `--page` and prints page 1 anyway.
    /// Each serves two items; `--limit 1 --page 2` must show the second and only the second.
    #[test]
    fn every_newly_paged_list_shows_the_page_it_was_asked_for() {
        use crate::cmd::support::testing as t;
        let two = |a: &str, b: &str| t::one_page(&format!("[{a},{b}]"));
        let named =
            |key: &str| two(&format!(r#"{{"{key}":"one"}}"#), &format!(r#"{{"{key}":"two"}}"#));
        let routes = [
            (
                "/api/v1/repos/o/r/hooks",
                two(r#"{"id":1,"type":"one"}"#, r#"{"id":2,"type":"two"}"#),
            ),
            (
                "/api/v1/repos/o/r/keys",
                two(r#"{"id":1,"title":"one"}"#, r#"{"id":2,"title":"two"}"#),
            ),
            ("/api/v1/user/blocks", named("login")),
            ("/api/v1/repos/o/r/issues/7/reactions", named("content")),
            ("/api/v1/admin/emails", named("email")),
            ("/api/v1/admin/unadopted", t::one_page(r#"["one","two"]"#)),
            ("/api/v1/admin/cron", named("name")),
            ("/api/v1/admin/users", named("login")),
            ("/api/v1/admin/orgs", named("username")),
            (
                "/api/v1/repos/o/r/actions/runs",
                t::one_page(
                    r#"{"total_count":2,"workflow_runs":[{"id":1,"display_title":"one"},{"id":2,"display_title":"two"}]}"#,
                ),
            ),
            (
                "/api/v1/admin/actions/runners",
                t::one_page(
                    r#"{"total_count":2,"runners":[{"id":1,"name":"one"},{"id":2,"name":"two"}]}"#,
                ),
            ),
            (
                "/api/v1/repos/o/r/actions/runners",
                t::one_page(
                    r#"{"total_count":2,"runners":[{"id":1,"name":"one"},{"id":2,"name":"two"}]}"#,
                ),
            ),
            (
                "/api/v1/repos/o/r/actions/artifacts",
                t::one_page(
                    r#"{"total_count":2,"artifacts":[{"id":1,"name":"one"},{"id":2,"name":"two"}]}"#,
                ),
            ),
        ];
        let fake = routes
            .into_iter()
            .fold(t::transport(), |f, (path, reply)| t::on(f, "GET", path, reply));
        let fake = std::sync::Arc::new(fake);
        for leaf in [
            &["webhook", "list"][..],
            &["deploy-key", "list"],
            &["block", "list"],
            &["reaction", "list", "--issue", "7"],
            &["admin", "email", "search"],
            &["admin", "adopt", "list"],
            &["admin", "cron", "list"],
            &["admin", "user", "list"],
            &["admin", "org", "list"],
            &["run", "list"],
            &["run", "runners"],
            &["runner", "list"],
            &["admin", "runner", "list"],
            &["run", "artifacts"],
        ] {
            let mut argv = leaf.to_vec();
            argv.extend(["--limit", "1", "--page", "2", "--jq", ".[] | tostring"]);
            let (result, out) = t::run_captured(&argv, fake.clone(), t::checkout);
            result.unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            assert!(out.contains("two") && !out.contains("one"), "{argv:?} printed {out:?}");
            assert_eq!(out.lines().count(), 1, "{argv:?} printed {out:?}");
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

        // Following is waiting, which a dry run cannot preview.
        for argv in [
            &["gea", "run", "logs", "1", "--follow", "--dry-run"][..],
            &["gea", "workflow", "run", "ci.yml", "--follow", "--dry-run"],
        ] {
            let e = check_argv(argv).unwrap_err();
            assert_eq!(e.exit_code(), 2, "{argv:?}");
            assert!(e.to_string().contains("--follow"), "{argv:?}: {e}");
        }
        check_argv(&["gea", "pr", "view", "1", "--dry-run"]).expect("so is a read");
    }

    /// `pr review --in-editor` opens an editor: a dry run cannot preview it and `--no-input`
    /// cannot allow it, the same as `-e`.
    #[test]
    fn in_editor_is_refused_under_dry_run_and_no_input() {
        let base = ["gea", "pr", "review", "1", "--in-editor", "-c"];
        let with = |extra: &str| {
            let mut argv = base.to_vec();
            argv.push(extra);
            check_argv(&argv)
        };
        let e = with("--dry-run").unwrap_err();
        assert!(e.to_string().contains("--in-editor"), "{e}");
        let e = with("--no-input").unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("--in-editor") && e.to_string().contains("--line"), "{e}");
        check_argv(&base).expect("allowed otherwise");
    }

    /// Bug this prevents: `gea auth export --web --dry-run` being refused for opening a browser
    /// it never opens. A refused flag is keyed by meaning, and every leaf carrying its id either
    /// has that meaning (its help says so) or is listed as meaning something else.
    #[test]
    fn a_refused_flag_is_refused_only_where_it_means_what_the_refusal_says() {
        let mut leaves = Vec::new();
        collect_commands(&crate::cli::command(), String::new(), &mut leaves);
        // A word a leaf's help for each flag contains when it has the meaning refused.
        const MEANINGS: &[(&str, &str)] = &[
            ("web", "browser"),
            ("editor", "the editor"),
            ("select", "Pick one"),
            ("follow", "Follow"),
            ("in_editor", "your editor"),
        ];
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

    /// Bug this prevents: a refused flag naming no argument any command has (a `--follow` was
    /// listed before any command took one), which reads as a rule and enforces nothing. Every
    /// entry must match a real argument, with its meaning, on at least one leaf.
    #[test]
    fn every_refused_flag_names_a_real_argument() {
        let mut leaves = Vec::new();
        collect_commands(&crate::cli::command(), String::new(), &mut leaves);
        for flag in DRY_RUN_REFUSED_FLAGS {
            let found = leaves.iter().any(|(leaf, cmd)| {
                !flag.elsewhere.contains(&leaf.as_str())
                    && cmd.get_arguments().any(|a| {
                        a.get_id() == flag.id
                            && a.get_long().is_some_and(|l| format!("--{l}") == flag.spelled)
                    })
            });
            assert!(found, "{} is refused but no command has it", flag.spelled);
        }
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

    fn validated(words: &[&str]) -> Result<GlobalOpts> {
        let argv: Vec<std::ffi::OsString> = words.iter().map(Into::into).collect();
        let parsed = Parsed::from_argv(&argv).unwrap_or_else(|_| panic!("{words:?} parses"));
        let mut globals = parsed.globals();
        globals.validate(Effect::of(&parsed.leaf_path(), parsed.leaf(), &globals))?;
        Ok(globals)
    }

    /// Bug this prevents: `gea api user --dry-run --jq .login` losing its `--jq` to a report
    /// that a GET never produces, and `--csv`/`-t` being refused, because `api` and `web` were
    /// classified as writes whatever their method.
    #[test]
    fn api_and_web_are_reads_or_writes_by_their_method() {
        use crate::session::Report;
        let g = validated(&["gea", "api", "user", "--dry-run", "--jq", ".login"]).unwrap();
        assert_eq!((g.report, g.jq.as_deref()), (Report::Text, Some(".login")));
        validated(&["gea", "api", "user", "--dry-run", "--csv", "login"]).expect("--csv");
        validated(&["gea", "api", "user", "--dry-run", "-t", "{{.login}}"]).expect("-t");
        validated(&["gea", "api", "-X", "HEAD", "user", "--dry-run", "--jq", "."]).expect("HEAD");
        let g =
            validated(&["gea", "web", "GET", "o/r/projects", "--dry-run", "--jq", "."]).unwrap();
        assert_eq!(g.jq.as_deref(), Some("."), "web GET is a read");

        // A write, explicit or implied by a field, keeps the report's claim on --jq.
        for words in [
            &["gea", "api", "-X", "POST", "repos/o/r/labels", "--dry-run", "--jq", "."][..],
            &["gea", "api", "repos/o/r/labels", "-f", "name=bug", "--dry-run", "--jq", "."],
            &["gea", "web", "POST", "o/r/projects/3/12/move", "--dry-run", "--jq", "."],
        ] {
            let g = validated(words).unwrap();
            assert_eq!(
                (g.report, g.jq),
                (Report::Json { jq: Some(".".into()) }, None),
                "{words:?}"
            );
        }
        let e = validated(&["gea", "api", "-X", "DELETE", "repos/o/r", "--dry-run", "--csv", "a"])
            .expect_err("a write's report cannot be CSV");
        assert_eq!(e.exit_code(), 2);
        // `-f` with `--paginate` stays a GET (see `api::method_for`), so it is a read.
        validated(&[
            "gea",
            "api",
            "repos/o/r/issues",
            "-f",
            "state=open",
            "--paginate",
            "--dry-run",
            "-t",
            "x",
        ])
        .expect("a paginated GET with query fields is a read");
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
