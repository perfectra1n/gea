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

/// The shell a completion request names, when [`VAR`] makes one and `argv` is the scripts' own
/// call, `gea -- WORDS`, or a bare `gea` (or `gea --`) asking for the script: `None` (one `var_os`, at once) when the variable is unset, empty or
/// `0`, which is every run that is not a TAB, and for any other command line, so a variable a
/// failed completion left set does not turn `gea issue list` into a completion request.
pub fn requested(argv: &[OsString]) -> Option<std::ffi::OsString> {
    request_from(std::env::var_os(VAR), argv)
}

/// [`requested`] with the variable's value passed in.
pub fn request_from(var: Option<OsString>, argv: &[OsString]) -> Option<OsString> {
    let name = var?;
    // `gea -- WORDS` completes; a bare `gea` or `gea --` prints the registration script, as
    // `source <(GEA_COMPLETE=bash gea)` expects.
    let scripts_call = argv.len() == 1 || argv.get(1).is_some_and(|a| a == "--");
    (!name.is_empty() && name != "0" && scripts_call).then_some(name)
}

/// Answer the completion request for the shell named `name` (what [`requested`] returned), on
/// stdout. A failure to complete is no candidates, and exit 0; a shell gea writes no scripts for
/// is a usage error, as clap's engine makes it: an answer in the wrong format would be worse, and
/// a variable set by mistake must not make every command silently do nothing.
pub fn answer(name: &std::ffi::OsStr, argv: &[OsString]) -> gitea_core::Result<()> {
    let Some(shell) = name.to_str().and_then(Shell::from_name) else {
        let names: Vec<&str> =
            <Shell as clap::ValueEnum>::value_variants().iter().map(|s| s.as_str()).collect();
        return Err(gitea_core::error::usage(format!(
            "{VAR}={:?} names no shell gea completes for; expected one of {}, or unset it",
            name.to_string_lossy(),
            names.join(", ")
        )));
    };
    // A panic's message would land on the user's prompt.
    std::panic::set_hook(Box::new(|_| {}));
    let protocol = Protocol::from_env();
    let cwd = std::env::current_dir().ok();
    let mut out = crate::output::stdout();
    let _ = respond(shell, argv, &protocol, cwd.as_deref(), &mut out).and_then(|()| out.flush());
    Ok(())
}

/// What clap's scripts pass besides the words.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Protocol {
    /// `_CLAP_COMPLETE_INDEX`: the word being completed (bash, zsh, elvish).
    pub index: Option<usize>,
    /// `_CLAP_IFS`: what separates candidates (bash, zsh, elvish).
    pub ifs: Option<String>,
    /// bash's line, as gea's bash script passes it.
    pub bash: Option<BashLine>,
    /// `_GEA_COMP_WORDS`: PowerShell's words, as gea's PowerShell script passes them.
    pub powershell: Option<Vec<String>>,
}

/// What bash knows about the line that its words lose: `COMP_LINE`, `COMP_POINT` (a count of
/// characters) and `COMP_WORDBREAKS`. `COMP_WORDS` splits `localhost:3000` and `--flag=value` into
/// three words each, and readline replaces only the part of the word after its last break
/// character, so gea reads the words from the line itself ([`BashLine::words`]) and hands back
/// each candidate without the part already typed before that break ([`BashLine::read`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BashLine {
    pub line: String,
    pub point: usize,
    pub wordbreaks: String,
}

impl BashLine {
    fn from_env() -> Option<Self> {
        let line = std::env::var("_GEA_COMP_LINE").ok()?;
        let point = std::env::var("_GEA_COMP_POINT").ok()?.parse().ok()?;
        let wordbreaks = std::env::var("_GEA_COMP_WORDBREAKS").ok()?;
        Some(Self { line, point, wordbreaks })
    }

