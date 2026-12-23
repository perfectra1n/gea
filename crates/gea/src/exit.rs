//! Exit codes, and the one place a failure turns into bytes on stderr.
//!
//! Two rules:
//!
//! 1. **The exit code comes from [`gitea_core::ErrorKind::exit_code`]**, never from a second
//!    mapping here. The table is documented in `docs/output.md` and scripts written against
//!    `gh` depend on 0/1/2/4 agreeing with it; two mappings would drift the moment a variant
//!    was added.
//! 2. **A broken pipe is success.** `gea pr list | head -1` closes stdout under us on
//!    purpose. Combined with restoring `SIGPIPE` in `main`, this is what makes that idiom
//!    silent instead of a panic and a non-zero status.

use std::io::{self, Write};
use std::process::ExitCode;

use anstyle::{AnsiColor, Style};
use gitea_core::error::{compat, render};
use gitea_core::{Error, ErrorKind};

/// A command failed, either while clap was still parsing or after.
///
/// clap's own errors carry their own rendering (with colour, suggestions, and usage), so they
/// are kept whole rather than flattened into an [`Error`] — remaking that output would be a
/// worse copy of it.
#[derive(Debug)]
pub enum Fail {
    Clap(Box<clap::Error>),
    Run(Error),
}

impl From<clap::Error> for Fail {
    /// A value clap refused, whichever parser refused it, is `gea`'s usage error; anything else
    /// clap refused (an unknown flag, a missing argument) keeps clap's rendering.
    fn from(e: clap::Error) -> Self {
        match crate::args::Refusal::of_clap(&e) {
            Some(refusal) => Fail::Run(refusal.into()),
            // clap's own rendering quotes what it refused, a password included.
            None => match crate::args::Refusal::unquotable_in_clap(&e) {
                Some(refusal) => Fail::Run(refusal.into()),
                None => Fail::Clap(Box::new(e)),
            },
        }
    }
}

impl From<Error> for Fail {
    fn from(e: Error) -> Self {
        Fail::Run(e)
    }
}

/// Whether to colour diagnostics, decided from **stderr** rather than stdout: that is where
/// they go, and `gea … | jq` should still get a coloured error.
pub fn color() -> render::Color {
    render::Color::from_tty(crate::output::tty::stderr_is_terminal())
}

/// Print whatever went wrong, drain the compatibility notes, and produce the process's status.
///
/// A dry run's report is printed here too — on stdout, or into `--output`'s file, and before any
/// error — because the command stopped at its first withheld write and never had the chance to.
pub fn report(result: Result<(), Fail>) -> ExitCode {
    let color = color();
    let dry_run = crate::session::dry_run();
    // A report that could not be written (a `--jq` that fails on it, a full disk) is the
    // command's failure: exit 0 would claim a preview nobody saw. A broken pipe stays silent.
    let outcome = match &result {
        Ok(()) => crate::dry_run::Outcome::Completed,
        Err(Fail::Run(e)) if gitea_core::dry_run::withheld(e) => crate::dry_run::Outcome::Completed,
        Err(_) => crate::dry_run::Outcome::Failed,
    };
    let report_failed = dry_run.as_ref().and_then(|dr| {
        crate::dry_run::write_report_to_dest(dr, outcome).err().filter(|e| !is_broken_pipe(e))
    });
    let settled = match (settle(result, dry_run.is_some()), report_failed) {
        (Settled::Quiet(_), Some(e)) => Settled::Printed(Printed::Run(e)),
        // The command's own failure is what gets reported and decides the exit code, but a
        // report that could not be written is said too, rather than vanishing behind it.
        (settled, Some(e)) => {
            warn(&e, color);
            settled
        }
        (settled, None) => settled,
    };
    let code = match settled {
        Settled::Quiet(code) => code,
        Settled::Help(e) => {
            // `--help` and `--version`, on stdout, coloured as clap colours them.
            let _ = write!(crate::output::styled_process_stdout(), "{}", e.render().ansi());
            0
        }
        // Only a failure that is about to be printed reads `GEA_ERROR_FORMAT`, so a bad value
        // cannot turn a success, a withheld dry-run write or a broken pipe into an error.
        Settled::Printed(failure) => match ErrorFormat::from_env() {
            Ok(format) => print_failure(&failure, format, color),
            // A bad value must not hide the failure it was meant to format: say so, then report
            // the failure as text, with its own exit code.
            Err(bad) => {
                warn(&bad, color);
                print_failure(&failure, ErrorFormat::Text, color)
            }
        },
    };

    notes(color);
    // A failed flush here is almost always the same broken pipe; the status is already decided.
    let _ = crate::output::process_stdout().flush();
    ExitCode::from(code)
}

