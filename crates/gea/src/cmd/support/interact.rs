//! When a command may ask a question, and what to do with the answer.
//!
//! # The gate
//!
//! **stdin *and* stdout must both be real terminals**, and prompting must not have been switched
//! off. `docs/porcelain-conventions.md` makes that binding, and both halves matter:
//!
//! - stdin alone is not enough. With stdout redirected the question itself is captured into the
//!   file and the user stares at a command that looks hung with no visible prompt.
//! - stdout alone is not enough. `gea repo delete x < /dev/null` in a CI job that allocates a
//!   TTY has a terminal on stdout and nothing on stdin: the prompt blocks until the job times
//!   out. This is the failure the rule exists to prevent, and the reason the check here uses
//!   the *real* `stdout().is_terminal()` and not [`crate::output::Term::tty`] — `GEA_FORCE_TTY`
//!   asks for padded columns in a pipe, which is a rendering request and not a claim that a
//!   human is watching.
//!
//! # Cancellation is not failure
//!
//! Ctrl-C or Ctrl-D at a prompt is [`ErrorKind::Cancelled`] — exit 130, which is what a shell
//! expects from an interrupted interactive program — and not a generic error. A script wrapping
//! `gea` has to be able to tell "the user said no" from "the command broke", so the
//! classification lives in exactly one function here.

use std::io::IsTerminal;

use gitea_core::config::{Config, Prompt};
use gitea_core::error::{Error, ErrorKind, Result};

use super::usage;
use crate::runtime::Runtime;

/// Whether this invocation may ask a question, and if not, why not.
///
/// The one answer to "may I prompt?". Every gate below — [`may_prompt`], [`may_prompt_for`],
/// [`can_prompt`] — is this with fewer inputs, so a new reason not to ask (`--no-input` was the
/// last one) is added here once and holds everywhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Prompting {
    Allowed,
    Disabled(Why),
}

/// Why a prompt is not allowed. Ordered by precedence: the first that applies is reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// `--dry-run`: the command is previewed exactly as it was typed.
    DryRun,
    /// `--no-input`.
    NoInput,
    /// `GEA_PROMPT_DISABLED` (or `GITEA_CLI_PROMPT_DISABLED`) is set.
    Env,
    /// `prompt = "disabled"` in the configuration.
    Config,
    /// stdin or stdout is not a terminal.
    NotATerminal,
}

impl Prompting {
    pub fn allowed(self) -> bool {
        self == Self::Allowed
    }
}

impl std::fmt::Display for Why {
    /// The clause a refusal appends: "…, and prompting is off because of --no-input".
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::DryRun => "--dry-run previews the command as typed",
            Self::NoInput => "--no-input was given",
            Self::Env => "GEA_PROMPT_DISABLED is set",
            Self::Config => "prompt = \"disabled\" is configured",
            Self::NotATerminal => "stdin or stdout is not a terminal",
        })
    }
}

/// Decide, from the session, the environment, the terminal and (when there is one) the
/// configuration for `host`.
pub fn prompting(config: Option<(&Config, Option<&str>)>) -> Prompting {
    let why = if crate::session::dry_run().is_some() {
        Some(Why::DryRun)
    } else if crate::session::no_input() {
        Some(Why::NoInput)
    } else if prompting_disabled() {
        Some(Why::Env)
    } else if config.is_some_and(|(c, host)| c.prompt(host) == Prompt::Disabled) {
        Some(Why::Config)
    } else if !streams_are_terminals() {
        Some(Why::NotATerminal)
    } else {
        None
    };
    why.map_or(Prompting::Allowed, Prompting::Disabled)
}

/// Whether prompting has been switched off by the environment: `GEA_PROMPT_DISABLED` read as a
/// switch (see [`crate::env::switch`]), so even an empty value disables prompting.
pub fn prompting_disabled() -> bool {
    crate::env::switch("GEA_PROMPT_DISABLED")
}

/// Both streams are terminals. See the module docs for why both.
pub fn streams_are_terminals() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// The gate, for a command that has no [`Config`] to hand (`auth login` runs before one exists
/// for the host, and the unit-testable helpers take only a terminal description).
pub fn may_prompt() -> bool {
    prompting(None).allowed()
}