    /// The words up to the cursor, as the shell will read them when the line runs: split at
    /// unquoted whitespace, quotes removed, a backslash taking the next character (inside double
    /// quotes only before `$`, `` ` ``, `"`, `\\` or a newline, as bash reads it); an unclosed
    /// quote runs to the cursor. The last word is the one being completed, empty after a space.
    pub fn words(&self) -> Vec<String> {
        self.read().words
    }

    /// The line up to the cursor. `COMP_POINT` counts characters, not bytes, in a multibyte
    /// locale (bash 4.3 and later), so it is counted in characters here; past the end, it is the
    /// whole line.
    fn typed(&self) -> &str {
        match self.line.char_indices().nth(self.point) {
            Some((at, _)) => &self.line[..at],
            None => &self.line,
        }
    }

    /// [`BashLine::words`], and how much of the last word readline keeps when it inserts a
    /// completion: up to and including the last break character it would break the raw line at
    /// (an unquoted, unescaped `:`, `=` or `@`), or, inside a quote still open, what came before
    /// that quote. Found while reading the raw line, so `kind\:b` and `"kind:"b` keep nothing.
    fn read(&self) -> Read {
        let breaks =
            |c: char| !c.is_whitespace() && c != '"' && c != '\'' && self.wordbreaks.contains(c);
        let mut words = Vec::new();
        let mut word = String::new();
        // Where in `word` readline's own word starts: after the last break.
        let mut kept = 0;
        let mut quote: Option<(char, usize)> = None;
        let mut chars = self.typed().chars().peekable();
        while let Some(c) = chars.next() {
            match (quote.map(|(q, _)| q), c) {
                (Some(q), c) if c == q => quote = None,
                (Some('"'), '\\') => match chars.peek() {
                    Some(&next) if matches!(next, '$' | '`' | '"' | '\\' | '\n') => {
                        word.push(next);
                        chars.next();
                    }
                    _ => word.push('\\'),
                },
                (None, '\\') => word.extend(chars.next()),
                (Some(_), c) => word.push(c),
                (None, '\'' | '"') => quote = Some((c, word.len())),
                (None, c) if c.is_whitespace() => {
                    if !word.is_empty() {
                        words.push(std::mem::take(&mut word));
                    }
                    kept = 0;
                }
                (None, c) => {
                    word.push(c);
                    if breaks(c) {
                        kept = word.len();
                    }
                }
            }
        }
        let kept = quote.map_or(kept, |(_, at)| at);
        words.push(word);
        Read { words, kept }
    }
}

impl Protocol {
    /// The words in `_GEA_COMP_WORDS`'s value, joined by U+001F, the word under the cursor last
    /// (empty after a space). One variable rather than arguments, which PowerShell 5.1 (and 7 with
    /// Legacy argument passing) passes without the empty ones.
    pub fn powershell_words(joined: Option<String>) -> Option<Vec<String>> {
        joined.map(|j| j.split('\u{1f}').map(str::to_owned).collect())
    }

    fn from_env() -> Self {
        Self {
            index: std::env::var("_CLAP_COMPLETE_INDEX").ok().and_then(|i| i.parse().ok()),
            ifs: std::env::var("_CLAP_IFS").ok(),
            powershell: Self::powershell_words(std::env::var("_GEA_COMP_WORDS").ok()),
            bash: BashLine::from_env(),
        }
    }
}

