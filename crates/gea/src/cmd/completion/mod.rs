//! `gea completion` — a shell completion script, and the engine that script calls back into.
//!
//! # Two kinds of script
//!
//! The default script is a few lines that run `GEA_COMPLETE=<shell> gea -- <words>` on every TAB
//! and offer what that prints ([`engine::answer`], checked first thing in `main`). Because gea
//! answers, the answer can come from anywhere gea can look: the whole command tree, `gea raw`'s
//! operations and flags included (built for the one group on the line, see [`engine`]), the
//! hosts and aliases in the configuration, git's remotes and branches, and values from the
//! selected instance — issue numbers, labels, branches — through a runtime that only looks
//! ([`api`]). `gea completion <shell> --static` prints the self-contained script clap generates
//! ahead of time instead: it never runs gea, so it completes commands and flags only, and stops
//! at `gea raw`'s group names, because the 506 operations under them are what the two-phase parse
//! exists to avoid building and would make a bash script well over a megabyte.
//!
//! Every script ends with a marker comment, `# gea <version> <kind> completion` ([`marker`]), so
//! `gea doctor` can tell a script this version wrote from one an older version left behind.

pub mod api;
pub mod context;
pub mod engine;
pub mod sources;

use clap::builder::PossibleValue;
use clap::{Args as ClapArgs, Command, ValueEnum};
use gitea_core::Result;

use crate::cmd::support;
use crate::cmd::support::Emit;
use crate::global::GlobalOpts;

/// The environment variable the scripts set when they call back into gea. Not clap's default
/// `COMPLETE`, which every clap program shares.
pub const VAR: &str = "GEA_COMPLETE";

#[derive(Debug, ClapArgs)]
#[command(after_long_help = LONG_HELP)]
pub struct Args {
    /// Shell to generate a script for
    #[arg(value_name = "SHELL", value_enum)]
    pub shell: Shell,
    /// Print a self-contained script that never runs gea while completing: no values from your
    /// configuration or instance, and no raw operations
    #[arg(long = "static")]
    pub static_script: bool,
}

const LONG_HELP: &str = "\
Generate a shell completion script.

The script runs gea each time you press TAB, so commands, flags, `gea raw`
operations and their flags complete, and so do values: hosts and aliases from
your configuration, git remotes and branches, and issue numbers, pull requests,
labels, milestones, branches and more from the selected instance. Instance
lookups use your saved login, take at most a second and a half, and change
nothing; turn them off with `gea config set api_completion disabled` (add
--host for one instance).

--static prints a self-contained script that never runs gea instead. It covers
commands, flags and `gea raw` group names, and nothing from your configuration
or instance. Individual raw operations are not included in it. Find them with
`gea raw search <words>` or `gea raw <group> --help`.

  gea completion bash > ~/.local/share/bash-completion/completions/gea
  gea completion zsh  > \"${fpath[1]}/_gea\"
  gea completion fish > ~/.config/fish/completions/gea.fish
  gea completion bash --static > /etc/bash_completion.d/gea

The scripts call `gea -- <words>` with GEA_COMPLETE set; only that call is a
completion request. A bare `gea` with GEA_COMPLETE set prints the script, as
`source <(GEA_COMPLETE=bash gea)` expects, so a GEA_COMPLETE left set in a shell
changes only what a bare `gea` does; any other command runs as usual.

The PowerShell script calls the `gea` on PATH, so it follows what `gea` means in
that shell (a version manager's shim included); only when PATH has no gea as it
is written does it name this gea by its path.";

/// The shells gea writes scripts for.
///
/// Spelled out locally rather than re-exporting `clap_complete::Shell` so that the value list in
/// `--help` is ours and cannot silently grow or shrink with a dependency bump — a completion for a
/// shell we have never tested is not a feature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shell {
    Bash,
    Zsh,
    Fish,
    PowerShell,
    Elvish,
}

impl ValueEnum for Shell {
    fn value_variants<'a>() -> &'a [Self] {
        &[Self::Bash, Self::Zsh, Self::Fish, Self::PowerShell, Self::Elvish]
    }

    fn to_possible_value(&self) -> Option<PossibleValue> {
        Some(PossibleValue::new(self.as_str()))
    }
}

impl Shell {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bash => "bash",
            Self::Zsh => "zsh",
            Self::Fish => "fish",
            Self::PowerShell => "powershell",
            Self::Elvish => "elvish",
        }
    }

    /// The shell a script names in [`VAR`]: one of ours, or a path to it (`$SHELL`), or `pwsh`.
    pub fn from_name(name: &str) -> Option<Self> {
        let stem = std::path::Path::new(name).file_stem()?.to_str()?;
        match stem {
            "bash" => Some(Self::Bash),
            "zsh" => Some(Self::Zsh),
            "fish" => Some(Self::Fish),
            "powershell" | "pwsh" | "powershell_ise" => Some(Self::PowerShell),
            "elvish" => Some(Self::Elvish),
            _ => None,
        }
    }

    /// clap's adapter for the shell, which writes the registration script.
    fn env_completer(self) -> &'static dyn clap_complete::env::EnvCompleter {
        match self {
            Self::Bash => &clap_complete::env::Bash,
            Self::Zsh => &clap_complete::env::Zsh,
            Self::Fish => &clap_complete::env::Fish,
            Self::PowerShell => &clap_complete::env::Powershell,
            Self::Elvish => &clap_complete::env::Elvish,
        }
    }
}

impl From<Shell> for clap_complete::Shell {
    fn from(s: Shell) -> Self {
        match s {
            Shell::Bash => Self::Bash,
            Shell::Zsh => Self::Zsh,
            Shell::Fish => Self::Fish,
            Shell::PowerShell => Self::PowerShell,
            Shell::Elvish => Self::Elvish,
        }
    }
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    if globals.wants_machine_output() {
        return Err(support::usage(
            "a completion script is shell code, not a JSON document; drop --json, --jq, \
             --template and --csv",
        ));
    }
    let (shell, static_script) = (args.shell, args.static_script);
    Emit::plain(globals).render_text(|out| match static_script {
        true => write_static(shell, out),
        false => write_dynamic(shell, out),
    })
}

