//! The derive root: every command `gea` parses outside layer 2, and the checks that run between
//! parsing a command line and running it.
//!
//! It lives in the library rather than in `main.rs` because three commands need the whole tree
//! as data — `gea help` renders another command's help, `gea man` writes a page per command,
//! `gea schema` walks every leaf — and a type private to the binary cannot be reached from a
//! command module. `main.rs` keeps only the two-phase dispatch.

use std::collections::BTreeSet;
use std::ffi::OsString;

use clap::{ArgMatches, CommandFactory, FromArgMatches, Parser, Subcommand};
use gitea_core::error::{Result, usage};

use crate::global::{self, GlobalOpts};
use crate::{ABOUT, LONG_ABOUT};

#[derive(Parser)]
#[command(name = "gea", about = ABOUT, long_about = LONG_ABOUT, disable_help_subcommand = true)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Subcommand)]
pub enum Cmd {
    /// Call any Gitea REST endpoint by path
    #[command(long_about = API_LONG_ABOUT)]
    Api(crate::api::ApiArgs),

    /// Call a route under the instance's web root, with a signed-in session
    ///
    /// Layer 0: for the parts of Gitea that have no REST API at all. Listed after `api`
    /// because it is the rarer answer -- anything reachable under `/api/v1` should go there.
    Web(crate::web::WebArgs),

    /// Call any Gitea API operation directly
    ///
    /// Present so that `gea --help` lists it. Real `gea raw …` invocations never reach here:
    /// `peek` diverts them to the layer-2 root before this tree is built. The variant still
    /// forwards rather than panicking, so a shape `peek` has not thought of degrades to a
    /// slightly slower correct answer instead of a crash.
    #[command(disable_help_flag = true)]
    Raw {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, hide = true)]
        rest: Vec<OsString>,
    },

    /// The layer-3 groups, flattened in so that `gea pr` sits beside `gea api` rather than
    /// under a wrapper noun.
    #[command(flatten)]
    Porcelain(crate::cmd::Porcelain),
}

const API_LONG_ABOUT: &str = "\
Call any Gitea REST endpoint by path.

The endpoint is a path relative to /api/v1; a leading slash is optional and an /api/v1 prefix is
accepted and not doubled. {owner}, {repo}, and {branch} are filled in from the resolved
repository.

-f/--raw-field sends strings. -F/--field sends
JSON types and reads a file when the value starts with @ (@- is stdin).

  gea api version
  gea api user --jq .login
  gea api 'repos/{owner}/{repo}/pulls' --paginate --jq '.[].number'
  gea api -X POST -f title=hi -F draft=true 'repos/{owner}/{repo}/issues'
  gea api -i repos/o/r";

/// The derive root as `main` runs it: globals attached, version set, the `--remote` nudge added.
pub fn command() -> clap::Command {
    global::augment(Cli::command().version(crate::version_string()), &BTreeSet::new())
        .arg(remote_nudge_arg())
}

/// Every leaf under `root`, as the space-joined path a user types after it: `pr list`,
/// `admin user create`.
///
/// A leaf is a command that runs. That is a command with no subcommands, and also a group that
/// runs on its own when given no verb (`args_conflicts_with_subcommands`): `gea ci` shows CI and
/// `gea pr review 42 -a` reviews, so each is a leaf at its own path as well as the parent of
/// its verbs. The porcelain inventory, the dry-run classification, `--page` and the schema all
/// count leaves through this one walk, so they cannot disagree about what a leaf is.
///
/// clap's synthesised `help` subcommand is skipped below the top level; at the top, `help` is
/// `gea help` and callers decide.
pub fn leaf_paths(root: &clap::Command) -> Vec<String> {
    fn walk(cmd: &clap::Command, path: String, out: &mut Vec<String>) {
        let mut children = cmd.get_subcommands().filter(|c| c.get_name() != "help").peekable();
        if children.peek().is_none() || cmd.is_args_conflicts_with_subcommands_set() {
            out.push(path.clone());
        }
        for sub in children {
            walk(sub, format!("{path} {}", sub.get_name()), out);
        }
    }
    let mut out = Vec::new();
    for group in root.get_subcommands() {
        walk(group, group.get_name().to_owned(), &mut out);
    }
    out
}

