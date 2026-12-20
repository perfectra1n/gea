//! The other end of the scripts `gea completion` prints: `GEA_COMPLETE=<shell> gea -- <words>`
//! answers with the candidates for the word under the cursor, in the shell's format.
//!
//! # What it costs a command that is not a completion
//!
//! One `var_os`, first thing in `main`, before alias expansion: [`answer`] returns `false` at once
//! when the variable is absent, empty or `0`.
//!
//! # The tree it completes against
//!
//! [`super::root`], which stops at `gea raw`'s group names, unless the words before the cursor
//! already name a group (`gea raw repo …`): then the real layer-2 root for that one group, built
//! as the two-phase parse builds it (`gea::raw::root`), so `gea raw repo create-p<TAB>` lists the
//! group's operations and `gea raw repo create-pull-request --<TAB>` that operation's flags,
//! without building the other 505.
//!
//! # Nothing but candidates reaches the shell
//!
//! The bash script does not silence stderr, so anything printed there lands on the prompt: no
//! error is reported (a failure is no candidates), panics are silenced, and the instance is asked
//! only through a runtime that keeps its warnings ([`super::api`]).
//!
//! The words and the cursor arrive as clap's scripts pass them (`_CLAP_COMPLETE_INDEX`,
//! `_CLAP_IFS`); the candidates are written as clap's writers write them, so the scripts it
//! generates read them back. gea writes them itself because it expands a user alias first, which
//! moves the cursor, and because a value a shell's script cannot quote is dropped rather than
//! offered broken.

use std::ffi::OsString;
use std::io::Write;
use std::sync::Arc;

use clap::Command;
use clap_complete::engine::{CompletionCandidate, SubcommandCandidates};

use super::context::{self, Context};
use super::{Shell, VAR, sources};

/// Answer a completion request when [`VAR`] asks for one, and say whether it did. Called first
/// in `main`; when it returns `true`, `main` exits 0 without doing anything else.
pub fn answer(argv: &[OsString]) -> bool {
    let Some(name) = std::env::var_os(VAR) else { return false };
    if name.is_empty() || name == "0" {
        return false;
    }
    // A panic's message would land on the user's prompt.
    std::panic::set_hook(Box::new(|_| {}));
    // A shell gea does not know gets nothing: an answer in the wrong format is worse.
    if let Some(shell) = name.to_str().and_then(Shell::from_name) {
        let protocol = Protocol::from_env();
        let cwd = std::env::current_dir().ok();
        let mut out = crate::output::stdout();
        let _ =
            respond(shell, argv, &protocol, cwd.as_deref(), &mut out).and_then(|()| out.flush());
    }
    true
}

/// What clap's scripts pass besides the words.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Protocol {
    /// `_CLAP_COMPLETE_INDEX`: the word being completed (bash, zsh, elvish).
    pub index: Option<usize>,
    /// `_CLAP_IFS`: what separates candidates (bash, zsh, elvish).
    pub ifs: Option<String>,
}

impl Protocol {
    fn from_env() -> Self {
        Self {
            index: std::env::var("_CLAP_COMPLETE_INDEX").ok().and_then(|i| i.parse().ok()),
            ifs: std::env::var("_CLAP_IFS").ok(),
        }
    }
}

/// Answer for `argv` (`gea -- <words>`, as the script runs it) into `out`. With no words, the
/// registration script itself, so `source <(GEA_COMPLETE=bash gea)` works too.
pub fn respond(
    shell: Shell,
    argv: &[OsString],
    protocol: &Protocol,
    cwd: Option<&std::path::Path>,
    out: &mut dyn Write,
) -> std::io::Result<()> {
    let mut words: Vec<OsString> = match argv.iter().position(|a| a == "--") {
        Some(at) => argv[at + 1..].to_vec(),
        None => Vec::new(),
    };
    if words.is_empty() {
        return super::write_dynamic(shell, out);
    }
    let index = match shell {
        Shell::Bash | Shell::Zsh | Shell::Elvish => protocol.index.unwrap_or_default(),
        Shell::Fish | Shell::PowerShell => words.len() - 1,
    };
    // zsh leaves the empty word under the cursor out of the line.
    while words.len() <= index {
        words.push(OsString::new());
    }
    let found = complete(shell, words, index, cwd);
    write(shell, &found, protocol, out)
}