/// What a result comes to, before anything is printed.
enum Settled {
    /// Nothing to print: success, a broken pipe, or a dry run that stopped at a withheld write.
    Quiet(u8),
    /// `--help` or `--version`: clap's output on stdout, and success.
    Help(Box<clap::Error>),
    /// A failure to report on stderr.
    Printed(Printed),
}

enum Printed {
    Clap(Box<clap::Error>),
    Run(Error),
}

fn settle(result: Result<(), Fail>, dry_run: bool) -> Settled {
    match result {
        Ok(()) => Settled::Quiet(0),
        // clap uses stderr for real errors and stdout for `--help`/`--version`; the latter is a
        // successful request for information, not a failure.
        Err(Fail::Clap(e)) if !e.use_stderr() => Settled::Help(e),
        Err(Fail::Clap(e)) => Settled::Printed(Printed::Clap(e)),
        // Nothing is printed for a broken pipe: the reader is gone, and a message about it on
        // stderr is noise in exactly the pipelines where this happens.
        Err(Fail::Run(e)) if is_broken_pipe(&e) => Settled::Quiet(0),
        // The dry run reached a write and stopped there; the report is the output.
        Err(Fail::Run(e)) if dry_run && gitea_core::dry_run::withheld(&e) => {
            if crate::output::tty::stderr_is_terminal() {
                // Not "nothing was sent": the reads were, and so was any OAuth token refresh or
                // web sign-in the reads needed.
                let _ = writeln!(crate::output::stderr(), "Dry run: no write was sent.");
            }
            Settled::Quiet(0)
        }
        // Named once, here, rather than by every command: a remedy's `-R` is only as good as
        // the host it reaches.
        Err(Fail::Run(e)) => Settled::Printed(Printed::Run(match crate::session::instance() {
            Some(instance) => e.on_instance(instance),
            None => e,
        })),
    }
}

/// Write a failure in `format` and return its exit code.
fn print_failure(failure: &Printed, format: ErrorFormat, color: render::Color) -> u8 {
    match (failure, format) {
        (Printed::Clap(e), ErrorFormat::Text) => {
            // Masked, its styling kept; anstream drops the colours where stderr has none, as
            // clap's own printing would.
            let _ = write!(crate::output::styled_stderr(), "{}", clap_styled(e));
            2
        }
        (Printed::Clap(e), ErrorFormat::Json) => {
            write_json_line(&clap_json(e));
            2
        }
        (Printed::Run(e), ErrorFormat::Text) => {
            let _ = writeln!(crate::output::stderr(), "{}", render::render(e, color));
            u8::try_from(e.exit_code()).unwrap_or(1)
        }
        (Printed::Run(e), ErrorFormat::Json) => {
            write_json_line(&error_json(e));
            u8::try_from(e.exit_code()).unwrap_or(1)
        }
    }
}

/// How a failure is written to stderr, from `GEA_ERROR_FORMAT` (or `GITEA_CLI_ERROR_FORMAT`).
///
/// JSON is for a program driving gea: one line it can parse, carrying the exit code it will also
/// see, so it never has to scrape the human text. The exit code itself does not change.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ErrorFormat {
    #[default]
    Text,
    Json,
}