/// The command at `path` (as [`leaf_paths`] spells it) under `root`.
pub fn find_command<'a>(root: &'a clap::Command, path: &str) -> Option<&'a clap::Command> {
    path.split(' ').try_fold(root, |cmd, word| cmd.find_subcommand(word))
}

/// A command line parsed by the derive root.
pub struct Parsed {
    pub cli: Cli,
    pub matches: ArgMatches,
}

impl Parsed {
    /// Parse `argv`, answering a misplaced `--remote` with the nudge rather than with clap's
    /// "a similar argument exists".
    pub fn from_argv(argv: &[OsString]) -> std::result::Result<Self, crate::exit::Fail> {
        let matches = match command().try_get_matches_from(argv) {
            Ok(m) => m,
            // `gea pr list --remote origin`: `--remote` is not an argument of *that* command, so
            // clap refuses it before the root's hidden copy is ever consulted.
            Err(e) if is_unknown_remote(&e) => return Err(remote_nudge(None).into()),
            Err(e) => return Err(e.into()),
        };
        // `gea --remote origin pr list`: parsed, and never run.
        if let Ok(Some(name)) = matches.try_get_one::<String>(REMOTE_NUDGE) {
            return Err(remote_nudge(Some(name.as_str())).into());
        }
        let cli = Cli::from_arg_matches(&matches)?;
        Ok(Self { cli, matches })
    }

    /// The matches from the root down to the leaf, leaf first.
    pub fn chain(&self) -> Vec<&ArgMatches> {
        chain(&self.matches)
    }

    /// The leaf's own matches: what `gea api` and `gea web` read their arguments from.
    pub fn leaf(&self) -> &ArgMatches {
        self.chain().first().copied().unwrap_or(&self.matches)
    }

    /// The leaf as a user types it after `gea`: `"pr create"`, `"api"`.
    pub fn leaf_path(&self) -> String {
        leaf_path(&self.matches)
    }

    /// The globals, read off every level: a global can appear anywhere on the line.
    pub fn globals(&self) -> GlobalOpts {
        GlobalOpts::from_chain(&self.chain())
    }
}

/// Every level of `matches` from the leaf up to the root.
pub fn chain(matches: &ArgMatches) -> Vec<&ArgMatches> {
    let mut levels = vec![matches];
    let mut cur = matches;
    while let Some((_, sub)) = cur.subcommand() {
        levels.push(sub);
        cur = sub;
    }
    levels.reverse();
    levels
}

/// The space-joined subcommand path of `matches`, without the program name.
pub fn leaf_path(matches: &ArgMatches) -> String {
    let mut words = Vec::new();
    let mut cur = matches;
    while let Some((name, sub)) = cur.subcommand() {
        words.push(name);
        cur = sub;
    }
    words.join(" ")
}

/// Check a `--json FIELDS` list before a dry run takes it from the command (which it does when
/// the report is JSON): against the command's field table where [`crate::cmd::schema::SCHEMA`]
/// has one, otherwise for its shape. A typo fails the same with and without `--dry-run`.
fn check_fields_before_a_dry_run(globals: &GlobalOpts, leaf: &str) -> Result<()> {
    let Some(raw) = globals.json.as_deref().filter(|f| globals.dry_run && !f.trim().is_empty())
    else {
        return Ok(());
    };
    let table = crate::cmd::schema::SCHEMA.iter().find(|(l, _)| *l == leaf).map(|(_, f)| f.specs());
    match table {
        Some(specs) => crate::output::project::resolve(raw, &specs).map(drop),
        None if raw.split(',').any(|name| name.trim().is_empty()) => Err(usage(format!(
            "the field list {raw:?} has an empty name in it; separate names with a single comma"
        ))),
        None => Ok(()),
    }
}