/// The script that calls back into `gea` by name (found on `PATH`, so a script generated once
/// and shipped in a release archive works wherever gea is installed), ending with [`marker`].
pub fn write_dynamic(shell: Shell, out: &mut dyn std::io::Write) -> std::io::Result<()> {
    write_dynamic_for(shell, &completer_program(), out)
}

/// [`write_dynamic`], with the PowerShell script calling `program` (see [`powershell_script`]).
pub(crate) fn write_dynamic_for(
    shell: Shell,
    program: &str,
    out: &mut dyn std::io::Write,
) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut script = Vec::new();
    shell.env_completer().write_registration(VAR, "gea", "gea", "gea", &mut script)?;
    let script = String::from_utf8_lossy(&script);
    let mut body: Vec<u8> = Vec::new();
    match shell {
        // bash splits `COMP_WORDS` at `COMP_WORDBREAKS` (`:`, `=`, `@`), so `-R h:3000/o/r` reaches
        // gea as four words: the line itself, the cursor and the break characters go along too,
        // and the engine reads the words from them (`engine::BashLine`).
        Shell::Bash => body.write_all(script.replace(BASH_ANCHOR, BASH_LINE).as_bytes())?,
        // clap's PowerShell script runs `Invoke-Expression` over the line, which runs what is
        // on it; gea's takes the words as text instead (see [`POWERSHELL`]).
        Shell::PowerShell => body.write_all(powershell_script(program).as_bytes())?,
        Shell::Zsh | Shell::Fish | Shell::Elvish => {
            body.write_all(script.as_bytes())?;
        }
    }
    if shell == Shell::Zsh {
        // Installed as `_gea` on `fpath`, the file is autoloaded as the function `_gea` on the
        // first TAB, and running it only defines and registers the completer: without this the
        // first TAB of every shell would complete nothing. Sourced instead, `funcstack[1]` is not
        // `_gea` and nothing runs.
        writeln!(body, "{ZSH_AUTOLOAD}")?;
    }
    finish(&body, Kind::Dynamic, out)
}

/// `body`, then the [`marker`] for it.
fn finish(body: &[u8], kind: Kind, out: &mut dyn std::io::Write) -> std::io::Result<()> {
    out.write_all(body)?;
    let text = String::from_utf8_lossy(body);
    if !text.is_empty() && !text.ends_with('\n') {
        writeln!(out)?;
    }
    writeln!(out, "{}", marker_for(kind, &text))
}

/// The program the PowerShell script calls to complete; see [`program_for`]. The release
/// archives' scripts are written by a `gea` found on `PATH`, so they name no path.
fn completer_program() -> String {
    let exe = std::env::current_exe().ok();
    let on_path =
        crate::cmd::doctor::find_on_path(std::env::var_os("PATH"), std::env::var("PATHEXT").ok());
    program_for(exe.as_deref(), on_path.as_deref())
}

/// The program a PowerShell completion script calls, from the running binary (`exe`, as the
/// system reports it) and the `gea` `PATH` finds: plain `gea` whenever `PATH` finds one, whatever
/// file it is (a version manager's shim, another install), so completion follows what `gea`
/// means in that shell; this binary's path only when `PATH` has no `gea` at all.
pub fn program_for(exe: Option<&std::path::Path>, on_path: Option<&std::path::Path>) -> String {
    match (on_path, exe) {
        (None, Some(exe)) => exe.to_string_lossy().into_owned(),
        _ => "gea".to_owned(),
    }
}

/// The program a PowerShell completion script names, decoded from its base64; `None` for one
/// that calls the `gea` on `PATH` (or is not gea's).
pub fn embedded_program(script: &str) -> Option<String> {
    let start = script.find("FromBase64String('")? + "FromBase64String('".len();
    let encoded = &script[start..start + script[start..].find('\'')?];
    String::from_utf8(unbase64(encoded)?).ok()
}

/// Standard base64, with padding, decoded; `None` when it is not.
fn unbase64(text: &str) -> Option<Vec<u8>> {
    let value = |c: u8| match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    };
    let bytes = text.trim_end_matches('=').as_bytes();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let mut n = 0u32;
        for (i, c) in chunk.iter().enumerate() {
            n |= u32::from(value(*c)?) << (18 - 6 * i);
        }
        for i in 0..chunk.len().saturating_sub(1) {
            out.push((n >> (16 - 8 * i) & 0xff) as u8);
        }
    }
    Some(out)
}

/// [`POWERSHELL`] calling `program`. A path that is gone by the time of a TAB (gea moved, or
/// upgraded elsewhere) falls back to the `gea` on `PATH`.
///
/// The path goes in base64, decoded when the script runs, so nothing in it (a quote of any of
/// the kinds PowerShell ends a string at, a `$`) can be read as code.
pub fn powershell_script(program: &str) -> String {
    let named = if program == "gea" {
        "'gea'".to_owned()
    } else {
        format!(
            "[System.Text.Encoding]::UTF8.GetString([System.Convert]::FromBase64String('{}'))",
            base64(program.as_bytes())
        )
    };
    // The one line that names it, by its own placeholder: the fallback to `gea` is left alone.
    POWERSHELL.replace("$program = @PROGRAM@", &format!("$program = {named}"))
}