/// The gate, honouring `prompt = "disabled"` for this host as well.
pub fn may_prompt_for(config: &Config, host: Option<&str>) -> bool {
    prompting(Some((config, host))).allowed()
}

/// The gate, for a command that has a [`Runtime`].
pub fn can_prompt(rt: &Runtime) -> bool {
    may_prompt_for(rt.config(), Some(rt.host().as_str()))
}

/// Turn an `inquire` outcome into the taxonomy. See the module docs.
pub fn prompted<T>(what: &str, r: inquire::error::InquireResult<T>) -> Result<T> {
    r.map_err(|e| prompt_error(what, e))
}

/// Classify an `inquire` failure.
pub fn prompt_error(what: &str, e: inquire::InquireError) -> Error {
    use inquire::InquireError as E;
    match e {
        E::OperationCanceled | E::OperationInterrupted => Error::new(ErrorKind::Cancelled),
        other => usage(format!("could not prompt for {what}: {other}")),
    }
}

/// The core confirmation.
///
/// `yes` skips it. When there is nobody to ask, `refusal` is returned as a usage error — it must
/// **name `--yes`**, because "this is destructive" with no way forward sends the reader to the
/// manual. Answering "no" is [`ErrorKind::Cancelled`], not an error about the action.
///
/// `may_prompt` is passed in rather than computed: the callers hold four different things that
/// can answer the question (a `Term`, a `Config`, a `Runtime`, a command context), and threading
/// any one of them through here would make the rest reach for it artificially.
///
/// A dry run is answered yes without asking: nothing it confirms will be sent, and the point of
/// the preview is to show the request the confirmation guards.
pub fn confirm(may_prompt: bool, yes: bool, question: &str, refusal: String) -> Result<()> {
    if yes || crate::session::dry_run().is_some() {
        return Ok(());
    }
    // The caller's gate and the process-wide one: a caller that computed `may_prompt` from a
    // terminal description alone cannot make this ask under `--no-input`.
    if !may_prompt || !prompting(None).allowed() {
        return Err(usage(refusal));
    }
    let answered =
        prompted("confirmation", inquire::Confirm::new(question).with_default(false).prompt())?;
    if answered { Ok(()) } else { Err(Error::new(ErrorKind::Cancelled)) }
}

/// Confirm something named as a **fragment**: `"delete webhook 4"`, `"purge ada"`.
///
/// The question mark and the refusal sentence are supplied here, which is the whole reason this
/// exists separately from [`confirm_question`]. Five waves each wrote their own wording for this
/// — "is destructive", "cannot be undone", "pass --yes to confirm it non-interactively" — and a
/// tool that phrases the same refusal five ways reads like five tools.
pub fn confirm_action(may_prompt: bool, yes: bool, action: &str) -> Result<()> {
    confirm(
        may_prompt,
        yes,
        &format!("{action}?"),
        format!("{action} is destructive; pass --yes to confirm"),
    )
}

/// Confirm something already phrased as a **whole question**: `"Log ada out of git.example.org?"`.
pub fn confirm_question(may_prompt: bool, yes: bool, question: &str) -> Result<()> {
    confirm(may_prompt, yes, question, format!("{question} Pass --yes to confirm."))
}

/// [`confirm_action`] for a command that has only a terminal description to hand.
///
/// The gate is [`may_prompt`] **and** a real output terminal: the wave this came from checked
/// only `term.tty`, which meant `gea webhook delete 4 < /dev/null` on a TTY-allocating CI runner
/// would sit on a prompt nobody could answer — the exact failure the conventions' two-stream rule
/// exists to prevent.
pub fn confirm_term(term: &crate::output::Term, yes: bool, action: &str) -> Result<()> {
    confirm_action(term.tty && may_prompt(), yes, action)
}

/// [`confirm_action`] for a command that has a [`Runtime`].
pub fn confirm_runtime(rt: &Runtime, yes: bool, action: &str) -> Result<()> {
    confirm_action(can_prompt(rt), yes, action)
}