/// Compile `--jq` and `--template` (and a dry-run report's `--jq`) once, before any command
/// runs, so a typo in either is a usage error before anything is sent — never after a write that
/// already happened. Each command compiles them again where it renders; this is only the check.
fn check_output_syntax(globals: &GlobalOpts) -> Result<()> {
    crate::cmd::support::machine::Triad::compile(globals, None)?;
    if let crate::session::Report::Json { jq: Some(expr) } = &globals.report {
        crate::output::Filter::compile(expr)?;
    }
    Ok(())
}

/// Everything that has to hold before a command runs, in one place: the global flags' own
/// combinations, the leaf's policy for them, and the session they set up.
pub fn start(globals: &mut GlobalOpts, leaf: &str, leaf_matches: &ArgMatches) -> Result<()> {
    // What a save of the configuration could not save is said, as every warning is.
    gitea_core::config::on_save_note(crate::cmd::support::warn);
    check_fields_before_a_dry_run(globals, leaf)?;
    globals.validate(crate::cmd::policy::Effect::of(leaf, leaf_matches, globals))?;
    crate::cmd::policy::check(leaf, leaf_matches, globals)?;
    check_output_syntax(globals)?;
    crate::session::begin(globals);
    crate::session::note_named_hosts(named_hosts(leaf, leaf_matches));
    Ok(())
}

/// The instances the leaf's targets name: each value parsed into a type that names a target
/// ([`crate::args::NamesATarget`]), and `repo rename`'s positionals, which the command parses
/// itself. Read by the type each was parsed into, never by the text: free text (a `--website`, a
/// `--body`) naming an instance's address names no target, and settles nothing.
fn named_hosts(leaf: &str, matches: &ArgMatches) -> Vec<String> {
    use crate::args::NamesATarget;
    fn of<T: NamesATarget + Clone + Send + Sync + 'static>(
        matches: &ArgMatches,
        id: &str,
    ) -> Option<Vec<String>> {
        let values = matches.try_get_many::<T>(id).ok()??;
        Some(values.filter_map(NamesATarget::named_host).collect())
    }
    let mut hosts: Vec<String> = matches
        .ids()
        .map(clap::Id::as_str)
        .filter_map(|id| {
            of::<crate::args::RepoArg>(matches, id)
                .or_else(|| of::<crate::args::PrSelector>(matches, id))
                .or_else(|| of::<crate::cmd::run::run_ref::RunRef>(matches, id))
                .or_else(|| of::<crate::cmd::ci::target::Target>(matches, id))
        })
        .flatten()
        .collect();
    // `pr reply`, `resolve` and `unresolve` keep their pull request and comments as typed and
    // read them themselves: read here by the same parsers.
    if matches!(leaf, "pr reply" | "pr resolve" | "pr unresolve") {
        use crate::cmd::pr::threads::CommentRef;
        for id in ["pr", "to", "comments"] {
            let Ok(Some(values)) = matches.try_get_many::<String>(id) else { continue };
            for value in values {
                let host = CommentRef::parse(value)
                    .ok()
                    .and_then(|c| c.named_host())
                    .or_else(|| value.parse::<crate::args::PrSelector>().ok()?.named_host());
                hosts.extend(host);
            }
        }
    }
    if leaf == "repo rename" {
        let word = |id: &str| matches.try_get_one::<String>(id).ok().flatten().cloned();
        if let Some(first) = word("first") {
            let args = crate::cmd::repo::edit::RenameArgs { first, second: word("second") };
            if let Ok((Some(repo), _)) = crate::cmd::repo::edit::rename_target(&args) {
                hosts.extend(repo.named_host());
            }
        }
    }
    hosts
}

/// Parse and run one command line of the derive tree (`api`, `web` and every porcelain group),
/// program name first: what a `--select` follow-up does to run the command the user picked. A
/// follow-up is never `gea raw`, which is refused.
pub fn dispatch_porcelain(argv: &[OsString]) -> std::result::Result<(), crate::exit::Fail> {
    let parsed = Parsed::from_argv(argv)?;
    run_parsed(&parsed, || {
        Err(usage(
            "a follow-up command cannot be `gea raw`; this is a bug in gea — please report it",
        )
        .into())
    })
}