/// `bytes` in standard base64, with padding.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(ALPHABET[(n >> (18 - 6 * i) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// gea's PowerShell registration, in place of clap's, which ran `Invoke-Expression` over the
/// line typed so far: a TAB then ran what was on the line (a redirection truncated its file, a
/// `$(…)` was evaluated), and a TAB inside an open quote threw before `GEA_COMPLETE` was put back,
/// so every later `gea` in the session answered as the completion engine.
///
/// This one evaluates nothing. The words are the parsed command's elements up to the cursor,
/// each as its text (a quoted string's value, never expanded); a redirection is not an element.
/// They reach gea in one variable, `_GEA_COMP_WORDS`, joined by U+001F with the word under the
/// cursor last, rather than as arguments, which PowerShell 5.1 (and 7 with Legacy argument
/// passing) passes without the empty ones. The variables and `$LASTEXITCODE` are put back in
/// `finally`, whatever happens.
const POWERSHELL: &str = r#"
Register-ArgumentCompleter -Native -CommandName gea -ScriptBlock {
    param($wordToComplete, $commandAst, $cursorPosition)

    # The words up to the cursor, read from the parsed line and never run: the word under the
    # cursor last, as typed up to the cursor; an empty one after a space.
    # The quotes PowerShell reads: ' and ", and the curly ones it takes for them (U+2018 to U+201E).
    $quotes = [char[]]@(39, 34, 0x2018, 0x2019, 0x201A, 0x201B, 0x201C, 0x201D, 0x201E)
    $singles = [char[]]@(39, 0x2018, 0x2019, 0x201A, 0x201B)
    $words = [System.Collections.Generic.List[string]]::new()
    $current = $false
    foreach ($element in $commandAst.CommandElements) {
        $extent = $element.Extent
        if ($extent.StartOffset -gt $cursorPosition) { break }
        $constant = $element -is [System.Management.Automation.Language.StringConstantExpressionAst]
        if ($extent.EndOffset -ge $cursorPosition) {
            # A string with a variable in it PowerShell replaces whole, variable and all, and what
            # the variable holds is not gea's to look up: nothing is offered there.
            if ($element -is [System.Management.Automation.Language.ExpandableStringExpressionAst]) { return }
            if ($constant -and $extent.EndOffset -eq $cursorPosition) {
                # The cursor at its end: its value, quotes and escapes read as PowerShell reads
                # them (`'b.test'`, `--repo='o`, `'it''s'`).
                $text = $element.Value
            } else {
                $text = $extent.Text.Substring(0, $cursorPosition - $extent.StartOffset)
                $single = $text.Length -gt 0 -and $singles -contains $text[0]
                # Only the quote that opens the word: in `'''t` the doubled quote after it is
                # one quote of the value.
                $opened = $text.Length -gt 0 -and $quotes -contains $text[0]
                if ($opened) { $text = $text.Substring(1) }
                # `--repo='o`: in a word that did not open with a quote, the quote that follows
                # the first `=` a quote follows opens the rest and is not part of it
                # (`--add-label='x=y` has another `=` in it; `--add-label=x='y` and a bare
                # `x='y` are `x=y`). In a word that opened with a quote (`"x='y`), it is the
                # value's.
                $eq = -1
                if (-not $opened) {
                    for ($i = 0; $i + 1 -lt $text.Length; $i++) {
                        if ($text[$i] -eq '=' -and $quotes -contains $text[$i + 1]) { $eq = $i; break }
                    }
                }
                if ($eq -ge 0) {
                    $single = $single -or $singles -contains $text[$eq + 1]
                    $text = $text.Remove($eq + 1, 1)
                }
                # Inside single quotes a doubled quote is one, as PowerShell reads it.
                if ($single) { $text = [regex]::Replace($text, '[\x27\u2018-\u201B]{2}', "'") }
            }
            $words.Add($text)
            $current = $true
            break
        }
        if ($constant -or
            $element -is [System.Management.Automation.Language.ExpandableStringExpressionAst]) {
            $words.Add($element.Value)
        } else {
            $words.Add($extent.Text)
        }
    }
    if (-not $current) { $words.Add('') }
    # The words travel joined by U+001F: one holding it would split, so complete nothing.
    foreach ($word in $words) { if ($word.Contains([char]31)) { return } }

    # Passed in one variable, joined by U+001F, not as arguments: PowerShell 5.1 (and 7 with
    # Legacy argument passing) drops an empty argument to a native command. Running gea sets
    # $LASTEXITCODE, which is put back as it was, or removed if there was none (read so that
    # strict mode does not throw on one that is not there).
    # The gea that wrote this script, or the one on PATH once that is gone.
    $program = @PROGRAM@
    if ($program -ne 'gea' -and -not (Test-Path -LiteralPath $program -PathType Leaf)) { $program = 'gea' }
    $hadCode = Test-Path Variable:global:LASTEXITCODE
    $code = if ($hadCode) { (Get-Variable -Scope Global -Name LASTEXITCODE).Value }
    $before = $env:GEA_COMPLETE, $env:_GEA_COMP_WORDS
    # gea writes UTF-8, and PowerShell reads a native command's output in this encoding: set
    # while gea runs, when it is not UTF-8 already. Where there is no console (PowerShell ISE)
    # reading or setting it can throw, which must not stop the completion or the restore.
    $encoding = $null
    try { $encoding = [Console]::OutputEncoding } catch { }
    $recode = $null -ne $encoding -and $encoding.WebName -ne 'utf-8'
    try {
        $env:GEA_COMPLETE = 'powershell'
        $env:_GEA_COMP_WORDS = $words -join [char]31
        if ($recode) {
            try { [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false) } catch { $recode = $false }
        }
        # The marker quoted: a bare -- is PowerShell's own when gea is a script (a .ps1 shim).
        $results = @(& $program '--' gea 2>$null)
        foreach ($line in $results) {
            $value, $help = "$line" -split "`t", 2
            if (-not $value) { continue }
            if (-not $help) { $help = $value }
            [System.Management.Automation.CompletionResult]::new($value, $value, 'ParameterValue', $help)
        }
    } catch {
    } finally {
        # The variables first: nothing after them can keep them from being put back.
        $env:GEA_COMPLETE, $env:_GEA_COMP_WORDS = $before
        if ($hadCode) {
            Set-Variable -Scope Global -Name LASTEXITCODE -Value $code
        } else {
            Remove-Variable -Scope Global -Name LASTEXITCODE -ErrorAction Ignore
        }
        if ($recode) {
            try { [Console]::OutputEncoding = $encoding } catch { }
        }
    }
}
"#;

