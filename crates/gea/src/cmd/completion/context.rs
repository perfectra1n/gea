//! What the line typed so far selects — the host, the repository, the command — worked out
//! without running anything, for the value sources to read.

use std::collections::BTreeMap;
use std::ffi::OsString;

use clap::Command;
use gitea_core::Result;

use super::Shell;
use crate::global::GlobalOpts;

/// The line being completed, read.
#[derive(Debug, Clone)]
pub struct Context {
    /// The shell asking, which decides which values it can be offered (see `engine`).
    pub shell: Shell,
    /// The global flags typed before the cursor (`-R`, `--host`, `--login`, `--cwd`). Never a
    /// dry run, never debug output, never a prompt: completion only looks, and says nothing.
    pub globals: GlobalOpts,
    /// The command the line has reached, as typed after `gea`: `"issue edit"`, `""` at the root.
    pub leaf: String,
    /// The words of the line, program name first, after a user alias in the command position is
    /// expanded.
    pub words: Vec<OsString>,
    /// Which of `words` is being completed.
    pub index: usize,
    /// The values the line gave each argument of the leaf before the cursor, by argument id:
    /// the `ORG` of `team view ORG <TAB>`, the numbers `issue close 3 4 <TAB>` already has.
    values: BTreeMap<String, Vec<String>>,
    /// Whether a `--` ended the flags before the cursor ([`Context::after_double_dash`]).
    ended_flags: bool,
}

/// Whether `arg` is the long flag `--long`, by its name or any alias, as clap matches it.
fn named_long(arg: &clap::Arg, long: &str) -> bool {
    arg.get_long() == Some(long) || arg.get_all_aliases().is_some_and(|all| all.contains(&long))
}

/// Whether `arg` is the short flag `-short`, by its letter or any alias.
fn named_short(arg: &clap::Arg, short: char) -> bool {
    arg.get_short() == Some(short)
        || arg.get_all_short_aliases().is_some_and(|all| all.contains(&short))
}

/// Whether a `--` in `before` (program name first) ends the flags, read as clap reads the line:
/// walking into each subcommand named. A `--` right after a flag that takes a value ends the
/// flags all the same, unless that flag allows hyphen values, when it is the flag's value.
fn ends_flags(tree: &Command, before: &[OsString]) -> bool {
    let mut cmd = tree.clone();
    cmd.build();
    // The flag waiting for its value, if any: whether it allows hyphen values.
    let mut pending: Option<bool> = None;
    for word in before.iter().skip(1) {
        let Some(word) = word.to_str() else {
            pending = None;
            continue;
        };
        // The word after a flag that takes a value is that value, unless the flag takes no
        // hyphen values and the word starts with `-`: clap reads that as a flag (or a `--`) of
        // its own.
        if let Some(hyphen_values) = pending.take()
            && (hyphen_values || !word.starts_with('-'))
        {
            continue;
        }
        if word == "--" {
            return true;
        }
        let takes_value = |arg: &clap::Arg| {
            arg.get_num_args().is_some_and(|n| n.min_values() > 0)
                || matches!(arg.get_action(), clap::ArgAction::Set | clap::ArgAction::Append)
                    && arg.get_num_args().is_none_or(|n| n.min_values() > 0)
        };
        if let Some(long) = word.strip_prefix("--") {
            if !long.contains('=') {
                pending = cmd
                    .get_arguments()
                    .find(|a| named_long(a, long) && takes_value(a))
                    .map(clap::Arg::is_allow_hyphen_values_set);
            }
        } else if let Some(shorts) = word.strip_prefix('-').filter(|s| !s.is_empty()) {
            // A cluster (`-vH`): read as clap reads it, short by short. One that takes a value
            // takes the rest of the cluster (`-Hv`), or the next word when it is the last.
            pending = None;
            let count = shorts.chars().count();
            for (i, short) in shorts.chars().enumerate() {
                let Some(arg) = cmd.get_arguments().find(|a| named_short(a, short)) else {
                    break;
                };
                if takes_value(arg) {
                    if i + 1 == count {
                        pending = Some(arg.is_allow_hyphen_values_set());
                    }
                    break;
                }
            }
        } else if let Some(sub) = cmd.find_subcommand(word).cloned() {
            cmd = sub;
            cmd.build();
        }
    }
    false
}