/// Run a command line the derive tree parsed, after [`start`] (validation, the leaf's policy,
/// the session) — for every variant, `raw` included, whose layer-2 run is `raw`'s to do (`main`
/// forwards it when `gea_raw::peek` missed the line).
pub fn run_parsed(
    parsed: &Parsed,
    raw: impl FnOnce() -> std::result::Result<(), crate::exit::Fail>,
) -> std::result::Result<(), crate::exit::Fail> {
    let mut globals = parsed.globals();
    start(&mut globals, &parsed.leaf_path(), parsed.leaf())?;
    let leaf = parsed.leaf();
    let ran = match &parsed.cli.command {
        Cmd::Api(args) => crate::api::run(&globals, args, leaf),
        Cmd::Web(args) => crate::web::run(&globals, args, leaf),
        Cmd::Porcelain(p) => p.run(&globals),
        Cmd::Raw { .. } => return raw(),
    };
    ran.map_err(crate::exit::Fail::from)
}

// --------------------------------------------------------------------------- the --remote nudge

/// Id of the hidden root-level `--remote`. Prefixed like [`crate::global`]'s so it cannot collide
/// with a generated layer-2 id.
const REMOTE_NUDGE: &str = "gea:remote-nudge";

/// The hidden `--remote`, **deliberately not `.global(true)`**.
///
/// # Why it cannot be a global
///
/// `tea`'s `-R` is `--remote` and takes a git remote *name*; `gea`'s `-R` is `--repo` and takes
/// `owner/name`. Those are different enough that a `tea` user typing `--remote origin` deserves to
/// be told so rather than left with clap's "a similar argument exists: --repo".
///
/// The obvious implementation — put `--remote` in [`crate::global::args`] alongside `--repo` — is a
/// **crash**. Every global there is `.global(true)`, which propagates it into every subcommand, and
/// clap answers a duplicate long name with a `panic!`, not an error. `--remote` already exists,
/// with its real meaning of a git remote, on three commands:
///
/// ```text
/// gea pr create --remote <name>     # the remote to push through
/// gea repo create --remote <name>   # the remote to add to --source  (also -r)
/// gea repo fork --remote            # a boolean: rewire this checkout
/// ```
///
/// A global copy would crash all three on an ordinary command line — the same failure
/// `crates/gea/tests/porcelain_cli.rs` was written to catch after it happened three times in one
/// commit. Suppressing the global per-command is not available either: clap's suppression is
/// tree-wide.
///
/// A **non-global** root argument has none of that exposure: it is not propagated, so it is
/// invisible to every subcommand and cannot collide with anything. It catches
/// `gea --remote origin pr list`, and [`is_unknown_remote`] catches the flag appearing after a
/// command, which is where `tea` users actually put it. Neither path can ever reach a command that
/// has a real `--remote`, because clap accepts it there and never errors.
fn remote_nudge_arg() -> clap::Arg {
    clap::Arg::new(REMOTE_NUDGE)
        .long("remote")
        .value_name("NAME")
        .num_args(0..=1)
        .default_missing_value("")
        .hide(true)
        .help("Use -R owner/name to select a repository")
}

/// What to say to somebody who typed `--remote`.
fn remote_nudge(given: Option<&str>) -> gitea_core::Error {
    let named = given.filter(|g| !g.is_empty());
    let example = named.map(|g| format!(" (you gave {g:?}, which is a git remote name)"));
    usage(format!(
        "--remote is not supported here{}. -R/--repo takes owner/name, for example \
         `gea -R myorg/myrepo pr list`. To select a remote for this checkout, run \
         `gea repo set-default`. --remote is available on pr create, repo create, and repo fork.",
        example.unwrap_or_default()
    ))
}