/// The line of clap's bash script after which [`BASH_LINE`] goes.
const BASH_ANCHOR: &str = "        _CLAP_COMPLETE_SPACE=\"$_CLAP_COMPLETE_SPACE\" \\\n";

/// [`BASH_ANCHOR`], then the variables the engine re-reads the line from.
const BASH_LINE: &str = "        _CLAP_COMPLETE_SPACE=\"$_CLAP_COMPLETE_SPACE\" \\\n        \
     _GEA_COMP_LINE=\"$COMP_LINE\" _GEA_COMP_POINT=\"$COMP_POINT\" \
     _GEA_COMP_WORDBREAKS=\"$COMP_WORDBREAKS\" \\\n";

/// The zsh script's last line of code: complete at once when the file runs as the autoloaded
/// `_gea`. The function name is the one clap's zsh registration defines for `gea`.
const ZSH_AUTOLOAD: &str =
    r#"if [ "$funcstack[1]" = "_gea" ]; then _clap_dynamic_completer_gea "$@"; fi"#;

/// clap's self-contained script over [`root`], ending with [`marker`].
fn write_static(shell: Shell, out: &mut dyn std::io::Write) -> std::io::Result<()> {
    let mut cmd = root();
    let mut body = Vec::new();
    clap_complete::generate(clap_complete::Shell::from(shell), &mut cmd, "gea", &mut body);
    if shell == Shell::PowerShell {
        body = ascii(&String::from_utf8_lossy(&body)).into_bytes();
    }
    finish(&body, Kind::Static, out)
}

/// `text` in plain ASCII, for a PowerShell script: PowerShell 5.1 reads gea's output in an OEM
/// code page, and a script saved through it (`| Set-Content`) would carry its non-ASCII help
/// text re-encoded, and no longer match its checksum. The punctuation help text uses (`…`, `—`,
/// `→`) becomes its ASCII spelling, and anything else `?`, never a quote mark.
fn ascii(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            c if c.is_ascii() => out.push(c),
            '\u{2026}' => out.push_str("..."),
            '\u{2014}' | '\u{2013}' => out.push('-'),
            '\u{2192}' => out.push_str("->"),
            // Never a quote: in the script's strings one would end the string.
            _ => out.push('?'),
        }
    }
    out
}

/// Which kind of script `gea completion` wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A script that calls back into `gea` on each TAB.
    Dynamic,
    /// A self-contained script (`--static`).
    Static,
}

impl Kind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Dynamic => "dynamic",
            Self::Static => "static",
        }
    }
}

/// The comment every script ends with, `# gea <version> <kind> completion`: how `gea doctor`
/// tells a script this version wrote from one an older version left behind. `#` starts a
/// comment in every shell gea writes for. It is the script's last line, in exactly the form a
/// released gea reads; the [`checksum`] of the lines above goes on its own line just before it
/// ([`marker_for`]).
pub fn marker(kind: Kind) -> String {
    format!("# gea {} {} completion", env!("CARGO_PKG_VERSION"), kind.as_str())
}

/// The checksum line for `body`, the script above it, then [`marker`]: the two lines that end
/// every script gea writes.
fn marker_for(kind: Kind, body: &str) -> String {
    format!("{CHECKSUM_LINE} {}\n{}", checksum(body.lines()), marker(kind))
}

/// What the line holding a script's checksum starts with.
const CHECKSUM_LINE: &str = "# gea checksum";

/// The SHA-256 of `lines`, each without its line ending, joined with `\n`: the same for a
/// script saved with CRLF (PowerShell's `Set-Content`) or with a UTF-8 BOM read away.
fn checksum<'a>(lines: impl Iterator<Item = &'a str>) -> String {
    use sha2::Digest as _;
    let mut hasher = sha2::Sha256::new();
    for (i, line) in lines.enumerate() {
        if i > 0 {
            hasher.update(b"\n");
        }
        hasher.update(line.trim_end_matches('\r').as_bytes());
    }
    hasher.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// gea's marker line, read: its version, its kind, and the checksum on the line above it when
/// there is one (a gea from before checksums wrote none; one from before this form put it at
/// the end of the marker line).
struct Marker<'a> {
    version: &'a str,
    kind: Kind,
    checksum: Option<&'a str>,
}

fn parse_marker(line: &str) -> Option<Marker<'_>> {
    let words: Vec<&str> = line.split_whitespace().collect();
    let (version, kind, checksum) = match words.as_slice() {
        ["#", "gea", version, kind, "completion"] => (*version, *kind, None),
        ["#", "gea", version, kind, "completion", sum] => (*version, *kind, Some(*sum)),
        _ => return None,
    };
    let kind = match kind {
        "dynamic" => Kind::Dynamic,
        "static" => Kind::Static,
        _ => return None,
    };
    Some(Marker { version, kind, checksum })
}

/// The last marker line in `script`, read, and the index of the first line the checksum does
/// not cover: the checksum line above the marker, when there is one, or the marker itself.
fn find_marker(script: &str) -> Option<(usize, Marker<'_>)> {
    let lines: Vec<&str> = script.lines().collect();
    let (at, mut marker) =
        lines.iter().enumerate().rev().find_map(|(i, l)| parse_marker(l.trim()).map(|m| (i, m)))?;
    let above = at.checked_sub(1).and_then(|i| {
        let sum = lines[i].trim().strip_prefix(CHECKSUM_LINE)?.trim();
        (!sum.is_empty() && !sum.contains(' ')).then_some((i, sum))
    });
    match above {
        Some((i, sum)) => {
            marker.checksum = Some(sum);
            Some((i, marker))
        }
        None => Some((at, marker)),
    }
}