impl Context {
    /// Whether a `--` ended the flags before the word being completed, after which every word is
    /// a value. A `--` is one even right after a flag that takes a value (`--jq --`), as clap reads
    /// it, unless that flag allows hyphen values.
    pub fn after_double_dash(&self) -> bool {
        self.ended_flags
    }

    /// Read `words[..index]` against `tree`, leniently: a line half typed (a required argument
    /// still missing, an unknown flag) still yields its globals and its command. A line clap
    /// cannot read at all yields an empty context, for which the sources that need nothing from
    /// the line still answer.
    pub fn read(shell: Shell, words: Vec<OsString>, index: usize, tree: &Command) -> Self {
        let before = words.get(..index).unwrap_or(&words).to_vec();
        let parsed = tree.clone().ignore_errors(true).try_get_matches_from(before);
        let (globals, leaf, values) = match &parsed {
            Ok(m) => {
                let chain = crate::cli::chain(m);
                let leaf_matches = chain.first().copied().unwrap_or(m);
                (GlobalOpts::from_chain(&chain), crate::cli::leaf_path(m), values_of(leaf_matches))
            }
            Err(_) => (GlobalOpts::default(), String::new(), BTreeMap::new()),
        };
        let ended_flags = ends_flags(tree, words.get(..index).unwrap_or(&words));
        Self { shell, globals: quiet(globals), leaf, words, index, values, ended_flags }
    }

    /// The first value the line gave argument `id`, if any.
    pub fn value(&self, id: &str) -> Option<&str> {
        self.values.get(id).and_then(|v| v.first()).map(String::as_str)
    }

    /// Every value the line gave argument `id`, so a positional that takes several does not offer
    /// one already given.
    pub fn given(&self, id: &str) -> &[String] {
        self.values.get(id).map_or(&[], Vec::as_slice)
    }
}

/// The globals as completion runs them: the line's choice of host, login, repository and
/// directory, and nothing that would make it act, print or ask.
fn quiet(mut globals: GlobalOpts) -> GlobalOpts {
    globals.dry_run = false;
    globals.debug = false;
    globals.no_input = true;
    globals.output = None;
    globals
}

/// Each argument of `m` the line gave, with its values as typed: a default the line did not
/// type is not a value it gave (`pr list --state <TAB>` has typed no state, whatever the default).
fn values_of(m: &clap::ArgMatches) -> BTreeMap<String, Vec<String>> {
    m.ids()
        .filter(|id| m.value_source(id.as_str()) == Some(clap::parser::ValueSource::CommandLine))
        .filter_map(|id| {
            let raw = m.try_get_raw(id.as_str()).ok().flatten()?;
            let values: Vec<String> = raw.filter_map(|v| v.to_str().map(str::to_owned)).collect();
            Some((id.as_str().to_owned(), values))
        })
        .collect()
}