/// bash's line, read: the words, and how many bytes of the last one readline keeps.
struct Read {
    words: Vec<String>,
    kept: usize,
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
    if let (Shell::PowerShell, Some(line)) = (shell, &protocol.powershell)
        && line.len() > 1
    {
        let words: Vec<OsString> = line.iter().map(OsString::from).collect();
        let index = words.len() - 1;
        let tilde = typed_tilde(&words[index]);
        let found = complete(shell, words, index, cwd);
        return write(shell, &found, protocol, tilde, out);
    }
    if let (Shell::Bash, Some(line)) = (shell, &protocol.bash) {
        let Read { words, kept } = line.read();
        let index = words.len() - 1;
        let current = words.last().map_or("", String::as_str);
        let typed = current.get(..kept).unwrap_or("").to_owned();
        let tilde = current.starts_with('~');
        let words = words.into_iter().map(OsString::from).collect();
        let found = complete(shell, words, index, cwd)
            .into_iter()
            .filter_map(|c| {
                let value = c.get_value().to_str()?.strip_prefix(typed.as_str())?.to_owned();
                Some(CompletionCandidate::new(value).help(c.get_help().cloned()))
            })
            .collect::<Vec<_>>();
        return write(shell, &found, protocol, tilde, out);
    }
    let index = match shell {
        Shell::Bash | Shell::Zsh | Shell::Elvish => protocol.index.unwrap_or_default(),
        // gea's PowerShell script passes its words in `_GEA_COMP_WORDS` (above); this is for a
        // script from before that, which named the cursor's word in `_CLAP_COMPLETE_INDEX`.
        Shell::PowerShell => protocol.index.unwrap_or(words.len() - 1),
        Shell::Fish => words.len() - 1,
    };
    // zsh leaves the empty word under the cursor out of the line.
    while words.len() <= index {
        words.push(OsString::new());
    }
    let tilde = typed_tilde(&words[index]);
    let found = complete(shell, words, index, cwd);
    write(shell, &found, protocol, tilde, out)
}

/// Whether the word being completed starts with a `~` the user typed (`~/Doc`): a candidate
/// that keeps it is theirs to have expanded, not a value the shell would misread.
fn typed_tilde(word: &OsString) -> bool {
    word.to_str().is_some_and(|w| w.starts_with('~'))
}

/// The candidates for `words[index]`, shell-agnostic, before any shell drops what it cannot
/// quote.
pub fn complete(
    shell: Shell,
    words: Vec<OsString>,
    index: usize,
    cwd: Option<&std::path::Path>,
) -> Vec<CompletionCandidate> {
    let (words, index) =
        context::expand_alias(words, index, |w| crate::cmd::alias::expand_with(w, drop));
    let tree = tree_for(words.get(..index).unwrap_or(&words));
    let ctx = Arc::new(Context::read(shell, words.clone(), index, &tree));
    // `--cwd` on the line, and from here on nothing may write or ask.
    crate::session::begin(&ctx.globals);
    crate::session::begin_inspect();
    crate::session::begin_completion();
    let mut tree = sources::annotate(tree, &ctx).add(SubcommandCandidates::new(aliases));
    // Files a command reads or writes stay relative to the shell's directory, `--cwd` or not
    // (`docs/porcelain-conventions.md`); only a path naming a checkout follows `--cwd`, which
    // `sources` completes itself.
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

/// `value` as `shell`'s script must be handed it, or `None` when it cannot be offered.
///
/// bash and elvish insert a candidate verbatim, so one the shell would split or expand when the
/// line runs would arrive as something else: it is dropped ([`splits_or_expands`]). Anything
/// else is offered as it is, non-ASCII names (`größe`, `feature/café`) included. PowerShell
/// inserts the completion text verbatim too, but reads a word in single quotes literally, so
/// anything it would not read as one plain word — a space, a `,` (an array), a leading `@`
/// (splatting), a `$`, a quote — is offered single-quoted, a `'` inside doubled. zsh's and
/// fish's scripts quote what they insert, fish all but a leading `~`, which is dropped.
///
/// `typed_tilde` is whether the user began the word with `~` themselves (a path from home,
/// `~/Doc`): then a candidate that keeps that `~` is offered, since expanding it is what they
/// asked for. A `~` gea would add (a server's label `~wip`) is still not.
fn for_shell(shell: Shell, value: &str, typed_tilde: bool) -> Option<std::borrow::Cow<'_, str>> {
    use std::borrow::Cow;
    // Only a path's own `~` (`~`, `~/…`): `~root` from a server is root's home, typed or not.
    let theirs = typed_tilde && (value == "~" || value.starts_with("~/"));
    match shell {
        // fish escapes what it inserts, but not a leading `~`, which it would then read as a
        // home directory: such a candidate is not offered, unless the user typed that `~`.
        Shell::Fish => (theirs || !value.starts_with('~')).then_some(Cow::Borrowed(value)),
        Shell::Zsh => Some(Cow::Borrowed(value)),
        Shell::Bash | Shell::Elvish => {
            // `~` alone is the user's home, and needs no more than that.
            let ok = if theirs {
                value == "~" || !splits_or_expands(&value[1..])
            } else {
                !splits_or_expands(value)
            };
            ok.then_some(Cow::Borrowed(value))
        }
        // PowerShell expands a bare `~/…` for a native command (not on Windows, where it leaves
        // it as typed), and never a quoted one: a path the user started with `~` is offered bare,
        // or not at all when what follows would need quoting.
        Shell::PowerShell if theirs => {
            (!value[1..].chars().any(powershell_special)).then_some(Cow::Borrowed(value))
        }
        Shell::PowerShell => Some(powershell_word(value)),
    }
}