impl ErrorFormat {
    /// Read the environment. Unset or empty is [`ErrorFormat::Text`]; anything but `text` and
    /// `json` is a usage error, because a typo silently giving text would break the parser it
    /// was set for.
    pub fn from_env() -> Result<Self, Error> {
        crate::env::var("GEA_ERROR_FORMAT").map_or(Ok(Self::Text), |v| v.parse())
    }
}

impl std::str::FromStr for ErrorFormat {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "" | "text" => Ok(Self::Text),
            "json" => Ok(Self::Json),
            other => Err(gitea_core::error::usage(format!(
                "GEA_ERROR_FORMAT={other:?} is not a format; use text or json"
            ))),
        }
    }
}

/// The broad class of a failure, named in the JSON error report. One per exit code in
/// `docs/output.md`, so a program can branch on either and get the same answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorClass {
    Failure,
    Usage,
    UpdateAvailable,
    Authentication,
    NotFound,
    Network,
    Server,
    Pending,
    Cancelled,
}

impl ErrorClass {
    pub fn from_exit_code(code: i32) -> Self {
        match code {
            2 => Self::Usage,
            3 => Self::UpdateAvailable,
            4 => Self::Authentication,
            5 => Self::NotFound,
            6 => Self::Network,
            7 => Self::Server,
            8 => Self::Pending,
            130 => Self::Cancelled,
            // 1, and any code a future variant invents before this table learns it.
            _ => Self::Failure,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Failure => "failure",
            Self::Usage => "usage",
            Self::UpdateAvailable => "update_available",
            Self::Authentication => "authentication",
            Self::NotFound => "not_found",
            Self::Network => "network",
            Self::Server => "server",
            Self::Pending => "pending",
            Self::Cancelled => "cancelled",
        }
    }
}

/// `{"error":{"code":…,"kind":…,"message":…,"status"?,"request"?,"detail":…}}`.
pub fn error_json(e: &Error) -> serde_json::Value {
    let code = e.exit_code();
    let mut body = serde_json::json!({
        "code": code,
        "kind": ErrorClass::from_exit_code(code).as_str(),
        "message": render::error_headline(e),
        "detail": render::render(e, render::Color::Never),
    });
    if let Some(status) = e.ctx.status {
        body["status"] = status.into();
    }
    if let (Some(method), Some(path)) = (&e.ctx.method, &e.ctx.path) {
        body["request"] = format!("{method} {path}").into();
    }
    serde_json::json!({ "error": body })
}

/// clap's own refusal as plain text, any address it quotes from the command line masked: an
/// unexpected argument or subcommand is quoted back as typed, password and all.
fn clap_text(e: &clap::Error) -> String {
    mask_addresses(&e.render().to_string())
}

/// `text` with every address in it masked: a `scheme://` one, a scheme-relative `//host/…` one,
/// and a `user:password@host` with no scheme, each token as gea masks what was typed
/// ([`gitea_core::http::redact::typed`]). Anything else, `a:b` and `x@y` included, is left as it is.
fn mask_addresses(text: &str) -> String {
    gitea_core::types::masked_text(text)
}

/// clap's own refusal styled as clap styles it, with each word [`clap_text`] masks masked in
/// place, so only the address changes and the colours stay. Should a word be split by styling
/// so that it cannot be found, the plain masked text is answered instead: never the password.
fn clap_styled(e: &clap::Error) -> String {
    let plain = e.render().to_string();
    let mut styled = e.render().ansi().to_string();
    let separator = |c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '`');
    for word in plain.split(separator).filter(|w| !w.is_empty()) {
        let shown = mask_addresses(word);
        if shown != word {
            styled = styled.replace(word, &shown);
        }
    }
    let masked = clap_text(e);
    if strip_ansi(&styled) == masked { styled } else { masked }
}

/// `s` without its ANSI escape sequences (`ESC [ … letter`).
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// The same shape for clap's own refusals, which are always usage errors.
fn clap_json(e: &clap::Error) -> serde_json::Value {
    let text = clap_text(e);
    let message = text.lines().next().unwrap_or_default().trim_start_matches("error: ").to_owned();
    serde_json::json!({ "error": {
        "code": 2,
        "kind": ErrorClass::Usage.as_str(),
        "message": message,
        "detail": text.trim_end(),
    }})
}