/// Refuse to ask when prompting is off, naming why — the backstop behind every asking helper
/// here, so a caller that forgot to check the gate fails with a usage error instead of reading
/// a terminal that `--no-input` or a dry run promised would not be read.
///
/// Only the process-wide reasons are checked (`--no-input`, a dry run, the environment, the
/// terminal); a caller holding a configuration still checks [`may_prompt_for`] first.
fn ensure_allowed(what: &str) -> Result<()> {
    match prompting(None) {
        Prompting::Allowed => Ok(()),
        Prompting::Disabled(why) => {
            Err(usage(format!("{what} is needed, and gea cannot ask for it: {why}")))
        }
    }
}

/// A free-text question with an optional default.
pub fn ask(prompt: &str, default: Option<&str>) -> Result<String> {
    ask_with_help(prompt, default, None)
}

/// [`ask`], with a help line under the question.
pub fn ask_with_help(prompt: &str, default: Option<&str>, help: Option<&str>) -> Result<String> {
    ensure_allowed(prompt)?;
    let mut q = inquire::Text::new(prompt);
    if let Some(d) = default {
        q = q.with_default(d);
    }
    if let Some(h) = help {
        q = q.with_help_message(h);
    }
    prompted(prompt, q.prompt())
}

/// Whether an editor may be opened: the one rule every `-e/--editor` and every editor fallback
/// shares.
///
/// An editor the user asked for is not an unsolicited prompt, so neither a redirected stdout nor
/// `GEA_PROMPT_DISABLED` stops it. A dry run and `--no-input` do (a dry run previews the command
/// as typed), and so does a stdin that is not a terminal — there is nothing for the editor to run
/// on.
pub fn editor_allowed() -> Result<()> {
    if crate::session::dry_run().is_some() {
        return Err(usage(format!("an editor cannot be opened: {}", Why::DryRun)));
    }
    if crate::session::no_input() {
        return Err(usage(format!("an editor cannot be opened: {}", Why::NoInput)));
    }
    if !std::io::stdin().is_terminal() {
        return Err(usage(
            "an editor needs a terminal; pass the text with -b/--body or -F/--body-file instead",
        ));
    }
    Ok(())
}

/// Open `command` (an editor, with its arguments) on a temporary file holding `seed`, and return
/// what came back. The one editor launcher.
///
/// `ext` is the file's extension, which is how an editor picks its highlighting: `md` for a body,
/// `sh` for a hook. An editor that exits non-zero usually means the user aborted (`:cq`), and
/// sending whatever was in the buffer would publish something they rejected, so that is a usage
/// error saying nothing was sent.
pub fn edit_text(command: &str, seed: &str, ext: &str) -> Result<String> {
    editor_allowed()?;
    let mut argv = crate::output::pager::split_command(command);
    if argv.is_empty() {
        return Err(usage("no editor is configured; set $EDITOR or `gea config set editor <cmd>`"));
    }
    let program = argv.remove(0);
    let path = private_temp_file(ext, seed)?;
    let status = std::process::Command::new(&program).args(&argv).arg(&path).status();
    let text = std::fs::read_to_string(&path);
    let _ = std::fs::remove_file(&path);
    let status = status.map_err(|e| usage(format!("could not run the editor {program:?}: {e}")))?;
    if !status.success() {
        return Err(usage(format!(
            "the editor {program:?} exited with {status}; nothing was sent"
        )));
    }
    Ok(text?)
}