/// Whether bash (or elvish) would read `value`, inserted bare, as anything but itself: it splits
/// on whitespace, takes quotes, `\` and `` ` ``, expands `$`, `!` (history), globs (`*?[`) and
/// braces (`{a,b}`), and ends or redirects a command at `;|&<>()`. At the start of a word, `~` is
/// a home directory and `#` begins a comment, so a value starting with either is dropped too; in
/// the middle of a word both are literal (`feature#2` is one word).
fn splits_or_expands(value: &str) -> bool {
    const SPECIAL: &str = "'\"\\`$!*?[]{};|&<>()";
    value.is_empty()
        || value.starts_with(['~', '#'])
        || value.chars().any(|c| c.is_whitespace() || c.is_control() || SPECIAL.contains(c))
}

/// Whether PowerShell reads `c` in a bare word as anything but itself: whitespace, a quote of
/// any kind it takes for one, a variable or splat, an array's `,`, a subexpression, a statement's
/// end, a pipe or redirect, a comment, its escape, or a wildcard (`*?[]`, which it globs in a
/// bare argument). Letters of any script are themselves.
fn powershell_special(c: char) -> bool {
    c.is_whitespace()
        || c.is_control()
        || "'\"`$@,;(){}|&<>#*?[]".contains(c)
        || ('\u{2018}'..='\u{201E}').contains(&c)
}

/// `value` as one PowerShell word: bare when PowerShell reads it as itself, else single-quoted.
fn powershell_word(value: &str) -> std::borrow::Cow<'_, str> {
    let plain = !value.is_empty()
        && !value.starts_with(['@', '#', '<', '>'])
        && value.chars().all(|c| c.is_ascii_alphanumeric() || "-_./:=+%@".contains(c));
    match plain {
        true => std::borrow::Cow::Borrowed(value),
        false => std::borrow::Cow::Owned(powershell_single_quoted(value)),
    }
}

/// `value` in a PowerShell single-quoted string. PowerShell ends one at any single quote mark,
/// the curly ones (U+2018 to U+201B) as well as `'`, so each of them is doubled.
pub fn powershell_single_quoted(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for c in value.chars() {
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            out.push(c);
        }
        out.push(c);
    }
    out.push('\'');
    out
}

/// The candidates as `shell`'s script reads them: what clap's writer for that shell writes.
fn write(
    shell: Shell,
    found: &[CompletionCandidate],
    protocol: &Protocol,
    typed_tilde: bool,
    out: &mut dyn Write,
) -> std::io::Result<()> {
    let ifs = protocol.ifs.as_deref().unwrap_or("\n");
    let kept = found.iter().filter_map(|c| {
        let value = for_shell(shell, c.get_value().to_str()?, typed_tilde)?;
        let help =
            c.get_help().map(|h| h.to_string().lines().next().unwrap_or_default().to_owned());
        Some((value, help))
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