fn write_json_line(v: &serde_json::Value) {
    let _ = writeln!(crate::output::stderr(), "{v}");
}

/// Report a non-fatal problem: a keyring we could not reach, an unreadable `hosts.toml` entry,
/// an alias an import skipped.
///
/// Routed through the *same* [`render`] as a real error, so the advice a variant carries — the
/// `what to do` block — is not lost just because the problem was survivable. Only the headline
/// label differs, and it is replaced by dropping `render`'s first line and writing our own,
/// rather than by styling a second copy of the message.
pub fn warn(warning: &Error, color: render::Color) {
    let _ = write!(crate::output::stderr(), "{}", warning_text(warning, color));
}

/// `label headline`, then the advice [`render`] gives `warning`, if it has its own, each line
/// newline-terminated.
fn warning_text(warning: &Error, color: render::Color) -> String {
    let label = match color {
        render::Color::Never => "warning:".to_owned(),
        render::Color::Always => {
            let s = Style::new().bold().fg_color(Some(AnsiColor::Yellow.into()));
            format!("{}warning:{}", s.render(), s.render_reset())
        }
    };
    // The command's hint is kept either way: on the headline's line when there is no advice to
    // carry it, as the advice's last note when there is. It may be the one useful detail.
    let Some(advised) = with_own_advice(warning.kind()) else {
        return format!("{label} {}\n", render::error_line(warning));
    };
    let advised = match &warning.ctx.hint {
        Some(hint) => advised.with_hint(hint.clone()),
        None => advised,
    };
    let mut text = format!("{label} {}\n", render::error_headline(warning));
    let full = render::render(&advised, color);
    let body = full.split_once('\n').map(|(_, rest)| rest).unwrap_or("");
    if !body.trim().is_empty() {
        text.push_str(body.trim_end());
        text.push('\n');
    }
    text
}

/// `kind` again, for the variants whose advice names their own fix; `None` for the rest, which
/// a warning then states as its headline alone.
///
/// `ErrorKind` is deliberately not `Clone` (it holds an `io::Error`), and [`render::render`]
/// wants an owned [`Error`]. Rather than widen the published API, the variants that appear as
/// warnings are reconstructed. Everything else, a usage error among them, is told by its
/// headline: a usage error's remedy is the generic `gea --help`, which clears no warning, and a
/// failure reported as a warning (a `hosts.toml` that could not be rewritten) has no advice
/// that fits a command which carried on.
fn with_own_advice(kind: &ErrorKind) -> Option<Error> {
    let kind = match kind {
        ErrorKind::KeyringUnavailable { cause } => {
            ErrorKind::KeyringUnavailable { cause: cause.clone() }
        }
        ErrorKind::CredFilePermissions { path, mode } => {
            ErrorKind::CredFilePermissions { path: path.clone(), mode: *mode }
        }
        ErrorKind::Warning { problem, fix } => {
            ErrorKind::Warning { problem: problem.clone(), fix: fix.clone() }
        }
        ErrorKind::ConnectionSetting { host, key, path, reason } => ErrorKind::ConnectionSetting {
            host: host.clone(),
            key: *key,
            path: path.clone(),
            reason: reason.clone(),
        },
        ErrorKind::UnknownHost { given, login_as, known } => ErrorKind::UnknownHost {
            given: given.clone(),
            login_as: login_as.clone(),
            known: known.clone(),
        },
        ErrorKind::OauthRefreshFailed { host, login, reason } => ErrorKind::OauthRefreshFailed {
            host: host.clone(),
            login: login.clone(),
            reason: reason.clone(),
        },
        ErrorKind::TlsVerificationDisabled { source } => {
            ErrorKind::TlsVerificationDisabled { source: source.clone() }
        }
        _ => return None,
    };
    Some(Error::new(kind))
}