/// A new file in the temporary directory holding `contents`, readable by its owner only.
///
/// What a user types into an editor is often a secret's neighbour — a hook script, a private
/// issue — and `/tmp` is shared. So the file is created with `create_new` (which refuses an
/// existing path, a symlink planted at it included) and, on Unix, mode `0600`; a name that is
/// already taken is retried with another.
fn private_temp_file(ext: &str, contents: &str) -> Result<std::path::PathBuf> {
    use std::io::Write as _;
    let dir = std::env::temp_dir();
    for attempt in 0..16u32 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or_default();
        let path = dir.join(format!("gea-{}-{nanos:x}{attempt}.{ext}", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        match options.open(&path) {
            Ok(mut file) => {
                file.write_all(contents.as_bytes())?;
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    Err(usage("could not create a private temporary file for the editor; check $TMPDIR"))
}

/// Confirm by having the user type `expected` back, for the one action with no undo.
///
/// A `y/N` prompt is muscle memory and gets a reflexive `y`; typing `owner/name` cannot be done
/// by reflex. Same rules as [`confirm`]: `--yes` and a dry run skip it, and with nobody to ask
/// `refusal` is the usage error.
pub fn confirm_typed(may_prompt: bool, yes: bool, expected: &str, refusal: String) -> Result<()> {
    if yes || crate::session::dry_run().is_some() {
        return Ok(());
    }
    if !may_prompt || !prompting(None).allowed() {
        return Err(usage(refusal));
    }
    let typed = ask(&format!("Type {expected} to confirm"), None)?;
    if typed.trim() == expected { Ok(()) } else { Err(Error::new(ErrorKind::Cancelled)) }
}

/// A single-choice picker. Returns the **index** into `options`.
///
/// The index and not the label, because callers pick from a list of structured things whose
/// labels are for reading — matching the answer back by string comparison would break the moment
/// two of them rendered the same way.
pub fn select(prompt: &str, options: &[String]) -> Result<usize> {
    ensure_allowed(prompt)?;
    prompted(prompt, inquire::Select::new(prompt, options.to_vec()).raw_prompt())
        .map(|chosen| chosen.index)
}

/// One-of-many, as a picker on a terminal and a usage error naming `flag` otherwise.
pub fn choose(
    may_prompt: bool,
    question: &str,
    flag: &str,
    options: Vec<String>,
) -> Result<String> {
    match options.len() {
        0 => Err(usage(format!("no choices available for {flag}"))),
        // Not ambiguous, so do not ask. Prompting for a single option trains people to hit
        // Enter without reading, which is how the *next* prompt gets answered wrongly.
        1 => Ok(options.into_iter().next().expect("length checked")),
        _ => {
            if !may_prompt || !prompting(None).allowed() {
                return Err(usage(format!(
                    "{question} Select with {flag}. Choices: {}",
                    options.join(", ")
                )));
            }
            prompted(flag, inquire::Select::new(question, options).prompt())
        }
    }
}

/// A yes/no question defaulting to no. Unlike [`confirm`], "no" is an answer, not a
/// cancellation: the caller decides what it means. Callers check the gate first.
pub fn ask_yes_no(question: &str) -> Result<bool> {
    prompted(question, inquire::Confirm::new(question).with_default(false).prompt())
}

/// Read a secret that will be stored and can never be read back, entered twice and compared, so
/// a typo is caught here rather than discovered when the receiver rejects it. Empty is returned
/// as-is after one entry: what emptiness means is the caller's question to ask. Callers check
/// the gate first.
pub fn secret_confirmed(prompt: &str) -> Result<String> {
    loop {
        let first = secret(prompt)?;
        if first.is_empty() || secret("Enter it again to confirm:")? == first {
            return Ok(first);
        }
        super::warn("the two entries differ; enter it again");
    }
}

/// Read a secret from the terminal without echoing it.
pub fn secret(prompt: &str) -> Result<String> {
    secret_with_help(prompt, None)
}

/// [`secret`], with a help line under the question.
pub fn secret_with_help(prompt: &str, help: Option<&str>) -> Result<String> {
    ensure_allowed(prompt)?;
    let mut q = inquire::Password::new(prompt)
        // The value is being sent to a server, not chosen: a confirmation prompt would ask
        // the user to type a secret they are copy-pasting twice.
        .without_confirmation()
        .with_display_mode(inquire::PasswordDisplayMode::Masked);
    if let Some(h) = help {
        q = q.with_help_message(h);
    }
    prompted(prompt, q.prompt())
}

/// A secret the command line did not carry: a hidden prompt when one may be shown, else stdin
/// when something is piped into it, else a usage error saying how to supply it.
///
/// The one place a command falls back to stdin for a missing value. Reading stdin "to EOF" when
/// it is a terminal looks exactly like a hang — which is what `--no-input` and `--dry-run` used to
/// produce in every command that hand-rolled this fallback. One trailing newline is removed, as
/// `printf '%s\n' "$TOKEN" |` adds one; `missing` must name the flag or the pipe to use.
pub fn secret_or_stdin(
    may_prompt: bool,
    prompt: &str,
    missing: &str,
    piped: Piped,
) -> Result<String> {
    if may_prompt && prompting(None).allowed() {
        return secret(prompt);
    }
    let value = match piped {
        Piped::Whole => strip_one_newline(&piped_stdin(missing)?),
        Piped::Line => piped_line(missing)?,
    };
    if value.is_empty() { Err(usage(missing)) } else { Ok(value) }
}

/// How much of a pipe a secret is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Piped {
    /// The first line, without its line ending: a password, which cannot contain one, and which
    /// may be followed by more input meant for something else.
    Line,
    /// Everything up to end of file, less one trailing newline: a secret's value, which may span
    /// lines (a key, a certificate) and must otherwise arrive byte for byte.
    Whole,
}

/// The first line piped into stdin, without its line ending; a usage error saying `missing`
/// when stdin is a terminal.
fn piped_line(missing: &str) -> Result<String> {
    if std::io::stdin().is_terminal() {
        return Err(usage(missing));
    }
    first_line(&mut std::io::stdin().lock())
}

/// The first line of `input`, every trailing `\r` and `\n` removed.
fn first_line(input: &mut impl std::io::BufRead) -> Result<String> {
    let mut line = String::new();
    input.read_line(&mut line).map_err(|e| usage(format!("could not read stdin: {e}")))?;
    Ok(line.trim_end_matches(['\n', '\r']).to_owned())
}

/// Everything piped into stdin, or a usage error saying `missing` when stdin is a terminal (so
/// nobody is left waiting on a read that only Ctrl-D would end).
pub fn piped_stdin(missing: &str) -> Result<String> {
    if std::io::stdin().is_terminal() {
        return Err(usage(missing));
    }
    let mut buf = Vec::new();
    std::io::Read::read_to_end(&mut std::io::stdin(), &mut buf)
        .map_err(|e| usage(format!("could not read stdin: {e}")))?;
    String::from_utf8(buf).map_err(|_| usage("stdin is not UTF-8 text"))
}

/// Remove exactly one trailing newline (and its `\r`), never more.
pub fn strip_one_newline(s: &str) -> String {
    let s = s.strip_suffix('\n').unwrap_or(s);
    s.strip_suffix('\r').unwrap_or(s).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: hanging on a confirmation prompt in CI. With nobody to ask, the
    /// refusal has to name `--yes` rather than wait for a keystroke nobody will type.
    #[test]
    fn a_destructive_action_with_nobody_to_ask_names_the_flag_instead_of_prompting() {
        let e = confirm_action(false, false, "delete webhook 4").unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("--yes"), "{e}");
        assert!(e.to_string().contains("delete webhook 4"), "{e}");

        let e = confirm_question(false, false, "Log ada out of git.example.org?").unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("--yes"), "{e}");

        // `--yes` never prompts, whatever the gate says.
        assert!(confirm_action(false, true, "delete webhook 4").is_ok());
        assert!(confirm_action(true, true, "delete webhook 4").is_ok());
    }

    /// Ctrl-C is a cancellation (exit 130), not a failure of the command.
    #[test]
    fn an_interrupted_prompt_is_cancelled_and_anything_else_is_a_usage_error() {
        let cancelled = prompt_error("a name", inquire::InquireError::OperationInterrupted);
        assert_eq!(cancelled.exit_code(), 130);
        let broken = prompt_error("a name", inquire::InquireError::NotTTY);
        assert_eq!(broken.exit_code(), 2);
        assert!(broken.to_string().contains("a name"), "{broken}");
    }

    /// Bug this prevents: `choose` prompting when there is exactly one candidate (which trains
    /// people to hit Enter without reading), and hanging instead of erroring when there is no
    /// terminal to prompt on.
    #[test]
    fn choose_only_asks_when_it_is_genuinely_ambiguous() {
        assert_eq!(choose(false, "Which?", "--host", vec!["a".into()]).unwrap(), "a");
        let e = choose(false, "Which?", "--host", vec!["a".into(), "b".into()]).unwrap_err();
        assert!(e.to_string().contains("--host"), "{e}");
        assert!(e.to_string().contains("a, b"), "{e}");
    }

    /// Bug this prevents: `prompt = "disabled"` in config being ignored, so a user who asked for
    /// every command to fail fast instead gets a blocking question.
    #[test]
    fn disabled_prompting_is_honoured_regardless_of_the_terminal() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::empty_at(dir.path());
        config.set(None, "prompt", "disabled").unwrap();
        assert!(!may_prompt_for(&config, None));
    }

    /// Bug this prevents: the editor's buffer written world-readable into a shared `/tmp`, or
    /// through a symlink planted at a guessable name.
    #[test]
    fn the_editor_buffer_is_a_new_private_file() {
        let path = private_temp_file("md", "draft").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "draft");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{mode:o}");
        }
        let _ = std::fs::remove_file(&path);
    }

    /// Bug this prevents: a command asking a question through `inquire` itself, or deciding on
    /// its own that a terminal is attached, and so prompting under `--no-input` or a dry run.
    /// `gea project delete` and `gea repo delete` both did. Every question goes through this
    /// module; the only other places that look at a terminal decide how output is drawn.
    #[test]
    fn nothing_outside_this_module_asks_a_question_or_tests_for_a_terminal() {
        const MAY_LOOK_AT_A_TERMINAL: &[&str] = &["output/tty.rs", "exit.rs"];
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut offenders = Vec::new();
        let mut stack = vec![src.clone()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                let rel = path.strip_prefix(&src).unwrap().to_string_lossy().replace('\\', "/");
                if rel == "cmd/support/interact.rs" || !rel.ends_with(".rs") {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                for (n, line) in text.lines().enumerate() {
                    let code = line.split("//").next().unwrap_or("");
                    let terminal = (code.contains(".is_terminal(")
                        || code.contains("::is_terminal("))
                        && !MAY_LOOK_AT_A_TERMINAL.contains(&rel.as_str());
                    if code.contains("inquire::") || terminal {
                        offenders.push(format!("{rel}:{}: {}", n + 1, line.trim()));
                    }
                }
            }
        }
        assert!(offenders.is_empty(), "ask through support::interact:\n{}", offenders.join("\n"));
    }

    /// Bug this prevents: `--no-input` or `--dry-run` making a command that needs a secret read
    /// a terminal's stdin to EOF, which looks like a hang. Under `cargo nextest` stdin is not a
    /// terminal, so this checks the prompt is never shown and an empty pipe is a usage error
    /// naming the way to supply the value.
    #[test]
    fn a_missing_secret_with_no_prompt_is_read_from_a_pipe_or_refused() {
        crate::session::begin(&crate::global::GlobalOpts { no_input: true, ..Default::default() });
        let e = secret_or_stdin(true, "Password", "pass --password or pipe it", Piped::Line)
            .unwrap_err();
        assert!(e.to_string().contains("pass --password or pipe it"), "{e}");
        crate::session::begin(&crate::global::GlobalOpts::default());
        assert_eq!(strip_one_newline("hunter2\r\n"), "hunter2");
        // A password is one line: what follows it, and any line ending, is not the password.
        let mut piped = std::io::Cursor::new("hunter2\r\n\nnext input\n");
        assert_eq!(first_line(&mut piped).unwrap(), "hunter2");
        assert_eq!(strip_one_newline("a\n\n"), "a\n");
    }

    /// `--no-input` and `--dry-run` turn prompting off with a reason a refusal can quote, and a
    /// dry run accepts a confirmation it would otherwise have to refuse.
    #[test]
    fn no_input_and_dry_run_switch_prompting_off_and_say_why() {
        use crate::global::GlobalOpts;
        crate::session::begin(&GlobalOpts { no_input: true, ..GlobalOpts::default() });
        assert_eq!(prompting(None), Prompting::Disabled(Why::NoInput));
        assert!(confirm_action(false, false, "delete webhook 4").is_err());

        // A caller that believed it could prompt is still refused, with the `--yes` advice.
        let e = confirm_action(true, false, "delete webhook 4").unwrap_err();
        assert!(e.to_string().contains("--yes"), "{e}");
        assert!(confirm_typed(true, false, "o/r", "pass --yes".into()).is_err());
        assert!(ask("Title", None).unwrap_err().to_string().contains("--no-input"));
        assert!(edit_text("true", "", "md").unwrap_err().to_string().contains("--no-input"));

        crate::session::begin(&GlobalOpts { dry_run: true, ..GlobalOpts::default() });
        assert_eq!(prompting(None), Prompting::Disabled(Why::DryRun));
        assert!(confirm_action(false, false, "delete webhook 4").is_ok());
        assert!(confirm_typed(false, false, "o/r", "pass --yes".into()).is_ok());

        crate::session::begin(&GlobalOpts::default());
    }
}