/// True when clap refused the command line because of a `--remote` the command does not have.
///
/// Narrow on purpose. It fires only where clap already produced an error, so a command that
/// genuinely takes `--remote` never reaches it, and only for that one flag name.
fn is_unknown_remote(e: &clap::Error) -> bool {
    use clap::error::{ContextKind, ContextValue, ErrorKind};
    if e.kind() != ErrorKind::UnknownArgument {
        return false;
    }
    matches!(
        e.get(ContextKind::InvalidArg),
        Some(ContextValue::String(s))
            if s == "--remote" || s.starts_with("--remote=") || s.starts_with("--remote ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A command line built in-process runs as if typed: parsed, started, and its output on the
    /// same stdout. A parse failure comes back as clap's, not as a panic.
    #[test]
    fn dispatch_porcelain_runs_a_command_line() {
        let words = |w: &[&str]| w.iter().map(OsString::from).collect::<Vec<_>>();
        let buf = crate::output::capture::install();
        let ran = dispatch_porcelain(&words(&["gea", "completion", "bash"]));
        crate::output::capture::release();
        crate::session::begin(&GlobalOpts::default());
        assert!(ran.is_ok(), "{:?}", ran.err().map(|f| format!("{f:?}")));
        assert!(buf.text().contains("complete"), "{}", buf.text());

        let refused = dispatch_porcelain(&words(&["gea", "no-such-command"]));
        assert!(matches!(refused, Err(crate::exit::Fail::Clap(_))));
    }

    /// A `raw` line the derive tree parsed (the fallback `main` forwards when `peek` missed it)
    /// is still checked like every other: `--page` on a leaf that does not take it is refused
    /// before layer 2 runs.
    #[test]
    fn a_raw_fallback_line_still_gets_the_policy_refusal() {
        let words: Vec<OsString> =
            ["gea", "--page", "2", "raw", "repo", "get"].iter().map(OsString::from).collect();
        let parsed = Parsed::from_argv(&words).unwrap_or_else(|_| panic!("parses"));
        assert!(matches!(parsed.cli.command, Cmd::Raw { .. }));
        let mut forwarded = false;
        let ran = run_parsed(&parsed, || {
            forwarded = true;
            Ok(())
        });
        crate::session::begin(&GlobalOpts::default());
        let Err(crate::exit::Fail::Run(e)) = ran else { panic!("refused") };
        assert!(e.to_string().contains("--page"), "{e}");
        assert!(!forwarded, "layer 2 ran despite the refusal");
    }

    /// The hazard this test exists for. A `--remote` added the obvious way — as one more entry in
    /// `global::args`, which marks everything `.global(true)` — is propagated into every
    /// subcommand, and clap answers a duplicate long name with a **panic**. Five commands already
    /// declare `--remote` with its real meaning, so the naive version crashes all five. This walks
    /// the whole tree through clap's own consistency checks with the nudge attached, which is the
    /// same check that would otherwise fire in a user's terminal.
    #[test]
    fn the_hidden_remote_nudge_does_not_collide_with_the_real_per_command_remote() {
        command().debug_assert();

        // Each of these has a genuine `--remote`; it must still parse, untouched.
        for argv in [
            &["gea", "pr", "create", "--remote", "upstream", "--fill"][..],
            &["gea", "repo", "create", "widget", "--remote", "origin"][..],
            &["gea", "repo", "create", "widget", "-r", "origin"][..],
            &["gea", "repo", "fork", "--remote"][..],
        ] {
            let m = command().try_get_matches_from(argv);
            assert!(m.is_ok(), "{argv:?} must parse: {:?}", m.err().map(|e| e.to_string()));
        }
    }

    /// What `render::command_with` relies on: every leaf with an operand reads one that starts
    /// with `-` as that operand when it follows `--`, with the global flags before it, so a
    /// printed `gea milestone view --host h -R o/r -- -rc1` runs as shown. `gea api` included.
    #[test]
    fn every_leaf_reads_an_operand_after_a_double_dash() {
        fn leaves(cmd: &clap::Command, path: &[String], out: &mut Vec<Vec<String>>) {
            if !cmd.has_subcommands() {
                if cmd.get_positionals().next().is_some() {
                    out.push(path.to_vec());
                }
                return;
            }
            for sub in cmd.get_subcommands().filter(|s| s.get_name() != "raw") {
                let mut deeper = path.to_vec();
                deeper.push(sub.get_name().to_owned());
                leaves(sub, &deeper, out);
            }
        }
        let mut found = Vec::new();
        leaves(&command(), &[], &mut found);
        assert!(found.iter().any(|p| p == &["api"]), "{found:?}");
        for path in found {
            let mut argv = vec!["gea".to_owned()];
            argv.extend(path.iter().cloned());
            argv.extend(["--host", "h.example", "-R", "o/r", "--", "-x"].map(str::to_owned));
            match command().try_get_matches_from(&argv) {
                Ok(m) => {
                    let mut leaf = &m;
                    while let Some((_, sub)) = leaf.subcommand() {
                        leaf = sub;
                    }
                    let first = leaf.ids().find(|id| {
                        leaf.get_raw(id.as_str()).is_some_and(|mut v| v.any(|v| v == "-x"))
                    });
                    assert!(first.is_some(), "{argv:?} did not read -x as an operand");
                }
                // Read as a value, then found wanting (a number, a missing second operand).
                Err(e) => assert!(
                    !matches!(
                        e.kind(),
                        clap::error::ErrorKind::UnknownArgument
                            | clap::error::ErrorKind::InvalidSubcommand
                    ),
                    "{argv:?}: {e}"
                ),
            }
        }
    }

    /// A printed command with an operand that starts with `-` parses back to that operand.
    #[test]
    fn a_printed_command_with_a_dash_operand_parses_back_to_it() {
        let printed = gitea_core::error::render::command_with(
            "package view --type cargo",
            &["-rc1", "1.0"],
            Some("forge.test"),
            None,
        )
        .to_string();
        assert_eq!(printed, "gea package view --type cargo --host forge.test -- -rc1 1.0");
        let m = command().try_get_matches_from(printed.split_whitespace()).expect("it parses");
        let Some(("package", m)) = m.subcommand() else { panic!("package") };
        let Some(("view", m)) = m.subcommand() else { panic!("view") };
        assert_eq!(m.get_one::<String>("name").map(String::as_str), Some("-rc1"));
        assert_eq!(m.get_one::<String>("version").map(String::as_str), Some("1.0"));
    }

    /// A flag the advice adds to a printed command with a dash-leading operand parses back as
    /// that flag, and the operand as the operand: the flag stays before the `--`.
    #[test]
    fn a_flag_added_to_a_printed_command_parses_back_as_a_flag() {
        use gitea_core::error::render::ci_command;
        let slug = gitea_core::types::RepoSlug::new("o", "r");
        let raw = |m: &clap::ArgMatches| {
            m.get_raw("target")
                .into_iter()
                .flatten()
                .map(|v| v.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        let logs = ci_command("logs", Some("-wip"), Some("forge.test"), Some(&slug)).flag("--all");
        assert_eq!(logs.to_string(), "gea ci logs --host forge.test -R o/r --all -- -wip");
        let m =
            command().try_get_matches_from(logs.to_string().split_whitespace()).expect("it parses");
        let Some(("ci", m)) = m.subcommand() else { panic!("ci") };
        let Some(("logs", m)) = m.subcommand() else { panic!("logs") };
        assert!(m.get_flag("all"));
        assert_eq!(raw(m), ["-wip"]);

        let watch = ci_command("watch", Some("-wip"), None, None).flag("--appear-timeout 300");
        let m = command()
            .try_get_matches_from(watch.to_string().split_whitespace())
            .expect("it parses");
        let Some(("ci", m)) = m.subcommand() else { panic!("ci") };
        let Some(("watch", m)) = m.subcommand() else { panic!("watch") };
        assert_eq!(m.get_one::<u64>("appear_timeout"), Some(&300));
        assert_eq!(raw(m), ["-wip"]);

        // An operand containing ` -- ` stays one quoted word when a host is added after it.
        let quoted = ci_command("logs", Some("v1 -- beta"), None, None).with_host("forge.test");
        let printed = quoted.to_string();
        assert_eq!(printed, "gea ci logs 'v1 -- beta' --host forge.test");
        let words = printed.replace("'v1 -- beta'", "\u{0}");
        let argv = words.split_whitespace().map(|w| if w == "\u{0}" { "v1 -- beta" } else { w });
        let m = command().try_get_matches_from(argv).expect("it parses");
        let Some(("ci", m)) = m.subcommand() else { panic!("ci") };
        let Some(("logs", m)) = m.subcommand() else { panic!("logs") };
        assert_eq!(raw(m), ["v1 -- beta"]);
    }

    /// `gea --remote origin pr list` parses — and is then refused with the nudge, before any
    /// command runs.
    #[test]
    fn a_leading_remote_is_answered_with_the_repo_flag_instead_of_silence() {
        let m = command()
            .try_get_matches_from(["gea", "--remote", "origin", "pr", "list"])
            .expect("the hidden argument accepts it");
        let given = m.try_get_one::<String>(REMOTE_NUDGE).ok().flatten().cloned();
        assert_eq!(given.as_deref(), Some("origin"));

        let e = remote_nudge(given.as_deref());
        assert_eq!(e.exit_code(), 2);
        let text = e.to_string();
        assert!(text.contains("-R/--repo takes owner/name"), "{text}");
        assert!(text.contains("\"origin\""), "the value they typed should be quoted back: {text}");
    }

    /// `gea pr list --remote origin` — where a tea user actually puts it. The flag is not an
    /// argument of that command, so clap refuses it and the refusal is recognised and replaced.
    #[test]
    fn a_trailing_remote_on_a_command_that_has_none_is_recognised() {
        for argv in [
            &["gea", "pr", "list", "--remote", "origin"][..],
            &["gea", "issue", "list", "--remote=origin"][..],
            &["gea", "repo", "view", "--remote", "upstream"][..],
        ] {
            let e = command().try_get_matches_from(argv).expect_err("clap must refuse it");
            assert!(is_unknown_remote(&e), "{argv:?} was not recognised as a --remote: {e}");
        }

        // ...and nothing else is mistaken for it.
        let e = command()
            .try_get_matches_from(["gea", "pr", "list", "--remotely"])
            .expect_err("clap must refuse it");
        assert!(!is_unknown_remote(&e), "{e}");
        let e = command()
            .try_get_matches_from(["gea", "pr", "list", "--nosuchflag"])
            .expect_err("clap must refuse it");
        assert!(!is_unknown_remote(&e), "{e}");
    }

    /// The nudge must never fire for a command that really does take `--remote`: those never
    /// produce an error for clap to reinterpret.
    #[test]
    fn the_nudge_never_fires_where_remote_is_real() {
        let ok = command().try_get_matches_from(["gea", "pr", "create", "--remote", "upstream"]);
        assert!(ok.is_ok(), "{:?}", ok.err().map(|e| e.to_string()));
    }

    /// The hidden aliases are hidden: they must not show up as subcommands of the real tree, or
    /// `gea --help` would grow five entries `gh` does not have.
    #[test]
    fn the_tea_aliases_are_not_subcommands_of_the_root() {
        let root = command();
        for (name, _) in crate::cmd::alias::BUILTIN {
            assert!(
                !root.get_subcommands().any(|c| c.get_name() == *name),
                "{name} must stay an argv-level alias, not a clap subcommand"
            );
        }
    }

    /// ...and what they expand to has to parse. This is the end-to-end shape: `expand` rewrites
    /// argv, and the rewritten argv is what the root then sees.
    #[test]
    fn every_tea_alias_expands_to_something_the_root_accepts() {
        let root = command();
        for (name, expansion) in crate::cmd::alias::BUILTIN {
            let mut argv = vec!["gea".to_owned()];
            argv.extend(expansion.split_whitespace().map(str::to_owned));
            argv.push("--help".to_owned());
            let e = root.clone().try_get_matches_from(&argv).expect_err("--help is an Err");
            assert!(
                !e.use_stderr(),
                "the built-in alias {name} expands to {expansion:?}, which the root refuses: {e}"
            );
        }
    }
}