/// True when the failure is the reader at the other end of a pipe going away.
pub fn is_broken_pipe(e: &Error) -> bool {
    matches!(e.kind(), ErrorKind::Io(io) if io.kind() == io::ErrorKind::BrokenPipe)
}

/// One grouped note about everything the server sent that this build did not fully understand.
///
/// Never changes the exit code: an unknown enum value round-tripped verbatim is not a failure,
/// it is a newer server, and a CI job must not go red for it.
fn notes(color: render::Color) {
    if crate::env::switch("GEA_NO_COMPAT_NOTES") {
        return;
    }
    let notes = compat::drain();
    if notes.is_empty() {
        return;
    }
    let label = match color {
        render::Color::Never => "note:".to_owned(),
        render::Color::Always => {
            let s = Style::new().bold();
            format!("{}note:{}", s.render(), s.render_reset())
        }
    };
    let mut err = crate::output::stderr();
    let (null_rows, newer): (Vec<_>, Vec<_>) =
        notes.iter().partition(|n| matches!(n, compat::Note::NullRows { .. }));
    if !newer.is_empty() {
        let _ = writeln!(
            err,
            "{label} this instance sent {} value{} newer than the API description this build was \
             generated from. They were passed through unchanged.",
            newer.len(),
            if newer.len() == 1 { "" } else { "s" }
        );
    }
    for note in &newer {
        let _ = match note {
            compat::Note::UnknownEnum { type_name, value } => {
                writeln!(err, "      {type_name}: {value:?}")
            }
            compat::Note::Unparsed { what, value } => writeln!(err, "      {what}: {value:?}"),
            compat::Note::NullRows { .. } => Ok(()),
        };
    }
    if !null_rows.is_empty() {
        let _ = writeln!(
            err,
            "{label} the server sent entries it could not render as null, and they were left out \
             of the listing:"
        );
        for note in &null_rows {
            if let compat::Note::NullRows { request } = note {
                let _ = writeln!(err, "      {request}");
            }
        }
    }
    let _ = writeln!(err, "      Silence this with GEA_NO_COMPAT_NOTES=1.");
}

#[cfg(test)]
mod tests {
    use gitea_core::error::usage;

    use super::*;

    /// Bug this prevents: clap's own refusal quoting what was typed, so `gea ci view
    /// https://user:PASSWORD@host/…` printed the password back. clap's text, in either error
    /// format, names an address masked.
    #[test]
    fn clap_names_an_address_without_its_password() {
        // An address with an `@` after its `://` (or a leading `//`) is not quoted at all, as
        // no masking of it is sure.
        for typed in [
            "https://ada:s3cret@forge.test/o/r/actions/runs/7",
            "//ada:s3cret@forge.test/o/r/actions/runs/7",
            "https://ada:my s3/cret@forge.test/o/r",
        ] {
            let words: Vec<std::ffi::OsString> =
                ["gea", "ci", "view", typed].into_iter().map(Into::into).collect();
            let Err(Fail::Run(e)) = crate::cli::Parsed::from_argv(&words) else {
                panic!("{typed}: quoted in clap's own refusal");
            };
            let text = e.to_string();
            assert!(!text.contains("cret") && !text.contains("forge.test"), "{text}");
            assert!(text.contains("holds an address with an '@'"), "{text}");
        }
        // A userinfo with no scheme at all is clap's own refusal, masked.
        for typed in ["ada:s3cret@forge.test/o/r", "ada:p@ss@forge.test/o/r"] {
            let words: Vec<std::ffi::OsString> =
                ["gea", "ci", "view", typed].into_iter().map(Into::into).collect();
            let Err(Fail::Clap(e)) = crate::cli::Parsed::from_argv(&words) else {
                panic!("{typed}: not clap's own refusal");
            };
            let text = clap_text(&e);
            assert!(!text.contains("s3cret") && !text.contains("p@ss"), "{text}");
            assert!(text.contains("forge.test"), "{text}");
            // Up to the last `@`: a password may hold one.
            assert!(!text.contains("ss@forge.test"), "{text}");
        }
        // `fix@v2` is no address; `ada:fix@v2` may hide one, and over-masking only hides text.
        assert_eq!(mask_addresses("'fix@v2' 'a:b'"), "'fix@v2' 'a:b'");
        // Masked in the styled rendering too, its colours kept.
        let words: Vec<std::ffi::OsString> = ["gea", "ci", "view", "ada:s3cret@forge.test/o/r"]
            .into_iter()
            .map(Into::into)
            .collect();
        let Err(Fail::Clap(e)) = crate::cli::Parsed::from_argv(&words) else { panic!() };
        let styled = clap_styled(&e);
        assert!(!styled.contains("s3cret"), "{styled}");
        assert_eq!(strip_ansi(&styled), clap_text(&e), "only the address changed");
        if e.render().ansi().to_string().contains('\u{1b}') {
            assert!(styled.contains('\u{1b}'), "the colours were dropped: {styled}");
        }
        // Text that only looks a little like an address is left alone.
        assert_eq!(
            mask_addresses("error: unexpected 'a:b' and 'x@y'"),
            "error: unexpected 'a:b' and 'x@y'"
        );
    }