/// Whether `script` was written by this version of gea: its marker, of either kind, names this
/// version. A script changed after gea wrote it ([`edited`]) is still current: it is up to date.
pub fn is_current(script: &str) -> bool {
    find_marker(script).is_some_and(|(_, m)| m.version == env!("CARGO_PKG_VERSION"))
}

/// Whether `line` (trimmed) is gea's marker, of either kind, from any version.
fn is_marker(line: &str) -> bool {
    parse_marker(line).is_some()
}

/// Which kind of script `script` is, by its marker, whichever version wrote it: so a `--static`
/// script is regenerated as one. A script with no marker was written by a gea from before
/// markers, which wrote only self-contained scripts, so it is a static one too.
///
/// This holds for upgrades *from* this version on. An older gea running `gea upgrade` to this
/// one regenerates with its own command line, `gea completion <shell>`, which now prints the
/// dynamic script: that one upgrade moves a script to the dynamic kind, and
/// `gea completion <shell> --static` puts the static one back.
pub fn kind_of(script: &str) -> Kind {
    // The marker wherever it is: lines the user added after it ([`edited`]) do not change what
    // gea wrote. One with none is from before markers, when gea wrote only static scripts.
    find_marker(script).map_or(Kind::Static, |(_, m)| m.kind)
}

/// Whether `script` was changed by hand after gea wrote it: a line added after its marker, or,
/// where the marker carries a [`checksum`], any difference in the lines above it. Such a script
/// is never overwritten. One with no marker at all is an old gea's, from before markers.
pub fn edited(script: &str) -> bool {
    let Some((at, marker)) = find_marker(script) else { return false };
    let added = !last_line(script).is_some_and(is_marker);
    let changed = marker.checksum.is_some_and(|sum| checksum(script.lines().take(at)) != sum);
    added || changed
}

/// The arguments that regenerate a script of `kind` for `shell`: `completion <shell>`, with
/// `--static` for a static one.
pub fn regenerate_args(shell: &str, kind: Kind) -> Vec<&str> {
    let mut args = vec!["completion", shell];
    if kind == Kind::Static {
        args.push("--static");
    }
    args
}

/// An installed completion script's text, whatever it was saved as: UTF-8 (a BOM dropped), or
/// UTF-16 when it starts with one's BOM — which is what PowerShell 5.1's `>` writes. `None` when
/// it cannot be read or decoded.
pub fn read_script(path: &std::path::Path) -> Option<String> {
    decode(&std::fs::read(path).ok()?)
}

fn decode(bytes: &[u8]) -> Option<String> {
    let units = |rest: &[u8], unit: fn([u8; 2]) -> u16| -> Vec<u16> {
        rest.as_chunks::<2>().0.iter().map(|&pair| unit(pair)).collect()
    };
    match bytes {
        [0xFF, 0xFE, rest @ ..] => String::from_utf16(&units(rest, u16::from_le_bytes)).ok(),
        [0xFE, 0xFF, rest @ ..] => String::from_utf16(&units(rest, u16::from_be_bytes)).ok(),
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8(rest.to_vec()).ok(),
        all => String::from_utf8(all.to_vec()).ok(),
    }
}

fn last_line(script: &str) -> Option<&str> {
    script.lines().rev().find(|l| !l.trim().is_empty()).map(str::trim)
}

/// The command tree completions are generated from, and the same tree `alias set` checks a new
/// alias against: the real root, [`crate::cli::command`], so no command can be missing from it
/// (`gea web` was, while this was a hand-built copy).
///
/// The one change is under `raw`: the real root forwards everything after `raw` to the layer-2
/// parse, so for completion the group names are hung off it as stubs. The engine swaps in the
/// real subtree of the one group on the line ([`engine`]).
pub fn root() -> Command {
    crate::cli::command().mut_subcommand("raw", |raw| {
        // `x` is `raw`'s hidden alias, answered by the layer-2 peek rather than by clap.
        raw.alias("x")
            .args_conflicts_with_subcommands(true)
            .subcommands(raw_group_stubs().get_subcommands().cloned())
    })
}

/// `gea raw <group>` with no leaves under it.
///
/// The group names come from the generated table, so they cannot drift from what `gea raw` will
/// actually accept.
fn raw_group_stubs() -> Command {
    let mut raw = Command::new("raw")
        .visible_alias("x")
        .about("Call any Gitea API operation directly")
        .subcommand(
            Command::new("search")
                .about("Find an operation by keyword")
                .arg(clap::Arg::new("terms").num_args(1..)),
        );
    for group in gitea_client::meta::GROUPS {
        raw = raw.subcommand(Command::new(group.name).about(group.about));
    }
    raw
}