/// The candidates for `words[index]`, shell-agnostic, before any shell drops what it cannot
/// quote.
pub fn complete(
    shell: Shell,
    words: Vec<OsString>,
    index: usize,
    cwd: Option<&std::path::Path>,
) -> Vec<CompletionCandidate> {
    let (words, index) = context::expand_alias(words, index, crate::cmd::alias::expand);
    let tree = tree_for(words.get(..index).unwrap_or(&words));
    let ctx = Arc::new(Context::read(shell, words.clone(), index, &tree));
    // `--cwd` on the line, and from here on nothing may write or ask.
    crate::session::begin(&ctx.globals);
    crate::session::begin_inspect();
    let mut tree = sources::annotate(tree, &ctx).add(SubcommandCandidates::new(aliases));
    clap_complete::engine::complete(&mut tree, words, index, cwd).unwrap_or_default()
}

/// The tree to complete `before` (the words before the cursor) against: the completion root, or
/// when they name a `gea raw` group, the real layer-2 root of that one group.
fn tree_for(before: &[OsString]) -> Command {
    match gea_raw::peek(before) {
        Some(gea_raw::Peeked { group: Some(group), leaf })
            if gitea_client::meta_types::lookup::group(gitea_client::meta::GROUPS, group)
                .is_some() =>
        {
            crate::raw::root(Some(group), leaf)
        }
        Some(_) | None => super::root(),
    }
}

/// User aliases, offered beside the commands; never the hidden built-in `tea` ones.
fn aliases() -> Vec<CompletionCandidate> {
    sources::alias_items()
        .into_iter()
        .map(|i| CompletionCandidate::new(i.value).help(Some(i.help.into())))
        .collect()
}

/// Whether `shell`'s script can offer `value` as it is. bash, PowerShell and elvish insert a
/// candidate verbatim, so one a shell would split or expand (`good first issue`) would arrive
/// broken: it is dropped. zsh's and fish's scripts quote what they insert.
fn offerable(shell: Shell, value: &str) -> bool {
    match shell {
        Shell::Zsh | Shell::Fish => true,
        Shell::Bash | Shell::PowerShell | Shell::Elvish => {
            gitea_core::dry_run::shell_word(value) == value
        }
    }
}

/// The candidates as `shell`'s script reads them: what clap's writer for that shell writes.
fn write(
    shell: Shell,
    found: &[CompletionCandidate],
    protocol: &Protocol,
    out: &mut dyn Write,
) -> std::io::Result<()> {
    let ifs = protocol.ifs.as_deref().unwrap_or("\n");
    let kept = found.iter().filter_map(|c| {
        let value = c.get_value().to_str()?;
        let help =
            c.get_help().map(|h| h.to_string().lines().next().unwrap_or_default().to_owned());
        offerable(shell, value).then_some((value, help))
    });
    for (i, (value, help)) in kept.enumerate() {
        match shell {
            Shell::Bash | Shell::Elvish => {
                if i != 0 {
                    write!(out, "{ifs}")?;
                }
                write!(out, "{value}")?;
            }
            Shell::Zsh => {
                if i != 0 {
                    write!(out, "{ifs}")?;
                }
                write!(out, "{}", value.replace('\\', "\\\\").replace(':', "\\:"))?;
                if let Some(help) = help {
                    write!(out, ":{}", help.replace('\\', "\\\\"))?;
                }
            }
            Shell::Fish | Shell::PowerShell => {
                write!(out, "{value}")?;
                if let Some(help) = help {
                    write!(out, "\t{help}")?;
                }
                writeln!(out)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