    /// Bug this prevents: a warning whose kind is told by its headline alone losing the
    /// command's hint, when the hint held the one useful detail.
    #[test]
    fn a_warning_keeps_the_commands_hint() {
        let e = Error::new(ErrorKind::ResourceNotFound {
            kind: gitea_core::error::Resource::Other("job"),
            id: "deploy".into(),
            slug: None,
            org: None,
            server_message: None,
        })
        .with_hint("the jobs are: build (id 11), lint (id 12)");
        let text = warning_text(&e, render::Color::Never);
        assert_eq!(
            text,
            "warning: there is no job deploy; the jobs are: build (id 11), lint (id 12)\n"
        );
    }

    /// Bug this prevents: a warning whose remedy is the generic `gea --help`, which clears none
    /// of them. Every kind a warning is built from, in both colours: the ones that carry their
    /// own advice keep it, and the rest, a usage error and a failure reported as a warning among
    /// them, are told by their headline alone.
    #[test]
    fn no_warning_offers_the_generic_help() {
        use gitea_core::config::HostKey;
        use gitea_core::error::KeyringCause;
        let host = HostKey::parse("git.example.org").unwrap();
        let refused = usage("alias names cannot contain spaces");
        let kinds = [
            ErrorKind::Usage("hosts.toml has both 'a' and 'b' for the same instance".into()),
            ErrorKind::Io(io::Error::from(io::ErrorKind::PermissionDenied)),
            ErrorKind::KeyringUnavailable { cause: KeyringCause::NoBackend },
            ErrorKind::CredFilePermissions { path: "/h/hosts.toml".into(), mode: 0o644 },
            ErrorKind::UnknownHost {
                given: "x".into(),
                login_as: "x".into(),
                known: vec!["git.example.org".into()],
            },
            ErrorKind::OauthRefreshFailed {
                host: "git.example.org".into(),
                login: "alice".into(),
                reason: None,
            },
            ErrorKind::TlsVerificationDisabled { source: gitea_core::http::InsecureSource::Flag },
            ErrorKind::ConnectionSetting {
                host: "git.example.org".into(),
                key: gitea_core::config::InstanceKey::CaFile,
                path: Some("/h/ca.pem".into()),
                reason: "the path is not text".into(),
            },
            crate::cmd::alias::already_set("co", "aliases.toml"),
            crate::cmd::alias::refused("my co", &refused, "aliases.toml"),
            crate::cmd::auth::login::login_ignored(
                "alice",
                "bob",
                &host,
                gitea_core::error::Proof::Token,
            ),
            crate::cmd::auth::logout::token_still_exported(vec!["GEA_TOKEN".into()]),
            crate::cmd::config::unknown_keys(std::path::Path::new("/h/config.toml"), &["x".into()]),
        ];
        let warnings = kinds.map(Error::new);
        for warning in &warnings {
            for color in [render::Color::Never, render::Color::Always] {
                let text = warning_text(warning, color);
                assert!(text.contains(&render::error_headline(warning)), "{text}");
                assert!(!text.contains("gea --help"), "{text}");
            }
        }
        let advised = |w: &Error| warning_text(w, render::Color::Never).contains("what to do:");
        assert!(!advised(&warnings[0]) && !advised(&warnings[1]));
        assert!(warnings[2..].iter().all(advised));
    }