/// Every top-level word `gea` itself answers to, read from the command tree, for `alias set`'s
/// check of a new alias's name. Worked out once per process, and only when asked; running an
/// alias reads `alias::COMMANDS` instead, which a test holds to this.
pub fn command_names() -> &'static [String] {
    static NAMES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    NAMES.get_or_init(|| {
        let root = root();
        let mut out = Vec::new();
        for sc in root.get_subcommands() {
            out.push(sc.get_name().to_owned());
            out.extend(sc.get_all_aliases().map(str::to_owned));
        }
        out.sort();
        out.dedup();
        out
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn script(shell: Shell, dynamic: bool) -> String {
        let mut buf = Vec::new();
        match dynamic {
            // As the release archives' scripts are written: by a `gea` found on PATH.
            true => write_dynamic_for(shell, "gea", &mut buf).unwrap(),
            false => write_static(shell, &mut buf).unwrap(),
        }
        String::from_utf8(buf).expect("scripts are UTF-8")
    }

    /// Bug this prevents: a hand-built copy of the tree drifting from the real one, so a
    /// command (it was `gea web`) is neither completed nor protected from `alias set`.
    #[test]
    fn the_completion_root_carries_all_three_layers() {
        let names = command_names();
        for cmd in crate::cli::command().get_subcommands() {
            assert!(names.iter().any(|n| n == cmd.get_name()), "{} is missing", cmd.get_name());
        }
        assert!(names.contains(&"api".to_owned()), "{names:?}");
        assert!(names.contains(&"raw".to_owned()), "{names:?}");
        assert!(names.contains(&"x".to_owned()), "the hidden raw alias: {names:?}");
        for group in [
            "auth",
            "config",
            "alias",
            "completion",
            "doctor",
            "upgrade",
            "status",
            "pr",
            "issue",
            "repo",
        ] {
            assert!(names.contains(&group.to_owned()), "{group} missing from {names:?}");
        }
    }

    /// Every leaf of the real tree, at every depth, is a leaf of the completion root, so no
    /// command added later can be missing from completion.
    #[test]
    fn every_leaf_of_the_cli_is_reachable_in_the_completion_root() {
        fn leaves(cmd: &Command, path: &str, out: &mut Vec<String>) {
            for sub in cmd.get_subcommands().filter(|s| s.get_name() != "raw") {
                let p = format!("{path} {}", sub.get_name());
                if sub.has_subcommands() {
                    leaves(sub, &p, out);
                } else {
                    out.push(p);
                }
            }
        }
        let (mut real, mut completed) = (Vec::new(), Vec::new());
        leaves(&crate::cli::command(), "", &mut real);
        leaves(&root(), "", &mut completed);
        assert!(real.len() > 200, "{}", real.len());
        assert_eq!(real, completed);
    }

    /// Bug this prevents: building the layer-2 leaves into the root after all, which is the cost
    /// the two-phase parse exists to avoid.
    #[test]
    fn raw_carries_group_names_but_no_leaves() {
        let root = root();
        let raw = root.get_subcommands().find(|c| c.get_name() == "raw").expect("raw");
        let groups: Vec<&str> = raw.get_subcommands().map(Command::get_name).collect();
        assert!(groups.contains(&"repo"), "{groups:?}");
        assert!(groups.contains(&"search"), "{groups:?}");
        let repo = raw.get_subcommands().find(|c| c.get_name() == "repo").expect("raw repo");
        assert_eq!(repo.get_subcommands().count(), 0, "layer-2 leaves must not be built");
    }

    /// The default scripts call back into the bare `gea` with gea's own variable, never an
    /// absolute path (they are shipped in release archives), and end with the marker.
    #[test]
    fn registration_scripts_call_back_bare_gea_with_the_gea_var() {
        let mut seen = std::collections::BTreeSet::new();
        for shell in <Shell as ValueEnum>::value_variants() {
            let text = script(*shell, true);
            assert!(text.contains(VAR), "{shell:?}: {text}");
            let others = text.replace(VAR, "").replace("_CLAP_COMPLETE_", "");
            assert!(!others.contains("COMPLETE="), "clap's shared variable: {text}");
            assert!(!text.contains("/gea"), "{shell:?} names a path: {text}");
            let last = text.lines().last().unwrap_or_default();
            assert_eq!(last, marker(Kind::Dynamic), "{shell:?}");
            assert!(is_current(&text));
            assert!(seen.insert(text), "{shell:?}'s script is another shell's");
        }
        let zsh = script(Shell::Zsh, true);
        assert!(zsh.starts_with("#compdef gea"));
        // Autoloaded from fpath, the first TAB completes too: the funcstack check calls the
        // completer the registration defines, after it is defined.
        let defined = zsh.find("function _clap_dynamic_completer_gea()").expect("the completer");
        let called = zsh.find(ZSH_AUTOLOAD).expect("the autoload call");
        assert!(called > defined, "{zsh}");
        for other in [Shell::Bash, Shell::Fish, Shell::PowerShell, Shell::Elvish] {
            assert!(!script(other, true).contains("funcstack"), "{other:?}");
        }
        // The protocol the engine reads back: bash and zsh pass the cursor this way, and bash
        // the line itself, which its own words split at `:`, `=` and `@`.
        let bash = script(Shell::Bash, true);
        assert!(bash.contains("_CLAP_COMPLETE_INDEX"));
        assert!(bash.contains(r#"_GEA_COMP_LINE="$COMP_LINE""#), "{bash}");
        assert!(bash.contains(r#"_GEA_COMP_WORDBREAKS="$COMP_WORDBREAKS""#), "{bash}");
        assert!(script(Shell::Zsh, true).contains("_CLAP_COMPLETE_INDEX"));
    }

    /// The program the PowerShell script calls ([`program_for`] decides which): `gea`, or a path
    /// in base64 so no quote in it ends a string, with the fallback to the `gea` on `PATH` kept
    /// for when that path is gone. Bug this prevents: a path with a curly quote ending the
    /// string and running the rest as code, and the fallback rewritten to the same path.
    #[test]
    fn the_powershell_script_names_its_program_safely() {
        let ps = powershell_script("/opt/my gea’s/gea");
        // In base64, so no quote in the path (here a curly one) ends a string.
        let encoded = base64("/opt/my gea’s/gea".as_bytes());
        assert!(ps.contains(&format!("FromBase64String('{encoded}')")), "{ps}");
        assert!(!ps.contains("gea’s"), "{ps}");
        assert_eq!(base64(b"ab"), "YWI=");
        assert_eq!(base64(b"abc"), "YWJj");
        assert_eq!(base64(b"abcd"), "YWJjZA==");
        assert!(ps.contains("& $program '--' gea"), "{ps}");
        assert!(ps.contains("-CommandName gea "), "{ps}");
        // Written by a `gea` found on PATH (the release archives' scripts), it names no path.
        assert!(powershell_script("gea").contains("$program = 'gea'"));
        // Bug this prevents: the fallback, for when that path is gone, rewritten to the same
        // path, so a moved gea completed nothing instead of using the one on PATH.
        assert!(ps.contains("-PathType Leaf)) { $program = 'gea' }"), "{ps}");
    }

    /// Bug this prevents: a script pinned to one binary's path while a `gea` was on `PATH` (a
    /// version manager's shim, or another install), so completion stayed on that version after
    /// an upgrade; and on Windows, `argv[0]` without its `.exe` named a file that never existed.
    /// With any `gea` on `PATH` the script calls `gea`; only with none does it name this binary,
    /// as the system reports it, never as it was typed.
    #[test]
    fn the_program_is_named_only_when_path_has_no_gea() {
        let exe = std::path::Path::new("/opt/gea/1.2.3/bin/gea");
        let shim = std::path::Path::new("/home/u/.local/share/mise/shims/gea");
        assert_eq!(program_for(Some(exe), Some(shim)), "gea");
        assert_eq!(program_for(Some(exe), Some(exe)), "gea");
        assert_eq!(program_for(Some(exe), None), "/opt/gea/1.2.3/bin/gea");
        assert_eq!(program_for(None, None), "gea");
    }

    /// The program a PowerShell script names, read back, for doctor to compare with the `gea`
    /// on `PATH`.
    #[test]
    fn the_named_program_reads_back() {
        let ps = powershell_script("/opt/my gea’s/gea");
        assert_eq!(embedded_program(&ps).as_deref(), Some("/opt/my gea’s/gea"));
        assert_eq!(embedded_program(&powershell_script("gea")), None);
    }

    /// Bug this prevents: a PowerShell script saved through PowerShell (doctor's own
    /// `| Set-Content` fix among them) counting as edited for ever, because PowerShell 5.1 reads
    /// gea's output in an OEM code page and re-encodes its non-ASCII help text (`…`, `—`). Both
    /// PowerShell scripts are plain ASCII, so there is nothing to re-encode.
    #[test]
    fn the_powershell_scripts_are_ascii() {
        for dynamic in [true, false] {
            let text = script(Shell::PowerShell, dynamic);
            let odd: String = text.chars().filter(|c| !c.is_ascii()).collect();
            assert!(odd.is_empty(), "dynamic {dynamic}: {odd}");
        }
    }

    /// Bug this prevents: a released gea, which reads a script's kind and version from its last
    /// line as exactly `# gea <version> <kind> completion`, taking a script with a checksum on
    /// that line for a static one from another version. The last line keeps that form, byte for
    /// byte; the checksum is on its own line just above it.
    #[test]
    fn the_marker_line_keeps_the_form_older_gea_reads() {
        for dynamic in [true, false] {
            let text = script(Shell::Bash, dynamic);
            let mut lines = text.lines().rev().filter(|l| !l.trim().is_empty());
            let kind = if dynamic { "dynamic" } else { "static" };
            let last = lines.next().unwrap();
            assert_eq!(last, format!("# gea {} {kind} completion", env!("CARGO_PKG_VERSION")));
            let sum = lines.next().unwrap();
            assert!(sum.starts_with("# gea checksum ") && sum.len() == 15 + 64, "{sum}");
        }
    }

    /// Bug this prevents: a line the user changed inside a script, rather than added after its
    /// marker, going unnoticed, so `gea upgrade` overwrote it. The marker carries a checksum of
    /// everything above it, and any difference counts as edited; a script saved with other line
    /// endings (PowerShell's `Set-Content` writes CRLF) is not one.
    #[test]
    fn a_change_anywhere_in_a_script_counts_as_edited() {
        for shell in <Shell as ValueEnum>::value_variants() {
            for dynamic in [true, false] {
                let text = script(*shell, dynamic);
                assert!(!edited(&text), "{shell:?} {dynamic}: fresh");
                assert!(!edited(&text.replace('\n', "\r\n")), "{shell:?} {dynamic}: CRLF");
                let changed = text.replacen("gea", "gea2", 1);
                assert!(edited(&changed), "{shell:?} {dynamic}: changed inside");
                assert!(is_current(&changed), "{shell:?} {dynamic}: still this version's");
            }
        }
    }

    /// Bug this prevents: a value opened with a curly quote (`--host ‘b`, `--host=“b`), which
    /// PowerShell takes for a quote, sent to gea with that quote as part of what was typed, so
    /// it completed nothing. The script strips them as it does ' and ".
    #[test]
    fn the_powershell_script_knows_the_curly_quotes() {
        let ps = script(Shell::PowerShell, true);
        for c in ["0x2018", "0x2019", "0x201A", "0x201B", "0x201C", "0x201D", "0x201E"] {
            assert!(ps.contains(c), "{c}: {ps}");
        }
    }

    /// Bug this prevents: a word with U+001F in it, the separator the words travel to gea
    /// joined by, split into two, so the wrong word was completed. Such a line completes nothing.
    #[test]
    fn the_powershell_script_refuses_a_word_holding_its_separator() {
        assert!(script(Shell::PowerShell, true).contains("Contains([char]31)"));
    }

    /// Bug this prevents: setting `[Console]::OutputEncoding` throwing where there is no console
    /// (PowerShell ISE), in the `finally`, before the variables were put back, so
    /// `GEA_COMPLETE` stayed set and every later `gea` in the session answered as the completion
    /// engine. The variables and `$LASTEXITCODE` are put back first, and each change of the
    /// encoding is tried on its own, only when it is not UTF-8 already.
    #[test]
    fn the_powershell_script_restores_its_variables_before_the_encoding() {
        let ps = script(Shell::PowerShell, true);
        let finally = &ps[ps.find("} finally {").expect("a finally")..];
        let restore = finally.find("$env:GEA_COMPLETE, $env:_GEA_COMP_WORDS = $before").unwrap();
        let code = finally.find("LASTEXITCODE").unwrap();
        let encoding = finally.find("[Console]::OutputEncoding =").unwrap();
        assert!(restore < encoding && code < encoding, "{finally}");
        // Every change of the encoding, setting it and putting it back, in a try of its own.
        let changes = ps.matches("[Console]::OutputEncoding =").count();
        let guarded = ps.matches("try { [Console]::OutputEncoding =").count();
        assert!(changes >= 2 && changes == guarded, "{ps}");
        assert!(ps.contains("WebName -ne 'utf-8'"), "only when it is not UTF-8: {ps}");
    }

    /// **Security.** Bug this prevents: clap's PowerShell script running `Invoke-Expression`
    /// over the line typed so far, so a TAB ran what was on it (`… > keep.txt --we<TAB>`
    /// truncated keep.txt, a `$(…)` was evaluated), and a TAB inside an open quote threw before
    /// `GEA_COMPLETE` was put back, leaving every later `gea` in that session printing the
    /// script. gea's own script takes the words from the parsed command's elements as text,
    /// evaluates nothing, and restores the variable in a `finally`. No script of any shell
    /// evaluates the line.
    #[test]
    fn no_completion_script_evaluates_the_line() {
        let ps = script(Shell::PowerShell, true);
        assert!(!ps.contains("Invoke-Expression") && !ps.contains("iex "), "{ps}");
        assert!(ps.contains("CommandElements"), "{ps}");
        let finally = ps.find("finally").expect("a finally");
        let restore =
            ps.rfind("$env:GEA_COMPLETE, $env:_GEA_COMP_WORDS = $before").expect("the restore");
        assert!(restore > finally, "{ps}");
        assert!(!ps.contains("Extent.Text\n"), "the whole line is never taken: {ps}");
        for shell in <Shell as ValueEnum>::value_variants() {
            let text = script(*shell, true);
            for evaluating in ["Invoke-Expression", "eval ", "eval\t", "--tokens-expanded"] {
                assert!(!text.contains(evaluating), "{shell:?} evaluates the line: {text}");
            }
        }
    }

    /// `--static` keeps the ahead-of-time script, which mentions the groups, ends with its own
    /// marker, and says what it leaves out.
    #[test]
    fn static_flag_keeps_the_aot_script() {
        for shell in <Shell as ValueEnum>::value_variants() {
            let text = script(*shell, false);
            assert!(text.contains("auth"), "{shell:?} script has no auth");
            assert!(!text.contains(VAR), "{shell:?}");
            let last = text.lines().last().unwrap_or_default();
            assert_eq!(last, marker(Kind::Static));
        }
        assert!(LONG_HELP.contains("Individual raw operations are not included"), "{LONG_HELP}");
        assert!(LONG_HELP.contains("gea raw search"), "{LONG_HELP}");
    }

    #[test]
    fn a_script_from_another_version_is_not_current() {
        assert!(!is_current("complete -F _gea gea\n"));
        assert!(!is_current("x\n# gea 0.0.1 dynamic completion\n"));
        assert!(is_current(&format!("x\n{}\n\n", marker(Kind::Static))));
    }

    /// Bug this prevents: a `--static` script someone chose replaced with the dynamic one by
    /// `gea upgrade` or by the doctor's fix.
    #[test]
    fn a_scripts_kind_is_read_back_from_its_marker_whatever_version_wrote_it() {
        assert_eq!(kind_of(&script(Shell::Bash, false)), Kind::Static);
        assert_eq!(kind_of(&script(Shell::Bash, true)), Kind::Dynamic);
        assert_eq!(kind_of("x\n# gea 0.0.1 static completion\n"), Kind::Static);
        assert_eq!(kind_of("x\n# gea 0.0.1 dynamic completion\n"), Kind::Dynamic);
        // Written before markers, by a gea that wrote only static scripts.
        assert_eq!(kind_of("complete -F _gea gea\n"), Kind::Static);
        assert_eq!(regenerate_args("zsh", Kind::Static), ["completion", "zsh", "--static"]);
        assert_eq!(regenerate_args("zsh", Kind::Dynamic), ["completion", "zsh"]);
    }

    /// Bug this prevents: a script PowerShell 5.1 saved (`>` writes UTF-16 with a BOM) read as
    /// unreadable, and so as stale for ever.
    #[test]
    fn a_script_saved_as_utf16_is_read() {
        let text = format!("x\n{}\n", marker(Kind::Dynamic));
        let mut le = vec![0xFF, 0xFE];
        le.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        assert_eq!(decode(&le).as_deref(), Some(text.as_str()));
        let mut be = vec![0xFE, 0xFF];
        be.extend(text.encode_utf16().flat_map(u16::to_be_bytes));
        assert_eq!(decode(&be).as_deref(), Some(text.as_str()));
        let mut bom = vec![0xEF, 0xBB, 0xBF];
        bom.extend(text.as_bytes());
        assert_eq!(decode(&bom).as_deref(), Some(text.as_str()));
        assert!(decode(&[0xFF, 0xFE, 0x00, 0xD8]).is_none(), "a lone surrogate");
    }

    #[test]
    fn a_shell_is_named_as_the_scripts_and_shell_variable_name_it() {
        assert_eq!(Shell::from_name("bash"), Some(Shell::Bash));
        assert_eq!(Shell::from_name("/usr/bin/zsh"), Some(Shell::Zsh));
        assert_eq!(Shell::from_name("pwsh"), Some(Shell::PowerShell));
        assert_eq!(Shell::from_name("tcsh"), None);
    }
}