/// Expand a user alias in the command position the way running the line would, keeping the
/// cursor on the same word. The word under the cursor goes through the expansion as an argument
/// of its own, so an alias with a placeholder (`co = 'pr checkout $1'`) takes it as its `$1` and
/// `gea co <TAB>` completes what `pr checkout` takes there; the words after it follow. An alias
/// still being typed is not expanded (it is the cursor's word). `expand` is
/// [`crate::cmd::alias::expand`]'s quiet form; an error, or a cursor word that is not UTF-8,
/// leaves the line as it was.
pub fn expand_alias(
    words: Vec<OsString>,
    index: usize,
    expand: impl FnOnce(&[OsString]) -> Result<Vec<OsString>>,
) -> (Vec<OsString>, usize) {
    /// What the cursor's word travels through the expansion as, to be found again after it.
    const CURSOR: &str = "\u{1}gea-completion-cursor\u{1}";
    let index = index.min(words.len().saturating_sub(1));
    let Some(current) = words.get(index).and_then(|w| w.to_str()) else { return (words, index) };
    let mut input = words[..index].to_vec();
    input.push(OsString::from(CURSOR));
    let Ok(expanded) = expand(&input) else { return (words, index) };
    let mut out: Vec<OsString> = Vec::with_capacity(expanded.len() + words.len() - index);
    let mut at = None;
    for word in expanded {
        match word.to_str().filter(|w| w.contains(CURSOR)) {
            Some(w) => {
                at = Some(out.len());
                out.push(OsString::from(w.replace(CURSOR, current)));
            }
            None => out.push(word),
        }
    }
    let Some(at) = at else { return (words, index) };
    out.extend(words[index + 1..].iter().cloned());
    (out, at)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(w: &[&str]) -> Vec<OsString> {
        w.iter().map(OsString::from).collect()
    }

    #[test]
    fn context_reads_globals_typed_before_the_cursor() {
        let line = words(&["gea", "-R", "h.example/o/r", "issue", "edit", "3", "--add-label", ""]);
        let ctx = Context::read(Shell::Bash, line, 7, &super::super::root());
        assert_eq!(ctx.leaf, "issue edit");
        let repo = ctx.globals.repo.as_ref().expect("-R was read");
        assert_eq!(repo.slug.to_string(), "o/r");
        assert_eq!(repo.host.as_deref(), Some("h.example"));
        assert_eq!(ctx.value("number"), Some("3"));
    }

    #[test]
    fn context_survives_a_half_typed_line() {
        let line = words(&["gea", "pr", "edit", "--nosuch", "--title"]);
        let ctx = Context::read(Shell::Zsh, line, 5, &super::super::root());
        assert_eq!(ctx.leaf, "pr edit");
        let line = words(&["gea", "issue", "close", ""]);
        let ctx = Context::read(Shell::Zsh, line, 3, &super::super::root());
        assert_eq!(ctx.leaf, "issue close", "a missing required number is no reason to give up");
    }

    #[test]
    fn completion_never_runs_as_a_dry_run_or_with_debug_output() {
        let line = words(&["gea", "--dry-run", "--debug", "issue", "view", ""]);
        let ctx = Context::read(Shell::Bash, line, 5, &super::super::root());
        assert!(!ctx.globals.dry_run && !ctx.globals.debug && ctx.globals.no_input);
    }

    #[test]
    fn already_given_positionals_are_known() {
        let line = words(&["gea", "issue", "close", "3", "4", ""]);
        let ctx = Context::read(Shell::Bash, line, 5, &super::super::root());
        assert_eq!(ctx.given("numbers"), ["3", "4"]);
    }

    /// Bug this prevents: an argument's default read as a value the line gave, so it was left
    /// out of the candidates as "already given" (or read as the organization to complete in).
    #[test]
    fn a_default_is_not_a_value_the_line_gave() {
        let tree = clap::Command::new("gea").subcommand(
            clap::Command::new("x")
                .arg(clap::Arg::new("org").long("org").default_value("acme"))
                .arg(clap::Arg::new("name").index(1).num_args(0..)),
        );
        let ctx = Context::read(Shell::Bash, words(&["gea", "x", "a", ""]), 3, &tree);
        assert_eq!(ctx.value("org"), None);
        assert_eq!(ctx.given("name"), ["a"]);
        let ctx = Context::read(Shell::Bash, words(&["gea", "x", "--org", "o", ""]), 4, &tree);
        assert_eq!(ctx.value("org"), Some("o"));
    }

    #[test]
    fn a_user_alias_is_expanded_and_the_cursor_shifted() {
        let aliases = |w: &[OsString]| -> Result<Vec<OsString>> {
            let mut out = w.to_vec();
            if out.get(1).is_some_and(|v| v == "prs") {
                out.splice(1..2, words(&["pr", "list", "--author", "@me"]));
            }
            Ok(out)
        };
        let (line, at) = expand_alias(words(&["gea", "prs", "--state", ""]), 3, aliases);
        assert_eq!(line, words(&["gea", "pr", "list", "--author", "@me", "--state", ""]));
        assert_eq!(at, 6);
        // The alias being typed is not expanded.
        let (line, at) = expand_alias(words(&["gea", "prs"]), 1, aliases);
        assert_eq!((line, at), (words(&["gea", "prs"]), 1));
    }

    /// Bug this prevents: `gea co <TAB>` for `co = 'pr checkout $1'` expanding to nothing (its
    /// `$1` missing), so the pull request it takes did not complete. The cursor's word is the
    /// `$1`.
    #[test]
    fn a_placeholder_alias_takes_the_cursor_word_as_its_argument() {
        let co = |w: &[OsString]| -> Result<Vec<OsString>> {
            match w {
                [gea, co, arg, rest @ ..] if co == "co" => {
                    let mut out = vec![gea.clone(), "pr".into(), "checkout".into(), arg.clone()];
                    out.extend(rest.iter().cloned());
                    Ok(out)
                }
                [_, co] if co == "co" => Err(gitea_core::error::usage("co needs $1")),
                other => Ok(other.to_vec()),
            }
        };
        let (line, at) = expand_alias(words(&["gea", "co", "4"]), 2, co);
        assert_eq!(line, words(&["gea", "pr", "checkout", "4"]));
        assert_eq!(at, 3);
        // Words after the cursor follow the expansion.
        let (line, at) = expand_alias(words(&["gea", "co", "", "--force"]), 2, co);
        assert_eq!(line, words(&["gea", "pr", "checkout", "", "--force"]));
        assert_eq!(at, 3);
    }

    /// Bug this prevents: `--jq --` read as `--` being `--jq`'s value, though clap ends the
    /// flags there unless the flag allows hyphen values. The answer must agree with clap's own
    /// parse of the same line.
    #[test]
    fn a_double_dash_after_a_flag_ends_the_flags_unless_the_flag_takes_hyphen_values() {
        let tree = clap::Command::new("gea").subcommand(
            clap::Command::new("x")
                .arg(clap::Arg::new("jq").long("jq"))
                .arg(clap::Arg::new("hy").long("hy").allow_hyphen_values(true))
                .arg(clap::Arg::new("rest").index(1).num_args(0..)),
        );
        let clap_ends = |line: &[&str]| {
            let m = tree.clone().ignore_errors(true).try_get_matches_from(words(line)).unwrap();
            let (_, sub) = m.subcommand().unwrap();
            sub.get_many::<String>("rest").is_some_and(|mut r| r.any(|v| v == "-w"))
        };
        for line in [["gea", "x", "--jq", "--", "-w"], ["gea", "x", "--hy", "--", "-w"]] {
            assert_eq!(ends_flags(&tree, &words(&line)), clap_ends(&line), "{line:?}");
        }
        assert!(ends_flags(&tree, &words(&["gea", "x", "--jq", "--"])));
        assert!(!ends_flags(&tree, &words(&["gea", "x", "--hy", "--"])));
    }

    /// Bug this prevents: a short-flag cluster whose last flag takes a value (`-vH --`) read as
    /// taking none, so the `--` that is `-H`'s value was taken for the end of the flags. The
    /// last short takes the next word when every one before it takes no value.
    #[test]
    fn a_cluster_ending_in_a_flag_that_takes_a_value_takes_the_next_word() {
        let tree = clap::Command::new("gea").subcommand(
            clap::Command::new("x")
                .arg(clap::Arg::new("v").short('v').action(clap::ArgAction::SetTrue))
                .arg(clap::Arg::new("q").short('q').action(clap::ArgAction::SetTrue))
                .arg(clap::Arg::new("h").short('H').allow_hyphen_values(true))
                .arg(clap::Arg::new("rest").index(1).num_args(0..)),
        );
        let clap_ends = |line: &[&str]| {
            let m = tree.clone().ignore_errors(true).try_get_matches_from(words(line)).unwrap();
            let (_, sub) = m.subcommand().unwrap();
            sub.get_many::<String>("rest").is_some_and(|mut r| r.any(|v| v == "-w"))
        };
        for line in [
            ["gea", "x", "-vH", "--", "-w"],
            ["gea", "x", "-Hv", "--", "-w"],
            ["gea", "x", "-vq", "--", "-w"],
        ] {
            assert_eq!(ends_flags(&tree, &words(&line)), clap_ends(&line), "{line:?}");
        }
    }

    /// Bug this prevents: a dashed word after a flag that takes a value but no hyphen values
    /// (`--jq -H`) read as that flag's value, as clap does not read it: clap reads `-H` as a
    /// flag of its own, here one that takes the `--` after it.
    #[test]
    fn a_dashed_word_after_a_flag_that_takes_no_hyphen_values_is_a_flag() {
        let tree = clap::Command::new("gea").subcommand(
            clap::Command::new("x")
                .arg(clap::Arg::new("jq").long("jq"))
                .arg(clap::Arg::new("h").short('H').allow_hyphen_values(true))
                .arg(clap::Arg::new("rest").index(1).num_args(0..)),
        );
        let clap_ends = |line: &[&str]| {
            let m = tree.clone().ignore_errors(true).try_get_matches_from(words(line)).unwrap();
            let (_, sub) = m.subcommand().unwrap();
            sub.get_many::<String>("rest").is_some_and(|mut r| r.any(|v| v == "-w"))
        };
        for line in [["gea", "x", "--jq", "-H", "--", "-w"], ["gea", "x", "--jq", ".", "--", "-w"]]
        {
            assert_eq!(ends_flags(&tree, &words(&line)), clap_ends(&line), "{line:?}");
        }
    }

    /// Bug this prevents: a flag that takes a value, typed by one of its aliases (`--query`
    /// for `--jq`, `-J` for `-j`), read as no flag at all, so the `--` that is its value was
    /// taken for the end of the flags.
    #[test]
    fn a_flag_typed_by_its_alias_takes_the_next_word() {
        let tree = clap::Command::new("gea").subcommand(
            clap::Command::new("x")
                .arg(
                    clap::Arg::new("jq")
                        .long("jq")
                        .short('j')
                        .visible_alias("query")
                        .short_alias('J')
                        .allow_hyphen_values(true),
                )
                .arg(clap::Arg::new("rest").index(1).num_args(0..)),
        );
        let clap_ends = |line: &[&str]| {
            let m = tree.clone().ignore_errors(true).try_get_matches_from(words(line)).unwrap();
            let (_, sub) = m.subcommand().unwrap();
            sub.get_many::<String>("rest").is_some_and(|mut r| r.any(|v| v == "-w"))
        };
        for line in [["gea", "x", "--query", "--", "-w"], ["gea", "x", "-J", "--", "-w"]] {
            assert_eq!(ends_flags(&tree, &words(&line)), clap_ends(&line), "{line:?}");
        }
    }

    #[test]
    fn cwd_in_the_words_is_read() {
        let dir = std::env::temp_dir();
        let line = words(&["gea", "--cwd", &dir.to_string_lossy(), "pr", "view", ""]);
        let ctx = Context::read(Shell::Bash, line, 5, &super::super::root());
        let cwd = ctx.globals.cwd.as_ref().map(|c| c.path().to_path_buf());
        assert_eq!(cwd, Some(std::path::absolute(dir).unwrap()));
    }
}