    /// The warnings that are a sentence each say what clears them, under the sentence.
    #[test]
    fn each_sentence_warning_names_its_own_fix() {
        use gitea_core::config::HostKey;
        let host = HostKey::parse("git.example.org").unwrap();
        let text = |k: ErrorKind| warning_text(&Error::new(k), render::Color::Never);
        assert_eq!(
            text(crate::cmd::alias::already_set("co", "my aliases.toml")),
            "warning: skipped co: an alias by that name exists\n\nwhat to do:\n  \
             replace it with gea alias import --clobber 'my aliases.toml'\n"
        );
        assert_eq!(
            text(crate::cmd::alias::refused(
                "my co",
                &usage("alias names cannot contain spaces"),
                "-"
            )),
            "warning: skipped my co: alias names cannot contain spaces\n\nwhat to do:\n  \
             correct my co in what was read from stdin, then gea alias import -\n"
        );
        assert_eq!(
            text(crate::cmd::auth::login::login_ignored(
                "alice",
                "bob",
                &host,
                gitea_core::error::Proof::Token,
            )),
            "warning: --login alice was ignored: this token belongs to bob, and a login is \
             always filed under the account it actually authenticates as\n\nwhat to do:\n  \
             to log in as alice, use a token alice created:\n  \
             gea auth login --host git.example.org\n"
        );
        assert_eq!(
            text(crate::cmd::auth::logout::token_still_exported(vec![
                "GEA_TOKEN".into(),
                "GITEA_TOKEN".into()
            ])),
            "warning: a token is still exported in your environment (GEA_TOKEN and \
             GITEA_TOKEN), and gea keeps using it: no process can unset a variable in its \
             parent shell\n\nwhat to do:\n  \
             only the shell that set it can clear it: unset GEA_TOKEN GITEA_TOKEN\n"
        );
        assert_eq!(
            text(crate::cmd::config::unknown_keys(
                std::path::Path::new("/h/config.toml"),
                &["future".into(), "other".into()]
            )),
            "warning: /h/config.toml has 2 key(s) this build does not recognise (future, \
             other); they are preserved, not applied\n\nwhat to do:\n  \
             a newer gea applies them: gea upgrade\n  or delete them from /h/config.toml\n"
        );
    }

    /// Bug this prevents: `gea … | head -1` exiting non-zero, which turns every such pipeline
    /// in a `set -e` script into a failure.
    #[test]
    fn a_broken_pipe_is_success() {
        let e = Error::new(ErrorKind::Io(io::Error::from(io::ErrorKind::BrokenPipe)));
        assert!(is_broken_pipe(&e));
        assert_eq!(format!("{:?}", report(Err(Fail::Run(e)))), format!("{:?}", ExitCode::from(0)));
    }

    /// Bug this prevents: a bad `GEA_ERROR_FORMAT` turning a dry run that withheld a write, or a
    /// broken pipe, into exit 2. Only a failure that is printed may read the variable.
    #[test]
    fn nothing_but_a_printed_failure_reads_the_error_format() {
        let withheld = Error::new(ErrorKind::DryRunWithheld { what: "POST x".into() });
        assert!(matches!(settle(Err(Fail::Run(withheld)), true), Settled::Quiet(0)));
        let pipe = Error::new(ErrorKind::Io(io::Error::from(io::ErrorKind::BrokenPipe)));
        assert!(matches!(settle(Err(Fail::Run(pipe)), false), Settled::Quiet(0)));
        assert!(matches!(settle(Ok(()), false), Settled::Quiet(0)));
        let real = gitea_core::error::usage("nope");
        assert!(matches!(settle(Err(Fail::Run(real)), false), Settled::Printed(_)));
    }

    /// Bug this prevents: `gea --host other.example pr view 42 -R o/r` failing on a missing pull
    /// request and advising `gea pr list --state all -R o/r`, which reaches the default host. A
    /// printed failure carries the saved name of the host the command ran against, and a remedy's
    /// `-R` names it; before any host was chosen there is none to name.
    #[test]
    fn a_printed_failure_names_the_host_the_command_ran_against() {
        let missing = || {
            Error::new(ErrorKind::ResourceNotFound {
                kind: gitea_core::error::Resource::PullRequest,
                id: "42".into(),
                slug: Some(gitea_core::types::RepoSlug::new("o", "r")),
                org: None,
                server_message: None,
            })
        };
        let printed = |e| match settle(Err(Fail::Run(e)), false) {
            Settled::Printed(Printed::Run(e)) => render::render(&e, render::Color::Never),
            _ => panic!("a failure is printed"),
        };
        crate::session::begin(&crate::global::GlobalOpts::default());
        assert!(printed(missing()).contains("gea pr list --state all -R o/r"));
        let host = gitea_core::config::HostKey::parse("h.example/gitea").expect("a host");
        crate::session::ran_against(&host);
        let text = printed(missing());
        assert!(text.contains("gea pr list --state all --host h.example/gitea -R o/r"), "{text}");
        crate::session::begin(&crate::global::GlobalOpts::default());
        assert!(printed(missing()).contains("gea pr list --state all -R o/r"), "a new invocation");
    }

    #[test]
    fn the_error_format_is_text_or_json_and_nothing_else() {
        assert_eq!("json".parse::<ErrorFormat>().unwrap(), ErrorFormat::Json);
        assert_eq!("".parse::<ErrorFormat>().unwrap(), ErrorFormat::Text);
        assert_eq!("text".parse::<ErrorFormat>().unwrap(), ErrorFormat::Text);
        assert_eq!("yaml".parse::<ErrorFormat>().unwrap_err().exit_code(), 2);
    }

    /// The contract a script parses: the exit code it also sees, a stable class, the one-line
    /// headline, and the HTTP status and request when there was one.
    #[test]
    fn a_json_error_carries_the_code_class_status_and_request() {
        let mut e = Error::new(ErrorKind::RouteNotFound {
            method: "GET".into(),
            path: "/api/v1/x".into(),
            instance: None,
        });
        e.ctx.status = Some(404);
        e.ctx.method = Some("GET".into());
        e.ctx.path = Some("/api/v1/x".into());
        let v = error_json(&e);
        assert_eq!(v["error"]["code"], 5);
        assert_eq!(v["error"]["kind"], "not_found");
        assert_eq!(v["error"]["status"], 404);
        assert_eq!(v["error"]["request"], "GET /api/v1/x");
        assert_eq!(v["error"]["message"], render::error_headline(&e));
        assert!(v["error"]["detail"].as_str().is_some_and(|d| d.contains("what to do")));

        let usage = error_json(&gitea_core::error::usage("nope"));
        assert_eq!(usage["error"]["kind"], "usage");
        assert!(usage["error"].get("status").is_none());
    }

    #[test]
    fn other_io_errors_are_not_swallowed() {
        let e = Error::new(ErrorKind::Io(io::Error::from(io::ErrorKind::PermissionDenied)));
        assert!(!is_broken_pipe(&e));
    }

    /// Bug this prevents: a warning losing the remedy the renderer would have printed, so a
    /// user told "the operating system keyring is not available" has no idea what to do.
    #[test]
    fn a_keyring_warning_keeps_its_advice() {
        let kind =
            ErrorKind::KeyringUnavailable { cause: gitea_core::error::KeyringCause::NoBackend };
        let rendered = warning_text(&Error::new(kind), render::Color::Never);
        assert!(rendered.contains("what to do"), "{rendered}");
        assert!(rendered.contains("GEA_CREDENTIAL_STORE"), "{rendered}");
    }
}
