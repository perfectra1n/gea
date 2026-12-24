//! The three-part diagnostic renderer.
//!
//! Every error this tool prints has the same shape, and the shape is the contract:
//!
//! 1. **What happened** — one plain line, lowercase, no jargon.
//! 2. **The relevant facts** — indented `key: value`, only facts that bear on *this* failure.
//! 3. **What to do** — imperative bullets, at least one of which is a literal runnable command.
//!
//! Part 3 is the one that matters and the one every CLI skips. An error that says "403 Forbidden"
//! is a transcription of the wire; an error that says "Gitea token scopes are fixed at creation
//! — create a NEW token that includes `write:issue` at the instance's token page, then
//! `gea auth login`" is the answer. A test at the bottom of this file iterates **every**
//! [`ErrorKind`] variant and asserts its rendering contains a "what to do" section with a
//! runnable command, so a new variant physically cannot ship without a remedy.
//!
//! Two rules keep the voice consistent:
//!
//! - **Never blame the user and never blame "the request".** Name the thing that is wrong.
//! - **Never invent certainty.** A 404 is genuinely ambiguous and the message says so, listing
//!   all three real causes, because confidently sending someone to debug the wrong one costs more
//!   than admitting the ambiguity.

use std::borrow::Cow;
use std::fmt::Write as _;

use anstyle::{AnsiColor, Style};

use super::read_back::{ReadBack, read_back};
use super::{
    AgitRemedy, Attempt, BasicRefusal, CallbackFailure, CheckSubject, CredentialKind, Error,
    ErrorKind, FailedCheck, FailedRun, FetchFailure, FieldError, HopSite, KeyringCause, Phase,
    Proof, RedirectRefusal, RemoteCandidate, RequestCtx, Resource, SignFailure, StepFailure,
    TargetsPhase, TlsProblem, TokenSource, UpgradeProblem, WarningFix, WriteStop,
};
use crate::http::InsecureSource;
use crate::types::{RepoRef, RepoSlug};

/// Whether to emit ANSI styling.
///
/// TTY detection is deliberately **not** done here: `std::io::IsTerminal` on stderr is the
/// binary's business, the renderer is called from tests and from `--json` error paths where the
/// answer differs, and a library that reaches for the terminal state cannot be tested for both
/// outcomes. Callers pass the answer in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Color {
    #[default]
    Never,
    Always,
}

impl Color {
    /// The usual policy: colour only on a terminal, and never when `NO_COLOR` is set.
    /// `CLICOLOR_FORCE` overrides both, per <https://bixense.com/clicolors/>.
    pub fn from_tty(tty: bool) -> Self {
        let set = |k: &str| std::env::var_os(k).is_some_and(|v| !v.is_empty() && v != "0");
        if set("CLICOLOR_FORCE") {
            return Color::Always;
        }
        if !tty || set("NO_COLOR") {
            return Color::Never;
        }
        Color::Always
    }

    fn paint(self, s: &str, style: Style) -> String {
        match self {
            Color::Never => s.to_owned(),
            Color::Always => format!("{}{s}{}", style.render(), style.render_reset()),
        }
    }
}

fn bold_red() -> Style {
    Style::new().bold().fg_color(Some(AnsiColor::Red.into()))
}

fn bold() -> Style {
    Style::new().bold()
}

fn command_style() -> Style {
    Style::new().fg_color(Some(AnsiColor::Cyan.into()))
}

fn url_style() -> Style {
    Style::new().underline()
}

/// One piece of an advice line, so a command inside a sentence can be styled without the caller
/// hand-assembling escape codes (and without a markup mini-language that would have to be
/// escaped).
enum Frag {
    Plain(String),
    /// A literal runnable command. Rendered cyan.
    Cmd(String),
    /// A command with a blank for the reader to fill in (`VALUE`, `<key file>`, an example
    /// host): shown as a command is, but never offered as one to run as it is
    /// ([`Remedy::Template`]).
    Template(String),
    /// Rendered underlined.
    Url(String),
    /// Something to find or copy as written, such as a file's path. Rendered plain, and never
    /// wrapped, so a long one is not broken across lines.
    Literal(String),
}

/// The body of a numbered step: a command, which is what a step is unless it says otherwise,
/// or prose for a step no command performs.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    /// A command written out as text, printed as written.
    Cmd(String),
    /// A `gea` command built in parts, which a flag is added to through [`Command::flag`].
    Gea(Command),
    /// A `gea api` command for the failed request, built by [`api_words`]. Its path carries the
    /// request's query with any secret in it masked, so a [`Line`] holding one shows
    /// [`masked_note`] under the remedy whenever the mask is in it.
    Api(Command),
    Prose(String),
    /// A command with a blank to fill in; see [`Frag::Template`].
    Template(String),
}

/// A step whose command has a blank for the reader to fill in ([`Frag::Template`]).
fn blank(cmd: impl Into<String>) -> Step {
    Step::Template(cmd.into())
}

impl From<String> for Step {
    fn from(cmd: String) -> Self {
        Step::Cmd(cmd)
    }
}

impl From<&str> for Step {
    fn from(cmd: &str) -> Self {
        Step::Cmd(cmd.to_owned())
    }
}

impl From<Command> for Step {
    fn from(cmd: Command) -> Self {
        Step::Gea(cmd)
    }
}

impl Step {
    /// A `gea api` read with `flags` added before any `--` that ends its flags; any other step as
    /// it is. Only [`Step::Api`]: the flags given here (`-i`, `--paginate`) are `gea api`'s, and
    /// another command, such as the `gea repo view` [`api_command`] falls back to, takes none
    /// of them.
    fn with_api_flags(self, flags: &str) -> Self {
        match self {
            Step::Api(c) => Step::Api(c.flag(flags)),
            other @ (Step::Gea(_) | Step::Cmd(_) | Step::Prose(_) | Step::Template(_)) => other,
        }
    }
}

/// One line of the "what to do" section.
struct Line {
    frags: Vec<Frag>,
    /// Extra indent, for continuation lines under a numbered bullet.
    hang: usize,
    /// Whether a [`Step::Api`] in this line shows a masked value, which [`Advice::todo`]
    /// answers with [`masked_note`].
    masked: bool,
}

impl Line {
    fn text(s: impl Into<String>) -> Self {
        Self { frags: vec![Frag::Plain(s.into())], hang: 0, masked: false }
    }

    /// A numbered bullet whose body is a command, `1. gea auth login --host x`, or where no
    /// command applies, what to do instead.
    fn step(n: usize, body: impl Into<Step>) -> Self {
        Line::text(format!("{n}. ")).and_step(body.into())
    }

    fn note(s: impl Into<String>) -> Self {
        Self { frags: vec![Frag::Plain(format!("note: {}", s.into()))], hang: 6, masked: false }
    }

    /// `step` appended: a command, or prose. The one place a [`Step::Api`] becomes text, so
    /// the one place that notices a mask in it.
    fn and_step(mut self, step: Step) -> Self {
        match step {
            Step::Cmd(c) => self.frags.push(Frag::Cmd(c)),
            Step::Gea(c) => self.frags.push(Frag::Cmd(c.to_string())),
            Step::Api(c) => {
                let c = c.to_string();
                self.masked |= c.contains(crate::http::redact::MASK);
                self.frags.push(Frag::Cmd(c));
            }
            Step::Prose(p) => self.frags.push(Frag::Plain(p)),
            Step::Template(t) => self.frags.push(Frag::Template(t)),
        }
        self
    }

    /// A command with a blank to fill in, appended; see [`Frag::Template`].
    fn and_blank(mut self, s: impl Into<String>) -> Self {
        self.frags.push(Frag::Template(s.into()));
        self
    }

    fn and_text(mut self, s: impl Into<String>) -> Self {
        self.frags.push(Frag::Plain(s.into()));
        self
    }

    fn and_cmd(mut self, s: impl Into<String>) -> Self {
        self.frags.push(Frag::Cmd(s.into()));
        self
    }

    fn and_url(mut self, s: impl Into<String>) -> Self {
        self.frags.push(Frag::Url(s.into()));
        self
    }

    fn and_literal(mut self, s: impl Into<String>) -> Self {
        self.frags.push(Frag::Literal(s.into()));
        self
    }

    fn hang(mut self, n: usize) -> Self {
        self.hang = n;
        self
    }

    /// Whether this line contains a literal runnable command. The all-variants test asserts at
    /// least one line in every rendering does; nothing in the rendering path needs to ask.
    #[cfg(test)]
    fn has_command(&self) -> bool {
        self.frags.iter().any(|f| matches!(f, Frag::Cmd(_) | Frag::Template(_)))
    }

    fn render(&self, color: Color) -> String {
        let mut out = String::new();
        for frag in &self.frags {
            match frag {
                Frag::Plain(s) | Frag::Literal(s) => out.push_str(s),
                Frag::Cmd(s) | Frag::Template(s) => out.push_str(&color.paint(s, command_style())),
                Frag::Url(s) => out.push_str(&color.paint(s, url_style())),
            }
        }
        out
    }

    /// The physical lines this logical line occupies.
    ///
    /// Prose is soft-wrapped at [`WRAP`]; anything containing a command or a URL is not.
    /// Wrapping a styled fragment would have to count escape bytes as zero-width, and wrapping a
    /// command would break something the reader is meant to copy and paste — so lines that carry
    /// one are written to fit by hand instead.
    fn lines(&self, color: Color) -> Vec<String> {
        let prose = self.frags.iter().all(|f| matches!(f, Frag::Plain(_)));
        let text = self.render(color);
        if !prose {
            return text.split('\n').map(str::to_owned).collect();
        }
        let width = WRAP.saturating_sub(2 + self.hang);
        text.split('\n').flat_map(|part| wrap(part, width)).collect()
    }
}

/// Total line width, including the two-space indent.
///
/// 80 is the width every terminal is at least as wide as. Prose is wrapped here rather than left
/// to the terminal because a terminal's own wrap ignores the hanging indent, so a long note
/// reflows into the left margin and stops looking like a note.
const WRAP: usize = 80;

/// Greedy word wrap. A word longer than `width` (a URL, a long path) gets its own line rather
/// than being broken, because breaking it would make it unusable.
fn wrap(s: &str, width: usize) -> Vec<String> {
    if s.chars().count() <= width {
        return vec![s.to_owned()];
    }
    let mut lines = Vec::new();
    let mut cur = String::new();
    for word in s.split(' ') {
        if cur.is_empty() {
            cur.push_str(word);
        } else if cur.chars().count() + 1 + word.chars().count() <= width {
            cur.push(' ');
            cur.push_str(word);
        } else {
            lines.push(std::mem::take(&mut cur));
            cur.push_str(word);
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}

/// The facts and the remedy for one error.
struct Advice {
    facts: Vec<(String, String)>,
    todo: Vec<Line>,
    /// [`masked_note`], once a line of `todo` shows a masked value in a `gea api` command:
    /// rendered after every other line, once however many lines show one.
    mask_note: Option<Line>,
}

impl Advice {
    fn new() -> Self {
        Self { facts: Vec::new(), todo: Vec::new(), mask_note: None }
    }

    fn fact(mut self, key: &str, value: impl Into<String>) -> Self {
        let value = value.into();
        if !value.trim().is_empty() {
            self.facts.push((key.to_owned(), value));
        }
        self
    }

    /// A fact with no key, aligned under the previous one. Used for lists (repeated `tried:`
    /// lines, a caret under an expression).
    fn cont(mut self, value: impl Into<String>) -> Self {
        self.facts.push((String::new(), value.into()));
        self
    }

    /// The note about the advice commands just above, on a line of its own (never on a
    /// command's), when there is one: a command naming a commit for a branch does not follow
    /// pushes to it.
    fn todo_note(self, note: Option<&str>) -> Self {
        match note {
            Some(n) => self.todo(Line::note(n)),
            None => self,
        }
    }

    /// A line of the remedy. One that shows a masked value in a `gea api` command (see
    /// [`Step::Api`]) brings [`masked_note`] with it, so no remedy can show the mask without
    /// saying it is not the value to send.
    fn todo(mut self, line: Line) -> Self {
        if line.masked && self.mask_note.is_none() {
            self.mask_note = Some(masked_note());
        }
        self.todo.push(line);
        self
    }

    /// Every line of the remedy, in the order it is rendered.
    fn lines(&self) -> impl Iterator<Item = &Line> {
        self.todo.iter().chain(&self.mask_note)
    }
}

/// The first command in a remedy: one to run as it is, or one with a blank to fill in first.
/// Which is which is said where the remedy is written, never guessed from its text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Remedy {
    /// Runs as it is shown.
    Command(String),
    /// Has a blank for the reader to fill in (`VALUE`, `<key file>`, an example host), with
    /// the steps after it: advice, never run as it is.
    Template(String),
}

impl std::fmt::Display for Remedy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Remedy {
    /// The command, as shown.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Command(c) | Self::Template(c) => c,
        }
    }
}

/// What the "what to do" section [`render`] gives `err` offers to run, decided by its first
/// command step: one that runs as it is is the remedy; a template (a blank to fill in) makes the
/// whole remedy a template, every command step in order (`a; then b`), since a later step may
/// need the first done. `None` when no step is a command (or the error has no such section).
///
/// What a report that lists several problems at once (`gea doctor`) offers as each one's fix, so
/// that it and the failing command it stands in for always say the same thing.
pub fn first_remedy(err: &Error) -> Option<Remedy> {
    let todo = advise(&err.kind, &err.ctx).todo;
    let commands: Vec<&Frag> = todo
        .iter()
        .flat_map(|line| line.frags.iter())
        .filter(|f| matches!(f, Frag::Cmd(_) | Frag::Template(_)))
        .collect();
    // The first step decides, and no step is ever skipped: a later command can depend on it.
    match commands.first()? {
        Frag::Cmd(c) => Some(Remedy::Command(c.clone())),
        _ => {
            let steps: Vec<&str> = commands
                .iter()
                .filter_map(|f| match f {
                    Frag::Cmd(c) | Frag::Template(c) => Some(c.as_str()),
                    _ => None,
                })
                .collect();
            Some(Remedy::Template(steps.join("; then ")))
        }
    }
}

/// [`headline`] for `err`, which knows what its kind alone does not: whether a server answered.
/// A resource `gea` found missing itself, in a list it read, says no HTTP status.
///
/// What every caller that holds the whole error uses: [`render`], `Display for Error`, and the
/// JSON error's `message`.
pub fn error_headline(err: &Error) -> String {
    match &*err.kind {
        ErrorKind::ResourceNotFound { kind, id, slug, org, .. } => {
            not_found_headline(*kind, id, slug.as_ref(), org.as_deref(), err.ctx.status.is_some())
        }
        other => headline(other),
    }
}

/// [`error_headline`], then the command's hint after a `;` when it has one: what a reporter with
/// one line to spare prints (a warning, a note about one of several targets, a refusal from a
/// typed argument), so a hint holding the only useful detail — the jobs a run does have, for a
/// job it does not — is not dropped with the rest of the remedy.
pub fn error_line(err: &Error) -> String {
    let headline = error_headline(err);
    match err.ctx.hint.as_deref().map(str::trim).filter(|h| !h.is_empty()) {
        Some(hint) => format!("{headline}; {hint}"),
        None => headline,
    }
}

/// `there is no team devs in acme (HTTP 404)`, the status only when `served`.
///
/// An empty id is the *collection* — `POST /repos/o/r/pulls`. Nothing in the path was named, so
/// nothing in the path can be missing; what 404'd is something the request referred to, and only
/// the server's message knows which. Saying "that pull request does not exist" here would be
/// describing the object the user was trying to create.
fn not_found_headline(
    kind: Resource,
    id: &str,
    slug: Option<&RepoSlug>,
    org: Option<&str>,
    served: bool,
) -> String {
    let status = if served { " (HTTP 404)" } else { "" };
    if id.is_empty() {
        return match slug {
            Some(s) => format!("referenced resource not found in {s}{status}"),
            None => format!("referenced resource not found{status}"),
        };
    }
    let id = prose_name(id);
    match org {
        Some(org) => format!("there is no {kind} {id} in {}{status}", prose_name(org)),
        None => format!("there is no {kind} {id}{status}"),
    }
}

/// A name as a sentence shows it: as it is when it is one plain word, and otherwise quoted as a
/// Rust string literal (`"my team"`), which keeps a name with a space in it one name and shows a
/// control character as an escape rather than sending it to the terminal. Prose, not a command:
/// a command quotes with [`shell_word`](crate::dry_run::shell_word).
pub(crate) fn prose_name(name: &str) -> std::borrow::Cow<'_, str> {
    let unprintable = crate::text::unprintable;
    if name.is_empty() || name.chars().any(|c| c.is_whitespace() || unprintable(c)) {
        // `Debug` escapes control characters but may leave a bidi control raw.
        crate::text::escape_unprintable(&format!("{name:?}")).into_owned().into()
    } else {
        name.into()
    }
}

/// The one-line summary: lowercase, no jargon, no punctuation at the end.
///
/// Used as `Display for Error` and as the first line of [`render`]. Kept separate so that
/// `--json` error output and log lines can have the summary without the essay.
pub fn headline(kind: &ErrorKind) -> String {
    use ErrorKind::*;
    match kind {
        Dns { host } => format!("cannot resolve hostname {host}"),
        Connect { host, .. } => format!("cannot connect to {host}"),
        Tls { host, .. } => format!("TLS connection to {host} failed"),
        TlsElsewhere { host, .. } => {
            format!("TLS connection to {host}, where the instance redirected, failed")
        }
        RedirectTargetUnreachable { failure, .. } => {
            format!("{}, where the instance redirected the request", headline(failure))
        }
        Timeout { host, .. } => format!("timed out waiting for {host}"),
        Proxy { proxy, .. } => format!("proxy {proxy} rejected the request"),

        NoHostConfigured => "no Gitea host configured".to_owned(),
        UnknownHost { given, .. } => format!("host {given} is not configured"),
        NotAuthenticated { host } => format!("you are not logged in to {host}"),
        UnknownLogin { host, login, .. } => format!("{host} has no login {login}"),
        WebSessionMissing { host } => format!("no web session for {host}"),
        WebSessionExpired { host } => format!("your web session for {host} has expired"),
        WebLoginFailed { host, .. } => format!("{host} rejected the sign-in"),
        WebAuthnRequired { host } => {
            format!("the account on {host} requires WebAuthn, which needs a browser")
        }
        TokenRejected { host, .. } => format!("{host} refused your token (HTTP 401)"),
        InsufficientScope { .. } => "token is missing a required scope (HTTP 403)".to_owned(),
        TwoFactorRequired { host } => format!("{host} requires a two-factor code"),
        SshSigning { failure, .. } => match failure {
            SignFailure::AgentUnavailable => {
                "ssh-agent is not running or cannot be reached".to_owned()
            }
            SignFailure::AgentUnsupported => {
                "ssh-agent signing is not available on this system".to_owned()
            }
            SignFailure::AgentRefused => "ssh-agent did not sign the request".to_owned(),
            SignFailure::AgentNoAnswer => "ssh-agent did not answer in time".to_owned(),
            SignFailure::AgentTooSlow => "each signature took too long to be made".to_owned(),
            SignFailure::ClockSkew { ahead_secs } => {
                let way = if *ahead_secs < 0 { "behind" } else { "ahead of" };
                let secs = ahead_secs.unsigned_abs();
                format!(
                    "the server's clock is {secs}s {way} this machine's: the signature did not count"
                )
            }
            SignFailure::AgentNoRsaSha512 => {
                "ssh-agent signed with SHA-1, which Gitea does not accept".to_owned()
            }
            SignFailure::KeyNotInAgent => "ssh-agent does not hold that key".to_owned(),
            SignFailure::AgentKeyAmbiguous(_) => {
                "ssh-agent holds several keys; name one".to_owned()
            }
            SignFailure::EncryptedKeyNoPrompt => {
                "the SSH key is encrypted and no passphrase can be asked for".to_owned()
            }
            SignFailure::UnsupportedKeyType(t) => {
                format!("Gitea cannot verify a signature made with a {t} key")
            }
            SignFailure::RsaFile => "an RSA key signs requests only through ssh-agent".to_owned(),
            SignFailure::Unreadable(_) => "the SSH key cannot be used".to_owned(),
        },
        BasicAuthRefused { host, reason } => match reason {
            BasicRefusal::WebAuthnEnrolled => {
                format!("{host} does not accept a password for an account with a security key")
            }
            BasicRefusal::TooManyOtpAttempts => {
                format!("{host} has locked two-factor codes after too many failed attempts")
            }
            BasicRefusal::InvalidOtp => format!("{host} did not accept the two-factor code"),
            BasicRefusal::WrongPassword => {
                format!("{host} did not accept that login and password")
            }
        },
        KeyringUnavailable { .. } => "OS keyring is unavailable".to_owned(),
        CredFilePermissions { .. } => "your credentials file can be read by other users".to_owned(),
        Warning { problem, .. } => problem.clone(),
        InsecureRedirectRefused { to, .. } => {
            format!("refused to follow a redirect to {to} with certificate verification off")
        }
        RedirectRefused { reason: RedirectRefusal::TooMany { limit }, .. } => {
            format!("gave up after {limit} redirects")
        }
        RedirectRefused { reason: RedirectRefusal::NotHttp { scheme }, .. } => {
            format!("refused to follow a redirect to a {scheme}: URL")
        }
        RedirectRefused { reason: RedirectRefusal::Downgrade, .. } => {
            "refused to follow a redirect from https down to plain http".to_owned()
        }
        RedirectRefused { reason: RedirectRefusal::Signed { renamed: Some(to) }, .. } => {
            format!("the repository is now called {to}")
        }
        RedirectRefused { reason: RedirectRefusal::Signed { renamed: None }, .. } => {
            "refused to sign a request to an address the server chose".to_owned()
        }
        TlsVerificationDisabled { source: InsecureSource::Flag } => {
            "TLS certificate verification is off for this command".to_owned()
        }
        TlsVerificationDisabled { source: InsecureSource::Setting { host } } => {
            format!("TLS certificate verification is off for {host} (its insecure setting)")
        }
        ConnectionSetting { host, key, .. } => {
            format!("the {key} setting for {host} cannot be used")
        }

        OauthNotSupported { host, .. } => format!("{host} does not offer OAuth login"),
        OauthAuthorizationDenied { host, .. } => format!("{host} did not authorize gea"),
        OauthStateMismatch { host } => {
            format!("the OAuth reply from {host} did not match the request")
        }
        OauthCallbackUnavailable { reason, .. } => match reason {
            CallbackFailure::Timeout(secs) => {
                format!("nothing came back from your browser within {secs}s")
            }
            CallbackFailure::Bind(_) => "gea could not listen for the OAuth reply".to_owned(),
        },
        OauthTokenExchangeFailed { host, .. } => format!("{host} refused the OAuth code"),
        OauthRefreshFailed { host, .. } => format!("your OAuth session for {host} has expired"),
        OauthEntropyUnavailable { .. } => {
            "could not generate a secure random value for the login".to_owned()
        }

        NotAGitRepo => "not in a Git checkout; specify a repository with -R".to_owned(),
        RepoNotResolved { .. } => "could not determine the repository".to_owned(),
        AmbiguousRemote { .. } => "multiple Git remotes match; select a repository".to_owned(),
        RemoteHostUnknown { remote, host, .. } => {
            format!("remote {remote} uses unconfigured host {host}")
        }
        RemoteOnSeveralHosts { remote, endpoint, .. } => {
            format!("remote {remote} ({endpoint}) could be on more than one saved instance")
        }

        // Two different claims, and only one of them is ever supported by evidence. `probed`
        // means `GET /repos/{owner}/{repo}` was run and 404'd, so the repository is genuinely
        // unreachable. Without it nobody asked, and saying the repository could not be found
        // would be inventing the result of a request that was never sent — visibly so once
        // `server says:` prints a sentence about a branch two lines below.
        RepoNotFound { slug, host, probed: true, .. } => {
            format!("could not find the repository {slug} on {host} (HTTP 404)")
        }
        RepoNotFound { slug, host, .. } => {
            format!("repository or resource not found under {slug} on {host} (HTTP 404)")
        }
        // With the status: a kind alone cannot tell, so `error_headline` says when it was not.
        ResourceNotFound { kind, id, slug, org, .. } => {
            not_found_headline(*kind, id, slug.as_ref(), org.as_deref(), true)
        }
        RouteNotFound { .. } => "API endpoint not found (HTTP 404)".to_owned(),
        HolderOrRouteNotFound { kind, id, .. } => format!(
            "{kind} {} not found, or this server has no such endpoint (HTTP 404)",
            prose_name(id)
        ),
        Conflict { .. } => "request conflicts with the current state (HTTP 409)".to_owned(),
        Validation { .. } => "the server rejected the values in this request (HTTP 422)".to_owned(),
        QuotaExceeded { .. } => "the storage quota is full (HTTP 413)".to_owned(),
        Archived { slug, .. } => {
            format!("{slug} is archived and read-only (HTTP 423)")
        }
        StateConflict { resource, state, .. } => {
            let what = resource.clone().unwrap_or_else(|| "that resource".to_owned());
            match state.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(s) => format!("operation unavailable: {what} is {s}"),
                None => format!("operation unavailable in the current state of {what}"),
            }
        }
        // Nothing was refused: what is in what state, as found.
        WorkTreeConflict { resource, state, .. } => {
            let what = resource.clone().unwrap_or_else(|| "the work tree".to_owned());
            match state.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(s) => format!("{what} is {s}"),
                None => format!("{what} needs a look"),
            }
        }
        ChecksPending { subject, .. } => {
            format!("checks are pending on {}", subject.describe())
        }
        ChecksFailed { subject, failed, .. } => {
            let what = subject.describe();
            match failed.len() {
                1 => format!("a check on {what} failed"),
                0 => format!("the checks on {what} did not pass"),
                n => format!("{n} checks on {what} failed"),
            }
        }
        RunFailed { run, conclusion, .. } => match conclusion.trim() {
            "" => format!("workflow run {run} did not succeed"),
            c => format!("workflow run {run} ended in {c}"),
        },
        RunHeadMismatch { run, run_sha, expected, .. } => format!(
            "workflow run {run} is of commit {}, not the expected {}",
            crate::types::sha::abbreviate(run_sha, crate::types::CommitSha::SHORT),
            expected.short()
        ),
        CiFailed { sha, failed, .. } => match failed.len() {
            0 => format!("CI did not pass for commit {}", sha.short()),
            1 => format!("1 workflow run failed for commit {}", sha.short()),
            n => format!("{n} workflow runs failed for commit {}", sha.short()),
        },
        DoctorFailed { failed, total, .. } => {
            let checks = if *total == 1 { "check" } else { "checks" };
            format!("{failed} of {total} {checks} failed")
        }
        CiPending { sha, pending, .. } => match pending.len() {
            0 | 1 => format!("CI is still running for commit {}", sha.short()),
            n => format!("{n} workflow runs are still running for commit {}", sha.short()),
        },
        CiNoRuns { sha, workflow, .. } => match workflow.as_deref() {
            Some(w) => format!("no Actions run of {w} appeared for commit {}", sha.short()),
            None => format!("no Actions run appeared for commit {}", sha.short()),
        },
        StillPending { what, waited, .. } => {
            format!("{what} is still pending after {}", span(*waited))
        }
        PaginationDidNotTerminate { pages, .. } => {
            format!("pagination stopped after {pages} pages without reaching the end")
        }
        RateLimited { host, .. } => format!("rate limit reached on {host} (HTTP 429)"),
        Forbidden { .. } => "permission denied (HTTP 403)".to_owned(),
        ServerError { status, .. } => format!("server error (HTTP {status})"),
        // A 303 is the server's "done, see there", sent somewhere gea will not follow a write's
        // answer to: the write may well have happened. The others are no such word.
        RedirectedWrite { method, status, location, why: WriteStop::AnsweredOffTheApi, .. } => {
            format!(
                "the {method} was answered with a redirect ({status}) to {location}, which gea did \
             not follow: it may have been done"
            )
        }
        RedirectedWrite { method, location, why: WriteStop::ConfirmedAnswerUnread, .. } => format!(
            "the {method} was answered (303) with its result at {location}, which gea could not \
             read: it may have been done"
        ),
        RedirectedWrite {
            method,
            status,
            location,
            why: WriteStop::OffTheApi | WriteStop::BodyNotResendable | WriteStop::LeftTheInstance,
            ..
        } => {
            format!("the {method} was redirected ({status}) to {location}; nothing was written")
        }
        RedirectTargetFailed { host, status: 200..=299, .. } => {
            format!("{host}, where a redirect led, answered in place of the instance's API")
        }
        RedirectTargetFailed { host, status, .. } => {
            format!("{host}, where a redirect led, answered HTTP {status}")
        }
        UnexpectedStatus { status, .. } => {
            format!("unexpected HTTP status {status}")
        }

        Decode { .. } => "unexpected API response format".to_owned(),

        Usage(msg) => msg.clone(),
        UnknownJsonField { given, .. } => {
            // Not "--json": the same selection is made by --csv, and the message must fit both.
            format!("unknown output field: {given}")
        }
        JqCompile { .. } => "invalid --jq expression".to_owned(),
        Template { .. } => "invalid --template syntax".to_owned(),
        GitFailed { command, .. } => {
            format!("Git command failed: {}", first_words(command))
        }
        AgitRefused { refspec, .. } => format!("the AGit push to {refspec} was refused"),
        UpdateAvailable { current, latest } => {
            format!("gea {latest} is available, and this is {current}")
        }
        Upgrade(problem) => upgrade_headline(problem),
        Io(e) => format!("a local file operation failed: {e}"),
        TargetsFailed { phase: TargetsPhase::Check, failed, total, .. } => {
            format!("{} of {total} targets failed their check; nothing was changed", failed.len())
        }
        TargetsFailed { phase: TargetsPhase::Act, failed, total, .. } => {
            format!("{} of {total} targets failed", failed.len())
        }
        PartlyDone { what, failed, .. } => format!(
            "{what}, but {} step{} after it failed",
            failed.len(),
            if failed.len() == 1 { "" } else { "s" }
        ),
        Cancelled => "cancelled".to_owned(),
        DryRunWithheld { what } => format!("dry run: withheld {what}"),
    }
}

fn upgrade_headline(problem: &UpgradeProblem) -> String {
    use UpgradeProblem::*;
    match problem {
        ReleaseList { failure: FetchFailure::RateLimited, .. } => {
            "GitHub rate-limited the request for gea's release list".to_owned()
        }
        ReleaseList { .. } => "could not read gea's release list".to_owned(),
        NoRelease { .. } => "the release list holds no release of gea".to_owned(),
        Download { .. } => "could not download the release".to_owned(),
        UnsupportedPlatform { os, arch } => {
            format!("there is no published build of gea for {arch} {os}")
        }
        PredatesSelfUpdate { tag, .. } => {
            format!("gea {tag} was released before `gea upgrade` existed")
        }
        NoSuchRelease { tag, target } => format!("there is no gea {tag} for {target}"),
        ChecksumMismatch { .. } => "the download does not match its published checksum".to_owned(),
        Unusable { .. } => "the downloaded binary failed its test run".to_owned(),
        NotWritable { dir, .. } => {
            format!("gea cannot replace itself: {} is not writable", dir.display())
        }
        CargoManaged { .. } => "this gea was installed with cargo".to_owned(),
        ContainerImage { .. } => "this gea is part of a container image".to_owned(),
        Replace { path, .. } => format!("could not replace {}", path.display()),
    }
}

/// The first few words of a command, so a headline naming it stays one readable line. The whole
/// command is in the facts block directly underneath, so nothing is lost by clipping here.
fn first_words(command: &str) -> String {
    let words: Vec<&str> = command.split_whitespace().take(3).collect();
    if command.split_whitespace().count() > 3 {
        format!("{} …", words.join(" "))
    } else {
        words.join(" ")
    }
}

/// The full three-part diagnostic.
pub fn render(err: &Error, color: Color) -> String {
    let mut advice = advise(&err.kind, &err.ctx);
    if let Some(hint) = &err.ctx.hint {
        advice.todo.push(Line::note(hint.clone()));
    }

    let mut facts: Vec<(String, String)> = Vec::new();
    if let Some(request) = request_line(&err.ctx) {
        facts.push(("request".to_owned(), request));
    }
    facts.extend(std::mem::take(&mut advice.facts));
    if let Some(source) = token_source_line(&err.ctx) {
        // Placed last, because it is context for the *credential* rather than for the failure,
        // and only shown for failures where the credential is implicated.
        if credential_relevant(&err.kind) {
            facts.push(("token from".to_owned(), source));
        }
    }

    let mut out = String::new();
    let _ = write!(out, "{} {}", color.paint("error:", bold_red()), error_headline(err));

    if !facts.is_empty() {
        out.push_str("\n\n");
        // Align values one column past the longest key, so the block scans vertically.
        let width = facts.iter().map(|(k, _)| k.len()).max().unwrap_or(0) + 1;
        for (key, value) in &facts {
            let label = if key.is_empty() { String::new() } else { format!("{key}:") };
            let _ = writeln!(out, "  {label:<width$} {value}");
        }
        // Trim the trailing newline; the "what to do" block adds its own separator.
        while out.ends_with('\n') {
            out.pop();
        }
    }

    if !advice.todo.is_empty() {
        out.push_str("\n\n");
        let _ = writeln!(out, "{}", color.paint("what to do:", bold()));
        for line in advice.lines() {
            let pad = " ".repeat(2 + line.hang);
            for (i, part) in line.lines(color).into_iter().enumerate() {
                if i == 0 {
                    let _ = writeln!(out, "  {part}");
                } else {
                    let _ = writeln!(out, "{pad}{part}");
                }
            }
        }
        while out.ends_with('\n') {
            out.pop();
        }
    }

    out
}

/// `POST /api/v1/repos/perf3ct/gea/issues`
/// The server's own words for an OAuth failure, preferring `error_description` over the bare
/// `error` code.
///
/// Gitea's OAuth handlers return both, and the description is the one written for a human —
/// "PKCE is required for public clients" says what to fix, where `invalid_request` does not.
/// Neither is ever paraphrased: `docs/porcelain-conventions.md` is explicit that a server
/// message is never swallowed, and a guess about someone else's error is worse than a quote.
fn oauth_reason(error: &str, description: &Option<String>) -> String {
    match description {
        Some(d) if !d.trim().is_empty() => d.clone(),
        _ => error.to_owned(),
    }
}

fn request_line(ctx: &RequestCtx) -> Option<String> {
    // Masked here, where it is printed: a URL named as one segment of the path carries its
    // credentials percent-encoded.
    let path = crate::http::redact::url(ctx.path.as_deref()?);
    Some(match &ctx.method {
        Some(m) => format!("{m} {path}"),
        None => path.into_owned(),
    })
}

/// The `endpoint:` line of a missing route, masked as the `request:` line is, or empty (and so
/// left out) when it is that line but for its query: repeating it makes the reader look for a
/// difference that is not there.
fn endpoint_line(ctx: &RequestCtx, method: &str, path: &str) -> String {
    let route =
        |p: &str| crate::http::redact::url(p.split('?').next().unwrap_or_default()).into_owned();
    let same = ctx.method.as_deref() == Some(method)
        && ctx.path.as_deref().is_some_and(|sent| route(sent) == route(path));
    if same { String::new() } else { format!("{method} {}", crate::http::redact::url(path)) }
}

/// Where the credential came from. This is the difference between "your token was rejected" and
/// "the token in your keyring under `gea:git.example.org` was rejected" — the second tells the
/// user which of their three credentials to go fix.
fn token_source_line(ctx: &RequestCtx) -> Option<String> {
    Some(match ctx.token_source.as_ref()? {
        TokenSource::Keyring { entry } => format!("the OS keyring, entry {entry}"),
        TokenSource::File { path } => format!("the file {}", path.display()),
        TokenSource::Env { var } => format!("the environment variable {var}"),
        TokenSource::Flag => "a command-line flag".to_owned(),
    })
}

fn credential_relevant(kind: &ErrorKind) -> bool {
    use ErrorKind::*;
    matches!(
        kind,
        TokenRejected { .. }
            | InsufficientScope { .. }
            | NotAuthenticated { .. }
            | TwoFactorRequired { .. }
            | Forbidden { .. }
            | RepoNotFound { .. }
            | OauthStateMismatch { .. }
            | OauthCallbackUnavailable { .. }
            | OauthTokenExchangeFailed { .. }
            | OauthRefreshFailed { .. }
    )
}

/// The step that reads what the failed request was for: a `GET`, whatever its method was, of
/// its path or, for an action route such as `runs/5/rerun`, of the resource it acted on (see
/// [`read_back`](super::read_back)). Where nothing in the API reads it, the step says to check
/// the resource and names no command. What "read the current state" and "check whether it went
/// through" mean: repeating a `DELETE` to find out would send it again.
///
/// With no request (a conflict gea found itself) the step views the repository the command
/// acted on, or, with none known, says to check what it acted on; with a request on the web
/// root rather than the API (a release asset download) it is about the web interface, since
/// `gea api` takes only API paths.
fn api_command(ctx: &RequestCtx) -> Step {
    if ctx.path.is_none() {
        return match ctx.repo.as_deref().and_then(|r| r.parse::<RepoSlug>().ok()) {
            Some(slug) => Step::Gea(here_command(ctx, None, "repo view", Some(&slug))),
            None => Step::Prose("check what the command acted on".to_owned()),
        };
    }
    let Some(rel) = api_rel(ctx) else {
        return Step::Prose("check the resource in the web interface".to_owned());
    };
    match read_back(ctx.method.as_deref(), rel) {
        ReadBack::Path(rel) => Step::Api(api_words(ctx, &rel, None)),
        ReadBack::Unreadable => Step::Prose("check the resource the request acted on".to_owned()),
    }
}

/// `gea api <path>` for the failed request's path, on the instance it ran against; `None` when
/// the error names no request, or a request `gea api` cannot send (one on the web root), and
/// then a remedy has no command step for it rather than one about something else.
fn api_request(ctx: &RequestCtx) -> Option<Step> {
    Some(Step::Api(api_words(ctx, api_rel(ctx)?, None)))
}

/// The failed request's path relative to `/api/v1/`, as `gea api` takes it; `None` for no
/// request, or one sent to the web root ([`Route::Web`](crate::error::Route::Web)), which
/// `gea api` would send to a different place — whatever its path says, since a repository `v1`
/// owned by `api` has `/api/v1/` in every web path.
///
/// Only the path is searched for the prefix, which a subpath install puts after its subpath: a
/// query or fragment may name an API path of its own (`/x?redirect_to=/api/v1/y`). What
/// follows the prefix, query and fragment included, is the result.
fn api_rel(ctx: &RequestCtx) -> Option<&str> {
    if ctx.route == crate::error::Route::Web {
        return None;
    }
    let path = ctx.path.as_deref()?;
    let end = path.find(['?', '#']).unwrap_or(path.len());
    let at = path[..end].find("/api/v1/")?;
    Some(path[at + "/api/v1/".len()..].trim_start_matches('/'))
}

/// `gea api [-X method] <rel>` on the instance the request ran against.
fn api_words(ctx: &RequestCtx, rel: &str, method: Option<&str>) -> Command {
    let rel = crate::dry_run::shell_word(rel);
    let words = match method {
        Some("GET") | None => format!("api {rel}"),
        Some(m) => format!("api -X {m} {rel}"),
    };
    here_command(ctx, None, &words, None)
}

/// What a [`Phase`] of a timed-out request was doing, said as a fact.
fn phase_label(phase: Phase) -> &'static str {
    match phase {
        Phase::Connect => "opening the connection",
        Phase::Send => "sending the request",
        Phase::Headers => "waiting for a response",
        Phase::Body => "reading the response body",
    }
}

/// A best-effort web URL for this instance, for "do it in the UI" advice.
fn web_base(ctx: &RequestCtx) -> String {
    match ctx.host.as_deref() {
        Some(h) => format!("https://{h}"),
        None => "https://your-instance".to_owned(),
    }
}

fn settings_hint(ctx: &RequestCtx) -> String {
    format!("{}/user/settings/applications", web_base(ctx))
}

/// A `gea` command for a hint or a remedy to name: `gea <words>`, then `--host <host>` when the
/// instance is known and `-R owner/name` when a repository is, each quoted where a shell would
/// split it. `words` are pasted as given, so the caller quotes any it builds from data.
///
/// The host is the instance as `hosts.toml` saves it, which selects it exactly, in `--host` —
/// never folded into `-R host/owner/name`, which `-R` reads otherwise for a subpath install
/// (`h.example/gitea/o/r` is the repository `o/r` on `h.example`). A bare `-R owner/name`, or no
/// `--host` at all, reaches whichever host the place the command is pasted in does, so every
/// caller that knows the instance passes it.
///
/// The one rendering of such a command, for every remedy in this module and every hint `gea`
/// prints, so none can name a command without its host. A command that names data the user
/// gave (a branch, a milestone, a package) passes it to [`command_with`] instead.
pub fn command(words: &str, host: Option<&str>, repo: Option<&RepoSlug>) -> String {
    command_with(words, &[], host, repo).to_string()
}

/// A `gea` command a hint or a remedy prints, kept in parts until it is printed so that adding
/// to it cannot change what its parts mean.
///
/// It holds the words a caller writes (the verb and any flags, pasted as given), the instance as
/// `--host`, the repository as `-R`, flags added afterwards, and the operands: data the user
/// named, which are shell-quoted when printed. Printed, it reads
/// `gea <words> [operands] [--host h] [-R o/r] [flags]`, or, when an operand starts with `-`
/// and would be read as a flag, `gea <words> [--host h] [-R o/r] [flags] -- <operands>`. So a
/// flag added with [`Command::flag`] or a host with [`Command::with_host`] always lands before
/// the `--`, never among the operands, and an operand containing ` -- ` stays one quoted word.
///
/// [`command_with`] and [`ci_command`] build one; [`command`] prints one with no operands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    /// The verb and any flags the caller wrote, pasted as given.
    words: String,
    /// `--host <host>`'s value, already spelled ([`host_word`]) and quoted.
    host: Option<String>,
    /// `-R`'s value, quoted.
    repo: Option<String>,
    /// Flags added after the command was built, pasted as given.
    flags: Vec<String>,
    /// Operands, in order: data, quoted when printed, and placeholders, printed as written.
    operands: Vec<Operand>,
}

/// One operand of a [`Command`].
#[derive(Debug, Clone, PartialEq, Eq)]
enum Operand {
    /// Data the user or the server named, unquoted; quoted when printed.
    Data(String),
    /// A placeholder the user fills in (`<TITLE>`), printed as written.
    Placeholder(String),
}

impl Command {
    /// `gea <words>`: the verb and any flags, pasted as given, so the caller quotes any word it
    /// builds from data. Data the user named goes in [`Command::operand`] instead.
    pub fn new(words: &str) -> Self {
        Self {
            words: words.to_owned(),
            host: None,
            repo: None,
            flags: Vec::new(),
            operands: Vec::new(),
        }
    }

    /// One more operand: data the user named, quoted where a shell would split it, and put
    /// behind `--` when any operand starts with `-`.
    #[must_use]
    pub fn operand(mut self, operand: &str) -> Self {
        self.operands.push(Operand::Data(operand.to_owned()));
        self
    }

    /// One more operand that is a placeholder for the user to fill in (`<TITLE>`): printed as
    /// written, unquoted like a placeholder in a flag, and in its place among the operands, so
    /// behind `--` with them when one of them looks like a flag.
    #[must_use]
    pub fn placeholder(mut self, placeholder: &str) -> Self {
        self.operands.push(Operand::Placeholder(placeholder.to_owned()));
        self
    }

    /// One more flag, pasted as given (`--all`, `--appear-timeout 300`), after `--host` and `-R`
    /// and before any `--` that ends the flags. A flag carrying a value someone else named goes
    /// through [`Command::flag_value`], which quotes it.
    #[must_use]
    pub fn flag(mut self, words: &str) -> Self {
        self.flags.push(words.to_owned());
        self
    }

    /// A flag and its value: `name value`, the value quoted where a shell would split it, or
    /// `name=value` when the value starts with `-`, which pasted as a word of its own would be
    /// read as another flag (`--head -x`). For a value the user or the server named; a value
    /// written into the hint itself can go through [`Command::flag`]. Like it, the flag lands
    /// after `--host` and `-R` and before any `--` that ends the flags.
    #[must_use]
    pub fn flag_value(self, name: &str, value: &str) -> Self {
        let quoted = crate::dry_run::shell_word(value);
        let words = if value.starts_with('-') {
            format!("{name}={quoted}")
        } else {
            format!("{name} {quoted}")
        };
        self.flag(&words)
    }

    /// [`Command::flag`] for each of `words`, in order.
    #[must_use]
    pub fn flags<'a>(self, words: impl IntoIterator<Item = &'a str>) -> Self {
        words.into_iter().fold(self, Command::flag)
    }

    /// `--host <host>`, as saved, spelled by its address where [`spell_host_as`] says so and
    /// quoted; it replaces any `--host` already set. An empty `host` names none and changes
    /// nothing.
    #[must_use]
    pub fn with_host(mut self, host: &str) -> Self {
        if !host.is_empty() {
            self.host = Some(host_word(host));
        }
        self
    }

    /// `-R owner/name`; it replaces any `-R` already set.
    #[must_use]
    pub fn with_repo(mut self, repo: &RepoSlug) -> Self {
        self.repo = Some(crate::dry_run::shell_word(&repo.to_string()));
        self
    }

    /// Whether the command names its instance with `--host`.
    pub fn has_host(&self) -> bool {
        self.host.is_some()
    }
}

/// Every part of a printed command is defanged as it is written, every unprintable character (a
/// control, a line separator, a bidi control) escaped: shell quoting keeps an operand one word, but
/// does nothing for the terminal the advice is read on, and a ref name may hold any of them. Such a
/// command no longer pastes as the original value, which it could not have anyway.
impl std::fmt::Display for Command {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut raw = String::new();
        self.write_raw(&mut raw)?;
        f.write_str(&defanged(&raw))
    }
}

impl Command {
    /// The command as quoted for a shell, before [`defanged`].
    fn write_raw(&self, f: &mut String) -> std::fmt::Result {
        let operands = |f: &mut String| {
            self.operands.iter().try_for_each(|o| match o {
                Operand::Data(d) => write!(f, " {}", crate::dry_run::shell_word(d)),
                Operand::Placeholder(p) => write!(f, " {p}"),
            })
        };
        let flag_like =
            self.operands.iter().any(|o| matches!(o, Operand::Data(d) if d.starts_with('-')));
        write!(f, "gea {}", self.words)?;
        if !flag_like {
            operands(f)?;
        }
        if let Some(h) = &self.host {
            write!(f, " --host {h}")?;
        }
        if let Some(r) = &self.repo {
            write!(f, " -R {r}")?;
        }
        self.flags.iter().try_for_each(|w| write!(f, " {w}"))?;
        if flag_like {
            f.write_str(" --")?;
            operands(f)?;
        }
        Ok(())
    }
}

impl From<Command> for String {
    fn from(cmd: Command) -> Self {
        cmd.to_string()
    }
}

/// A command an error carries for the user to run next: a `gea` command, kept in parts so the
/// rendering can name the instance in it ([`Command::with_host`]), or another program's (`git
/// …`), printed as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Carried {
    /// A `gea` command.
    Gea(Command),
    /// Another program's command, as the user would type it.
    Other(String),
}

impl From<Command> for Carried {
    fn from(cmd: Command) -> Self {
        Carried::Gea(cmd)
    }
}

impl std::fmt::Display for Carried {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Carried::Gea(cmd) => cmd.fmt(f),
            Carried::Other(cmd) => f.write_str(cmd),
        }
    }
}

thread_local! {
    /// Saved host names a printed `--host` spells as an address instead; see [`spell_host_as`].
    static ADDRESSES: std::cell::RefCell<Vec<(String, String)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Spell the host saved as `name` as `address` in every `--host` this thread prints from now on.
///
/// For a host whose name alone a later run would read with another scheme
/// ([`HostEntry::host_flag`](crate::config::HostEntry::host_flag)): `--host h:3000` for a
/// plain-http host reconnects over https, `--host http://h:3000` does not. Called by whatever
/// chooses the hosts a command runs against (`gea`'s runtime), so every hint, in this module or
/// the command's own, names the host the same way without each carrying its scheme. A command
/// runs on one thread, so this is as wide as the run and no wider.
pub fn spell_host_as(name: &str, address: &str) {
    ADDRESSES.with(|a| {
        let mut a = a.borrow_mut();
        a.retain(|(n, _)| n != name);
        a.push((name.to_owned(), address.to_owned()));
    });
}

/// How a printed `--host` names the host saved as `name`: its address when [`spell_host_as`] gave
/// one, otherwise the name.
fn host_word(name: &str) -> String {
    let spelled =
        ADDRESSES.with(|a| a.borrow().iter().find(|(n, _)| n == name).map(|(_, a)| a.clone()));
    crate::dry_run::shell_word(spelled.as_deref().unwrap_or(name))
}

/// [`command`] for a command with operands: data the user named, which this quotes. `words` are
/// the verb and any flags, as the caller writes them.
///
/// An operand that starts with `-` (a milestone `-rc1`) would be read as a flag when the command
/// is pasted, so then `--host` and `-R` come first and `--` ends the flags before the operands:
/// `gea milestone view --host h -R o/r -- -rc1`. Otherwise the operands keep their place after
/// `words`. A flag to add goes through [`Command::flag`], which keeps it before that `--`.
pub fn command_with(
    words: &str,
    operands: &[&str],
    host: Option<&str>,
    repo: Option<&RepoSlug>,
) -> Command {
    let cmd = operands.iter().fold(Command::new(words), |c, o| c.operand(o));
    let cmd = match host {
        Some(h) => cmd.with_host(h),
        None => cmd,
    };
    match repo {
        Some(r) => cmd.with_repo(r),
        None => cmd,
    }
}

/// `gea ci <verb> [target]` through [`command`]: the target when there was one (none means "the
/// branch you are on", which must stay implicit), then `--host` and `-R` as given.
///
/// Whether the command needs `-R` is the caller's decision, which knows whether the user gave
/// one and whether the target already names the repository (a pull request URL does). `gea ci`
/// builds its own `next:` hint with this too, so the two never disagree.
///
/// What is printed is meant to be pasted, so it is pasteable: a target written as a URL loses
/// its userinfo and any sensitive query parameter rather than showing them masked (a command
/// with `<redacted>` in it does not run), and every word is quoted where a shell would split it.
pub fn ci_command(
    verb: &str,
    target: Option<&str>,
    host: Option<&str>,
    repo: Option<&RepoSlug>,
) -> Command {
    // A URL quoted in the punctuation it was pasted with (`<https://…>`) is printed as the URL
    // inside, without its userinfo; text holding one further in, masked.
    let target = target.map(str::trim).filter(|t| !t.is_empty()).map(|t| {
        let inside = crate::types::unwrapped(t);
        if crate::types::written_as_url(inside) {
            crate::http::redact::without_sensitive_params(inside)
        } else if crate::types::written_as_address(t) {
            crate::types::masked_text(t)
        } else {
            t.to_owned()
        }
    });
    let operands: Vec<&str> = target.iter().map(String::as_str).collect();
    command_with(&format!("ci {verb}"), &operands, host, repo)
}

/// The command that shows `subject`'s checks again, with its operand quoted.
fn recheck(subject: &CheckSubject, host: Option<&str>, repo: Option<&RepoSlug>) -> Command {
    let (words, operand) = subject.recheck();
    command_with(words, &[operand], host, repo)
}

/// [`command`] on the instance the command ran against ([`RequestCtx::instance`]), or on
/// `fallback` — the host the error itself names — until that is known.
fn here(ctx: &RequestCtx, fallback: Option<&str>, words: &str, repo: Option<&RepoSlug>) -> String {
    here_command(ctx, fallback, words, repo).to_string()
}

/// [`here`] kept in parts, for a remedy that adds a flag to it.
fn here_command(
    ctx: &RequestCtx,
    fallback: Option<&str>,
    words: &str,
    repo: Option<&RepoSlug>,
) -> Command {
    command_with(words, &[], ctx.instance.as_deref().or(fallback), repo)
}

/// A `gea` command a variant carries ([`ErrorKind::StillPending`]'s resume,
/// [`ErrorKind::TargetsFailed`]'s retry), on the instance the command ran against: one that names
/// no host gets `--host <instance>`, as every command [`command`] builds does, through
/// [`Command::with_host`], which spells the host as [`command`] does ([`spell_host_as`]) and keeps
/// it before any `--` that ends the flags. One that names a host keeps it.
fn reaching(ctx: &RequestCtx, cmd: &Command) -> Command {
    match ctx.instance.as_deref() {
        Some(h) if !cmd.has_host() => cmd.clone().with_host(h),
        Some(_) | None => cmd.clone(),
    }
}

/// [`reaching`] for a command that may be another program's ([`ErrorKind::PartlyDone`]'s
/// retries): a `gea` one names the instance, anything else (`git …`) is left as it is.
fn reaching_carried(ctx: &RequestCtx, cmd: &Carried) -> Step {
    match cmd {
        Carried::Gea(cmd) => Step::Gea(reaching(ctx, cmd)),
        Carried::Other(cmd) => Step::Cmd(cmd.clone()),
    }
}

/// The `failed:` fact of [`ErrorKind::TargetsFailed`] and [`ErrorKind::PartlyDone`]: each target
/// or step, `name: reason`, with the request and the hint of the error that stopped it beneath,
/// as that error alone would have shown them.
fn failures(mut a: Advice, failed: &[(String, StepFailure)]) -> Advice {
    for (i, (name, why)) in failed.iter().enumerate() {
        let line = format!("{name}: {}", why.reason);
        a = if i == 0 { a.fact("failed", line) } else { a.cont(line) };
        if let Some(request) = &why.request {
            a = a.cont(format!("  request: {request}"));
        }
        if let Some(hint) = &why.hint {
            a = a.cont(format!("  note: {hint}"));
        }
    }
    a
}

/// The host and repository a variant that carries its own `-R` decision names: its repository's
/// host, as saved, or the instance the command ran against.
fn addressed<'a>(
    repo: Option<&'a RepoRef>,
    ctx: &'a RequestCtx,
) -> (Option<&'a str>, Option<&'a RepoSlug>) {
    (repo.and_then(|r| r.host.as_deref()).or(ctx.instance.as_deref()), repo.map(|r| &r.slug))
}

/// One `failed:` fact for [`ErrorKind::CiFailed`]: `ci.yml (run 6442): failure — jobs: a, b — url`.
/// A run that finished with no conclusion at all says so, rather than ending in a bare `: `.
fn failed_run_line(run: &FailedRun) -> String {
    let conclusion = match run.conclusion.trim() {
        "" => "no conclusion",
        c => c,
    };
    let mut line = format!("{} (run {}): {conclusion}", run.workflow, run.id);
    if !run.failed_jobs.is_empty() {
        line.push_str(&format!(" — jobs: {}", run.failed_jobs.join(", ")));
    }
    if let Some(u) = &run.url {
        line.push_str(&format!(" — {u}"));
    }
    line
}

/// A wait's length as the duration grammar writes it, so it can be passed back as a
/// `--timeout`: `45s`, `10m`, `1h30m`, `2h0m5s` reads `2h5s`. Whole seconds; zero is `0s`.
fn span(d: std::time::Duration) -> String {
    let secs = d.as_secs();
    let parts = [(secs / 3600, "h"), (secs / 60 % 60, "m"), (secs % 60, "s")];
    let text: String =
        parts.iter().filter(|(n, _)| *n > 0).map(|(n, unit)| format!("{n}{unit}")).collect();
    if text.is_empty() { "0s".to_owned() } else { text }
}

fn quoted(server_message: &str) -> String {
    if server_message.trim().is_empty() {
        "(the server sent no message)".to_owned()
    } else {
        server_message.trim().to_owned()
    }
}

fn join_scopes(v: &[String]) -> String {
    v.join(", ")
}

/// The scope list, or an honest placeholder.
///
/// `classify` fills this from the server's own message, then from `OpMeta::scope`, then from
/// inference, so in practice it is always populated — but a caller that constructs
/// `InsufficientScope` by hand may not, and "create a NEW token that includes  at" is worse than
/// saying we do not know.
fn scopes_or_unknown(v: &[String]) -> String {
    if v.is_empty() {
        "the scope for this route (gea could not determine it)".to_owned()
    } else {
        join_scopes(v)
    }
}

fn attempts(mut a: Advice, tried: &[Attempt]) -> Advice {
    for (i, attempt) in tried.iter().enumerate() {
        let text = format!("{} — {}", attempt.what, attempt.outcome);
        a = if i == 0 { a.fact("tried", text) } else { a.cont(text) };
    }
    a
}

/// What a set of checks was about, as the first fact: `pull request: 42`, or `commit: main`
/// with the resolved full SHA unless the revision is that SHA (in any case), so the reader
/// always sees which commit the checks are on.
fn subject_fact(a: Advice, subject: &CheckSubject) -> Advice {
    match subject {
        CheckSubject::PullRequest { index } => a.fact("pull request", index),
        CheckSubject::Commit { rev, sha } if rev.eq_ignore_ascii_case(sha.as_str()) => {
            a.fact("commit", rev)
        }
        CheckSubject::Commit { rev, sha } => a.fact("commit", format!("{rev} ({sha})")),
    }
}

fn fields_facts(mut a: Advice, fields: &[FieldError]) -> Advice {
    for f in fields {
        a = match &f.field {
            Some(name) => a.fact(name, &f.message),
            None => a.fact("problem", &f.message),
        };
    }
    a
}

/// A porcelain command that lists things of this kind, for a `ResourceNotFound` remedy: in
/// `slug`, or in `org` for a thing an organization holds.
fn list_command(
    kind: Resource,
    slug: Option<&RepoSlug>,
    org: Option<&str>,
    ctx: &RequestCtx,
) -> String {
    let words = match kind {
        Resource::PullRequest => "pr list --state all",
        Resource::Issue => "issue list --state all",
        Resource::Release => "release list",
        Resource::Label => "label list",
        Resource::Milestone => "milestone list",
        Resource::WorkflowRun => "run list",
        Resource::Branch => "branch list",
        Resource::BranchProtection => "branch protection list",
        Resource::Commit => "commit list",
        Resource::Tag => "tag list",
        Resource::TagProtection => "tag protection list",
        // A ref is a branch or a tag, and the two are listed apart.
        Resource::Ref => {
            return format!(
                "{}; {}",
                here(ctx, None, "branch list", slug),
                here(ctx, None, "tag list", slug)
            );
        }
        // `team list` lists one organization's teams, so without one it is the organizations.
        Resource::Team => {
            return match org {
                Some(org) => {
                    command_with("team list", &[org], ctx.instance.as_deref(), None).to_string()
                }
                None => here(ctx, None, "org list", None),
            };
        }
        Resource::User => return here(ctx, None, "api users/search --jq '.data[].login'", None),
        Resource::Org => return here(ctx, None, "org list", None),
        // No porcelain lists these on its own, so point at what does exist.
        Resource::Asset
        | Resource::Attachment
        | Resource::Collaborator
        | Resource::Comment
        | Resource::File
        | Resource::GpgKey
        | Resource::Job
        | Resource::Key
        | Resource::Member
        | Resource::Package
        | Resource::PushMirror
        | Resource::Review
        | Resource::ReviewComment
        | Resource::Runner
        | Resource::Secret
        | Resource::Token
        | Resource::Topic
        | Resource::TrackedTime
        | Resource::Variable
        | Resource::Webhook
        | Resource::WikiPage
        | Resource::Workflow
        | Resource::Other(_) => {
            return match slug {
                Some(s) => here(ctx, None, &format!("api repos/{s}"), None),
                None => "gea auth status".to_owned(),
            };
        }
    };
    here(ctx, None, words, slug)
}

/// The per-variant facts and remedy. Exhaustive over [`ErrorKind`] on purpose — see the test.
fn advise(kind: &ErrorKind, ctx: &RequestCtx) -> Advice {
    use ErrorKind::*;
    let a = Advice::new();
    match kind {
        // ------------------------------------------------------------------- transport
        Dns { host } => a
            .fact("host", host)
            .todo(Line::text("check the hostname and your DNS connection."))
            .todo(Line::text("1. check the hostname and port"))
            .todo(Line::step(2, "gea auth status").and_text("  (configured hosts)"))
            .todo(
                Line::text(
                    "3. if the instance is only reachable on a private network, connect to it \
                     first",
                )
                .hang(3),
            ),

        Connect { host, port, cause, scheme } => {
            let a = a
                .fact("host", host)
                .fact("port", if *port == 0 { String::new() } else { port.to_string() })
                .fact("cause", cause);
            let with_port =
                if *port == 0 { host.clone() } else { format!("{host}:{port}") };
            a.todo(Line::text(
                "the hostname resolved, but the connection failed.",
            ))
            // Both commands repeat the scheme the request used rather than asserting
            // https. Asserting it was wrong twice over for a plain-HTTP instance: the curl
            // went to a URL the server does not serve, and the login suggestion dropped the
            // scheme entirely — and a bare host makes `scheme_for` guess https for anything
            // non-loopback, so taking the advice moved the reader from this failure into the
            // plaintext one.
            // Step 1 curls the address gea actually used, port and all, rather than a
            // guessed default. It answers the question the reader has — "is it really
            // refused, or is this gea?" — with an independent tool, and a definitive
            // answer about the right address beats a hint about a different one.
            .todo(Line::text("1. test the same address with curl:").hang(3))
            .todo(Line::text("   ").and_cmd(format!(
                "curl -sS -o /dev/null -w '%{{http_code}}\\n' {}",
                crate::dry_run::shell_word(&format!("{scheme}://{with_port}/api/v1/version"))
            )))
            .todo(
                Line::text("2. if the port is wrong, log in with the correct port (example: 3000):")
                    .hang(3),
            )
            .todo(
                Line::text("   ")
                    .and_blank(command("auth login", Some(&format!("{scheme}://{host}:3000")), None)),
            )
            .todo(Line::note("check whether a firewall or VPN is blocking the connection."))
        }

        RedirectTargetUnreachable { url, failure } => {
            let a = a.fact("redirected to", url);
            let a = match &**failure {
                Connect { cause, .. } | Proxy { cause, .. } => a.fact("cause", cause),
                Timeout { phase, .. } => a.fact("phase", phase_label(*phase)),
                _ => a,
            };
            a.todo(Line::text(
                "the instance sent this request on to another host (its storage, or a CDN), \
                 which could not be reached from this machine. gea goes there without the \
                 instance's login or settings, so logging in again does not help.",
            ))
            .todo(Line::text("1. check this machine's network, DNS and proxy for that host").hang(3))
            .todo(Line::text("2. see whether it answers at all: ").and_cmd(format!(
                "curl -sS -o /dev/null -D - {}",
                crate::dry_run::shell_word(url)
            )))
            .todo(Line::note(
                "if it never answers from anywhere, the instance's administrator can say where \
                 it serves this content from.",
            ))
        }
        TlsElsewhere { host, cause, problem } => {
            let a = a.fact("host", host).fact("cause", cause).todo(Line::text(
                "gea reaches a host the instance redirects to with the system's CAs alone and no \
                 client certificate: the instance's ca_file and client_cert stay with the instance.",
            ));
            let a = match problem {
                TlsProblem::UntrustedIssuer => a.todo(Line::text(
                    "add the CA that signed its certificate to the system trust store, then retry",
                )),
                TlsProblem::ClientCertificate | TlsProblem::ClientCertificateRequired => a.todo(
                    Line::text(
                        "it asks for a client certificate; ask the instance's administrator to \
                         serve this content without one",
                    ),
                ),
                TlsProblem::Certificate | TlsProblem::Plaintext | TlsProblem::Handshake => a,
            };
            a.todo(Line::text("inspect what it serves: ").and_cmd(s_client_command(host)))
        }
        Tls { host, cause, problem } => {
            let a = a.fact("host", host).fact("cause", cause);
            match problem {
                TlsProblem::UntrustedIssuer => a
                    .todo(Line::text(
                        "this machine does not trust the server's certificate authority (CA).",
                    ))
                    .todo(Line::text(
                        "1. add the CA certificate to the system trust store, then retry",
                    ))
                    .todo(
                        Line::text("2. or trust it for this instance only: ")
                            .and_blank(here(ctx, Some(host), "config set ca_file /path/to/ca.pem", None))
                            .hang(3),
                    )
                    .todo(Line::note(
                        "use a trusted CA certificate. Disabling verification leaves the connection unverified.",
                    )),
                TlsProblem::Certificate => a
                    .todo(Line::text(
                        "check for an expired certificate or a hostname mismatch.",
                    ))
                    .todo(Line::text("1. inspect the server certificate:").hang(3))
                    .todo(Line::text("   ").and_cmd(s_client_command(host)))
                    .todo(
                        Line::text(
                            "2. ask the server administrator to renew or correct the certificate",
                        )
                        .hang(3),
                    ),
                TlsProblem::ClientCertificate => a
                    .todo(Line::text(
                        "the server asks for a client certificate (mutual TLS), and gea does not present one.",
                    ))
                    .todo(
                        Line::text("1. see which CAs the server accepts client certificates from:")
                            .hang(3),
                    )
                    .todo(Line::text("   ").and_cmd(client_ca_command(host)))
                    .todo(
                        Line::text(
                            "2. ask the server administrator to let gea in without a client certificate, or reach the instance through a proxy that presents one",
                        )
                        .hang(3),
                    ),
                // The port answered — it just answered in HTTP. Telling the reader to check the
                // port here would send them to change the one thing that is already correct.
                TlsProblem::Plaintext => a
                    .todo(Line::text("the server replied with HTTP, but gea used HTTPS."))
                    .todo(Line::text("1. use an explicit HTTP address:").hang(3))
                    .todo(Line::text("   ").and_cmd(command("auth login", Some(&format!("http://{host}")), None)))
                    .todo(Line::text("2. check the server response:").hang(3))
                    .todo(Line::text("   ").and_cmd(format!(
                        "curl -sS -o /dev/null -w '%{{http_code}}\\n' {}",
                        crate::dry_run::shell_word(&format!("http://{host}/api/v1/version"))
                    )))
                    .todo(Line::note(
                        "non-loopback hosts default to HTTPS. Use http:// only if the server requires it.",
                    )),
                TlsProblem::ClientCertificateRequired => a
                    .todo(Line::text("the server asks for a client certificate, and none is set."))
                    .todo(
                        Line::step(1, here(ctx, Some(host), "config set client_cert /path/to/cert.pem", None))
                            .hang(3),
                    )
                    .todo(Line::note(
                        "the key may sit in the same file; else also set client_key to an unencrypted PEM key.",
                    )),
                TlsProblem::Handshake => a
                    .todo(Line::text(
                        "gea and the server could not agree on a TLS handshake (protocol version or cipher).",
                    ))
                    .todo(Line::text("1. see what the server offers:").hang(3))
                    .todo(Line::text("   ").and_cmd(s_client_command(host)))
                    .todo(
                        Line::text(
                            "2. ask the server administrator to enable TLS 1.2 or 1.3",
                        )
                        .hang(3),
                    ),
            }
        }

        Timeout { host, after, phase } => a
            .fact("host", host)
            .fact("phase", phase_label(*phase))
            .fact("waited", if after.is_zero() { String::new() } else { format!("{:.1?}", after) })
            .todo(Line::text("the request timed out during the phase shown above."))
            .todo(Line::step(1, here(ctx, Some(host), "api version", None)).and_text("  (check server availability)"))
            .todo(
                Line::text(
                    "2. check the server status before retrying a long-running operation",
                )
                .hang(3),
            )
            // What is known about the request decides whether a retry can repeat a write, so each
            // phase says exactly that and nothing more.
            .todo(Line::note(match phase {
                Phase::Connect => "the connection never opened, so nothing was sent. Retrying is safe.",
                Phase::Send => "part of the request was sent. Check the result before retrying a write.",
                Phase::Headers => "the request was sent, so a write may have completed. Read-only requests are safe to retry.",
                Phase::Body => "the response had started. Check the result before retrying a write.",
            })),

        Proxy { proxy, cause } => a
            .fact("proxy", proxy)
            .fact("cause", cause)
            .todo(Line::text("check the proxy settings and access requirements."))
            .todo(Line::step(1, "env | grep -i proxy").and_text("  (proxy settings)"))
            .todo({
                let lead = Line::text("2. exclude this host from the proxy: ");
                let lead = match ctx.host.as_deref() {
                    Some(host) => lead.and_cmd(format!(
                        "NO_PROXY={} gea auth status",
                        crate::dry_run::shell_word(host)
                    )),
                    // No host known: an example, to fill in.
                    None => lead.and_blank("NO_PROXY=git.example.org gea auth status"),
                };
                lead.hang(3)
            }),

        // -------------------------------------------------------------- config and auth
        NoHostConfigured => a
            .todo(Line::text("log in to your Gitea server:"))
            .todo(Line::step(1, blank("gea auth login --host git.example.org")))
            .todo(Line::note(
                "use the server address without /api/v1.",
            )),

        UnknownHost { given, login_as, known } => a
            .fact("asked for", given)
            .fact("configured", if known.is_empty() { "(none)".to_owned() } else { known.join(", ") })
            .todo(
                Line::step(1, format!("gea auth login --host {}", crate::dry_run::shell_word(login_as)))
                    .and_text("  (add it)"),
            )
            .todo(Line::step(2, "gea auth status").and_text("  (list configured hosts)"))
            .todo(Line::note(
                "git.example.org and www.git.example.org are separate hosts.",
            )),

        UnknownLogin { host, login, known } => {
            let a = a.fact("logins", if known.is_empty() { "none".to_owned() } else { known.join(", ") });
            a.todo(Line::step(1, here(ctx, Some(host), "auth login", None)).and_text(format!("  (and log in as {login})")))
                .todo(Line::note("or pick one of the logins above with --login"))
        }

        NotAuthenticated { host } => a
            .fact("host", host)
            .todo(Line::text("this endpoint requires authentication."))
            .todo(
                Line::text("1. create a token at ")
                    .and_url(settings_hint(ctx))
                    .hang(3),
            )
            .todo(Line::step(2, command("auth login", Some(host.as_str()), None)))
            .todo(Line::note(
                "in CI, set GEA_TOKEN or GITEA_TOKEN instead of logging in.",
            )),

        // ------------------------------------------------------------------ web session
        //
        // Deliberately not folded into NotAuthenticated. That error's whole remedy is a token,
        // and a token cannot reach these routes at all — Gitea answers one with the same 303
        // to /user/login that it gives an anonymous request. Sending someone to create a token
        // would be sending them to do work that cannot possibly help.
        WebSessionMissing { host } => a
            .fact("host", host)
            .todo(Line::text(
                "this is a web-only route, which needs a signed-in session rather than a token.",
            ))
            .todo(Line::step(1, command("auth login --with-password", Some(host.as_str()), None)))
            .todo(Line::note(
                "in CI, set GEA_WEB_SESSION to a session document instead of logging in.",
            )),

        WebSessionExpired { host } => a
            .fact("host", host)
            .todo(Line::text(
                "the sign-in that renews it has lapsed, been revoked, or followed a password \
                 change.",
            ))
            .todo(Line::step(1, command("auth login --with-password", Some(host.as_str()), None)))
            .todo(Line::note(
                "web sessions are renewed automatically; this means the remember token itself \
                 is gone.",
            )),

        WebLoginFailed { host, reason } => {
            let a = a.fact("host", host);
            // The server's own words when it gave any, because Gitea distinguishes a wrong
            // password from a disabled account from a login source that forbids passwords, and
            // re-deriving that here would be guessing at which one happened.
            let a = match reason {
                Some(r) => a.fact("server said", r),
                None => a,
            };
            a.todo(Line::text("check the username and password, then try again."))
                .todo(Line::step(1, command("auth login --with-password", Some(host.as_str()), None)))
                .todo(Line::note(
                    "a token is not a password here; this route wants the one you type into the \
                     web UI.",
                ))
        }

        WebAuthnRequired { host } => a
            .fact("host", host)
            .todo(Line::text(
                "WebAuthn cannot be completed without a browser, so this account cannot sign in \
                 from the command line. Enrol TOTP alongside it, then:",
            ))
            .todo(Line::step(1, blank(command("auth login --with-password --otp 123456", Some(host.as_str()), None))))
            .todo(Line::note(
                "or use a dedicated account for automation, with TOTP or no second factor.",
            ))
            .todo(Line::note(format!("both are configured at {host}/user/settings/security"))),

        // The same 401, from the same place, with two different remedies. Which one depends on
        // what was actually presented, which is why `RequestCtx` carries the credential kind.
        // Sending someone whose OAuth session lapsed to the token settings page is sending them
        // to the wrong screen, and they will do what it says before discovering that.
        TokenRejected { host, login, settings_url } => {
            let a = a.fact("host", host).fact("login", login.as_deref().unwrap_or_default());
            match ctx.credential_kind {
                Some(CredentialKind::Oauth2) => a
                    .todo(Line::text(
                        "your OAuth session has expired or been revoked.",
                    ))
                    .todo(Line::step(1, command("auth login --web", Some(host.as_str()), None)))
                    .todo(Line::step(2, command("auth login", Some(host.as_str()), None)))
                    .todo(Line::note(
                        "OAuth sessions lapse after about 30 days; a token made in the web UI does not.",
                    )),
                Some(CredentialKind::SshSignature) => a
                    .todo(Line::text(
                        "the server did not accept the request's SSH signature: the key is not on \
                         this account, or this machine's clock is more than a few seconds off.",
                    ))
                    // Which key is a guess: a template, for the reader's own key file.
                    .todo(Line::step(1, blank(command("user key add ~/.ssh/id_ed25519.pub", Some(host), None))).and_text("  (with a working login)"))
                    .todo(Line::step(2, command("auth status", Some(host), None))),
                Some(CredentialKind::Pat) | None => a
                    .todo(Line::text(
                        "the token may be expired, revoked, or from another server.",
                    ))
                    .todo(
                        Line::text("1. create a new token at ")
                            .and_url(settings_url.clone())
                            .hang(3),
                    )
                    .todo(Line::step(2, command("auth login", Some(host.as_str()), None)))
                    .todo(Line::note(
                        "replacing a token requires creating a new one.",
                    )),
            }
        }

        OauthNotSupported { host, tried } => a
            .fact("host", host)
            .fact("tried", tried.join(", "))
            .todo(Line::text(
                "this instance answered nothing at its OAuth2 endpoints.",
            ))
            .todo(Line::step(1, command("auth login", Some(host.as_str()), None)))
            .todo(Line::step(2, here(ctx, Some(host), "api version", None)))
            .todo(Line::note(
                "an administrator can switch the built-in OAuth applications off with [oauth2] DEFAULT_APPLICATIONS.",
            )),

        OauthAuthorizationDenied { host, error, description } => a
            .fact("reason", oauth_reason(error, description))
            .fact("code", error)
            .todo(Line::text("the browser came back without authorizing gea."))
            .todo(Line::step(1, command("auth login --web", Some(host.as_str()), None)))
            .todo(Line::step(2, command("auth login", Some(host.as_str()), None)))
            .todo(Line::note(
                "access_denied usually means the Authorize button was not clicked.",
            )),

        OauthStateMismatch { host } => a
            .fact("host", host)
            .todo(Line::text(
                "the reply did not carry the value gea sent, so no code was exchanged.",
            ))
            .todo(Line::step(1, command("auth login --web", Some(host.as_str()), None)))
            .todo(Line::note(
                "this can mean two logins were running at once; run one at a time.",
            )),

        OauthCallbackUnavailable { host, port, reason } => {
            let a = match reason {
                CallbackFailure::Timeout(_) => a
                    .fact(
                        "listening on",
                        port.map_or_else(
                            || "127.0.0.1".to_owned(),
                            |p| format!("http://127.0.0.1:{p}"),
                        ),
                    )
                    .todo(Line::text("the browser never reached gea.")),
                CallbackFailure::Bind(cause) => {
                    a.fact("cause", cause).todo(Line::text(
                        "gea could not open a socket on 127.0.0.1 to receive the reply.",
                    ))
                }
            };
            a.todo(Line::step(
                1,
                command("auth login --web --no-browser", Some(host.as_str()), None),
            ))
            .todo(Line::step(2, command("auth login --with-token", Some(host.as_str()), None)))
            .todo(Line::note(
                "over SSH, forward the port with ssh -L, or use --no-browser and paste the reply back.",
            ))
        }

        OauthTokenExchangeFailed { host, error, description } => a
            .fact("reason", oauth_reason(error, description))
            .fact("code", error)
            .todo(Line::text("the authorization code was refused."))
            .todo(Line::step(1, command("auth login --web", Some(host.as_str()), None)))
            .todo(Line::step(2, command("auth login", Some(host.as_str()), None)))
            .todo(Line::note(
                "if this instance registers its own application, pass its --client-id.",
            )),

        OauthRefreshFailed { host, login, reason } => a
            .fact("login", login)
            .fact(
                "reason",
                reason.clone().unwrap_or_else(|| "the refresh token was not accepted".to_owned()),
            )
            .todo(Line::text(
                "OAuth sessions last about 30 days and cannot be renewed once they lapse.",
            ))
            .todo(Line::step(1, command("auth login --web", Some(host.as_str()), None)))
            .todo(Line::step(2, command("auth login", Some(host.as_str()), None)))
            .todo(Line::note(
                "a token created in the web UI never expires, which is what CI should use.",
            )),

        OauthEntropyUnavailable { cause } => a
            .fact("cause", cause)
            .todo(Line::text(
                "a browser login needs unguessable values, and the OS random source refused.",
            ))
            .todo(Line::step(1, "gea auth login --with-token"))
            .todo(Line::note(
                "this usually means a restricted sandbox or a seccomp filter blocking getrandom.",
            )),

        // Reproduces the worked example in the plan, because the wording is the design.
        InsufficientScope { host, needed, have, settings_url } => a
            .fact("needs", scopes_or_unknown(needed))
            .fact(
                "token has",
                match have {
                    Some(h) if !h.is_empty() => join_scopes(h),
                    // Honest beats guessing: Gitea genuinely does not report a token's scopes.
                    _ => "unknown (Gitea does not report a token's scopes)".to_owned(),
                },
            )
            .todo(Line::text(
                "create a token with the required scopes; existing token scopes cannot be changed.",
            ))
            .todo(
                Line::text(format!(
                    "1. create a token with {} at",
                    scopes_or_unknown(needed)
                ))
                .hang(3),
            )
            .todo(Line::text("   ").and_url(settings_url.clone()))
            .todo(Line::step(2, command("auth login", Some(host.as_str()), None)))
            .todo(Line::note(
                "Gitea scopes use read:<area> and write:<area>.",
            )),

        TwoFactorRequired { host } => a
            .fact("host", host)
            .todo(Line::text(
                "password authentication requires a two-factor code for this account.",
            ))
            .todo(Line::step(1, blank(here(ctx, Some(host), "--otp 123456 <command>", None))).and_text("  (the current code)"))
            .todo(Line::step(2, command("auth login", Some(host.as_str()), None)).and_text("  (store a token instead)"))
            .todo(Line::note("API tokens do not require a two-factor code.")),

        SshSigning { host, key, failure } => {
            let a = if host.is_empty() { a } else { a.fact("host", host) };
            let a = a.fact("key", key);
            let login = |extra: &str| command(&format!("auth login {extra}"), Some(host), None);
            match failure {
                SignFailure::AgentUnavailable => a
                    .todo(Line::text("start ssh-agent and add the key, then retry:"))
                    .todo(Line::step(1, "eval \"$(ssh-agent)\" && ssh-add ~/.ssh/id_ed25519")),
                SignFailure::AgentUnsupported => a
                    .todo(Line::text("sign with an ed25519 key file instead:"))
                    .todo(Line::step(1, login("--ssh-key ~/.ssh/id_ed25519"))),
                SignFailure::AgentRefused => a
                    .todo(Line::text("check that the agent still holds the key:"))
                    .todo(Line::step(1, "ssh-add -l")),
                SignFailure::AgentNoAnswer => a
                    .todo(Line::text(
                        "a key added with ssh-add -c waits for you to confirm each signature; \
                         confirm it when asked, or check the agent answers at all:",
                    ))
                    .todo(Line::step(1, "ssh-add -l")),
                SignFailure::AgentTooSlow => a
                    .todo(Line::text(
                        "a signature is good for a few seconds. A key added with ssh-add -c waits \
                         for you to confirm each one; confirm it at once, or add the key without -c:",
                    ))
                    .todo(Line::step(1, "ssh-add -l")),
                SignFailure::ClockSkew { .. } => {
                    let write = ctx.method.as_deref().is_some_and(|m| !matches!(m, "GET" | "HEAD"));
                    let a = a
                        .todo(Line::text(
                            "Gitea takes a request signed with an SSH key for about twenty \
                             seconds, and answers any other as if there were no login, so its \
                             answer was not used. Set the clock that is wrong, this machine's or \
                             the server's, then retry:",
                        ))
                        .todo(Line::step(1, "date -u").and_text("  (what this machine thinks)"))
                        .todo(
                            Line::step(2, login("--with-token"))
                                .and_text("  (a token does not depend on the clock)"),
                        );
                    if write {
                        a.todo(Line::note(
                            "the server may have carried this request out, or refused it as \
                             nobody's. Check before you repeat it.",
                        ))
                    } else {
                        a
                    }
                }
                SignFailure::AgentNoRsaSha512 => a
                    .todo(Line::text(
                        "the agent cannot sign RSA with SHA-512; upgrade it (OpenSSH 7.2 or later), or use an ed25519 key:",
                    ))
                    .todo(Line::step(1, blank(login("--ssh-agent-key SHA256:…"))).and_text("  (an ed25519 key)")),
                SignFailure::KeyNotInAgent => a
                    .todo(Line::text("add the key to the agent, or name one it holds:"))
                    .todo(Line::step(1, "ssh-add -l").and_text("  (the keys it holds)"))
                    .todo(Line::step(2, blank("ssh-add <key file>"))),
                SignFailure::AgentKeyAmbiguous(ids) => {
                    let mut a = a;
                    for (i, id) in ids.iter().enumerate() {
                        a = if i == 0 { a.fact("agent keys", id) } else { a.cont(id.clone()) };
                    }
                    a.todo(Line::text("name the key to sign with:"))
                        .todo(Line::step(1, blank(login("--ssh-agent-key SHA256:…"))))
                }
                SignFailure::EncryptedKeyNoPrompt => a
                    .todo(Line::text("let ssh-agent hold the decrypted key, and sign through it:"))
                    .todo(Line::step(1, blank("ssh-add <key file>")))
                    .todo(Line::step(2, login("--ssh-agent-key"))),
                SignFailure::UnsupportedKeyType(_) => a
                    .todo(Line::text(
                        "Gitea verifies only ed25519 and RSA signatures; use an ed25519 key, or an RSA key through ssh-agent.",
                    ))
                    .todo(Line::step(1, "ssh-keygen -t ed25519")),
                SignFailure::RsaFile => a
                    .todo(Line::text("add the key to ssh-agent and sign through it:"))
                    .todo(Line::step(1, blank("ssh-add <key file>")))
                    .todo(Line::step(2, login("--ssh-agent-key"))),
                SignFailure::Unreadable(reason) => a
                    .fact("reason", reason)
                    .todo(Line::text("check the file, or log in again with another key:"))
                    .todo(Line::step(1, blank(login("--ssh-key <key file>")))),
            }
        }

        BasicAuthRefused { host, reason } => match reason {
            BasicRefusal::WebAuthnEnrolled => a
                .fact("host", host)
                .todo(Line::text("sign in another way:"))
                .todo(Line::step(1, command("auth login --web", Some(host), None)).and_text("  (in your browser)"))
                .todo(
                    Line::step(2, command("auth login --with-token", Some(host), None))
                        .and_text("  (a token made in the web UI)"),
                ),
            BasicRefusal::TooManyOtpAttempts => a
                .fact("host", host)
                .todo(Line::text("wait a few minutes, then try again with a fresh code."))
                .todo(Line::step(1, blank("gea --otp <CODE> <command>"))),
            BasicRefusal::InvalidOtp => a
                .fact("host", host)
                .todo(Line::text("codes change every 30 seconds and each works once; use the current one."))
                .todo(Line::step(1, blank("gea --otp <CODE> <command>"))),
            BasicRefusal::WrongPassword => a
                .fact("host", host)
                .todo(Line::text(
                    "check the login (or the account's email) and the password, then try again; or sign in another way:",
                ))
                .todo(Line::step(1, command("auth login --web", Some(host), None)).and_text("  (in your browser)"))
                .todo(
                    Line::step(2, command("auth login --with-token", Some(host), None))
                        .and_text("  (a token made in the web UI)"),
                ),
        },

        KeyringUnavailable { cause } => a
            .fact(
                "cause",
                match cause {
                    KeyringCause::NoBackend => {
                        "no credential backend answered (on Linux, usually no D-Bus session)".to_owned()
                    }
                    KeyringCause::Locked => "the keyring is locked".to_owned(),
                    KeyringCause::Denied => "access was denied".to_owned(),
                    KeyringCause::Timeout => "the keyring did not answer in time".to_owned(),
                    KeyringCause::Other(m) => m.clone(),
                },
            )
            .todo(Line::text(
                "unlock or enable the keyring, or use one of these alternatives:",
            ))
            .todo(
                Line::step(1, blank("gea auth login --host git.example.org --insecure-storage"))
                    .and_text("  (a 0600 file)")
                    .hang(3),
            )
            .todo(Line::step(2, blank("GEA_TOKEN=<token> gea auth status")).and_text("  (environment only)"))
            .todo(Line::note(
                "set GEA_CREDENTIAL_STORE to env, file, or keyring to select a storage backend.",
            )),

        CredFilePermissions { path, mode } => a
            .fact("file", path.display().to_string())
            .fact("mode", format!("{mode:04o}"))
            .todo(Line::text("restrict the token file to your account:"))
            .todo(Line::step(
                1,
                format!("chmod 600 {}", crate::dry_run::shell_word(&path.to_string_lossy())),
            ))
            .todo(Line::note("gea will not read the file until its permissions are restricted.")),

        // The headline says what is wrong; the remedy is specific to it, never the generic
        // `gea --help`, which clears no warning.
        Warning { fix: WarningFix::RemoveCredentials { masked, host, path }, .. } => a
            .todo(
                Line::text(format!("remove the credentials from `{masked}` in "))
                    .and_literal(path.display().to_string()),
            )
            .todo(
                Line::text("a token belongs in ")
                    .and_cmd(command("auth login", Some(host), None)),
            ),
        Warning {
            fix: WarningFix::RemoveCredentialsOrEntry { masked, path, logout }, ..
        } => {
            let a = a.todo(
                Line::text(format!("remove the credentials from `{masked}` in "))
                    .and_literal(path.display().to_string()),
            );
            logout.iter().enumerate().fold(a, |a, (i, command)| {
                let lead = if i == 0 { "or remove the entry with " } else { "and " };
                a.todo(logout_line(lead, command))
            })
        }
        Warning { fix: WarningFix::LogOut(commands), .. } => {
            commands.iter().enumerate().fold(a, |a, (i, command)| {
                let lead = if i == 0 { "rename or remove the entry with " } else { "and " };
                a.todo(logout_line(lead, command))
            })
        }
        // Stdin is read once: importing `-` again reads nothing, so the input goes to a file.
        Warning { fix: WarningFix::ReplaceAlias { file }, .. } if file == "-" => a
            .todo(Line::text(
                "stdin is read once: save the same input to a file, then replace it with",
            ))
            .todo(Line::text("").and_cmd("gea alias import --clobber aliases.toml")),
        Warning { fix: WarningFix::ReplaceAlias { file }, .. } => a.todo(
            Line::text("replace it with ")
                .and_cmd(command_with("alias import --clobber", &[file], None, None)),
        ),
        Warning { fix: WarningFix::RenameAlias { name, to, expansion }, .. } => a
            .todo(Line::text("save it under another name, then remove this one:"))
            .todo(Line::step(1, command_with("alias set", &[to, expansion], None, None)))
            .todo(Line::step(2, command_with("alias delete", &[name], None, None))),
        Warning { fix: WarningFix::CorrectAlias { name, file }, .. } => {
            // `-` is stdin, which `alias import` takes as its operand, not a flag to put `--`
            // ahead of.
            let (source, again) = if file == "-" {
                ("what was read from stdin".to_owned(), command("alias import -", None, None))
            } else {
                (file.clone(), command_with("alias import", &[file], None, None).to_string())
            };
            a.todo(
                Line::text(format!("correct {name} in "))
                    .and_literal(source)
                    .and_text(", then ")
                    .and_cmd(again),
            )
        }
        Warning { fix: WarningFix::LogInAs { asked, host, with }, .. } => {
            let login = |extra: &str| command(&format!("auth login{extra}"), Some(host), None);
            match with {
                Proof::Token => a
                    .todo(Line::text(format!("to log in as {asked}, use a token {asked} created:")))
                    .todo(Line::text("").and_cmd(login(""))),
                // The key to sign with is one on `asked`'s account: named by its fingerprint
                // in ssh-agent, which lists them, or by its file.
                Proof::SshKey => a
                    .todo(Line::text(format!(
                        "to log in as {asked}, sign with one of {asked}'s keys; list the agent's:"
                    )))
                    .todo(Line::text("").and_cmd("ssh-add -l"))
                    .todo(Line::text("then: ").and_blank(login(" --ssh-agent-key SHA256:…")))
                    .todo(Line::text("or, for a key file: ").and_blank(login(" --ssh-key FILE"))),
            }
        }
        Warning { fix: WarningFix::SavedAs { host }, .. } => a.todo(
            Line::text("see how it is saved: ")
                .and_cmd(command("auth status", Some(host), None)),
        ),
        Warning { fix: WarningFix::Unset(vars), .. } => a.todo(
            Line::text("only the shell that set it can clear it: ")
                .and_cmd(format!("unset {}", vars.join(" "))),
        ),
        Warning { fix: WarningFix::NameTheInstance { var, host }, .. } => a.todo(
            Line::text(format!("to send ${var} to {host}, name that instance for it: "))
                .and_cmd(format!("export GEA_HOST={}", crate::dry_run::shell_word(host))),
        ),
        Warning { fix: WarningFix::SetOneOf { var, values }, .. } => a.todo(
            Line::text("set it to one of the values gea reads: ")
                .and_blank(format!("export {var}=<{}>", values.join("|"))),
        ),
        Warning { fix: WarningFix::UpgradeOrDelete { path }, .. } => a
            .todo(Line::text("a newer gea applies them: ").and_cmd("gea upgrade"))
            .todo(Line::text("or delete them from ").and_literal(path.display().to_string())),
        Warning { fix: WarningFix::SetTheClock { host }, .. } => a
            .todo(Line::text("set the clock that is wrong, this machine's or the server's:"))
            .todo(Line::step(1, "date -u").and_text("  (what this machine thinks)"))
            .todo(
                Line::step(2, command("auth login --with-token", Some(host), None))
                    .and_text("  (a token does not depend on the clock)"),
            ),
        Warning { fix: WarningFix::SaveAsHttps { host }, .. } => a
            .todo(Line::text("save the host as https, so no request crosses plain http:"))
            .todo(
                Line::text("")
                    .and_cmd(command("auth login", Some(host), None)),
            ),
        Warning { fix: WarningFix::SetAgain { key, host }, .. } => a
            .todo(Line::text("set it again, if you want it:"))
            .todo(Line::text("").and_blank(command(&format!("config set {key} VALUE"), Some(host), None))),
        Warning { fix: WarningFix::KeepOnOne { key, hosts }, .. } => {
            let mut a = a.todo(Line::text(format!(
                "keep {key} on the one instance it names: run all but one of these, leaving out \
                 that instance's"
            )));
            for host in hosts {
                a = a.todo(Line::text("").and_cmd(command(
                    &format!("config unset {key}"),
                    Some(host),
                    None,
                )));
            }
            a
        }
        Warning { fix: WarningFix::SetCertFirst { host }, .. } => a
            .todo(Line::text("set the certificate first, then its key, if you want them:"))
            .todo(Line::step(1, blank(command("config set client_cert FILE", Some(host), None))))
            .todo(Line::step(2, blank(command("config set client_key FILE", Some(host), None)))),
        Warning { fix: WarningFix::NotConfigurable { header, host }, .. } => a
            .todo(Line::text(format!("{header} cannot be configured; remove it:")))
            .todo(Line::text("").and_cmd(command_with(
                "config set headers",
                &[&format!("{header}:")],
                Some(host),
                None,
            ))),
        Warning { fix: WarningFix::SetOrDropHeader { var, header, host }, .. } => a
            .todo(Line::text(format!("export {var} before running gea, or stop sending the header:")))
            // Removes that one header (`NAME:`); stopping it is a choice to weigh, not a command
            // to run.
            .todo(Line::text("").and_blank(
                command_with("config set headers", &[&format!("{header}:")], Some(host), None)
                    .to_string(),
            )),

        InsecureRedirectRefused { from, to, source } => {
            // `to` is a fact, never a suggestion: it came over a connection nobody verified, and
            // a `--host` naming it would send the user's token to whoever chose it.
            let why = match source {
                InsecureSource::Flag => "--insecure-skip-tls-verify",
                InsecureSource::Setting { .. } => "the host's insecure setting",
            };
            let a = a.fact("from", from).fact("to", to).todo(Line::text(format!(
                "the server redirected this request to another host — usually object storage or \
                 a CDN serving the file directly (Gitea's SERVE_DIRECT). With certificate checks \
                 off ({why}) that host cannot be verified, so the redirect is not followed and \
                 nothing was sent there."
            )));
            let a = match source {
                InsecureSource::Flag => a
                    .todo(
                        Line::text(
                            "1. trust the instance's CA certificate (the system trust store, or \
                             `gea config set ca_file`), so every host is verified",
                        )
                        .hang(3),
                    )
                    .todo(
                        Line::step(2, here(ctx, None, "api version", None))
                            .and_text("  (without the flag: check it connects with checks on)"),
                    ),
                InsecureSource::Setting { host } => a
                    .todo(Line::text("trust the instance's CA instead, then turn the setting off:"))
                    .todo(Line::step(
                        1,
                        blank(command("config set ca_file /path/to/ca.pem", Some(host.as_str()), None)),
                    ))
                    .todo(Line::step(2, command("config unset insecure", Some(host.as_str()), None))),
            };
            a.todo(Line::note(
                "the redirect's address was not verified, so gea does not suggest it as a host. \
                 Use it only if whoever runs the instance confirms it is theirs.",
            ))
        }

        RedirectRefused { reason: RedirectRefusal::TooMany { limit }, location } => a
            .fact("last to", location)
            .todo(Line::text(
                "the server kept redirecting. That is usually a loop between the instance and a \
                 reverse proxy in front of it: a proxy that forces https while ROOT_URL in the \
                 instance's app.ini says http, or the other way round.",
            ))
            .todo(Line::text("1. see every hop the server sends:").hang(3))
            .todo(Line::text("   ").and_cmd(format!(
                "curl -sSIL --max-redirs {limit} {}",
                crate::dry_run::shell_word(location)
            )))
            .todo(
                Line::text(
                    "2. make ROOT_URL match the address the proxy serves (the instance's \
                     administrator can), then retry",
                )
                .hang(3),
            ),

        RedirectRefused { reason: RedirectRefusal::NotHttp { scheme }, location } => a
            .fact("location", location)
            .todo(Line::text(format!(
                "the server answered with a redirect to a {scheme}: URL. gea follows only http \
                 and https redirects: another scheme could read a local file or start another \
                 program."
            )))
            .todo(
                Line::text(format!(
                    "1. if you expected it, open the location with a program that handles \
                     {scheme}: URLs"
                ))
                .hang(3),
            )
            .todo(
                Line::step(2, here(ctx, None, "api version", None))
                    .and_text("  (check the instance answers without one)"),
            )
            .todo(Line::note(
                "the instance or a proxy in front of it sets a redirect like this; its \
                 administrator can say why.",
            )),

        RedirectRefused { reason: RedirectRefusal::Downgrade, location } => a
            .fact("location", location)
            .todo(Line::text(
                "the server sent this request from https to a plain http address on another \
                 host. gea does not follow it: anything on the network path could read or change \
                 what came back.",
            ))
            .todo(
                Line::step(1, here(ctx, None, "api version", None))
                    .and_text("  (check the instance answers at all)"),
            )
            .todo(Line::note(
                "the instance or a proxy in front of it sets a redirect like this (often a \
                 storage or CDN address saved as http://); its administrator can change it to \
                 https.",
            )),

        RedirectRefused { reason: RedirectRefusal::Signed { renamed: Some(to) }, location } => a
            .fact("redirected to", location)
            .todo(Line::text(
                "nothing was done: this login signs its requests with an SSH key, and gea signs \
                 only for the address you gave. Use the new name:",
            ))
            .todo(Line::step(1, here(ctx, None, "repo view", Some(to))))
            .todo(
                Line::text("2. in a checkout, change the remote's address with ")
                    .and_cmd("git remote set-url")
                    .hang(3),
            ),

        RedirectRefused { reason: RedirectRefusal::Signed { renamed: None }, location } => a
            .fact("redirected to", location)
            .todo(Line::text(
                "this login signs its requests with an SSH key. A server that chose what is \
                 signed could use the signature on another instance that has the same key, so gea \
                 follows a redirect only to the same request again: the same path and query, \
                 over https or with a slash more or less at the end, and for a write only a 307 \
                 or 308, which keeps its method and body.",
            ))
            .todo(
                Line::step(1, here(ctx, None, "api version", None))
                    .and_text("  (check the instance answers without one)"),
            )
            .todo(
                Line::text(
                    "2. if the address is the instance's own, for something renamed or moved, \
                     run the command again for the new name",
                )
                .hang(3),
            ),

        TlsVerificationDisabled { source: InsecureSource::Setting { host } } => a
            .fact("host", host.to_string())
            .fact("risk", "anything on the network path can read your token")
            .todo(Line::text("trust the instance's CA certificate instead, then turn the setting off:"))
            .todo(Line::step(1, blank(command("config set ca_file /path/to/ca.pem", Some(host.as_str()), None))))
            .todo(Line::step(2, command("config unset insecure", Some(host.as_str()), None))),

        ConnectionSetting { host, key, path, reason } => {
            let a = a.fact("host", host).fact("setting", key.as_str());
            let a = match path {
                Some(p) => a.fact("file", p.display().to_string()),
                None => a,
            };
            let a = a.fact("reason", reason);
            match key {
                // `unset headers` would take every header with it, the working ones too.
                crate::config::InstanceKey::Headers => a
                    .todo(Line::text("remove the header at fault, leaving the others:"))
                    .todo(Line::step(1, command("config get headers", Some(host), None)))
                    .todo(
                        Line::step(2, blank(command("config set headers 'NAME:'", Some(host), None)))
                            .and_text("   (NAME from step 1)"),
                    ),
                crate::config::InstanceKey::CaFile
                | crate::config::InstanceKey::ClientCert
                | crate::config::InstanceKey::ClientKey
                | crate::config::InstanceKey::Insecure
                | crate::config::InstanceKey::SshHost => a
                    .todo(Line::text("fix the file, or remove the setting:"))
                    .todo(Line::step(1, command(&format!("config unset {key}"), Some(host), None))),
            }
        }

        TlsVerificationDisabled { source: InsecureSource::Flag } => a
            .fact("risk", "anything on the network path can read your token")
            .todo(Line::text(
                "add the instance's CA certificate to your operating system's trust store, then \
                 drop --insecure-skip-tls-verify.",
            ))
            .todo(Line::step(1, here(ctx, None, "api version", None)).and_text("  (check it connects without the flag)"))
            .todo(Line::note("gea reads the operating system's trust store.")),

        // ------------------------------------------------------------------ git context
        NotAGitRepo => a
            .todo(Line::text(
                "specify a repository or run the command from a Git checkout.",
            ))
            .todo(Line::step(1, blank(here_command(ctx, None, "<command>", None).flag("-R owner/name").to_string())).and_text("  (name it explicitly)"))
            .todo(Line::text("2. or cd into a clone and try again"))
            .todo(Line::note("GEA_REPO=owner/name works too, for a shell session or a CI job.")),

        RepoNotResolved { tried } => attempts(a, tried)
            .todo(Line::text("specify a repository or save a default for this checkout."))
            .todo(Line::step(1, blank(here_command(ctx, None, "<command>", None).flag("-R owner/name").to_string())))
            .todo(Line::step(2, "gea repo set-default").and_text("  (remember it for this checkout)"))
            .todo(Line::note("-R also accepts host/owner/name and a full URL.")),

        AmbiguousRemote { candidates } => {
            let mut a = a;
            for (i, RemoteCandidate { remote, host, slug }) in candidates.iter().enumerate() {
                let text = format!("{remote} → {host}/{slug}");
                a = if i == 0 { a.fact("remotes", text) } else { a.cont(text) };
            }
            a.todo(Line::text(
                "choose which remote repository to use.",
            ))
            .todo(Line::step(1, "gea repo set-default").and_text("  (save the choice in Git config)"))
            .todo(Line::step(2, blank(here_command(ctx, None, "<command>", None).flag("-R owner/name").to_string())).and_text("  (choose for one command)"))
        }

        RemoteHostUnknown { remote, host, ssh_alias_for: Some(configured) } => a
            .fact("remote", remote)
            .fact("host", host)
            .todo(Line::text("name the SSH alias, log in to the remote host, or select another repository."))
            .todo(
                Line::step(
                    1,
                    command_with("config set ssh_host", &[host], Some(configured), None).to_string(),
                )
                .and_text(format!("  (if {host} is an SSH alias for {configured})")),
            )
            .todo(Line::step(2, command("auth login", Some(host), None)))
            .todo(Line::step(3, "gea repo set-default").and_text("  (select a repository explicitly)"))
            .todo(Line::note("~/.ssh/config is not read; ssh_host names an alias for gea.")),
        RemoteOnSeveralHosts { remote, endpoint, hosts } => a
            .fact("remote", remote)
            .fact("instances", hosts.join(", "))
            .todo(Line::text(format!(
                "say which instance {endpoint} is: an SSH remote names neither a port nor a path."
            )))
            .todo(Line::step(1, blank("gea repo set-default HOST/OWNER/NAME")).and_text("  (pin it for this checkout)"))
            .todo(Line::step(2, blank(command("config set ssh_host ALIAS", Some("HOST"), None))).and_text("  (write the remote through an SSH alias for it)"))
            .todo(Line::step(3, blank("--host HOST")).and_text("  (choose for one command)")),
        RemoteHostUnknown { remote, host, ssh_alias_for: None } => a
            .fact("remote", remote)
            .fact("host", host)
            .todo(Line::text("log in to the remote host, or select another repository."))
            .todo(Line::step(1, command("auth login", Some(host.as_str()), None)))
            .todo(Line::step(2, "gea repo set-default").and_text("  (select a repository explicitly)"))
            .todo(Line::note(
                "An SSH Host alias resolves once named: gea config set ssh_host ALIAS --host HOST.",
            )),

        // --------------------------------------------------------------- API semantics
        // The probe was never run, so the one thing this rendering must not do is list the three
        // causes of a missing repository as though the repository had been ruled out. The
        // remedy is the check itself: `gea api repos/{slug}` is literally the request
        // `probe_404` would have made, and running it collapses the ambiguity the same way.
        RepoNotFound { slug, host, login, probed: false, server_message } => a
            .fact("repository", format!("{slug}  (not checked)"))
            .fact("host", host)
            .fact("logged in as", login.clone().unwrap_or_else(|| "(not logged in)".to_owned()))
            .fact("server says", server_message.as_deref().unwrap_or_default())
            .todo(Line::text(
                "the repository check was disabled or failed. The repository or a referenced resource may be missing.",
            ))
            .todo(Line::step(1, here(ctx, Some(host), &format!("api repos/{slug}"), None)).and_text("  (check repository access)"))
            .todo(Line::text("2. another 404 may mean the repository is missing, private with a token").hang(3))
            .todo(Line::text("   that lacks read:repository, or on another server. Check: ").and_cmd("gea auth status"))
            .todo(Line::text("3. if it succeeds, check the resources referenced by the request:").hang(3))
            .todo(Line::text("   branch, tag, or user names")),

        // A 404 really is ambiguous. Naming one cause would send most people down the wrong path.
        RepoNotFound { slug, host, login, server_message, .. } => a
            .fact("repository", slug)
            .fact("host", host)
            .fact("logged in as", login.clone().unwrap_or_else(|| "(not logged in)".to_owned()))
            // Present only when the probe was skipped or failed and the body said more than
            // "not found" — but when it is there it usually outranks all three guesses below.
            .fact("server says", server_message.as_deref().unwrap_or_default())
            .todo(Line::text("check these possible causes:"))
            .todo(
                Line::text("1. check the owner and repository name; the repository may have been")
                    .hang(3),
            )
            .todo(Line::text("   renamed, transferred, or deleted"))
            .todo(Line::text("2. for a private repository, check account access and read:repository.").hang(3))
            .todo(Line::text("   if the scope is missing, create a new token at"))
            .todo(Line::text("   ").and_url(settings_hint(ctx)))
            .todo(Line::text("3. check the configured server: ").and_cmd("gea auth status").hang(3))
            .todo(Line::text("check repository access: ").and_cmd(here(ctx, Some(host), &format!("api repos/{slug}"), None))),

        // The collection case: the path ended on `…/pulls`, with no identifier after it. See
        // `headline` above — and note that neither remedy below is the other's with a word
        // changed. "Go and list the pull requests" is the answer when an identifier is wrong and
        // exactly the wrong answer when the user was creating one.
        ResourceNotFound { kind, slug, server_message, id, .. } if id.is_empty() => {
            let a = a
                .fact(
                    "repository",
                    slug.clone().map(|s| format!("{s}  (found)")).unwrap_or_default(),
                )
                .fact("server says", server_message.as_deref().unwrap_or_default());
            let a = a.todo(Line::text(format!(
                "this request has no {kind} identifier. Check referenced branch, tag, or user names.",
            )));
            let a = match server_message {
                Some(_) => a.todo(
                    Line::text(
                        "1. correct the value named in the server message, then retry",
                    )
                    .hang(3),
                ),
                None => a.todo(
                    Line::text(
                        "1. check branch, tag, and user names in the request body",
                    )
                    .hang(3),
                ),
            };
            match slug {
                Some(s) => a
                    .todo(Line::step(2, here(ctx, None, &format!("api repos/{s}/branches --jq '.[].name'"), None)))
                    .todo(Line::step(3, here(ctx, None, &format!("api repos/{s}/tags --jq '.[].name'"), None)))
                    .todo(Line::note(
                        "when creating a pull request, check --head and --base.",
                    )),
                None => a.todo(
                    Line::step(2, "gea auth status")
                        .and_text("  (check the selected server)"),
                ),
            }
        }

        ResourceNotFound { kind, id, slug, org, server_message } => {
            let a = a
                .fact("repository", slug.clone().map(|s| format!("{s}  (found)")).unwrap_or_default())
                .fact("organization", org.clone().unwrap_or_default())
                .fact(kind.name(), id)
                .fact("server says", server_message.as_deref().unwrap_or_default());
            a.todo(Line::text(format!(
                "check the {kind} identifier and list the available resources:"
            )))
            .todo(Line::step(1, list_command(*kind, slug.as_ref(), org.as_deref(), ctx)))
            .todo(Line::note(
                "most issue and pull request paths use the number shown in the web UI, not the database ID.",
            ))
        }

        // As an unprobed repository is: neither reading was checked, so both are named, each
        // with the way to tell.
        HolderOrRouteNotFound { kind, id, method, path, instance } => {
            let root = match kind {
                Resource::Org => "orgs",
                Resource::Team => "teams",
                _ => "users",
            };
            a.fact("endpoint", endpoint_line(ctx, method, path))
                .fact(
                    "instance",
                    instance.clone().unwrap_or_else(|| "unknown (/version did not answer)".to_owned()),
                )
                .todo(Line::text(format!(
                    "{kind} {id} was not checked: either it does not exist, or this server does not \
                     have this endpoint."
                )))
                .todo(Line::step(1, here(ctx, None, &format!("api {root}/{id}"), None)).and_text(
                    format!("  (whether {kind} {id} exists)"),
                ))
                .todo(Line::note("check whether the server version supports this operation."))
        }

        RouteNotFound { method, path, instance } => a
            .fact("endpoint", endpoint_line(ctx, method, path))
            .fact(
                "instance",
                instance.clone().unwrap_or_else(|| "unknown (/version did not answer)".to_owned()),
            )
            .todo(Line::text(
                "the server does not support this endpoint or HTTP method.",
            ))
            .todo(Line::step(1, here(ctx, None, "api settings/api", None)).and_text("  (server API settings)"))
            .todo(Line::text("2. try the web interface at ").and_url(web_base(ctx)).hang(3))
            .todo(Line::note(
                "check whether the server version supports this operation.",
            )),

        Conflict { server_message } => a
            .fact("server says", quoted(server_message))
            .todo(Line::text(
                "resolve the conflict described in the server message before retrying.",
            ))
            .todo(Line::step(1, api_command(ctx)).and_text("  (read the current state)"))
            .todo(Line::text("2. correct the reported conflict, then retry")),

        Validation { fields, server_message } => {
            let a = fields_facts(a, fields);
            let a = match server_message {
                Some(m) => a.fact("server says", quoted(m)),
                None => a,
            };
            a.todo(Line::text("correct the rejected values listed above."))
                .todo(Line::text("1. correct the values and retry"))
                .todo(Line::step(2, "gea raw search issue").and_text("  (find the endpoint and its flags)"))
                .todo(Line::note(
                    "the server may require a field that the API specification marks optional.",
                ))
        }

        QuotaExceeded { server_message, uploading } => a
            .fact("uploading", uploading.as_deref().unwrap_or_default())
            .fact("server says", quoted(server_message))
            .todo(Line::text(
                "check storage usage, including LFS objects, packages, and release assets.",
            ))
            .todo(Line::step(1, here(ctx, None, "quota", None)).and_text("  (what is using the space)"))
            .todo(
                Line::text(
                    "2. delete old release assets or package versions, or ask an admin to raise \
                     the quota",
                )
                .hang(3),
            )
            .todo(Line::note("check which quota rule applies before removing data.")),

        // The reads go to the archived repository on its instance: the one the command ran
        // against, or until that is recorded the host the error names. A repository with no
        // name to give `-R` gets no such step rather than `-R ''`.
        Archived { slug, host } => {
            let a = a
                .fact("repository", slug)
                .todo(Line::text("archived repositories are read-only."))
                .todo(
                    Line::text("1. unarchive it at ")
                        .and_url(format!("https://{host}/{slug}/settings"))
                        .hang(3),
                )
                .todo(Line::text("2. then run the command again"));
            let host = Some(host.as_str());
            match slug.trim() {
                "" => a,
                named => a.todo(Line::text("reads still work: ").and_cmd(
                    match named.parse::<RepoSlug>() {
                        Ok(s) => here(ctx, host, "issue list", Some(&s)),
                        Err(_) => here_command(ctx, host, "issue list", None)
                            .flag_value("-R", named)
                            .to_string(),
                    },
                )),
            }
        }

        // Found by gea itself in a work tree (an autostash's conflicts): its own words, which say
        // what to do, and the work tree to look at. No server read, no scope note, and no "run it
        // again" for a command that may be done.
        WorkTreeConflict { resource, state, found } => a
            .fact("resource", resource.as_deref().unwrap_or_default())
            .fact("state", state.as_deref().unwrap_or_default())
            .fact("found", quoted(found))
            .todo(Line::text("what it found is said above, with what to do about it."))
            .todo(Line::step(1, "git status").and_text("  (in the work tree: what is there now)")),
        // Gitea answers a refused operation with 405 as readily as with 409, so the status is
        // not the signal here — the message is, and it is the whole point of the variant.
        StateConflict { resource, state, server_message } => a
            .fact("resource", resource.as_deref().unwrap_or_default())
            .fact("state", state.as_deref().unwrap_or_default())
            .fact("server says", quoted(server_message))
            .todo(Line::text(
                "the current state prevents this operation. Check the server message above.",
            ))
            .todo(Line::step(1, api_command(ctx)).and_text("  (read the current state)"))
            .todo(
                Line::text(
                    "2. resolve the reported state conflict, then retry",
                )
                .hang(3),
            )
            .todo(Line::note(
                "changing token scopes does not resolve a state conflict.",
            )),

        ChecksPending { repo, subject, pending } => {
            let (host, slug) = addressed(repo.as_ref(), ctx);
            let a = subject_fact(a, subject)
                .fact("repository", repo.as_ref().map(ToString::to_string).unwrap_or_default())
                .fact(
                    "still running",
                    if pending.is_empty() { String::new() } else { pending.join(", ") },
                );
            let a = a
                .todo(Line::text(
                    "wait for the pending checks to finish.",
                ))
                .todo(Line::step(1, recheck(subject, host, slug)).and_text("  (run it again in a minute)"));
            // Only a pull request has a merge to automate.
            let a = match subject {
                CheckSubject::PullRequest { index } => a.todo(
                    Line::text("2. or enable automatic merge: ")
                        .and_cmd(command_with(&format!("pr merge {index}"), &[], host, slug).flag("--auto"))
                        .hang(3),
                ),
                CheckSubject::Commit { .. } => a,
            };
            a.todo(Line::note(
                "pending checks return exit code 8. Rate limits also use this code.",
            ))
        }

        // No invented remedy. The checks table printed directly above already names the check
        // that failed, and gea does not know why it failed — a status check is a name, a state
        // and a URL. So the advice is the URL, and the reason there is no `gea run view` here.
        ChecksFailed { repo, subject, failed } => {
            let (host, slug) = addressed(repo.as_ref(), ctx);
            let mut a = subject_fact(a, subject).fact("repository", repo.as_ref().map(ToString::to_string).unwrap_or_default());
            for (i, FailedCheck { name, url }) in failed.iter().enumerate() {
                let text = match url.as_deref() {
                    Some(u) => format!("{name} — {u}"),
                    None => name.clone(),
                };
                a = if i == 0 { a.fact("failed", text) } else { a.cont(text) };
            }
            let published_a_url = failed.iter().any(|c| c.url.is_some());
            let a = a.todo(Line::text(
                "inspect the failed checks listed above.",
            ));
            let a = if published_a_url {
                a.todo(
                    Line::text(
                        "1. open each failed check's URL for details",
                    )
                    .hang(3),
                )
            } else {
                a.todo(
                    Line::text(
                        "1. no URL was published; check the logs in the service that runs these checks",
                    )
                    .hang(3),
                )
            };
            // `pr checks --web` opens the checks; a commit's page has no checks tab to open.
            let a = match subject {
                CheckSubject::PullRequest { .. } => a.todo(
                    Line::step(2, recheck(subject, host, slug).flag("--web"))
                        .and_text("  (the same checks in a browser)"),
                ),
                CheckSubject::Commit { .. } => a,
            };
            a.todo(Line::note(
                "checks may come from external services. For Gitea Actions, this prints the failed \
                 jobs' logs:",
            ))
            .todo(Line::text("      ").and_cmd(ci_command("logs", Some(subject.ci_target()), host, slug)))
        }

        RunFailed { repo, run, conclusion, failed_jobs, url } => {
            let (host, slug) = addressed(repo.as_ref(), ctx);
            let a = a
                .fact("run", run)
                .fact("ended in", conclusion)
                .fact("repository", repo.as_ref().map(ToString::to_string).unwrap_or_default())
                .fact(
                    "failed jobs",
                    if failed_jobs.is_empty() { String::new() } else { failed_jobs.join(", ") },
                )
                .fact("web", url.as_deref().unwrap_or_default());
            a.todo(Line::text(
                "inspect the workflow logs to find the cause.",
            ))
            .todo(
                Line::step(1, command_with(&format!("run view {run}"), &[], host, slug).flag("--log-failed"))
                    .and_text("  (only the steps that failed)"),
            )
            .todo(
                Line::step(2, command(&format!("run logs {run}"), host, slug))
                    .and_text("  (full logs)"),
            )
            .todo(Line::note(
                "cancelled or timed-out runs may not have started. Check runner availability:",
            ))
            .todo(Line::text("      ").and_cmd(command("run runners", host, slug)))
        }

        // Watching this run would report on another commit's CI. The run for the expected
        // commit may not exist yet (it was never pushed, or Gitea has not started it).
        RunHeadMismatch { repo, run, run_sha, expected } => {
            let (host, slug) = addressed(repo.as_ref(), ctx);
            let list = command(&format!("run list --commit {}", expected.as_str()), host, slug);
            a.fact("run", run)
                .fact("run's commit", run_sha.as_str())
                .fact("expected", expected.as_str())
                .todo(Line::text("this run is not the one for your commit."))
                .todo(
                    Line::step(1, "git push")
                        .and_text("  (if the commit is not on the server yet)"),
                )
                .todo(
                    Line::step(2, list)
                        .and_text("  (find the run of the expected commit)"),
                )
        }

        // The commands are the whole remedy, and they are `gea ci` ones rather than one
        // `gea run view` per run: the user asked about a commit, and `ci logs`/`ci rerun` act on
        // every failed run of it at once. The target is repeated exactly as the user gave it
        // (or omitted for "here"), so the advice resolves to the same commit when pasted back.
        CiFailed { repo, target, sha, failed, note } => {
            let (host, slug) = addressed(repo.as_ref(), ctx);
            let ci = |verb| ci_command(verb, target.as_deref(), host, slug);
            let mut a = a
                .fact("commit", sha.as_str())
                .fact("target", target.as_deref().unwrap_or_default())
                .fact("repository", repo.as_ref().map(ToString::to_string).unwrap_or_default());
            for (i, run) in failed.iter().enumerate() {
                let text = failed_run_line(run);
                a = if i == 0 { a.fact("failed", text) } else { a.cont(text) };
            }
            // A run whose conclusion gea cannot read has no failed job to rerun, so when every
            // failing run is one, `ci rerun` would do nothing: say why instead.
            if !failed.is_empty() && failed.iter().all(|r| r.unreadable.is_some()) {
                a = a.todo(Line::text(
                    "no run here failed in a way gea can rerun: each counts as failed for a conclusion gea cannot read, and has no failed job.",
                ));
                for run in failed {
                    let why = run.unreadable.as_deref().unwrap_or_default();
                    a = a.todo(Line::text(format!("{} (run {}) {why}.", run.workflow, run.id)));
                }
                a.todo(
                    Line::step(1, ci("logs").flag("--all"))
                        .and_text("  (every job's log)"),
                )
                .todo_note(note.as_deref())
            } else {
                a.todo(Line::text("read the logs of the jobs that failed, then fix or rerun them."))
                    .todo(
                        Line::step(1, ci("logs"))
                            .and_text("  (only the failed jobs)"),
                    )
                    .todo(
                        Line::step(2, ci("rerun"))
                            .and_text("  (rerun only the failed jobs)"),
                    )
                    .todo_note(note.as_deref())
            }
            .todo(Line::note(
                "a failed CI run returns exit code 1, as gea pr checks does for a failed check.",
            ))
        }

        CiPending { repo, target, sha, pending, note } => {
            let (host, slug) = addressed(repo.as_ref(), ctx);
            let ci = |verb| ci_command(verb, target.as_deref(), host, slug);
            a.fact("commit", sha.as_str())
                .fact("target", target.as_deref().unwrap_or_default())
                .fact("repository", repo.as_ref().map(ToString::to_string).unwrap_or_default())
                .fact(
                    "still running",
                    if pending.is_empty() { String::new() } else { pending.join(", ") },
                )
                .todo(Line::text("nothing has failed yet; wait for the runs to finish."))
                .todo(
                    Line::step(1, ci("watch"))
                        .and_text("  (follow them to the end)"),
                )
                .todo_note(note.as_deref())
                .todo(Line::note(
                    "pending CI returns exit code 8. Rate limits also use this code.",
                ))
        }

        // The causes are listed because none of them shows in the command's output: an empty
        // run list looks the same whether the `on:` filter skipped the push, Actions is off, or
        // Gitea is merely slow. Waiting longer is the remedy for exactly one of them, so it is
        // the command, and the rest are things to check.
        CiNoRuns { repo, target, sha, workflow, note } => {
            let (host, slug) = addressed(repo.as_ref(), ctx);
            let ci = |verb| ci_command(verb, target.as_deref(), host, slug);
            let mut a = a
                .fact("commit", sha.as_str())
                .fact("target", target.as_deref().unwrap_or_default())
                .fact("repository", repo.as_ref().map(ToString::to_string).unwrap_or_default())
                .fact("workflow", workflow.as_deref().unwrap_or_default())
                .todo(Line::text("CI has not looked at this commit; the usual reasons are:"))
                .todo(Line::text(
                    "- the workflows' `on:` filters (branches, paths, events) do not match it",
                ))
                .todo(Line::text("- Actions is disabled for the repository or the instance"))
                .todo(Line::text("- the push has not been processed yet"));
            if workflow.is_some() {
                a = a.todo(Line::text(
                    "- --workflow names a file that has no run for this commit",
                ));
            }
            a.todo(
                Line::step(1, ci("watch").flag("--appear-timeout 300"))
                    .and_text("  (wait longer for a run to appear)"),
            )
            .todo_note(note.as_deref())
            .todo(Line::note(
                "no CI result yet returns exit code 8, as pending CI does.",
            ))
        }

        // The report above already carries each failed check's own fix; this only closes the loop.
        DoctorFailed { rerun, .. } => a
            .todo(Line::text("each failed check above names its fix."))
            .todo(Line::step(1, reaching(ctx, rerun)).and_text("  (once they are fixed)")),

        // The loop knows what it waited on and how to resume; nothing has failed, so the one
        // remedy is to wait again, from where it stopped.
        StillPending { resume, .. } => a
            .todo(Line::text("nothing has failed yet; it needs more time."))
            .todo(Line::step(1, reaching(ctx, resume)).and_text("  (keep waiting)"))
            .todo(Line::note("still pending returns exit code 8. Rate limits also use this code.")),

        // The content of this advice is load-bearing: `http::paginate`'s rule-(f) test asserts
        // that the rendering names the page count, a `?page`-ignoring instance, a
        // header-stripping proxy, and something actionable. That is the contract, not decoration.
        PaginationDidNotTerminate { pages, items } => {
            let a = a
                .fact("pages fetched", pages.to_string())
                .fact("items so far", items.to_string())
                .todo(Line::text(
                    "the page limit was reached before the server indicated the end of the results.",
                ))
                .todo(Line::text(
                    "check whether the server ignores ?page or a proxy strips the Link and X-Total-Count headers.",
                ));
            let report = "report unexpected pagination behavior to the server or proxy administrator";
            let a = match api_request(ctx) {
                Some(cmd) => a
                    .todo(Line::text("1. inspect the response headers: ").and_step(cmd.clone().with_api_flags("-i")).hang(3))
                    .todo(
                        Line::text("2. request a limited number of items: ")
                            .and_step(cmd.with_api_flags("--paginate --limit 500"))
                            .hang(3),
                    )
                    .todo(Line::text(format!("3. {report}"))),
                None => a
                    .todo(Line::text("1. run the command again with --limit, to cap how many items it fetches"))
                    .todo(Line::text(format!("2. {report}"))),
            };
            a.todo(Line::note("the request failed because the result may be incomplete."))
        }

        RateLimited { host, retry_after } => a
            .fact("host", host)
            .fact(
                "retry after",
                match retry_after {
                    Some(d) => format!("{}s (reported by the server)", d.as_secs()),
                    None => "not stated".to_owned(),
                },
            )
            .todo(Line::text("wait before sending more requests."))
            .todo(Line::step(1, format!("sleep {}", retry_after.map_or(60, |d| d.as_secs().max(1)))).and_text("  then run it again"))
            .todo(
                Line::text(
                    "2. reduce the request rate in scripts; server limits may be shared",
                )
                .hang(3),
            ),

        Forbidden { server_message } => a
            .fact("server says", quoted(server_message))
            .todo(Line::text(
                "the server denied this action. Check the message and your account permissions.",
            ))
            .todo(Line::step(1, here(ctx, None, "api user --jq .login", None)).and_text("  (confirm who you are)"))
            .todo(
                Line::text("2. ask for the access you need, or, as an instance admin, act as")
                    .hang(3),
            )
            .todo(Line::text("   someone who has it with ").and_blank("--sudo <user>")),

        ServerError { status, server_message } => a
            .fact("status", status.to_string())
            .fact("server says", quoted(server_message))
            .todo(Line::text("the server returned an error. Check its availability and logs."))
            .todo(Line::step(1, here(ctx, None, "api version", None)).and_text("  (is the instance up?)"))
            .todo(
                Line::text(
                    "2. if the error persists, ask the server administrator to check the logs",
                )
                .hang(3),
            ),

        RedirectedWrite { method, location, why, see, .. } => {
            let a = a.fact("method", method).fact("redirected to", location);
            let a = match why {
                WriteStop::ConfirmedAnswerUnread => a.todo(Line::text(
                    "check whether it was done before running it again, or it may be done twice: \
                     the address above is where its result was.",
                )),
                WriteStop::AnsweredOffTheApi => a.todo(Line::text(
                    "check whether it was done before running it again, or it may be done twice; \
                     an answer off the instance's API usually means its ROOT_URL names another \
                     address.",
                )),
                WriteStop::OffTheApi => a.todo(Line::text(format!(
                    "gea does not follow a {method} there: the instance's address has moved \
                     (http now https, a new ROOT_URL), or a login page stands in front of it."
                ))),
                // Moved on the instance itself (a renamed repository): nothing to log in to.
                WriteStop::BodyNotResendable => {
                    return a
                        .todo(Line::text(
                            "its body was streamed (an upload, or stdin), and gea does not send a \
                             streamed body twice: nothing was written there.",
                        ))
                        .todo(
                            Line::text("if a repository was renamed, check the remote it is \
                                        named by: ")
                                .and_cmd("git remote -v"),
                        );
                }
                WriteStop::LeftTheInstance => a.todo(Line::text(format!(
                    "a {method} is not sent off the instance, nor down to plain http: the \
                     instance's address has moved, or a proxy in front of it sends elsewhere."
                ))),
            };
            let check = here(ctx, ctx.host.as_deref(), "auth status", None);
            match why {
                // Done on the instance, which has not moved: see that it was.
                WriteStop::ConfirmedAnswerUnread => match see {
                    Some(see) => a.todo(
                        Line::text("see what is there now: ")
                            .and_cmd(here(ctx, ctx.host.as_deref(), see, None)),
                    ),
                    None => a,
                },
                WriteStop::AnsweredOffTheApi
                | WriteStop::OffTheApi
                | WriteStop::BodyNotResendable
                | WriteStop::LeftTheInstance => a.todo(
                    Line::text("check the address gea uses, and log in again at the new one: ")
                        .and_cmd(check),
                ),
            }
        }
        RedirectTargetFailed { host, url, status, body_excerpt, site, next } => {
            let a = a
                .fact("host", host)
                .fact("status", status.to_string())
                .fact("body", quoted(body_excerpt));
            let a = match (next, site) {
                (None, HopSite::Elsewhere) if (200..300).contains(status) => a.todo(Line::text(
                    "an API request was sent on to it, and answered there: a login page or a \
                     proxy in front of the instance answers its API, or its address has moved.",
                )),
                (Some(next), _) => a.todo(Line::text(format!(
                    "it redirected on to {next}, which gea does not follow (down to plain http, \
                     one redirect too many, or a kind it does not follow)."
                ))),
                (None, HopSite::Instance) if *status == 429 || *status >= 500 => a.todo(
                    Line::text("the instance, reached again after a redirect elsewhere, is busy \
                                or failing: run the command again shortly."),
                ),
                (None, HopSite::Api | HopSite::Elsewhere) if *status == 429 || *status >= 500 => {
                    a.todo(Line::text(
                        "the instance sent the request on to this host, which is busy or \
                         failing: run the command again shortly.",
                    ))
                }
                (None, HopSite::Instance) => a.todo(Line::text(
                    "the redirect led off the instance and back, and gea does not send its \
                     credential on a chain that left it: the instance's redirect setup sends \
                     this request through another host.",
                )),
                (None, HopSite::Api) => a.todo(Line::text(
                    "a Gitea API answered at an address other than the one configured, which \
                     gea sends no credential to: if the instance moved, log in at its new \
                     address.",
                )),
                (None, HopSite::Elsewhere) => a.todo(Line::text(
                    "the instance sent the request on to this host (its storage, or a CDN), \
                     which gea reaches without the instance's credential: ask the instance's \
                     administrator about it.",
                )),
            };
            a.todo(Line::text(
                "see what the address answers; this leaves out its query, which may hold a \
                 signature, so a presigned answer will differ: ",
            )
            .and_cmd(format!(
                "curl -sS -o /dev/null -D - {}",
                crate::dry_run::shell_word(url)
            )))
        }
        UnexpectedStatus { status, body_excerpt } => a
            .fact("status", status.to_string())
            .fact("body", quoted(body_excerpt))
            .todo(Line::text("inspect the response for details."))
            .todo(match api_command(ctx) {
                // No request to read: the repository it was about, whose `repo view` shows no
                // headers.
                view @ Step::Gea(_) => Line::step(1, view),
                read => Line::step(1, read.with_api_flags("-i")).and_text("  (read it, headers included)"),
            })
            .todo(
                Line::text(
                    "2. check the server and reverse proxy logs",
                )
                .hang(3),
            ),

        // -------------------------------------------------------------------- local
        Decode { pointer, expected, body_excerpt } => a
            .fact("at", pointer)
            .fact("expected", expected)
            .fact("body", quoted(body_excerpt))
            .todo(Line::text(
                "the response does not match the expected API format.",
            ))
            .todo(Line::step(1, api_command(ctx)).and_text("  (read what the server holds now)"))
            .todo(Line::text("2. report the error with the field path shown above"))
            .todo(Line::note("a write may have succeeded before response decoding failed. Check before retrying.")),

        // No `problem` fact: the message is already the headline, and repeating it verbatim two
        // lines later reads like a bug. And no "that is not a shape gea accepts" either — it is
        // not always true. `Usage` also carries "not implemented yet" and "this flag is not
        // supported by this build", where that sentence is simply wrong.
        //
        // The consequence is that a `Usage` message must be self-sufficient: it is the entire
        // explanation the user gets, so write it as advice rather than as a complaint.
        Usage(_) => a
            .todo(Line::step(1, "gea --help"))
            .todo(Line::step(2, blank("gea raw search <words>")).and_text("  (find the operation you want)")),

        UnknownJsonField { given, available, suggest } => {
            let a = a.fact("asked for", given).fact("did you mean", suggest.as_deref().unwrap_or_default());
            let a = if available.is_empty() {
                a
            } else {
                a.fact("available", available.join(", "))
            };
            a.todo(Line::text("use --json for top-level fields and --jq for nested fields."))
                .todo(Line::step(1, here(ctx, None, "pr list --json", None)).and_text("  (list available fields)"))
                .todo(Line::step(2, here(ctx, None, "pr list --jq '.[].head.ref'", None)).and_text("  (select a nested field)"))
        }

        JqCompile { expr, message, col } => {
            let a = a.fact("expr", expr);
            let a = match col {
                // A caret under the offending column, aligned with the expression above it.
                Some(c) => a.cont(format!("{}^", " ".repeat(*c))),
                None => a,
            };
            a.fact("message", message)
                .todo(Line::text("correct the jq expression using the error above."))
                .todo(
                    Line::step(1, blank(format!("{} > /tmp/p.json", here(ctx, None, "api repos/OWNER/REPO/pulls", None))))
                        .and_text("  then iterate with jq locally")
                        .hang(3),
                )
                .todo(Line::text("2. reference: ").and_url("https://jqlang.github.io/jq/manual/").hang(3))
        }

        Template { message, line } => a
            .fact("line", line.to_string())
            .fact("message", message)
            .todo(Line::text(
                "helpers are: tablerow, tablerender, timeago, timefmt, truncate, color, autocolor, \
                 join, pluck, hyperlink.",
            ))
            .todo(Line::text("1. try this template:").hang(3))
            .todo(Line::text("   ").and_cmd(
                here(ctx, None, "pr list --template '{{range .}}{{tablerow .number .title}}{{end}}{{tablerender}}'", None),
            ))
            .todo(Line::note("tablerender prints buffered rows; remaining rows are printed automatically at the end.")),

        // git's stderr goes in whole, one physical line per physical line, rather than being
        // summarised. It is the only account of what happened, and the same rule that forbids
        // discarding a server message forbids discarding this.
        GitFailed { command, stderr, status } => {
            let mut a = a.fact("ran", command).fact(
                "exit",
                status.map(|s| s.to_string()).unwrap_or_else(|| "killed by a signal".to_owned()),
            );
            for (i, line) in
                stderr.lines().map(str::trim_end).filter(|l| !l.trim().is_empty()).enumerate()
            {
                a = if i == 0 { a.fact("git says", line) } else { a.cont(line) };
            }
            a.todo(Line::text(
                "check Git's error above. Your Git configuration and credential helpers apply.",
            ))
            .todo(Line::step(1, command.clone()).and_text("  (run Git directly)"))
            .todo(
                Line::text(
                    "2. for authentication failures, check Git's credential configuration",
                )
                .hang(3),
            )
            .todo(Line::note("gea auth setup-git makes git use the same credential gea does."))
        }

        // git worked; the *server* declined. Which is why the remedy is not git advice, and why
        // the stderr goes in whole: Gitea's entire reply arrives as `remote:` lines, and there
        // is no response body anywhere else to read it from.
        AgitRefused { refspec, remedy, stderr } => {
            let mut a = a.fact("refspec", refspec);
            for (i, line) in
                stderr.lines().map(str::trim_end).filter(|l| !l.trim().is_empty()).enumerate()
            {
                a = if i == 0 { a.fact("git says", line) } else { a.cont(line) };
            }
            match remedy {
                AgitRemedy::ForcePush => a
                    .todo(Line::text(
                        "amended or rebased commits require a force push to update the AGit pull request.",
                    ))
                    .todo(Line::step(1, here(ctx, None, "pr create --agit --force-push", None)))
                    .todo(Line::note(
                        "keep the same topic to update this pull request; a new topic creates another.",
                    )),

                AgitRemedy::PushOptionsDisabled => a
                    .todo(Line::text(
                        "AGit requires Git push options, which this server has disabled.",
                    ))
                    .todo(
                        Line::text("1. ask the server administrator to enable Git push options")
                            .hang(3),
                    )
                    .todo(
                        Line::step(2, blank(here(ctx, None, "pr create --head <branch>", None)))
                            .and_text("  (create from a branch instead)"),
                    ),

                AgitRemedy::TopicRequired => a
                    .todo(Line::text(
                        "AGit requires a topic. Reuse it when updating the same pull request.",
                    ))
                    .todo(Line::step(1, blank(here(ctx, None, "pr create --agit --topic <name>", None))))
                    .todo(Line::note(
                        "--topic defaults to the current branch name.",
                    )),

                AgitRemedy::Unrecognised => a
                    .todo(Line::text(
                        "check the server response above for the reason.",
                    ))
                    .todo(
                        Line::step(1, blank(here(ctx, None, "pr create --head <branch>", None)))
                            .and_text("  (if you can push a branch)"),
                    )
                    .todo(Line::note(
                        "if AGit is unavailable, create a pull request from a branch you can push.",
                    )),
            }
        }

        UpdateAvailable { current, latest } => a
            .fact("installed", current)
            .fact("available", latest)
            .todo(Line::text("nothing was changed. To install it:"))
            .todo(Line::step(1, "gea upgrade"))
            .todo(Line::note(
                "an available update returns exit code 3; 0 means this is the newest release.",
            )),

        Upgrade(problem) => advise_upgrade(a, problem),

        Io(e) => a
            .fact("cause", e.to_string())
            .todo(Line::text("check the local path, permissions, and available disk space."))
            .todo(Line::step(1, "df -h .").and_text("  (out of space?)"))
            .todo(Line::text("2. check that the path exists and is writable by you")),

        // Each target's own reason, then the retry. A failed check changed nothing, so the
        // retry is the whole command: running only the failed targets would never act on the
        // ones that passed. A failure while acting left the rest done, and acting on them again
        // is not a no-op for every verb (a second delete is a 404), so the retry is only what
        // failed, or a command that redoes only what is undone.
        TargetsFailed { phase, failed, retry, retry_note, .. } => {
            let a = failures(a, failed);
            let names = || {
                let quoted: Vec<String> =
                    failed.iter().map(|(target, _)| crate::dry_run::shell_word(target)).collect();
                quoted.join(" ")
            };
            match (phase, retry) {
                (TargetsPhase::Check, Some(cmd)) => a
                    .todo(Line::text(
                        "nothing was changed. Fix what each failure names, then run the whole \
                         command again:",
                    ))
                    .todo(Line::step(1, reaching(ctx, cmd)))
                    .todo_note(retry_note.as_deref()),
                (TargetsPhase::Check, None) => a.todo(Line::text(
                    "nothing was changed. Fix what each failure names, then run the whole \
                     command again, every target included.",
                )),
                // The caller's retry: only the failed targets, or a command that redoes only
                // what is still undone (`gea ci rerun` for the same commit), so the wording
                // promises neither.
                (TargetsPhase::Act, Some(cmd)) => a
                    .todo(Line::text(
                        "the other targets are done. Fix what each failure names, then run:",
                    ))
                    .todo(Line::step(1, reaching(ctx, cmd)))
                    .todo_note(retry_note.as_deref()),
                (TargetsPhase::Act, None) => a
                    .todo(Line::text(
                        "the other targets are done. Fix what each failure names, then run the \
                         command again naming only these targets:",
                    ))
                    .todo(Line::text("  ").and_literal(names())),
            }
        }

        // What ran, what failed and why, then the commands that finish the job, in order.
        PartlyDone { done, failed, retry, .. } => {
            let mut a = a;
            for (i, step) in done.iter().enumerate() {
                a = if i == 0 { a.fact("done", step.clone()) } else { a.cont(step.clone()) };
            }
            a = failures(a, failed);
            a = a.todo(Line::text("finish the rest with:"));
            for (i, cmd) in retry.iter().enumerate() {
                a = a.todo(Line::step(i + 1, reaching_carried(ctx, cmd)));
            }
            a
        }

        Cancelled => a
            .todo(Line::text("check the operation's result before retrying."))
            .todo(Line::step(1, api_command(ctx)).and_text("  (check whether the request went through)"))
            .todo(Line::note("a request already sent may still have completed on the server.")),

        // Git's command is the one that would have run, verbatim, so it is a step of its own. A
        // request is shown as the dry run recorded it, as data: a `gea api` command rebuilt from
        // it would be a different request wherever the rebuild falls short (a query, a web
        // route, a masked value), and it is the user's own command that sends it for real.
        DryRunWithheld { what } => {
            let a = a.todo(Line::text("no write was sent. Run the command again without --dry-run to send it."));
            let a = if what.starts_with("git ") {
                a.todo(Line::text("or run this step on its own:")).todo(Line::step(1, what.clone()))
            } else {
                withheld_request(a, what, ctx.withheld_body.as_ref())
            };
            a.todo(Line::note("a dry run stops at its first write, because later steps depend on its result."))
        }
    }
}

/// The remedy's view of a withheld request: its redacted body, as the dry-run report shows it,
/// under a line that says it is not a command. The method and whole redacted URL (query
/// included) are `what`, which the headline already shows, so they are not repeated here. A
/// masked value, whole or part of a string, in either is pointed out.
fn withheld_request(a: Advice, what: &str, body: Option<&crate::dry_run::WithheldBody>) -> Advice {
    use crate::http::redact::MASK;
    let body = body.map(crate::dry_run::WithheldBody::lines).unwrap_or_default();
    let masked = what.contains(MASK) || body.iter().any(|l| l.contains(MASK));
    let a = if body.is_empty() {
        a
    } else {
        let a = a.todo(Line::text("the body it would have sent, as data (not a command to run):"));
        body.into_iter().fold(a, |a, l| a.todo(Line::text("  ").and_literal(defanged(&l))))
    };
    if masked { a.todo(masked_note()) } else { a }
}

/// `lead`, then a `gea auth logout` command saved with a warning: a template when it shows an
/// address masked, which is not the one to type, so the reader puts theirs back first.
fn logout_line(lead: &str, command: &str) -> Line {
    if command.contains(crate::http::redact::MASK) {
        Line::text(lead).and_blank(command)
    } else {
        Line::text(lead).and_cmd(command)
    }
}

/// The note under a remedy that shows a value masked as [`MASK`](crate::http::redact::MASK):
/// the real value is the one the user's own command was given.
fn masked_note() -> Line {
    Line::note(format!(
        "where it shows {}, the real value is not shown here; use the one your command was given.",
        crate::http::redact::MASK
    ))
}

/// `s` with every [unprintable](crate::text::unprintable) character escaped: text from a request
/// body or a printed command is shown as data, and a raw escape sequence or bidi control in it
/// would reprogram or reorder the terminal reading the remedy.
fn defanged(s: &str) -> Cow<'_, str> {
    crate::text::escape_unprintable(s)
}

const RELEASES_URL: &str = "https://github.com/perfectra1n/gea/releases";
const INSTALL_SH: &str = "https://raw.githubusercontent.com/perfectra1n/gea/main/install.sh";
const INSTALL_PS1: &str = "https://raw.githubusercontent.com/perfectra1n/gea/main/install.ps1";

/// The installer command for one version, replacing the copy in `dir`.
///
/// Spelled for the platform this binary was built for, because the advice is read on the machine
/// that printed it. `dir` is `None` when the installer's own default location is the point.
fn installer_command(tag: Option<&str>, dir: Option<&std::path::Path>, windows: bool) -> String {
    if windows {
        let mut vars = String::new();
        if let Some(t) = tag {
            let _ = write!(vars, "$env:GEA_VERSION='{t}'; ");
        }
        if let Some(d) = dir {
            let _ = write!(vars, "$env:GEA_INSTALL_DIR='{}'; ", d.display());
        }
        return format!("{vars}irm {INSTALL_PS1} | iex");
    }
    let mut vars = String::new();
    if let Some(t) = tag {
        let _ = write!(vars, "GEA_VERSION={t} ");
    }
    if let Some(d) = dir {
        let _ = write!(
            vars,
            "GEA_INSTALL_DIR={} ",
            crate::dry_run::shell_word(&d.display().to_string())
        );
    }
    format!("curl -fsSL {INSTALL_SH} | {vars}sh")
}

/// The remedy for each way `gea upgrade` can stop.
///
/// Two things hold for every arm. None suggests `sudo`: the installer never uses it, and a
/// binary somebody else's tooling put in place should be updated by that tooling. And none
/// leaves the reader wondering what state they are in — every failure here happens before the
/// installed binary is touched, which the `unchanged` note says wherever a download had begun.
fn advise_upgrade(a: Advice, problem: &UpgradeProblem) -> Advice {
    use UpgradeProblem::*;
    let windows = cfg!(windows);
    let unchanged = || Line::note("the installed binary was not changed.");
    match problem {
        ReleaseList { url, cause, failure } => {
            let a = a.fact("url", url).fact("cause", cause);
            let a = match failure {
                FetchFailure::RateLimited => a.todo(Line::text(
                    "GitHub allows 60 unauthenticated requests an hour per address, and gea \
                     sends no token. Wait, or skip the list by naming a version:",
                )),
                FetchFailure::Network => a.todo(Line::text(
                    "check that api.github.com is reachable from here, or skip the list by \
                     naming a version:",
                )),
                _ => a.todo(Line::text(
                    "the answer was not a list of releases. Try again, or skip the list by \
                     naming a version:",
                )),
            };
            a.todo(Line::step(1, blank("gea upgrade v<version>")).and_text("  (asks github.com, not the API)"))
                .todo(Line::text("2. find the newest version at ").and_url(RELEASES_URL).hang(3))
                .todo(Line::note("this is a failed check, not an answer: gea may or may not be current."))
        }

        NoRelease { url, listed } => a
            .fact("url", url)
            .fact("releases listed", listed.to_string())
            .todo(Line::text(
                "no entry is tagged vX.Y.Z and published, so there is nothing to compare \
                 against. Name a version instead:",
            ))
            .todo(Line::step(1, blank("gea upgrade v<version>")))
            .todo(Line::text("2. find one at ").and_url(RELEASES_URL).hang(3)),

        Download { url, cause, failure } => {
            let a = a.fact("url", url).fact("cause", cause);
            let a = match failure {
                FetchFailure::RateLimited => a.todo(Line::text("wait a few minutes, then run it again.")),
                FetchFailure::Network => {
                    a.todo(Line::text("check that github.com is reachable from here, then run it again."))
                }
                _ => a.todo(Line::text("run it again; if it keeps failing, install from the release page.")),
            };
            a.todo(Line::step(1, "gea upgrade"))
                .todo(Line::text("2. or download by hand from ").and_url(RELEASES_URL).hang(3))
                .todo(unchanged())
        }

        UnsupportedPlatform { os, arch } => a
            .fact("platform", format!("{arch} {os}"))
            .todo(Line::text(
                "releases are built for Linux (x86_64, aarch64; glibc and musl), macOS \
                 (x86_64, aarch64) and Windows (x86_64). Build this one from source:",
            ))
            .todo(Line::step(
                1,
                "cargo install --git https://github.com/perfectra1n/gea --locked gea",
            )),

        PredatesSelfUpdate { tag, target, install_dir } => a
            .fact("release", tag)
            .fact("platform", target)
            .todo(Line::text(
                "that release publishes archives only, which `gea upgrade` does not unpack. \
                 The installer does:",
            ))
            .todo(Line::step(1, installer_command(Some(tag), Some(install_dir), windows)))
            .todo(Line::note(
                "GEA_INSTALL_DIR points the installer at this copy; without it the installer \
                 uses its own default directory.",
            ))
            .todo(unchanged()),

        NoSuchRelease { tag, target } => a
            .fact("release", tag)
            .fact("platform", target)
            .todo(Line::text(
                "either that version was never released or it has no build for this platform.",
            ))
            .todo(Line::step(1, "gea upgrade --check").and_text("  (what the newest release is)"))
            .todo(Line::text("2. every release is listed at ").and_url(RELEASES_URL).hang(3))
            .todo(unchanged()),

        ChecksumMismatch { asset, expected, actual } => a
            .fact("file", asset)
            .fact("published", expected)
            .fact("downloaded", actual)
            .todo(Line::text(
                "the bytes that arrived are not the bytes that were released, so nothing was \
                 installed. A truncated or corrupted download is the usual cause:",
            ))
            .todo(Line::step(1, "gea upgrade").and_text("  (download it again)"))
            .todo(
                Line::text("2. if it keeps happening, compare against ").and_url(RELEASES_URL).hang(3),
            )
            .todo(unchanged()),

        Unusable { asset, expected_version, cause } => a
            .fact("file", asset)
            .fact("expected", format!("gea {expected_version}"))
            .fact("cause", cause)
            .todo(Line::text(
                "the download passed its checksum but `--version` did not answer as that \
                 release should, so it was not installed.",
            ))
            .todo(Line::step(1, "gea upgrade").and_text("  (try again)"))
            .todo(Line::text("2. report it at ").and_url("https://github.com/perfectra1n/gea/issues").hang(3))
            .todo(unchanged()),

        NotWritable { dir, cause } => a
            .fact("directory", dir.display().to_string())
            .fact("cause", cause)
            .todo(Line::text(
                "whatever installed gea there should update it: a system package, a \
                 configuration manager, an administrator. To have a copy of your own instead:",
            ))
            .todo(Line::step(1, installer_command(None, None, windows)).and_text("  (installs for this user only)"))
            .todo(Line::note(
                "the installer's directory must come before this one on PATH for the new copy to be used.",
            )),

        CargoManaged { path } => a
            .fact("binary", path.display().to_string())
            .todo(Line::text(
                "cargo keeps its own record of what it installed, and replacing the file \
                 underneath it would leave that record wrong. Update through cargo:",
            ))
            .todo(Line::step(
                1,
                "cargo install --git https://github.com/perfectra1n/gea --locked gea",
            )),

        ContainerImage { path } => a
            .fact("binary", path.display().to_string())
            .todo(Line::text(
                "a change made inside a container is gone when the container exits. Pull a \
                 newer image instead:",
            ))
            .todo(Line::step(1, "docker pull ghcr.io/perfectra1n/gea:latest"))
            .todo(Line::note(
                "the image sets GEA_CONTAINER=1, which is how gea knows. `gea upgrade --check` still works here.",
            )),

        Replace { path, cause } => a
            .fact("binary", path.display().to_string())
            .fact("cause", cause)
            .todo(Line::text(
                "the new version was downloaded and verified, and the last step — moving it \
                 into place — failed.",
            ))
            .todo(Line::step(1, "gea --version").and_text("  (confirm which version is installed)"))
            .todo(Line::step(2, "gea upgrade").and_text("  (try again)")),
    }
}

/// `openssl s_client` aimed at the server's TLS endpoint. `host` is the authority the request
/// went to, so it may already carry a port: `localhost:8443` must not become
/// `localhost:8443:443`, and `-servername` takes the bare name. An IP literal gets no
/// `-servername` at all: SNI carries host names only, and `-servername [::1]` is not one.
fn s_client_command(host: &str) -> String {
    format!("{} </dev/null | head -20", s_client(host))
}

/// [`s_client_command`], filtered to the certificate authorities whose client certificates the
/// server accepts: the list OpenSSL prints, under `Acceptable client certificate CA names`, when
/// the server asks for a client certificate.
fn client_ca_command(host: &str) -> String {
    format!(
        "{} </dev/null 2>/dev/null | grep -A5 'Acceptable client certificate CA names'",
        s_client(host)
    )
}

/// `openssl s_client -connect …` for `host`, as [`s_client_command`] describes.
fn s_client(host: &str) -> String {
    let (name, port) = match crate::config::hosts::split_port(host) {
        Ok((name, Some(port))) => (name, port),
        Ok((name, None)) => (name, 443),
        Err(_) => (host, 443),
    };
    let is_ip = name.starts_with('[') || name.parse::<std::net::IpAddr>().is_ok();
    let sni = if is_ip { String::new() } else { format!(" -servername {name}") };
    format!("openssl s_client -connect {name}:{port}{sni}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::Duration;

    fn ctx() -> RequestCtx {
        RequestCtx {
            host: Some("git.example.org".into()),
            login: Some("perf3ct".into()),
            method: Some("POST".into()),
            path: Some("/api/v1/repos/perf3ct/gea/issues".into()),
            repo: Some("perf3ct/gea".into()),
            status: Some(403),
            token_source: Some(TokenSource::Keyring { entry: "gea:git.example.org".into() }),
            credential_kind: Some(CredentialKind::Pat),
            instance: None,
            hint: None,
            withheld_body: None,
            route: crate::error::Route::Api,
            unsent: false,
        }
    }

    /// Names every variant, and is **exhaustive on purpose**: adding an `ErrorKind` variant makes
    /// this match fail to compile, which forces you to add it to `all_variants` below, which makes
    /// the "every variant has a remedy" test cover it. That chain is the mechanism that stops a
    /// variant shipping with no advice.
    fn variant_name(k: &ErrorKind) -> &'static str {
        use ErrorKind::*;
        match k {
            Dns { .. } => "Dns",
            Connect { .. } => "Connect",
            Tls { .. } => "Tls",
            TlsElsewhere { .. } => "TlsElsewhere",
            RedirectTargetUnreachable { .. } => "RedirectTargetUnreachable",
            Timeout { .. } => "Timeout",
            Proxy { .. } => "Proxy",
            NoHostConfigured => "NoHostConfigured",
            UnknownHost { .. } => "UnknownHost",
            NotAuthenticated { .. } => "NotAuthenticated",
            UnknownLogin { .. } => "UnknownLogin",
            WebSessionMissing { .. } => "WebSessionMissing",
            WebSessionExpired { .. } => "WebSessionExpired",
            WebLoginFailed { .. } => "WebLoginFailed",
            WebAuthnRequired { .. } => "WebAuthnRequired",
            TokenRejected { .. } => "TokenRejected",
            OauthNotSupported { .. } => "OauthNotSupported",
            OauthAuthorizationDenied { .. } => "OauthAuthorizationDenied",
            OauthStateMismatch { .. } => "OauthStateMismatch",
            OauthCallbackUnavailable { .. } => "OauthCallbackUnavailable",
            OauthTokenExchangeFailed { .. } => "OauthTokenExchangeFailed",
            OauthRefreshFailed { .. } => "OauthRefreshFailed",
            OauthEntropyUnavailable { .. } => "OauthEntropyUnavailable",
            InsufficientScope { .. } => "InsufficientScope",
            TwoFactorRequired { .. } => "TwoFactorRequired",
            BasicAuthRefused { .. } => "BasicAuthRefused",
            SshSigning { .. } => "SshSigning",
            KeyringUnavailable { .. } => "KeyringUnavailable",
            CredFilePermissions { .. } => "CredFilePermissions",
            Warning { .. } => "Warning",
            TlsVerificationDisabled { .. } => "TlsVerificationDisabled",
            ConnectionSetting { .. } => "ConnectionSetting",
            InsecureRedirectRefused { .. } => "InsecureRedirectRefused",
            RedirectRefused { .. } => "RedirectRefused",
            NotAGitRepo => "NotAGitRepo",
            RepoNotResolved { .. } => "RepoNotResolved",
            AmbiguousRemote { .. } => "AmbiguousRemote",
            RemoteHostUnknown { .. } => "RemoteHostUnknown",
            RemoteOnSeveralHosts { .. } => "RemoteOnSeveralHosts",
            RepoNotFound { .. } => "RepoNotFound",
            ResourceNotFound { .. } => "ResourceNotFound",
            RouteNotFound { .. } => "RouteNotFound",
            HolderOrRouteNotFound { .. } => "HolderOrRouteNotFound",
            Conflict { .. } => "Conflict",
            Validation { .. } => "Validation",
            QuotaExceeded { .. } => "QuotaExceeded",
            Archived { .. } => "Archived",
            PaginationDidNotTerminate { .. } => "PaginationDidNotTerminate",
            StateConflict { .. } => "StateConflict",
            WorkTreeConflict { .. } => "WorkTreeConflict",
            ChecksPending { .. } => "ChecksPending",
            ChecksFailed { .. } => "ChecksFailed",
            RunFailed { .. } => "RunFailed",
            RunHeadMismatch { .. } => "RunHeadMismatch",
            CiFailed { .. } => "CiFailed",
            DoctorFailed { .. } => "DoctorFailed",
            CiPending { .. } => "CiPending",
            CiNoRuns { .. } => "CiNoRuns",
            StillPending { .. } => "StillPending",
            RateLimited { .. } => "RateLimited",
            Forbidden { .. } => "Forbidden",
            ServerError { .. } => "ServerError",
            UnexpectedStatus { .. } => "UnexpectedStatus",
            RedirectedWrite { .. } => "RedirectedWrite",
            RedirectTargetFailed { .. } => "RedirectTargetFailed",
            Decode { .. } => "Decode",
            Usage(_) => "Usage",
            UnknownJsonField { .. } => "UnknownJsonField",
            JqCompile { .. } => "JqCompile",
            Template { .. } => "Template",
            GitFailed { .. } => "GitFailed",
            AgitRefused { .. } => "AgitRefused",
            UpdateAvailable { .. } => "UpdateAvailable",
            Upgrade(_) => "Upgrade",
            Io(_) => "Io",
            TargetsFailed { .. } => "TargetsFailed",
            PartlyDone { .. } => "PartlyDone",
            Cancelled => "Cancelled",
            DryRunWithheld { .. } => "DryRunWithheld",
        }
    }

    /// One of every [`UpgradeProblem`], named. Exhaustive on purpose, for the reason
    /// `variant_name` is: a new problem fails to compile here until it is added to
    /// `all_upgrade_problems`, which is what puts it in front of the remedy test.
    fn upgrade_problem_name(p: &UpgradeProblem) -> &'static str {
        use UpgradeProblem::*;
        match p {
            ReleaseList { .. } => "ReleaseList",
            NoRelease { .. } => "NoRelease",
            Download { .. } => "Download",
            UnsupportedPlatform { .. } => "UnsupportedPlatform",
            PredatesSelfUpdate { .. } => "PredatesSelfUpdate",
            NoSuchRelease { .. } => "NoSuchRelease",
            ChecksumMismatch { .. } => "ChecksumMismatch",
            Unusable { .. } => "Unusable",
            NotWritable { .. } => "NotWritable",
            CargoManaged { .. } => "CargoManaged",
            ContainerImage { .. } => "ContainerImage",
            Replace { .. } => "Replace",
        }
    }

    fn all_upgrade_problems() -> Vec<UpgradeProblem> {
        use UpgradeProblem::*;
        let api = "https://api.github.com/repos/perfectra1n/gea/releases?per_page=100";
        let asset = "gea-v0.3.5-x86_64-unknown-linux-gnu";
        let url = format!("https://github.com/perfectra1n/gea/releases/download/v0.3.5/{asset}");
        vec![
            ReleaseList {
                url: api.into(),
                cause: "cannot resolve hostname api.github.com".into(),
                failure: FetchFailure::Network,
            },
            ReleaseList {
                url: api.into(),
                cause: "HTTP 403: API rate limit exceeded".into(),
                failure: FetchFailure::RateLimited,
            },
            ReleaseList {
                url: api.into(),
                cause: "the body is not a JSON list of releases".into(),
                failure: FetchFailure::Other,
            },
            NoRelease { url: api.into(), listed: 2 },
            Download { url: url.clone(), cause: "HTTP 502".into(), failure: FetchFailure::Other },
            Download {
                url: url.clone(),
                cause: "timed out waiting for github.com".into(),
                failure: FetchFailure::Network,
            },
            Download { url, cause: "HTTP 429".into(), failure: FetchFailure::RateLimited },
            UnsupportedPlatform { os: "freebsd".into(), arch: "x86_64".into() },
            PredatesSelfUpdate {
                tag: "v0.3.4".into(),
                target: "x86_64-unknown-linux-gnu".into(),
                install_dir: PathBuf::from("/home/perf3ct/.local/bin"),
            },
            NoSuchRelease { tag: "v9.9.9".into(), target: "x86_64-unknown-linux-gnu".into() },
            ChecksumMismatch {
                asset: asset.into(),
                expected: "aa".repeat(32),
                actual: "bb".repeat(32),
            },
            Unusable {
                asset: asset.into(),
                expected_version: "0.3.5".into(),
                cause: "it reported `gea 0.3.4 (Gitea API 17.0.3)`".into(),
            },
            NotWritable {
                dir: PathBuf::from("/usr/local/bin"),
                cause: "Permission denied (os error 13)".into(),
            },
            CargoManaged { path: PathBuf::from("/home/perf3ct/.cargo/bin/gea") },
            ContainerImage { path: PathBuf::from("/usr/local/bin/gea") },
            Replace {
                path: PathBuf::from("/home/perf3ct/.local/bin/gea"),
                cause: "Text file busy (os error 26)".into(),
            },
        ]
    }

    /// Every variant, with plausible data. Keep in step with `variant_name`.
    fn all_variants() -> Vec<ErrorKind> {
        use ErrorKind::*;
        vec![
            Dns { host: "git.exmaple.org".into() },
            Connect {
                host: "git.example.org".into(),
                port: 443,
                cause: "connection refused".into(),
                scheme: "https".into(),
            },
            // A refused connection and plain HTTP on a TLS port, because they give OPPOSITE
            // advice and the gate below only guarantees a runnable command for variants it is
            // actually handed.
            Tls {
                host: "172.17.0.1:39683".into(),
                cause: "received corrupt message of type InvalidContentType".into(),
                problem: TlsProblem::Plaintext,
            },
            // Every other fixture here speaks https, which is exactly why the hardcoded
            // `https://` in the refused-connection advice went unnoticed. This is the case that
            // exposes it: a plain-HTTP instance on a private address, refused.
            Connect {
                host: "192.168.1.5".into(),
                port: 8080,
                cause: "tcp connect error: Connection refused (os error 111)".into(),
                scheme: "http".into(),
            },
            Tls {
                host: "git.example.org".into(),
                cause: "invalid peer certificate: UnknownIssuer".into(),
                problem: TlsProblem::UntrustedIssuer,
            },
            Tls {
                host: "git.example.org".into(),
                cause: "invalid peer certificate: Expired".into(),
                problem: TlsProblem::Certificate,
            },
            Tls {
                host: "git.example.org".into(),
                cause: "received fatal alert: CertificateRequired".into(),
                problem: TlsProblem::ClientCertificate,
            },
            Tls {
                host: "git.example.org".into(),
                cause: "received fatal alert: ProtocolVersion".into(),
                problem: TlsProblem::Handshake,
            },
            TlsElsewhere {
                host: "objects.example.org".into(),
                cause: "invalid peer certificate: UnknownIssuer".into(),
                problem: TlsProblem::UntrustedIssuer,
            },
            TlsElsewhere {
                host: "objects.example.org".into(),
                cause: "received fatal alert: CertificateRequired".into(),
                problem: TlsProblem::ClientCertificateRequired,
            },
            RedirectTargetUnreachable {
                url: "https://objects.example-cdn.net/bucket/asset.tar.gz".into(),
                failure: Box::new(Connect {
                    host: "objects.example-cdn.net".into(),
                    port: 443,
                    cause: "connection refused".into(),
                    scheme: "https".into(),
                }),
            },
            Timeout {
                host: "git.example.org".into(),
                after: Duration::from_secs(30),
                phase: Phase::Headers,
            },
            Proxy {
                proxy: "proxy.corp:3128".into(),
                cause: "407 Proxy Authentication Required".into(),
            },
            NoHostConfigured,
            UnknownHost {
                given: "codeberg.org".into(),
                login_as: "codeberg.org".into(),
                known: vec!["git.example.org".into()],
            },
            NotAuthenticated { host: "git.example.org".into() },
            UnknownLogin {
                host: "git.example.org".into(),
                login: "bob".into(),
                known: vec!["perf3ct".into()],
            },
            WebSessionMissing { host: "git.example.org".into() },
            WebSessionExpired { host: "git.example.org".into() },
            // Both shapes: the server's message is the useful half when there is one, and its
            // absence must not produce advice with an empty fact line.
            WebLoginFailed {
                host: "git.example.org".into(),
                reason: Some("Username or password is incorrect.".into()),
            },
            WebLoginFailed { host: "git.example.org".into(), reason: None },
            WebAuthnRequired { host: "git.example.org".into() },
            TokenRejected {
                host: "git.example.org".into(),
                login: Some("perf3ct".into()),
                settings_url: "https://git.example.org/user/settings/applications".into(),
            },
            OauthNotSupported {
                host: "git.example.org".into(),
                tried: vec![
                    "/.well-known/openid-configuration".into(),
                    "/login/oauth/access_token".into(),
                ],
            },
            OauthAuthorizationDenied {
                host: "git.example.org".into(),
                error: "access_denied".into(),
                description: Some("the user denied the request".into()),
            },
            OauthStateMismatch { host: "git.example.org".into() },
            // Both shapes: they render different headlines and different facts, and the gate
            // below only guarantees a runnable command for what it is actually handed.
            OauthCallbackUnavailable {
                host: "git.example.org".into(),
                port: Some(45231),
                reason: CallbackFailure::Timeout(120),
            },
            OauthCallbackUnavailable {
                host: "git.example.org".into(),
                port: None,
                reason: CallbackFailure::Bind("permission denied".into()),
            },
            OauthTokenExchangeFailed {
                host: "git.example.org".into(),
                error: "invalid_request".into(),
                description: Some("PKCE is required for public clients".into()),
            },
            OauthRefreshFailed {
                host: "git.example.org".into(),
                login: "perf3ct".into(),
                reason: Some("invalid_grant".into()),
            },
            OauthEntropyUnavailable { cause: "Operation not permitted (os error 1)".into() },
            InsufficientScope {
                host: "git.example.org".into(),
                needed: vec!["write:issue".into()],
                have: Some(vec!["read:repository".into(), "read:issue".into()]),
                settings_url: "https://git.example.org/user/settings/applications".into(),
            },
            InsufficientScope {
                host: "git.example.org".into(),
                needed: vec!["write:issue".into()],
                have: None,
                settings_url: "https://git.example.org/user/settings/applications".into(),
            },
            InsufficientScope {
                host: "git.example.org".into(),
                needed: vec![],
                have: None,
                settings_url: "https://git.example.org/user/settings/applications".into(),
            },
            TwoFactorRequired { host: "git.example.org".into() },
            BasicAuthRefused {
                host: "git.example.org".into(),
                reason: BasicRefusal::WebAuthnEnrolled,
            },
            SshSigning {
                host: "git.example.org".into(),
                key: "/home/u/.ssh/id_rsa".into(),
                failure: SignFailure::RsaFile,
            },
            SshSigning {
                host: "git.example.org".into(),
                key: "/home/u/.ssh/id_rsa".into(),
                failure: SignFailure::AgentNoAnswer,
            },
            SshSigning {
                host: "git.example.org".into(),
                key: "SHA256:abc".into(),
                failure: SignFailure::ClockSkew { ahead_secs: -45 },
            },
            KeyringUnavailable { cause: KeyringCause::NoBackend },
            KeyringUnavailable { cause: KeyringCause::Timeout },
            CredFilePermissions {
                path: PathBuf::from("/home/u/.config/gea/hosts.toml"),
                mode: 0o644,
            },
            TlsVerificationDisabled { source: InsecureSource::Flag },
            TlsVerificationDisabled {
                source: InsecureSource::Setting {
                    host: crate::config::HostKey::parse("git.example.org").unwrap(),
                },
            },
            ConnectionSetting {
                host: "git.example.org".into(),
                key: crate::config::InstanceKey::CaFile,
                path: Some(PathBuf::from("/etc/ca.pem")),
                reason: "cannot read it: No such file or directory (os error 2)".into(),
            },
            InsecureRedirectRefused {
                from: "https://git.example.org:443".into(),
                to: "https://elsewhere.example:443".into(),
                source: InsecureSource::Flag,
            },
            RedirectRefused {
                reason: RedirectRefusal::TooMany { limit: 10 },
                location: "https://git.example.org/user/login?redirect_to=%2F".into(),
            },
            RedirectRefused {
                reason: RedirectRefusal::NotHttp { scheme: "file".into() },
                location: "file:///etc/gitea/app.ini".into(),
            },
            RedirectRefused {
                reason: RedirectRefusal::Downgrade,
                location: "http://objects.example.org/bucket/asset.tar.gz".into(),
            },
            RedirectRefused {
                reason: RedirectRefusal::Signed { renamed: None },
                location: "https://git.example.org/api/v1/user/emails".into(),
            },
            RedirectRefused {
                reason: RedirectRefusal::Signed { renamed: Some("perf3ct/new".parse().unwrap()) },
                location: "https://git.example.org/api/v1/repos/perf3ct/new".into(),
            },
            NotAGitRepo,
            RepoNotResolved {
                tried: vec![
                    Attempt::new("-R/--repo", "not given"),
                    Attempt::new("GEA_REPO", "not set"),
                    Attempt::new("git remotes", "none configured"),
                ],
            },
            AmbiguousRemote {
                candidates: vec![
                    RemoteCandidate {
                        remote: "fork".into(),
                        host: "git.example.org".into(),
                        slug: "me/gea".into(),
                    },
                    RemoteCandidate {
                        remote: "mirror".into(),
                        host: "codeberg.org".into(),
                        slug: "perf3ct/gea".into(),
                    },
                ],
            },
            RemoteHostUnknown {
                remote: "origin".into(),
                host: "work-forge".into(),
                ssh_alias_for: None,
            },
            RemoteHostUnknown {
                remote: "origin".into(),
                host: "work-forge".into(),
                ssh_alias_for: Some("git.example.org".into()),
            },
            RemoteOnSeveralHosts {
                remote: "origin".into(),
                endpoint: "git.example.org".into(),
                hosts: vec!["git.example.org:3000".into(), "git.example.org:4000".into()],
            },
            RepoNotFound {
                slug: "perf3ct/gea".into(),
                host: "git.example.org".into(),
                login: Some("perf3ct".into()),
                probed: true,
                server_message: None,
            },
            // The probe was off, so a body that named the missing thing landed here instead of
            // on `ResourceNotFound`. It must still reach the user — and the headline must not
            // announce a repository nobody looked for.
            RepoNotFound {
                slug: "perf3ct/gea".into(),
                host: "git.example.org".into(),
                login: Some("perf3ct".into()),
                probed: false,
                server_message: Some(
                    "could not find 'no-such-branch' to be a commit, branch or tag".into(),
                ),
            },
            // The same unchecked case with a silent server: the remedy is still the check that
            // was skipped, not a list of causes for a repository nobody ruled out.
            RepoNotFound {
                slug: "perf3ct/gea".into(),
                host: "git.example.org".into(),
                login: Some("perf3ct".into()),
                probed: false,
                server_message: None,
            },
            ResourceNotFound {
                kind: Resource::PullRequest,
                id: "4212".into(),
                slug: Some(RepoSlug::new("perf3ct", "gea")),
                org: None,
                server_message: None,
            },
            // The collection: no identifier in the path, and the server said why.
            ResourceNotFound {
                kind: Resource::PullRequest,
                id: String::new(),
                slug: Some(RepoSlug::new("perf3ct", "gea")),
                org: None,
                server_message: Some(
                    "could not find 'no-such-branch' to be a commit, branch or tag".into(),
                ),
            },
            // The same, with a server that said nothing usable — the remedy must not claim a
            // message is printed above when none is.
            ResourceNotFound {
                kind: Resource::PullRequest,
                id: String::new(),
                slug: Some(RepoSlug::new("perf3ct", "gea")),
                org: None,
                server_message: None,
            },
            ResourceNotFound {
                kind: Resource::Package,
                id: String::new(),
                slug: None,
                org: None,
                server_message: None,
            },
            RouteNotFound {
                method: "POST".into(),
                path: "/api/v1/repos/perf3ct/gea/actions/runs/12/rerun".into(),
                instance: Some("gitea 7.0.0".into()),
            },
            HolderOrRouteNotFound {
                kind: Resource::User,
                id: "alice".into(),
                method: "GET".into(),
                path: "/api/v1/users/alice/heatmap".into(),
                instance: Some("gitea 7.0.0".into()),
            },
            Conflict {
                server_message: "The pull request is not mergeable: base branch has been updated"
                    .into(),
            },
            Validation {
                fields: vec![FieldError {
                    field: Some("title".into()),
                    message: "can't be blank".into(),
                }],
                server_message: None,
            },
            Validation {
                fields: vec![],
                server_message: Some("user does not exist [name: nope]".into()),
            },
            QuotaExceeded {
                server_message: "quota exceeded for size:assets".into(),
                uploading: Some("gea-v1.2.3-linux.tar.gz".into()),
            },
            Archived { slug: "perf3ct/gea".into(), host: "git.example.org".into() },
            StateConflict {
                resource: Some("pull request 4212".into()),
                state: None,
                server_message: "The head branch is behind the base branch".into(),
            },
            // The porcelain path: the command already fetched the pull request, so it knows the
            // state and there is no server message to quote.
            StateConflict {
                resource: Some("pull request 4212".into()),
                state: Some("closed".into()),
                server_message: String::new(),
            },
            WorkTreeConflict {
                resource: Some("branch main".into()),
                state: Some("in conflict".into()),
                found: "main was moved, but the changes are now conflicts in f.txt".into(),
            },
            ChecksPending {
                repo: Some(RepoSlug::new("perf3ct", "gea").into()),
                subject: CheckSubject::PullRequest { index: "4212".into() },
                pending: vec!["build / test (pull_request)".into()],
            },
            ChecksPending { repo: None, subject: CheckSubject::PullRequest { index: "4212".into() }, pending: vec![] },
            ChecksFailed {
                repo: Some(RepoSlug::new("perf3ct", "gea").into()),
                subject: CheckSubject::PullRequest { index: "4212".into() },
                failed: vec![FailedCheck::new(
                    "build / test (pull_request)",
                    Some("https://ci.example.org/runs/9".into()),
                )],
            },
            // A check that published no URL: the advice must not tell the reader to open one.
            ChecksFailed {
                repo: None,
                subject: CheckSubject::PullRequest { index: "4212".into() },
                failed: vec![FailedCheck::new("lint", None)],
            },
            ChecksFailed { repo: None, subject: CheckSubject::PullRequest { index: "4212".into() }, failed: vec![] },
            RunFailed {
                repo: Some(RepoSlug::new("perf3ct", "gea").into()),
                run: "918".into(),
                conclusion: "failure".into(),
                failed_jobs: vec!["test (ubuntu-latest)".into()],
                url: Some("https://git.example.org/perf3ct/gea/actions/runs/918".into()),
            },
            RunFailed {
                repo: None,
                run: "918".into(),
                conclusion: String::new(),
                failed_jobs: vec![],
                url: None,
            },
            RunHeadMismatch {
                repo: Some(RepoSlug::new("perf3ct", "gea").into()),
                run: "918".into(),
                run_sha: "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed".into(),
                expected: "0000000c0ffee0ddba11f00dfeedface0b5e55ed".parse().expect("a whole commit id"),
            },
            CiFailed {
                repo: Some(RepoSlug::new("perf3ct", "gea").into()),
                target: Some("2626".into()),
                sha: "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed".parse().expect("a whole commit id"),
                failed: vec![FailedRun::new(
                    6442,
                    "ci.yml",
                    "failure",
                    vec!["Fast Checks".into()],
                    Some("https://git.example.org/perf3ct/gea/actions/runs/6442".into()),
                )],
                note: None,
            },
            // "Here": no target, so the advice must not print a stray positional.
            CiFailed {
                repo: None,
                target: None,
                sha: "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed".parse().expect("a whole commit id"),
                failed: vec![],
                note: None,
            },
            CiPending {
                repo: Some(RepoSlug::new("perf3ct", "gea").into()),
                target: Some("main".into()),
                sha: "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed".parse().expect("a whole commit id"),
                pending: vec!["ci.yml".into(), "release.yml".into()],
                note: None,
            },
            CiPending {
                repo: None,
                target: None,
                sha: "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed".parse().expect("a whole commit id"),
                pending: vec![],
                note: None,
            },
            CiNoRuns {
                repo: Some(RepoSlug::new("perf3ct", "gea").into()),
                target: Some("main".into()),
                sha: "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed".parse().expect("a whole commit id"),
                workflow: Some("ci.yml".into()),
                note: None,
            },
            CiNoRuns {
                repo: None,
                target: None,
                sha: "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed".parse().expect("a whole commit id"),
                workflow: None,
                note: None,
            },
            StillPending {
                what: "run 6442".into(),
                waited: Duration::from_secs(600),
                resume: Command::new("run watch 6442 -R perf3ct/gea --timeout 10m"),
            },
            PaginationDidNotTerminate { pages: 10_000, items: 500_000 },
            RateLimited {
                host: "git.example.org".into(),
                retry_after: Some(Duration::from_secs(30)),
            },
            Forbidden { server_message: "user is not a collaborator on this repository".into() },
            ServerError { status: 502, server_message: "upstream connect error".into() },
            RedirectedWrite {
                method: "POST".into(),
                status: 303,
                location: "http://localhost:3000/api/v1/repos/o/r/issues/5".into(),
                why: WriteStop::AnsweredOffTheApi,
                see: None,
            },
            RedirectedWrite {
                method: "POST".into(),
                status: 303,
                location: "https://git.example.org/api/v1/repos/o/r/issues/5".into(),
                why: WriteStop::ConfirmedAnswerUnread,
                see: Some("api repos/o/r/issues/5 --login alice".into()),
            },
            RedirectedWrite {
                method: "POST".into(),
                status: 301,
                location: "https://git.example.org/api/v1/repos/o/new/issues".into(),
                why: WriteStop::BodyNotResendable,
                see: None,
            },
            RedirectedWrite {
                method: "PUT".into(),
                status: 308,
                location: "https://other.example/api/v1/x".into(),
                why: WriteStop::LeftTheInstance,
                see: None,
            },
            RedirectTargetFailed {
                host: "objects.example".into(),
                url: "https://objects.example/blob".into(),
                status: 403,
                body_excerpt: "AccessDenied".into(),
                site: HopSite::Elsewhere,
                next: None,
            },
            RedirectTargetFailed {
                host: "objects.example".into(),
                url: "https://objects.example/blob".into(),
                status: 503,
                body_excerpt: "SlowDown".into(),
                site: HopSite::Elsewhere,
                next: None,
            },
            RedirectTargetFailed {
                host: "gitea.example.org".into(),
                url: "https://gitea.example.org/api/v1/repos/o/r".into(),
                status: 404,
                body_excerpt: "".into(),
                site: HopSite::Api,
                next: None,
            },
            RedirectTargetFailed {
                host: "sso.example".into(),
                url: "https://sso.example/login".into(),
                status: 200,
                body_excerpt: "(not shown)".into(),
                site: HopSite::Elsewhere,
                next: None,
            },
            RedirectTargetFailed {
                host: "cdn.example".into(),
                url: "https://cdn.example/x".into(),
                status: 302,
                body_excerpt: "".into(),
                site: HopSite::Elsewhere,
                next: Some("http://cdn.example/x".into()),
            },
            RedirectedWrite {
                method: "DELETE".into(),
                status: 302,
                location: "https://git.example.org/user/login".into(),
                why: WriteStop::OffTheApi,
                see: None,
            },
            UnexpectedStatus { status: 418, body_excerpt: "I'm a teapot".into() },
            Decode {
                pointer: "/items/3/head/repo/owner".into(),
                expected: "invalid type: null, expected a string".into(),
                body_excerpt: r#"[{"head":{"repo":{"owner":null}}}]"#.into(),
            },
            Usage("--limit expects a positive integer".into()),
            UnknownJsonField {
                given: "titel".into(),
                available: vec!["number".into(), "title".into(), "state".into()],
                suggest: Some("title".into()),
            },
            JqCompile {
                expr: ".[] | .titel".into(),
                message: "undefined variable".into(),
                col: Some(6),
            },
            Template { message: "unknown helper \"tablerowx\"".into(), line: 3 },
            GitFailed {
                command: "git push origin HEAD:refs/for/main/my-topic".into(),
                stderr: "remote: Permission to perf3ct/gea.git denied.\nfatal: unable to access 'https://git.example.org/perf3ct/gea.git/': The requested URL returned error: 403"
                    .into(),
                status: Some(128),
            },
            GitFailed {
                command: "git rev-parse --abbrev-ref HEAD".into(),
                stderr: String::new(),
                status: None,
            },
            AgitRefused {
                refspec: "HEAD:refs/for/main/fix-parser".into(),
                remedy: AgitRemedy::ForcePush,
                stderr: "! [remote rejected] HEAD -> refs/for/main/fix-parser (non-fast-forward)"
                    .into(),
            },
            AgitRefused {
                refspec: "HEAD:refs/for/main/fix-parser".into(),
                remedy: AgitRemedy::PushOptionsDisabled,
                stderr: "fatal: the receiving end does not support push options".into(),
            },
            AgitRefused {
                refspec: "HEAD:refs/for/main/fix-parser".into(),
                remedy: AgitRemedy::TopicRequired,
                stderr: "remote: Gitea: topic is required".into(),
            },
            AgitRefused {
                refspec: "HEAD:refs/for/main/fix-parser".into(),
                remedy: AgitRemedy::Unrecognised,
                stderr: String::new(),
            },
            DoctorFailed { failed: 1, total: 11, rerun: command_with("doctor", &[], None, None) },
            UpdateAvailable { current: "0.3.4".into(), latest: "0.3.5".into() },
            Io(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "permission denied")),
            TargetsFailed {
                phase: TargetsPhase::Act,
                failed: vec![
                    ("4".into(), crate::error::StepFailure::from("issue #4 was not found in perf3ct/gea")),
                    ("7".into(), crate::error::StepFailure::from("the server answered 403: permission denied")),
                ],
                total: 3,
                retry: None,
                retry_note: None,
            },
            TargetsFailed {
                phase: TargetsPhase::Check,
                failed: vec![("4".into(), crate::error::StepFailure::from("issue #4 was not found in perf3ct/gea"))],
                total: 3,
                retry: Some(Command::new("issue delete 1 4 7")),
                retry_note: None,
            },
            PartlyDone {
                what: "acme/x was created".into(),
                done: vec!["clone it into x".into()],
                failed: vec![("give team devs access".into(), "the server answered 403".into())],
                retry: vec![Command::new("raw repo add-team acme x devs").into()],
            },
            Cancelled,
            DryRunWithheld { what: "POST https://git.example.org/api/v1/repos/o/r/issues".into() },
        ]
        .into_iter()
        .chain(all_upgrade_problems().into_iter().map(Upgrade))
        .chain(
            all_warning_fixes()
                .into_iter()
                .map(|fix| Warning { problem: format!("{} needs fixing", fix_name(&fix)), fix }),
        )
        .collect()
    }

    /// One of every [`WarningFix`], named. Exhaustive on purpose, for the reason `variant_name`
    /// is: a new fix fails to compile here until it is added to `all_warning_fixes`, which is
    /// what puts it in front of the remedy test and the generic-help test.
    fn fix_name(f: &WarningFix) -> &'static str {
        use WarningFix::*;
        match f {
            RemoveCredentials { .. } => "RemoveCredentials",
            LogOut(_) => "LogOut",
            RemoveCredentialsOrEntry { .. } => "RemoveCredentialsOrEntry",
            ReplaceAlias { .. } => "ReplaceAlias",
            RenameAlias { .. } => "RenameAlias",
            CorrectAlias { .. } => "CorrectAlias",
            LogInAs { .. } => "LogInAs",
            SavedAs { .. } => "SavedAs",
            Unset(_) => "Unset",
            SetOneOf { .. } => "SetOneOf",
            UpgradeOrDelete { .. } => "UpgradeOrDelete",
            SaveAsHttps { .. } => "SaveAsHttps",
            SetOrDropHeader { .. } => "SetOrDropHeader",
            SetAgain { .. } => "SetAgain",
            KeepOnOne { .. } => "KeepOnOne",
            SetCertFirst { .. } => "SetCertFirst",
            NotConfigurable { .. } => "NotConfigurable",
            NameTheInstance { .. } => "NameTheInstance",
            SetTheClock { .. } => "SetTheClock",
        }
    }

    fn all_warning_fixes() -> Vec<WarningFix> {
        use WarningFix::*;
        vec![
            RemoveCredentials {
                masked: "https://<redacted>@git.example.org".into(),
                host: "git.example.org".into(),
                path: PathBuf::from("/home/u/.config/gea/hosts.toml"),
            },
            LogOut(vec![
                "gea auth logout --host 'not a host' --login alice".into(),
                "gea auth logout --host 'not a host' --login bob".into(),
            ]),
            RemoveCredentialsOrEntry {
                masked: "https://<redacted>@git.example.org".into(),
                path: PathBuf::from("/home/u/.config/gea/hosts.toml"),
                logout: vec![
                    "gea auth logout --host 'https://<redacted>@git.example.org' --login a".into(),
                ],
            },
            ReplaceAlias { file: "my aliases.toml".into() },
            RenameAlias {
                name: "doctor".into(),
                to: "doctor-alias".into(),
                expansion: "pr list".into(),
            },
            CorrectAlias { name: "co".into(), file: "-".into() },
            LogInAs { asked: "alice".into(), host: "git.example.org".into(), with: Proof::Token },
            // Each proof has its own advice, and the key one has blanks the template test checks.
            LogInAs { asked: "alice".into(), host: "git.example.org".into(), with: Proof::SshKey },
            Unset(vec!["GEA_TOKEN".into(), "GITEA_TOKEN".into()]),
            SetOneOf {
                var: "GEA_CREDENTIAL_STORE".into(),
                values: vec!["keyring".into(), "file".into(), "env".into()],
            },
            UpgradeOrDelete { path: PathBuf::from("/home/u/.config/gea/config.toml") },
            SaveAsHttps { host: "https://git.example.org".into() },
            SetAgain { key: crate::config::InstanceKey::CaFile, host: "git.example.org".into() },
            KeepOnOne {
                key: crate::config::InstanceKey::SshHost,
                hosts: vec!["a.example".into(), "b.example".into()],
            },
            SetCertFirst { host: "git.example.org".into() },
            NotConfigurable { header: "authorization".into(), host: "git.example.org".into() },
            SavedAs { host: "git.example.org".into() },
            SetOrDropHeader {
                var: "PROXY_TOKEN".into(),
                header: "x-proxy".into(),
                host: "git.example.org".into(),
            },
            NameTheInstance { var: "GEA_TOKEN".into(), host: "git.example.org".into() },
            SetTheClock { host: "git.example.org".into() },
        ]
    }

    /// Bug this prevents: a [`WarningFix`] added without a fixture, which the remedy test would
    /// then never render.
    #[test]
    fn every_warning_fix_is_put_in_front_of_the_remedy_test() {
        let named: std::collections::BTreeSet<&str> =
            all_warning_fixes().iter().map(fix_name).collect();
        assert_eq!(named.len(), 19, "a fix has no fixture in all_warning_fixes: {named:?}");
    }

    /// Bug this prevents: a problem whose remedy is the generic `gea --help`, which names no fix.
    /// Only a usage error, the one variant about how gea was invoked, may offer it; a warning
    /// built as one is rendered without it (see the warning writer in the binary).
    #[test]
    fn only_a_usage_error_offers_the_generic_help() {
        for kind in all_variants() {
            let name = variant_name(&kind);
            let usage = matches!(kind, ErrorKind::Usage(_));
            let text = render(&Error::new(kind), Color::Never);
            assert_eq!(text.contains("gea --help"), usage, "{name}: {text}");
        }
    }

    /// Bug this prevents: an [`UpgradeProblem`] added without a fixture. `Upgrade(_)` is one
    /// `ErrorKind` variant, so the remedy test would stay green having rendered only the
    /// problems somebody remembered to list.
    #[test]
    fn every_upgrade_problem_is_put_in_front_of_the_remedy_test() {
        let named: std::collections::BTreeSet<&str> =
            all_upgrade_problems().iter().map(upgrade_problem_name).collect();
        assert_eq!(named.len(), 12, "a problem has no fixture in all_upgrade_problems: {named:?}");
    }

    /// Bug this prevents: advice that reaches for root. The installer never uses `sudo`, and a
    /// binary in a directory this user cannot write was put there by something that should be
    /// the one to update it.
    #[test]
    fn no_upgrade_advice_suggests_sudo() {
        for problem in all_upgrade_problems() {
            let name = upgrade_problem_name(&problem);
            let text = snap(ErrorKind::Upgrade(problem), RequestCtx::default());
            assert!(!text.contains("sudo"), "{name}: {text}");
        }
    }

    /// Bug this prevents: a failed check being read as an answer. Whatever stopped the release
    /// list from being read, the message has to offer the route that does not need the list.
    #[test]
    fn a_failed_release_list_always_offers_an_explicit_version() {
        for problem in all_upgrade_problems() {
            if !matches!(
                problem,
                UpgradeProblem::ReleaseList { .. } | UpgradeProblem::NoRelease { .. }
            ) {
                continue;
            }
            let text = snap(ErrorKind::Upgrade(problem), RequestCtx::default());
            assert!(text.contains("gea upgrade v<version>"), "{text}");
            assert!(!text.contains("up to date"), "{text}");
        }
    }

    /// The installer line has to replace the copy that is running, which is not necessarily in
    /// the installer's default directory, and has to survive a directory with a space in it.
    #[test]
    fn the_installer_command_pins_the_version_and_the_directory() {
        let dir = PathBuf::from("/opt/my tools/bin");
        assert_eq!(
            installer_command(Some("v0.3.4"), Some(&dir), false),
            format!(
                "curl -fsSL {INSTALL_SH} | GEA_VERSION=v0.3.4 GEA_INSTALL_DIR='/opt/my tools/bin' sh"
            )
        );
        assert_eq!(installer_command(None, None, false), format!("curl -fsSL {INSTALL_SH} | sh"));
        let win = installer_command(Some("v0.3.4"), None, true);
        assert_eq!(win, format!("$env:GEA_VERSION='v0.3.4'; irm {INSTALL_PS1} | iex"));
    }

    /// With one host configured, an unknown SSH host is most likely an alias for it, and the
    /// first remedy is the line that names it.
    #[test]
    fn remote_host_unknown_suggests_ssh_host_with_one_host() {
        let text = snap(
            ErrorKind::RemoteHostUnknown {
                remote: "origin".into(),
                host: "work-forge".into(),
                ssh_alias_for: Some("git.example.org".into()),
            },
            RequestCtx::default(),
        );
        let ssh_host = text.find("gea config set ssh_host work-forge --host git.example.org");
        let set_default = text.find("gea repo set-default");
        assert!(ssh_host.is_some() && ssh_host < set_default, "{text}");
        insta::assert_snapshot!(text);
    }

    #[test]
    fn snapshot_update_available() {
        insta::assert_snapshot!(snap(
            ErrorKind::UpdateAvailable { current: "0.3.4".into(), latest: "0.3.5".into() },
            RequestCtx::default()
        ));
    }

    #[test]
    fn snapshot_upgrade_release_list_rate_limited() {
        insta::assert_snapshot!(snap(
            ErrorKind::Upgrade(UpgradeProblem::ReleaseList {
                url: "https://api.github.com/repos/perfectra1n/gea/releases?per_page=100".into(),
                cause: "HTTP 403: API rate limit exceeded for 203.0.113.7".into(),
                failure: FetchFailure::RateLimited,
            }),
            RequestCtx::default()
        ));
    }

    #[cfg(not(windows))]
    #[test]
    fn snapshot_upgrade_predates_self_update() {
        insta::assert_snapshot!(snap(
            ErrorKind::Upgrade(UpgradeProblem::PredatesSelfUpdate {
                tag: "v0.3.4".into(),
                target: "x86_64-unknown-linux-gnu".into(),
                install_dir: PathBuf::from("/home/perf3ct/.local/bin"),
            }),
            RequestCtx::default()
        ));
    }

    #[test]
    fn snapshot_upgrade_checksum_mismatch() {
        insta::assert_snapshot!(snap(
            ErrorKind::Upgrade(UpgradeProblem::ChecksumMismatch {
                asset: "gea-v0.3.5-x86_64-unknown-linux-gnu".into(),
                expected: "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08".into(),
                actual: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".into(),
            }),
            RequestCtx::default()
        ));
    }

    #[cfg(not(windows))]
    #[test]
    fn snapshot_upgrade_not_writable() {
        insta::assert_snapshot!(snap(
            ErrorKind::Upgrade(UpgradeProblem::NotWritable {
                dir: PathBuf::from("/usr/local/bin"),
                cause: "Permission denied (os error 13)".into(),
            }),
            RequestCtx::default()
        ));
    }

    /// Every variant's exit code, as one table a reviewer can read in a diff.
    ///
    /// `exit_code` has no catch-all arm, so a new variant does not compile until it is placed in
    /// a bucket; this snapshot is where that placement becomes visible, next to every other.
    #[test]
    fn every_variant_has_a_pinned_exit_code() {
        let mut table = String::new();
        for kind in all_variants() {
            let name = match &kind {
                // One variant, many codes: name the problem, which is what decides it.
                ErrorKind::Upgrade(problem) => {
                    let debug = format!("{problem:?}");
                    let inner = debug.split([' ', '{', '(']).next().unwrap_or_default().to_owned();
                    format!("Upgrade({inner})")
                }
                other => variant_name(other).to_owned(),
            };
            table.push_str(&format!("{name:<28} {}\n", kind.exit_code()));
        }
        insta::assert_snapshot!(table);
    }

    /// Bug this prevents: one broken header answered with `config unset headers`, which takes
    /// the working ones (an access proxy's id and secret) with it.
    #[test]
    fn a_broken_header_is_removed_alone() {
        let kind = ErrorKind::ConnectionSetting {
            host: "git.example.org".into(),
            key: crate::config::InstanceKey::Headers,
            path: None,
            reason: "x-bad is not a valid header value".into(),
        };
        let err = Error { kind: Box::new(kind), ctx: Box::new(ctx()) };
        let text = render(&err, Color::Never);
        assert!(!text.contains("config unset headers"), "{text}");
        assert!(text.contains("gea config set headers 'NAME:' --host git.example.org"), "{text}");
    }

    /// Bug this prevents: a TLS failure on the host a redirect led to (object storage) blaming
    /// the instance and offering its `ca_file`/`client_cert`, which never reach that host.
    #[test]
    fn a_tls_failure_off_the_instance_names_that_host_and_not_the_instance_settings() {
        for problem in [TlsProblem::UntrustedIssuer, TlsProblem::ClientCertificateRequired] {
            let kind = ErrorKind::TlsElsewhere {
                host: "objects.example.org".into(),
                cause: "x".into(),
                problem,
            };
            let err = Error { kind: Box::new(kind), ctx: Box::new(ctx()) };
            let text = render(&err, Color::Never);
            assert!(text.contains("objects.example.org"), "{text}");
            assert!(!text.contains("gea config set"), "{text}");
        }
    }

    /// **The test that stops a variant shipping without a remedy.**
    ///
    /// Every `ErrorKind` must render a "what to do:" section containing at least one literal
    /// runnable command. Without this, the natural failure mode of adding a variant is a message
    /// that describes a problem and offers nothing.
    ///
    /// Run twice: once for an error about a request, and once with no request path at all, as
    /// for a conflict gea found itself, where a step about "the request" would name nothing.
    #[test]
    fn every_variant_renders_a_what_to_do_section_with_a_runnable_command() {
        let unsent = RequestCtx { path: None, method: None, status: None, ..ctx() };
        for (kind, ctx) in all_variants()
            .into_iter()
            .map(|k| (k, ctx()))
            .chain(all_variants().into_iter().map(|k| (k, unsent.clone())))
        {
            let name = variant_name(&kind);
            let advice = advise(&kind, &ctx);
            assert!(!advice.todo.is_empty(), "{name}: no 'what to do' section");
            // The one exception: a dry run's withheld request. Its remedy is the user's own
            // command without --dry-run, which gea does not have verbatim, and the request is
            // shown as data because a command rebuilt from it would be a different request.
            // So too a listing that never ended with no request to name: its remedy is the
            // user's own command with --limit.
            // And several targets' failure when the command could not be named: its remedy is
            // the user's own command, whole or with only the failed targets, said in words.
            let own_command = matches!(
                kind,
                ErrorKind::DryRunWithheld { .. } | ErrorKind::TargetsFailed { retry: None, .. }
            ) || (ctx.path.is_none()
                && matches!(kind, ErrorKind::PaginationDidNotTerminate { .. }));
            if !own_command {
                assert!(
                    advice.todo.iter().any(Line::has_command),
                    "{name}: 'what to do' has no literal runnable command"
                );
            }

            let err = Error { kind: Box::new(kind), ctx: Box::new(ctx.clone()) };
            let text = render(&err, Color::Never);
            assert!(text.starts_with("error: "), "{name}: {text}");
            assert!(text.contains("what to do:"), "{name}: {text}");
            if ctx.path.is_none() {
                assert!(!text.contains("the request acted on"), "{name}: {text}");
            }
        }
    }

    /// Bug this prevents: a warning ending in the generic `gea --help`, which clears none of
    /// them. Each names its own fix: the file to remove a saved name's credentials from, every
    /// logout that removes an entry, the import to run again, the login to make, the variables
    /// to unset, the upgrade that applies unknown keys.
    #[test]
    fn a_warning_renders_its_own_fix() {
        let render_fix = |fix: WarningFix| {
            let kind = ErrorKind::Warning { problem: "p".into(), fix };
            let text = render(&Error::new(kind), Color::Never);
            assert!(!text.contains("gea --help"), "{text}");
            text
        };
        let text = render_fix(WarningFix::RemoveCredentials {
            masked: "https://<redacted>@git.example.org".into(),
            host: "git.example.org".into(),
            path: PathBuf::from(
                "/a/long/enough/path/to/push/this/line/past/eighty/columns/hosts.toml",
            ),
        });
        assert!(!text.contains("gea --help"), "{text}");
        assert!(
            text.ends_with(
                "what to do:\n  remove the credentials from `https://<redacted>@git.example.org` \
                 in /a/long/enough/path/to/push/this/line/past/eighty/columns/hosts.toml\n  \
                 a token belongs in gea auth login --host git.example.org"
            ),
            "{text}"
        );
        // The host is a word of a command, quoted as one: an IPv6 literal's brackets are a glob.
        let text = render_fix(WarningFix::RemoveCredentials {
            masked: "https://<redacted>@[::1]:3000".into(),
            host: "[::1]:3000".into(),
            path: PathBuf::from("/h/hosts.toml"),
        });
        assert!(text.ends_with("gea auth login --host '[::1]:3000'"), "{text}");
        let text = render_fix(WarningFix::RemoveCredentialsOrEntry {
            masked: "https://<redacted>@git.example.org".into(),
            path: PathBuf::from("/h/hosts.toml"),
            logout: vec![
                "gea auth logout --host 'https://<redacted>@git.example.org' --login a".into(),
                "gea auth logout --host 'https://<redacted>@git.example.org' --login b".into(),
            ],
        });
        assert!(!text.contains("gea --help"), "{text}");
        assert!(
            text.ends_with(
                "what to do:\n  remove the credentials from `https://<redacted>@git.example.org` \
                 in /h/hosts.toml\n  or remove the entry with \
                 gea auth logout --host 'https://<redacted>@git.example.org' --login a\n  \
                 and gea auth logout --host 'https://<redacted>@git.example.org' --login b"
            ),
            "{text}"
        );
        let text = render_fix(WarningFix::LogOut(vec![
            "gea auth logout --host 'not a host' --login alice".into(),
            "gea auth logout --host 'not a host' --login bob".into(),
        ]));
        assert!(!text.contains("gea --help"), "{text}");
        assert!(
            text.ends_with(
                "what to do:\n  rename or remove the entry with \
                 gea auth logout --host 'not a host' --login alice\n  \
                 and gea auth logout --host 'not a host' --login bob"
            ),
            "{text}"
        );
        let ends = |fix: WarningFix, todo: &str| {
            let text = render_fix(fix);
            assert!(text.ends_with(&format!("what to do:\n{todo}")), "{text}");
        };
        ends(
            WarningFix::ReplaceAlias { file: "my aliases.toml".into() },
            "  replace it with gea alias import --clobber 'my aliases.toml'",
        );
        // Stdin was read once, so importing `-` again would read nothing: the input is saved
        // to a file first, and that file imported.
        ends(
            WarningFix::ReplaceAlias { file: "-".into() },
            "  stdin is read once: save the same input to a file, then replace it with\n  \
             gea alias import --clobber aliases.toml",
        );
        ends(
            WarningFix::RenameAlias {
                name: "doctor".into(),
                to: "doctor-alias".into(),
                expansion: "pr list".into(),
            },
            "  save it under another name, then remove this one:\n  \
             1. gea alias set doctor-alias 'pr list'\n  2. gea alias delete doctor",
        );
        ends(
            WarningFix::CorrectAlias { name: "co".into(), file: "aliases.toml".into() },
            "  correct co in aliases.toml, then gea alias import aliases.toml",
        );
        ends(
            WarningFix::CorrectAlias { name: "co".into(), file: "-".into() },
            "  correct co in what was read from stdin, then gea alias import -",
        );
        ends(
            WarningFix::LogInAs {
                asked: "alice".into(),
                host: "git.example.org".into(),
                with: Proof::Token,
            },
            "  to log in as alice, use a token alice created:\n  gea auth login --host git.example.org",
        );
        ends(
            WarningFix::LogInAs {
                asked: "alice".into(),
                host: "git.example.org".into(),
                with: Proof::SshKey,
            },
            "  to log in as alice, sign with one of alice's keys; list the agent's:\n  \
             ssh-add -l\n  then: gea auth login --ssh-agent-key SHA256:… --host git.example.org\n  \
             or, for a key file: gea auth login --ssh-key FILE --host git.example.org",
        );
        // The host as one shell word, so the command pastes whatever the saved name is.
        ends(
            WarningFix::LogInAs {
                asked: "alice".into(),
                host: "git.example.org/my gitea".into(),
                with: Proof::Token,
            },
            "  to log in as alice, use a token alice created:\n  \
             gea auth login --host 'git.example.org/my gitea'",
        );
        ends(
            WarningFix::Unset(vec!["GEA_TOKEN".into(), "GITEA_TOKEN".into()]),
            "  only the shell that set it can clear it: unset GEA_TOKEN GITEA_TOKEN",
        );
        ends(
            WarningFix::SetOneOf {
                var: "GEA_CREDENTIAL_STORE".into(),
                values: vec!["keyring".into(), "file".into()],
            },
            "  set it to one of the values gea reads: export GEA_CREDENTIAL_STORE=<keyring|file>",
        );
        ends(
            WarningFix::NameTheInstance { var: "GEA_TOKEN".into(), host: "git.example.org".into() },
            "  to send $GEA_TOKEN to git.example.org, name that instance for it: \
             export GEA_HOST=git.example.org",
        );
        ends(
            WarningFix::UpgradeOrDelete { path: PathBuf::from("/home/u/config.toml") },
            "  a newer gea applies them: gea upgrade\n  or delete them from /home/u/config.toml",
        );
        ends(
            WarningFix::SetOrDropHeader {
                var: "PROXY_TOKEN".into(),
                header: "x-proxy".into(),
                host: "git.example.org".into(),
            },
            "  export PROXY_TOKEN before running gea, or stop sending the header:\n  \
             gea config set headers x-proxy: --host git.example.org",
        );
        ends(
            WarningFix::SetCertFirst { host: "git.example.org".into() },
            "  set the certificate first, then its key, if you want them:\n  \
             1. gea config set client_cert FILE --host git.example.org\n  \
             2. gea config set client_key FILE --host git.example.org",
        );
        ends(
            WarningFix::NotConfigurable {
                header: "authorization".into(),
                host: "git.example.org".into(),
            },
            "  authorization cannot be configured; remove it:\n  \
             gea config set headers authorization: --host git.example.org",
        );
    }

    /// Bug this prevents: one alias on several instances rendered as "unset it on the others"
    /// followed by a command for every one of them, which, all run, leave it on none.
    #[test]
    fn keeping_an_alias_on_one_says_to_run_all_but_one() {
        let fix = WarningFix::KeepOnOne {
            key: crate::config::InstanceKey::SshHost,
            hosts: vec!["a.example".into(), "b.example".into()],
        };
        let text =
            render(&Error::new(ErrorKind::Warning { problem: "p".into(), fix }), Color::Never);
        assert!(text.contains("all but one"), "{text}");
        for host in ["a.example", "b.example"] {
            assert!(text.contains(&format!("gea config unset ssh_host --host {host}")), "{text}");
        }
    }

    /// Bug this prevents: an expired OAuth session rendering the personal-access-token advice,
    /// which sends the user to /user/settings/applications to make a token they do not need and
    /// cannot use to fix the thing that broke.
    #[test]
    fn a_rejected_oauth_session_is_told_to_log_in_again_not_to_make_a_token() {
        let kind = ErrorKind::TokenRejected {
            host: "git.example.org".into(),
            login: Some("perf3ct".into()),
            settings_url: "https://git.example.org/user/settings/applications".into(),
        };

        let mut oauth = ctx();
        oauth.credential_kind = Some(CredentialKind::Oauth2);
        let text = render(&Error { kind: Box::new(kind), ctx: Box::new(oauth) }, Color::Never);
        assert!(text.contains("gea auth login --web --host git.example.org"), "{text}");
        assert!(!text.contains("create a new token"), "{text}");

        let kind = ErrorKind::TokenRejected {
            host: "git.example.org".into(),
            login: Some("perf3ct".into()),
            settings_url: "https://git.example.org/user/settings/applications".into(),
        };
        let pat = ctx();
        assert_eq!(pat.credential_kind, Some(CredentialKind::Pat));
        let text = render(&Error { kind: Box::new(kind), ctx: Box::new(pat) }, Color::Never);
        assert!(text.contains("create a new token"), "{text}");
    }

    /// Bug this prevents: a refused SSH signature on one host advising `gea user key add`
    /// without `--host`, which adds the key to whichever host is active where it is pasted:
    /// after `gea doctor --host b`, not the host whose check failed.
    #[test]
    fn a_refused_signature_adds_the_key_on_the_host_that_refused_it() {
        let kind = ErrorKind::TokenRejected {
            host: "b.example".into(),
            login: Some("perf3ct".into()),
            settings_url: "https://b.example/user/settings/applications".into(),
        };
        let mut signed = ctx();
        signed.credential_kind = Some(CredentialKind::SshSignature);
        let err = Error { kind: Box::new(kind), ctx: Box::new(signed) };
        let text = render(&err, Color::Never);
        assert!(text.contains("gea user key add ~/.ssh/id_ed25519.pub --host b.example"), "{text}");
        // Which key to add is a guess (`~/.ssh/id_ed25519.pub`): the remedy starts with a
        // template, so it is advice as a whole, every step of it in order.
        let Some(Remedy::Template(steps)) = first_remedy(&err) else { panic!("a template") };
        assert!(steps.contains("user key add") && steps.contains("auth status"), "{steps}");
    }

    /// Bug this prevents: a report's fix skipping a remedy's first step, a template, for a later
    /// command that depends on it: for an insecure host, `config unset insecure` without the
    /// `ca_file` step before it cut off every connection. The first step decides: a command is
    /// the fix; a template makes the whole remedy advice, every step in order.
    #[test]
    fn the_first_step_decides_the_remedy() {
        let insecure = Error::new(ErrorKind::TlsVerificationDisabled {
            source: crate::http::InsecureSource::Setting {
                host: crate::config::HostKey::parse("h.example").unwrap(),
            },
        });
        let Some(Remedy::Template(steps)) = first_remedy(&insecure) else { panic!("a template") };
        let (ca, unset) = (steps.find("ca_file").unwrap(), steps.find("unset insecure").unwrap());
        assert!(ca < unset, "{steps}");
        let encrypted = Error::new(ErrorKind::SshSigning {
            host: "h.example".into(),
            key: "SHA256:x".into(),
            failure: SignFailure::EncryptedKeyNoPrompt,
        });
        let Some(Remedy::Template(steps)) = first_remedy(&encrypted) else { panic!("a template") };
        assert!(steps.starts_with("ssh-add") && steps.contains("--ssh-agent-key"), "{steps}");
        // A first step that runs as it is: that is the fix.
        let not_logged_in = Error::new(ErrorKind::NotAuthenticated { host: "h.example".into() });
        assert!(matches!(first_remedy(&not_logged_in), Some(Remedy::Command(_))));
    }

    /// The words a remedy writes for something to fill in. Only for the test below, which
    /// makes sure each is written as a [`Frag::Template`] where the remedy is built.
    const BLANKS: &[&str] = &[
        "123456", "VALUE", "FILE", "NAME", "ALIAS", "TITLE", "REMOTE", "NEW-URL", "PATH", "TOKEN",
        "HOST", "NUMBER", "KEY", "OWNER", "REPO",
    ];

    fn looks_like_a_blank(cmd: &str) -> bool {
        // `<key file>`, `<command>`; not a redirect such as `</dev/null` or `2>/dev/null`.
        let angled = cmd.match_indices('<').any(|(i, _)| {
            cmd[i + 1..].starts_with(|c: char| c.is_alphabetic()) && cmd[i..].contains('>')
        });
        // Setting headers replaces them all, a choice to weigh; `NAME:` removes that one header
        // alone, a command to run.
        let removes_one_header = cmd
            .split_whitespace()
            .skip_while(|w| *w != "headers")
            .nth(1)
            .is_some_and(|w| w.trim_matches('\'').ends_with(':'));
        angled
            || cmd.contains("/path/to/")
            || cmd.contains("config set headers") && !removes_one_header
            || cmd.split_whitespace().any(|w| {
                w.starts_with("SHA256:")
                    || BLANKS.contains(
                        &w.trim_matches(|c: char| !c.is_alphanumeric() && c != '_' && c != '-'),
                    )
            })
    }

    /// Bug this prevents: a remedy with a blank to fill in (`VALUE`, `<key file>`, `SHA256:…`)
    /// offered as a command to run as it is (doctor's `fix`), because the blank was only
    /// guessed at from the text. Each is written as a template where the remedy is built.
    #[test]
    fn every_remedy_with_a_blank_is_written_as_a_template() {
        let kinds_of = [CredentialKind::Pat, CredentialKind::Oauth2, CredentialKind::SshSignature];
        let mut offenders = std::collections::BTreeSet::new();
        for kind in all_variants() {
            for credential in kinds_of {
                let mut c = ctx();
                c.credential_kind = Some(credential);
                let todo = advise(&kind, &c).todo;
                for (i, line) in todo.iter().enumerate() {
                    // A command under a line that gives it as an example (`(example: 3000)`) is one
                    // to fill in, whatever it looks like.
                    let example = |l: &Line| {
                        l.frags
                            .iter()
                            .any(|f| matches!(f, Frag::Plain(p) if p.contains("(example:")))
                    };
                    let under_example = example(line) || i > 0 && example(&todo[i - 1]);
                    for frag in &line.frags {
                        if let Frag::Cmd(cmd) = frag
                            && (looks_like_a_blank(cmd) || under_example)
                        {
                            offenders.insert(format!("{}: {cmd}", variant_name(&kind)));
                        }
                    }
                }
            }
        }
        assert!(offenders.is_empty(), "{}", offenders.into_iter().collect::<Vec<_>>().join("\n"));
    }

    /// Bug this prevents: the `chmod 600` remedy for a credentials file others can read putting
    /// the file's path in as it is, so a path with a space (or a `$(…)`) was two words, or ran,
    /// when pasted.
    #[test]
    fn the_chmod_remedy_quotes_the_path() {
        let err = Error::new(ErrorKind::CredFilePermissions {
            path: PathBuf::from("/home/a b/$(id)/hosts.toml"),
            mode: 0o644,
        });
        let first = first_remedy(&err).expect("a command");
        assert_eq!(first.as_str(), "chmod 600 '/home/a b/$(id)/hosts.toml'");
    }

    /// Whether every `needle` in `cmd` sits inside a single-quoted shell word.
    fn only_quoted(cmd: &str, needle: &str) -> bool {
        let mut quoted = false;
        let mut i = 0;
        while i < cmd.len() {
            if cmd[i..].starts_with(needle) && !quoted {
                return false;
            }
            let c = cmd[i..].chars().next().unwrap_or_default();
            if c == '\'' {
                quoted = !quoted;
            }
            i += c.len_utf8();
        }
        true
    }

    /// Bug this prevents: a remedy pasting the host into `gea auth login --host {host}` as it
    /// came, so a host named in `$GEA_HOST` or `--host` with `$(…)` in it ran that when the
    /// advice (or `gea doctor`'s fix, which is the first of it) was pasted.
    #[test]
    fn every_login_remedy_quotes_the_host() {
        use ErrorKind::*;
        let host = || "a$(id)b.test".to_owned();
        let kinds = vec![
            NotAuthenticated { host: host() },
            WebSessionMissing { host: host() },
            WebSessionExpired { host: host() },
            WebLoginFailed { host: host(), reason: None },
            WebAuthnRequired { host: host() },
            TokenRejected { host: host(), login: None, settings_url: "https://h/s".into() },
            OauthNotSupported { host: host(), tried: vec![] },
            OauthAuthorizationDenied { host: host(), error: "e".into(), description: None },
            OauthStateMismatch { host: host() },
            OauthTokenExchangeFailed { host: host(), error: "e".into(), description: None },
            OauthRefreshFailed { host: host(), login: "me".into(), reason: None },
            InsufficientScope {
                host: host(),
                needed: vec!["write:repository".into()],
                have: None,
                settings_url: "https://h/s".into(),
            },
            TwoFactorRequired { host: host() },
            RemoteHostUnknown { remote: "origin".into(), host: host(), ssh_alias_for: None },
            Proxy { proxy: "http://proxy:3128".into(), cause: "refused".into() },
            Connect { host: host(), port: 3000, cause: "refused".into(), scheme: "https".into() },
            Tls { host: host(), cause: "plain".into(), problem: TlsProblem::Plaintext },
        ];
        let kinds_of = [CredentialKind::Pat, CredentialKind::Oauth2, CredentialKind::SshSignature];
        for kind in kinds {
            for credential in kinds_of {
                let mut c = ctx();
                c.credential_kind = Some(credential);
                c.host = Some(host());
                for line in advise(&kind, &c).todo {
                    for frag in &line.frags {
                        let Frag::Cmd(cmd) = frag else { continue };
                        assert!(only_quoted(cmd, "$(id)"), "{}: {cmd}", variant_name(&kind));
                    }
                }
            }
        }
    }

    /// A headline is the one line a user reads first, and it has a house style: lowercase start,
    /// no trailing period, no Rust jargon leaking through a `Debug` impl.
    #[test]
    fn headlines_follow_the_house_style() {
        for kind in all_variants() {
            let name = variant_name(&kind);
            let h = headline(&kind);
            assert!(!h.is_empty(), "{name}: empty headline");
            assert!(!h.contains('\n'), "{name}: headline must be one line: {h}");
            assert!(!h.ends_with('.'), "{name}: no trailing period: {h}");
            for jargon in ["Err(", "ErrorKind", "unwrap", "None,", "Some(", "{:?}"] {
                assert!(!h.contains(jargon), "{name}: jargon {jargon:?} in {h}");
            }
        }
    }

    /// All variants must survive the styled path too — an `anstyle` sequence built from a
    /// malformed string would only show up here.
    #[test]
    fn every_variant_also_renders_with_colour() {
        for kind in all_variants() {
            let name = variant_name(&kind);
            let err = Error { kind: Box::new(kind), ctx: Box::new(ctx()) };
            let text = render(&err, Color::Always);
            assert!(text.contains("\u{1b}["), "{name}: no styling emitted");
            assert!(text.contains("what to do:"), "{name}");
        }
    }

    /// Colour must collapse to exactly the plain text, byte for byte, so that piping into a file
    /// or a test harness produces something diffable.
    #[test]
    fn plain_and_styled_renderings_differ_only_in_escape_sequences() {
        let err = Error {
            kind: Box::new(ErrorKind::NoHostConfigured),
            ctx: Box::new(RequestCtx::default()),
        };
        let plain = render(&err, Color::Never);
        let styled = render(&err, Color::Always);
        let stripped: String = strip_ansi(&styled);
        assert_eq!(plain, stripped);
    }

    fn strip_ansi(s: &str) -> String {
        let mut out = String::new();
        let mut chars = s.chars();
        while let Some(c) = chars.next() {
            if c == '\u{1b}' {
                for c in chars.by_ref() {
                    if c == 'm' {
                        break;
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    /// Facts must never contain a credential. The `token from:` line names *where* the credential
    /// lives, never what it is.
    #[test]
    fn no_rendering_can_contain_a_token() {
        let err = Error {
            kind: Box::new(ErrorKind::TokenRejected {
                host: "git.example.org".into(),
                login: Some("perf3ct".into()),
                settings_url: "https://git.example.org/user/settings/applications".into(),
            }),
            ctx: Box::new(ctx()),
        };
        let text = render(&err, Color::Never);
        assert!(text.contains("the OS keyring, entry gea:git.example.org"));
        assert!(!text.contains("token abc"), "{text}");
    }

    /// `Display for Error` is the headline, not the essay — log lines and `--json` want one line.
    #[test]
    fn display_is_the_headline_only() {
        let err = Error::new(ErrorKind::Cancelled);
        assert_eq!(err.to_string(), "cancelled");
    }

    /// A command's explanation of a 404 is added to the advice, and changes nothing else: the
    /// kind, the exit code and the request survive, whichever order they were attached in.
    #[test]
    fn a_hint_is_the_last_note_and_keeps_the_kind_and_the_request() {
        let kind = || ErrorKind::ResourceNotFound {
            kind: Resource::Issue,
            id: "42".into(),
            slug: Some(RepoSlug::new("perf3ct", "gea")),
            org: None,
            server_message: None,
        };
        let hinted = Error::new(kind()).with_ctx(ctx()).with_hint("time tracking may be off.");
        assert_eq!(hinted.exit_code(), 5);
        assert_eq!(hinted.ctx.status, Some(403));
        let text = render(&hinted, Color::Never);
        assert!(text.ends_with("\n  note: time tracking may be off."), "{text}");

        let early = Error::new(kind()).with_hint("time tracking may be off.").with_ctx(ctx());
        assert_eq!(render(&early, Color::Never), text);
    }

    // ---------------------------------------------------------------------- snapshots

    fn snap(kind: ErrorKind, ctx: RequestCtx) -> String {
        render(&Error { kind: Box::new(kind), ctx: Box::new(ctx) }, Color::Never)
    }

    /// One accurate sentence per phase. Bug this prevents: a connect timeout warning that "a
    /// write may have completed" when the connection never opened, so nothing was sent — which
    /// sends the user to check for a change that cannot have happened.
    #[test]
    fn timeout_advice_matches_the_phase() {
        let mut report = String::new();
        for phase in [Phase::Connect, Phase::Headers, Phase::Body] {
            let kind = ErrorKind::Timeout {
                host: "git.example.org".into(),
                after: Duration::from_secs(30),
                phase,
            };
            let text = snap(kind, ctx());
            if phase == Phase::Connect {
                assert!(!text.contains("may have completed"), "{text}");
            }
            report.push_str(&format!("== {phase:?}\n{text}\n"));
        }
        insta::assert_snapshot!(report);
    }

    /// The worked example from the plan. This snapshot *is* the specification of the voice: if it
    /// changes, the change was to how the tool feels and wants reviewing as such.
    #[test]
    fn snapshot_insufficient_scope() {
        insta::assert_snapshot!(snap(
            ErrorKind::InsufficientScope {
                host: "git.example.org".into(),
                needed: vec!["write:issue".into()],
                have: Some(vec!["read:repository".into(), "read:issue".into()]),
                settings_url: "https://git.example.org/user/settings/applications".into(),
            },
            ctx()
        ));
    }

    #[test]
    fn snapshot_insufficient_scope_with_unknown_scopes() {
        insta::assert_snapshot!(snap(
            ErrorKind::InsufficientScope {
                host: "git.example.org".into(),
                needed: vec!["write:issue".into()],
                have: None,
                settings_url: "https://git.example.org/user/settings/applications".into(),
            },
            ctx()
        ));
    }

    #[test]
    fn snapshot_token_rejected() {
        let mut c = ctx();
        c.status = Some(401);
        c.method = Some("GET".into());
        c.path = Some("/api/v1/user".into());
        insta::assert_snapshot!(snap(
            ErrorKind::TokenRejected {
                host: "git.example.org".into(),
                login: Some("perf3ct".into()),
                settings_url: "https://git.example.org/user/settings/applications".into(),
            },
            c
        ));
    }

    /// Both flavours of 404, side by side, because the whole point is that they read differently.
    #[test]
    fn snapshot_repo_not_found_is_honestly_ambiguous() {
        let mut c = ctx();
        c.method = Some("GET".into());
        c.path = Some("/api/v1/repos/perf3ct/gea/pulls/4212".into());
        c.status = Some(404);
        insta::assert_snapshot!(snap(
            ErrorKind::RepoNotFound {
                slug: "perf3ct/gea".into(),
                host: "git.example.org".into(),
                login: Some("perf3ct".into()),
                probed: true,
                server_message: None,
            },
            c
        ));
    }

    /// The same variant when the probe never ran — `Client::probe_404(false)`, which every bulk
    /// loop sets, or a probe that failed. The headline must not say the repository could not be
    /// found, because nobody looked; the remedy is the look itself.
    #[test]
    fn snapshot_repo_not_checked_does_not_claim_the_repository_is_missing() {
        let mut c = ctx();
        c.method = Some("GET".into());
        c.path = Some("/api/v1/repos/perf3ct/gea/pulls/4212".into());
        c.status = Some(404);
        insta::assert_snapshot!(snap(
            ErrorKind::RepoNotFound {
                slug: "perf3ct/gea".into(),
                host: "git.example.org".into(),
                login: Some("perf3ct".into()),
                probed: false,
                server_message: None,
            },
            c
        ));
    }

    /// Bug this pins: the headline asserting the repository was not found directly above a
    /// `server says:` line about a *branch*, with nothing having checked the repository at all.
    #[test]
    fn an_unchecked_404_does_not_announce_a_missing_repository() {
        let kind = ErrorKind::RepoNotFound {
            slug: "perf3ct/gea".into(),
            host: "git.example.org".into(),
            login: Some("perf3ct".into()),
            probed: false,
            server_message: Some(
                "could not find 'no-such-branch' to be a commit, branch or tag".into(),
            ),
        };
        let h = headline(&kind);
        assert!(!h.contains("could not find the repository"), "{h}");
        assert!(h.contains("perf3ct/gea"), "the slug is still named: {h}");

        let text = render(&Error { kind: Box::new(kind), ctx: Box::new(ctx()) }, Color::Never);
        assert!(text.contains("(not checked)"), "{text}");
        // The remedy is the request the probe would have made, spelled out and runnable.
        assert!(text.contains("gea api repos/perf3ct/gea"), "{text}");
    }

    #[test]
    fn snapshot_resource_not_found_is_definite() {
        let mut c = ctx();
        c.method = Some("GET".into());
        c.path = Some("/api/v1/repos/perf3ct/gea/pulls/4212".into());
        c.status = Some(404);
        insta::assert_snapshot!(snap(
            ErrorKind::ResourceNotFound {
                kind: Resource::PullRequest,
                id: "4212".into(),
                slug: Some(RepoSlug::new("perf3ct", "gea")),
                org: None,
                server_message: None,
            },
            c
        ));
    }

    /// The third flavour of 404, and the one that had no rendering of its own: a `POST` to a
    /// collection. There is no identifier in the path, so the diagnostic must not claim one is
    /// wrong — and the server's sentence is the only thing that knows what actually was.
    #[test]
    fn snapshot_resource_not_found_on_a_collection_blames_no_identifier() {
        let mut c = ctx();
        c.method = Some("POST".into());
        c.path = Some("/api/v1/repos/perf3ct/gea/pulls".into());
        c.status = Some(404);
        insta::assert_snapshot!(snap(
            ErrorKind::ResourceNotFound {
                kind: Resource::PullRequest,
                id: String::new(),
                slug: Some(RepoSlug::new("perf3ct", "gea")),
                org: None,
                server_message: Some(
                    "could not find 'no-such-branch' to be a commit, branch or tag".into(),
                ),
            },
            c
        ));
    }

    /// The same shape with a silent server. The remedy must change, not just lose a line: there
    /// is no "message above" to point at.
    #[test]
    fn snapshot_resource_not_found_on_a_collection_without_a_message() {
        let mut c = ctx();
        c.method = Some("POST".into());
        c.path = Some("/api/v1/repos/perf3ct/gea/pulls".into());
        c.status = Some(404);
        insta::assert_snapshot!(snap(
            ErrorKind::ResourceNotFound {
                kind: Resource::PullRequest,
                id: String::new(),
                slug: Some(RepoSlug::new("perf3ct", "gea")),
                org: None,
                server_message: None,
            },
            c
        ));
    }

    /// With the disambiguation probe disabled, the *same* body arrives on `RepoNotFound`. The
    /// server's own sentence has to survive the trip — and it is exactly this pairing that made
    /// the old collapsed wording indefensible: "could not find the repository perf3ct/gea" sat
    /// one line above a server message about a branch, having checked nothing.
    #[test]
    fn snapshot_repo_not_found_keeps_the_server_message_too() {
        let mut c = ctx();
        c.method = Some("POST".into());
        c.path = Some("/api/v1/repos/perf3ct/gea/pulls".into());
        c.status = Some(404);
        insta::assert_snapshot!(snap(
            ErrorKind::RepoNotFound {
                slug: "perf3ct/gea".into(),
                host: "git.example.org".into(),
                login: Some("perf3ct".into()),
                probed: false,
                server_message: Some(
                    "could not find 'no-such-branch' to be a commit, branch or tag".into(),
                ),
            },
            c
        ));
    }

    #[test]
    fn snapshot_route_not_found() {
        let mut c = ctx();
        c.path = Some("/api/v1/repos/perf3ct/gea/actions/runs/12/rerun".into());
        c.status = Some(404);
        insta::assert_snapshot!(snap(
            ErrorKind::RouteNotFound {
                method: "POST".into(),
                path: "/api/v1/repos/perf3ct/gea/actions/runs/12/rerun".into(),
                instance: Some("gitea 7.0.0".into()),
            },
            c
        ));
    }

    /// Bug this prevents: a state gea found itself (uncommitted changes an autostash left in
    /// conflict, a branch that moved) rendered as what "the server says", with a `gea api` read
    /// and a note on token scopes, none of which has anything to do with it. With no request
    /// behind it, it is said as gea's own finding, and what to do is what it says.
    #[test]
    fn a_state_found_locally_is_not_what_the_server_says() {
        let local = render(
            &Error::new(ErrorKind::WorkTreeConflict {
                resource: Some("branch main".into()),
                state: Some("in conflict".into()),
                found: "main was moved, but the changes are now conflicts in f".into(),
            }),
            Color::Never,
        );
        assert!(!local.contains("server says"), "{local}");
        assert!(!local.contains("token scopes"), "{local}");
        assert!(
            local.contains("main was moved, but the changes are now conflicts in f"),
            "{local}"
        );
        // Bug this prevents: a state found in the work tree answered with `gea repo view` and
        // "run the command again", for a command that is done. The work tree is where to look.
        assert!(local.contains("git status"), "{local}");
        assert!(!local.contains("repo view") && !local.contains("command again"), "{local}");
        // Bug this prevents: a work tree's state headed "operation unavailable", as if a request
        // had been refused. It says what is in what state.
        assert!(local.starts_with("error: branch main is in conflict\n"), "{local}");
        // Bug this prevents: every state gea built itself with no request behind it (a draft
        // pull request it read, a head that moved) taken for a work tree's, and pointed at
        // `git status`. Only a work tree's says so; the rest are as they were.
        let built = render(
            &Error::new(ErrorKind::StateConflict {
                resource: Some("pull request 4".into()),
                state: Some("a draft".into()),
                server_message: "#4 is a draft; mark it ready first".into(),
            }),
            Color::Never,
        );
        assert!(!built.contains("git status") && !built.contains("found:"), "{built}");
        assert!(built.contains("server says"), "{built}");
    }

    /// Bug this prevents: a 404 that could be a missing holder or a missing route printing its
    /// endpoint twice, as the `request:` line and again as `endpoint:`, which sends the reader
    /// looking for a difference that is not there. As for a missing route, it is said once.
    #[test]
    fn a_holder_or_route_404_names_its_request_once() {
        let mut c = ctx();
        c.method = Some("GET".into());
        c.path = Some("/api/v1/users/alice/heatmap".into());
        c.status = Some(404);
        let out = snap(
            ErrorKind::HolderOrRouteNotFound {
                kind: Resource::User,
                id: "alice".into(),
                method: "GET".into(),
                path: "/api/v1/users/alice/heatmap".into(),
                instance: Some("gitea 7.0.0".into()),
            },
            c,
        );
        assert_eq!(out.matches("GET /api/v1/users/alice/heatmap").count(), 1, "{out}");
        assert!(!out.contains("endpoint:"), "{out}");
    }

    /// Bug this prevents: the endpoint repeated under the request line because the request
    /// line carried the query the endpoint does not, or a percent-encoded value masked in one
    /// and not the other. They are compared without the query and masked alike.
    #[test]
    fn an_endpoint_that_is_the_request_but_for_its_query_is_not_repeated() {
        let mut c = ctx();
        c.method = Some("GET".into());
        c.path = Some("/api/v1/users/alice/heatmap?limit=5".into());
        c.status = Some(404);
        let path = "/api/v1/users/alice/heatmap";
        for kind in [
            ErrorKind::HolderOrRouteNotFound {
                kind: Resource::User,
                id: "alice".into(),
                method: "GET".into(),
                path: path.into(),
                instance: None,
            },
            ErrorKind::RouteNotFound { method: "GET".into(), path: path.into(), instance: None },
        ] {
            let out = snap(kind, c.clone());
            assert!(!out.contains("endpoint:"), "{out}");
        }
        // A different route is still named.
        let out = snap(
            ErrorKind::RouteNotFound {
                method: "GET".into(),
                path: "/api/v1/users/alice".into(),
                instance: None,
            },
            c,
        );
        assert!(out.contains("endpoint: GET /api/v1/users/alice\n"), "{out}");
    }

    #[test]
    fn snapshot_conflict_keeps_the_server_message() {
        let mut c = ctx();
        c.method = Some("POST".into());
        c.path = Some("/api/v1/repos/perf3ct/gea/pulls/12/merge".into());
        c.status = Some(409);
        insta::assert_snapshot!(snap(
            ErrorKind::Conflict {
                server_message: "The pull request is not mergeable: base branch has been updated"
                    .into(),
            },
            c
        ));
    }

    #[test]
    fn snapshot_validation() {
        let mut c = ctx();
        c.status = Some(422);
        insta::assert_snapshot!(snap(
            ErrorKind::Validation {
                fields: vec![
                    FieldError { field: Some("title".into()), message: "can't be blank".into() },
                    FieldError {
                        field: Some("assignees".into()),
                        message: "user does not exist [name: nope]".into()
                    },
                ],
                server_message: None,
            },
            c
        ));
    }

    #[test]
    fn snapshot_quota_exceeded() {
        let mut c = ctx();
        c.path = Some("/api/v1/repos/perf3ct/gea/releases/12/assets".into());
        c.status = Some(413);
        insta::assert_snapshot!(snap(
            ErrorKind::QuotaExceeded {
                server_message: "quota exceeded for size:assets".into(),
                uploading: Some("gea-v1.2.3-linux.tar.gz".into()),
            },
            c
        ));
    }

    #[test]
    fn snapshot_archived() {
        let mut c = ctx();
        c.status = Some(423);
        insta::assert_snapshot!(snap(
            ErrorKind::Archived { slug: "perf3ct/gea".into(), host: "git.example.org".into() },
            c
        ));
    }

    #[test]
    fn snapshot_state_conflict_from_a_405() {
        let mut c = ctx();
        c.method = Some("POST".into());
        c.path = Some("/api/v1/repos/perf3ct/gea/pulls/4212/merge".into());
        c.status = Some(405);
        insta::assert_snapshot!(snap(
            ErrorKind::StateConflict {
                resource: Some("pull request 4212".into()),
                state: None,
                server_message: "The head branch is behind the base branch".into(),
            },
            c
        ));
    }

    /// Bug this prevents: a failed download from the web root (a release asset) offered
    /// `gea api o/r/releases/download/…`, which `gea api` sends under `/api/v1/`, to a route
    /// that does not exist there. A path outside the API prefix gets prose and no command; one
    /// under it, on a subpath install too, keeps its read-back.
    #[test]
    fn a_web_route_gets_no_gea_api_read_back() {
        let at = |path: &str| RequestCtx {
            path: Some(path.into()),
            method: Some("GET".into()),
            ..RequestCtx::default()
        };
        let unexpected =
            || ErrorKind::UnexpectedStatus { status: 418, body_excerpt: String::new() };
        let pages = || ErrorKind::PaginationDidNotTerminate { pages: 3, items: 9 };
        for kind in [unexpected(), pages()] {
            let err = Error::new(kind).with_ctx(at("/o/r/releases/download/v1/x.tgz"));
            let text = render(&err, Color::Never);
            assert!(!text.contains("gea api"), "{text}");
        }
        let text = render(&Error::new(unexpected()).with_ctx(at("/o/r/raw/x")), Color::Never);
        assert!(text.contains("check the resource in the web interface"), "{text}");
        let text =
            render(&Error::new(unexpected()).with_ctx(at("/gitea/api/v1/repos/o/r")), Color::Never);
        assert!(text.contains("gea api repos/o/r -i"), "{text}");
    }

    /// Bug this prevents: an unexpected status with no request to read back suggesting
    /// `gea repo view o/r -i`, a flag `repo view` does not take. `-i` goes on a `gea api` read
    /// alone.
    #[test]
    fn i_is_added_to_a_gea_api_read_and_never_to_repo_view() {
        let unsent = RequestCtx { path: None, method: None, status: None, ..ctx() };
        let kind = || ErrorKind::UnexpectedStatus { status: 418, body_excerpt: String::new() };
        let text = render(&Error::new(kind()).with_ctx(unsent), Color::Never);
        assert!(text.contains("repo view"), "{text}");
        assert!(!text.contains(" -i"), "{text}");
        let text = render(&Error::new(kind()).with_ctx(ctx()), Color::Never);
        assert!(text.contains("gea api repos/perf3ct/gea/issues -i"), "{text}");
    }

    /// The porcelain shape: the command already knew the state, so there is no server message and
    /// the headline says the state outright.
    #[test]
    fn snapshot_state_conflict_known_locally() {
        insta::assert_snapshot!(snap(
            ErrorKind::StateConflict {
                resource: Some("pull request 4212".into()),
                state: Some("closed".into()),
                server_message: String::new(),
            },
            RequestCtx::default()
        ));
    }

    #[test]
    fn snapshot_checks_pending() {
        let mut c = ctx();
        c.method = Some("GET".into());
        c.path = Some("/api/v1/repos/perf3ct/gea/commits/abc123/status".into());
        c.status = Some(200);
        insta::assert_snapshot!(snap(
            ErrorKind::ChecksPending {
                repo: Some(RepoSlug::new("perf3ct", "gea").into()),
                subject: CheckSubject::PullRequest { index: "4212".into() },
                pending: vec!["build / test (pull_request)".into(), "lint".into()],
            },
            c
        ));
    }

    /// The counterpart to `snapshot_checks_pending`, and the point of the pair: pending says
    /// "wait", failed says "here is the log". Neither invents a remedy the other's shape lacks.
    #[test]
    fn snapshot_checks_failed() {
        let mut c = ctx();
        c.method = Some("GET".into());
        c.path = Some("/api/v1/repos/perf3ct/gea/commits/abc123/status".into());
        c.status = Some(200);
        insta::assert_snapshot!(snap(
            ErrorKind::ChecksFailed {
                repo: Some(RepoSlug::new("perf3ct", "gea").into()),
                subject: CheckSubject::PullRequest { index: "4212".into() },
                failed: vec![
                    FailedCheck::new(
                        "build / test (pull_request)",
                        Some("https://ci.example.org/runs/9".into())
                    ),
                    FailedCheck::new("lint", None),
                ],
            },
            c
        ));
    }

    /// The whole reason this is not `Usage`: every check here published a URL and none of them
    /// is a Gitea Actions run id, so the advice points at the URLs.
    #[test]
    fn snapshot_checks_failed_with_no_urls_does_not_offer_one() {
        insta::assert_snapshot!(snap(
            ErrorKind::ChecksFailed {
                repo: None,
                subject: CheckSubject::PullRequest { index: "4212".into() },
                failed: vec![FailedCheck::new("lint", None)],
            },
            RequestCtx::default()
        ));
    }

    /// A commit's checks: the advice re-runs `gea commit status`, offers no automatic merge
    /// (there is no pull request to merge), and points `gea ci` at the commit, not the branch.
    /// Bug this prevents: `commit: ad` for branch `ad` whose tip is `ad41…`, hiding which commit
    /// the checks were on, and `commit: F36D1A7 (f36d1a7)` for an id typed in capitals. The full
    /// id shows unless the revision is that id, in any case.
    #[test]
    fn the_commit_fact_shows_the_full_id_unless_the_revision_is_it() {
        let sha: crate::types::CommitSha =
            "ad41a7c0ffee0ddba11f00dfeedface0b5e55ed0".parse().expect("a full id");
        let fact = |rev: &str| {
            let subject = CheckSubject::Commit { rev: rev.into(), sha: sha.clone() };
            let text = snap(
                ErrorKind::ChecksFailed { repo: None, subject, failed: vec![] },
                RequestCtx::default(),
            );
            text.lines().find(|l| l.trim_start().starts_with("commit:")).unwrap_or("").to_owned()
        };
        assert!(fact("ad").contains(&format!("ad ({sha})")));
        assert!(fact("AD41A7").contains(&format!("AD41A7 ({sha})")));
        let upper = sha.as_str().to_ascii_uppercase();
        let shown = fact(&upper);
        assert!(shown.contains(&upper) && !shown.contains('('), "{shown}");
    }

    #[test]
    fn snapshot_checks_on_a_commit() {
        let sha: crate::types::CommitSha =
            "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed".parse().expect("a full id");
        let subject = CheckSubject::Commit { rev: "main".into(), sha };
        let pending = snap(
            ErrorKind::ChecksPending {
                repo: Some(RepoSlug::new("perf3ct", "gea").into()),
                subject: subject.clone(),
                pending: vec!["lint".into()],
            },
            RequestCtx::default(),
        );
        let failed = snap(
            ErrorKind::ChecksFailed {
                repo: None,
                subject,
                failed: vec![FailedCheck::new("lint", None)],
            },
            RequestCtx::default(),
        );
        insta::assert_snapshot!(format!("{pending}\n----\n{failed}"));
    }

    /// An AGit refusal, which used to render as a multi-line `Usage` headline. The diagnosis is
    /// now a fact and the remedy is in the "what to do" block, where the three-part shape puts it.
    #[test]
    fn snapshot_agit_refused_needs_a_force_push() {
        insta::assert_snapshot!(snap(
            ErrorKind::AgitRefused {
                refspec: "HEAD:refs/for/main/fix-parser".into(),
                remedy: AgitRemedy::ForcePush,
                stderr: "remote: Gitea: user does not have permission\n\
                     ! [remote rejected] HEAD -> refs/for/main/fix-parser (non-fast-forward)"
                    .into(),
            },
            RequestCtx::default()
        ));
    }

    /// Several targets, two failed while acting: each reason on its own line under the
    /// headline's count, and a retry that names only the failed targets, because the rest are
    /// already done. Without a command to name, the targets are named, quoted for a shell.
    #[test]
    fn snapshot_targets_failed_lists_each_failure_and_retries_only_those() {
        insta::assert_snapshot!(snap(
            ErrorKind::TargetsFailed {
                phase: TargetsPhase::Act,
                failed: vec![
                    (
                        "4".into(),
                        crate::error::StepFailure::from("issue #4 was not found in perf3ct/gea")
                    ),
                    (
                        "#7".into(),
                        crate::error::StepFailure {
                            reason: "the server answered 422: issue is locked".into(),
                            request: Some("DELETE /api/v1/repos/perf3ct/gea/issues/7".into()),
                            hint: Some("unlock it with `gea issue unlock 7`".into()),
                            exit: 1,
                        }
                    ),
                ],
                total: 3,
                retry: None,
                retry_note: None,
            },
            RequestCtx::default()
        ));
        insta::assert_snapshot!(
            "targets_failed_act_with_its_command",
            snap(
                ErrorKind::TargetsFailed {
                    phase: TargetsPhase::Act,
                    failed: vec![(
                        "4".into(),
                        crate::error::StepFailure::from(
                            "the server answered 403: permission denied"
                        )
                    )],
                    total: 3,
                    retry: Some(Command::new("issue delete 4")),
                    retry_note: None,
                },
                RequestCtx { instance: Some("git.example.org".into()), ..RequestCtx::default() }
            )
        );
    }

    /// Bug this prevents: `issue delete 1 2 3` with 2 missing advising a rerun of only `2`, so 1
    /// and 3, which passed their check but were never deleted because nothing is changed after
    /// a failed check, would never be deleted. A failed check retries the whole command.
    #[test]
    fn snapshot_a_failed_check_retries_the_whole_command() {
        insta::assert_snapshot!(snap(
            ErrorKind::TargetsFailed {
                phase: TargetsPhase::Check,
                failed: vec![(
                    "2".into(),
                    crate::error::StepFailure::from("issue #2 was not found in perf3ct/gea")
                )],
                total: 3,
                retry: Some(Command::new("issue delete 1 2 3")),
                retry_note: None,
            },
            RequestCtx { instance: Some("git.example.org".into()), ..RequestCtx::default() }
        ));
        insta::assert_snapshot!(
            "targets_failed_check_without_a_command",
            snap(
                ErrorKind::TargetsFailed {
                    phase: TargetsPhase::Check,
                    failed: vec![(
                        "2".into(),
                        crate::error::StepFailure::from("issue #2 was not found in perf3ct/gea")
                    )],
                    total: 3,
                    retry: None,
                    retry_note: None,
                },
                RequestCtx::default()
            )
        );
    }

    /// The main write done, a later step failed: what ran, what failed, and the commands that
    /// finish the job, in order.
    #[test]
    fn snapshot_partly_done_lists_the_steps_and_the_retries_in_order() {
        insta::assert_snapshot!(snap(
            ErrorKind::PartlyDone {
                what: "acme/x was created".into(),
                done: vec!["clone it into x".into()],
                failed: vec![
                    (
                        "give team devs access".into(),
                        crate::error::StepFailure {
                            reason: "the server answered 403: forbidden".into(),
                            request: Some("PUT /api/v1/teams/7/repos/acme/x".into()),
                            hint: Some("the team needs an owner to grant it".into()),
                            exit: 4,
                        },
                    ),
                    ("add remote origin in /src/x".into(), "origin points elsewhere".into()),
                ],
                retry: vec![
                    Command::new("raw repo add-team acme x devs").into(),
                    Carried::Other(
                        "git -C /src/x remote set-url origin https://h/acme/x.git".into()
                    ),
                    Carried::Other("git -C /src/x push -u origin HEAD".into()),
                ],
            },
            RequestCtx::default()
        ));
    }

    /// The refusal nothing on the client side can fix, which is exactly why exit 2 was wrong:
    /// no command line could have avoided this.
    #[test]
    fn snapshot_agit_refused_without_push_options() {
        insta::assert_snapshot!(snap(
            ErrorKind::AgitRefused {
                refspec: "HEAD:refs/for/main/fix-parser".into(),
                remedy: AgitRemedy::PushOptionsDisabled,
                stderr: "fatal: the receiving end does not support push options".into(),
            },
            RequestCtx::default()
        ));
    }

    #[test]
    fn snapshot_run_failed() {
        let mut c = ctx();
        c.method = Some("GET".into());
        c.path = Some("/api/v1/repos/perf3ct/gea/actions/runs/918".into());
        c.status = Some(200);
        insta::assert_snapshot!(snap(
            ErrorKind::RunFailed {
                repo: Some(RepoSlug::new("perf3ct", "gea").into()),
                run: "918".into(),
                conclusion: "failure".into(),
                failed_jobs: vec!["test (ubuntu-latest)".into()],
                url: Some("https://git.example.org/perf3ct/gea/actions/runs/918".into()),
            },
            c
        ));
    }

    /// `run watch --expect-head` on a run of another commit: both commits named, and the way to
    /// the right run.
    #[test]
    fn snapshot_run_head_mismatch() {
        let out = snap(
            ErrorKind::RunHeadMismatch {
                repo: Some(RepoSlug::new("perf3ct", "gea").into()),
                run: "918".into(),
                run_sha: "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed"
                    .parse()
                    .expect("a whole commit id"),
                expected: "0000000c0ffee0ddba11f00dfeedface0b5e55ed"
                    .parse()
                    .expect("a whole commit id"),
            },
            RequestCtx::default(),
        );
        assert!(
            out.contains(
                "gea run list --commit 0000000c0ffee0ddba11f00dfeedface0b5e55ed -R perf3ct/gea"
            ),
            "{out}"
        );
        insta::assert_snapshot!(out);
    }

    /// A red commit with two failed workflows: the headline counts them, each is a fact with its
    /// run id and failed jobs, and the advice is `gea ci logs`/`gea ci rerun` with the target the
    /// user gave, pasted back verbatim.
    #[test]
    fn snapshot_ci_failed() {
        insta::assert_snapshot!(snap(
            ErrorKind::CiFailed {
                repo: Some(RepoSlug::new("perf3ct", "gea").into()),
                target: Some("2626".into()),
                sha: "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed".parse().expect("a whole commit id"),
                failed: vec![
                    FailedRun::new(
                        6442,
                        "ci.yml",
                        "failure",
                        vec!["Fast Checks (fmt + static lints)".into(), "Build - workspace".into()],
                        Some("https://git.example.org/perf3ct/gea/actions/runs/6442".into()),
                    ),
                    FailedRun::new(6445, "release.yml", "cancelled", vec![], None),
                ],
                note: None,
            },
            RequestCtx::default()
        ));
    }

    /// Bug this prevents: advice to `gea ci rerun` a commit whose every failing run finished
    /// with no conclusion gea can read, where `ci rerun` has no failed job to rerun and does
    /// nothing. The advice says why instead, naming each run; with one run that did fail beside
    /// them, `ci rerun` is still the remedy for that one.
    #[test]
    fn snapshot_ci_failed_with_only_unreadable_runs_does_not_advise_a_rerun() {
        let unreadable = |id: i64, file: &str, conclusion: &str| {
            FailedRun::new(id, file, conclusion, vec![], None).unreadable(format!(
                "finished with the conclusion {conclusion:?}, which is not a pass"
            ))
        };
        let kind = |failed| ErrorKind::CiFailed {
            repo: None,
            target: Some("main".into()),
            sha: "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed".parse().expect("a whole commit id"),
            failed,
            note: None,
        };
        let out = snap(
            kind(vec![unreadable(6446, "odd.yml", "stale"), unreadable(6447, "none.yml", "")]),
            RequestCtx::default(),
        );
        assert!(!out.contains("gea ci rerun"), "{out}");
        assert!(out.contains("odd.yml (run 6446) finished with the conclusion \"stale\""), "{out}");
        insta::assert_snapshot!(out);

        let mixed = snap(
            kind(vec![
                FailedRun::new(6442, "ci.yml", "failure", vec![], None),
                unreadable(6446, "odd.yml", "stale"),
            ]),
            RequestCtx::default(),
        );
        assert!(mixed.contains("gea ci rerun main"), "{mixed}");
    }

    /// "Here": `gea ci` with no positional. Bug this prevents: advice reading `gea ci logs  -R …`
    /// or `gea ci logs None`, either of which is a different command from the one that failed.
    #[test]
    fn snapshot_ci_failed_here_omits_the_target() {
        let out = snap(
            ErrorKind::CiFailed {
                repo: None,
                target: None,
                sha: "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed".parse().expect("a whole commit id"),
                failed: vec![FailedRun::new(6442, "ci.yml", "failure", vec![], None)],
                note: None,
            },
            RequestCtx::default(),
        );
        assert!(out.contains("1. gea ci logs  ("), "{out}");
        assert!(out.contains("2. gea ci rerun  ("), "{out}");
        insta::assert_snapshot!(out);
    }

    /// Pending says "wait" and names the watch command, never logs or a rerun.
    #[test]
    fn snapshot_ci_pending() {
        let out = snap(
            ErrorKind::CiPending {
                repo: Some(RepoSlug::new("perf3ct", "gea").into()),
                target: Some("main".into()),
                sha: "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed".parse().expect("a whole commit id"),
                pending: vec!["ci.yml".into(), "claude-code-review.yml".into()],
                note: None,
            },
            RequestCtx::default(),
        );
        assert!(out.contains("gea ci watch main -R perf3ct/gea"), "{out}");
        assert!(!out.contains("gea ci logs"), "{out}");
        insta::assert_snapshot!(out);
    }

    /// No run ever appeared: the headline says so plainly, the advice lists the causes a reader
    /// cannot see from the output, and the command is the same watch with a longer wait. Bug
    /// this prevents: `gea ci watch` reporting "nothing" as if it were "passed".
    #[test]
    fn snapshot_ci_no_runs() {
        let out = snap(
            ErrorKind::CiNoRuns {
                repo: None,
                target: Some("feature/x".into()),
                sha: "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed".parse().expect("a whole commit id"),
                workflow: None,
                note: None,
            },
            RequestCtx::default(),
        );
        assert!(out.contains("no Actions run appeared for commit f36d1a7"), "{out}");
        assert!(out.contains("gea ci watch feature/x --appear-timeout"), "{out}");
        assert!(!out.contains(" -R "), "{out}");
        assert!(!out.contains("--workflow names"), "{out}");
        insta::assert_snapshot!(out);
    }

    /// Bug this prevents: a `gea ci` advice command pinned to a commit for a branch printed
    /// with nothing to say so, where the `next:` line did. The advice carries the note on a
    /// line of its own, under its commands, never on a command's line.
    #[test]
    fn a_pinned_ci_advice_command_says_so_beside_it() {
        let sha: crate::types::CommitSha =
            "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed".parse().expect("a whole commit id");
        let note = "pinned to commit f36d1a7; pushes to the branch are not followed";
        let target = Some(sha.to_string());
        for kind in [
            ErrorKind::CiFailed {
                repo: None,
                target: target.clone(),
                sha: sha.clone(),
                failed: vec![FailedRun::new(6442, "ci.yml", "failure", vec![], None)],
                note: Some(note.into()),
            },
            ErrorKind::CiPending {
                repo: None,
                target: target.clone(),
                sha: sha.clone(),
                pending: vec!["ci.yml".into()],
                note: Some(note.into()),
            },
            ErrorKind::CiNoRuns {
                repo: None,
                target: target.clone(),
                sha: sha.clone(),
                workflow: None,
                note: Some(note.into()),
            },
        ] {
            let out = snap(kind, RequestCtx::default());
            // On a line of its own, never on a command's.
            let steps: Vec<&str> = out.lines().filter(|l| l.contains("gea ci ")).collect();
            assert!(!steps.is_empty() && steps.iter().all(|l| !l.contains("pinned")), "{out}");
            assert!(out.lines().any(|l| l.trim() == format!("note: {note}")), "{out}");
        }
    }

    /// Bug this prevents: a flag the advice adds to `gea ci logs`/`gea ci watch` (`--all`,
    /// `--appear-timeout 300`) printed after the `--` that ends the flags before a target that
    /// starts with `-`, where it reads as one more operand. The flag stays before `--`.
    #[test]
    fn a_flag_the_ci_advice_adds_stays_before_the_double_dash() {
        let sha: crate::types::CommitSha =
            "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed".parse().expect("a whole commit id");
        let repo = Some(RepoRef { host: Some("h.example".into()), slug: RepoSlug::new("o", "r") });
        let failed = snap(
            ErrorKind::CiFailed {
                repo: repo.clone(),
                target: Some("-wip".into()),
                sha: sha.clone(),
                failed: vec![
                    FailedRun::new(6446, "odd.yml", "stale", vec![], None)
                        .unreadable("finished with the conclusion \"stale\", which is not a pass"),
                ],
                note: None,
            },
            RequestCtx::default(),
        );
        assert!(failed.contains("gea ci logs --host h.example -R o/r --all -- -wip"), "{failed}");
        let none = snap(
            ErrorKind::CiNoRuns {
                repo,
                target: Some("-wip".into()),
                sha,
                workflow: None,
                note: None,
            },
            RequestCtx::default(),
        );
        assert!(
            none.contains("gea ci watch --host h.example -R o/r --appear-timeout 300 -- -wip"),
            "{none}"
        );
    }

    /// A [`Command`] keeps its flags before the `--` that ends them and its operands after it, so
    /// a flag or a host added later never lands among the operands, and an operand that itself
    /// contains ` -- ` stays one quoted word.
    #[test]
    fn a_command_keeps_flags_before_its_operands() {
        let slug = RepoSlug::new("o", "r");
        let dashed = command_with("ci logs", &["-wip"], None, Some(&slug))
            .flag("--all")
            .with_host("h.example");
        assert_eq!(dashed.to_string(), "gea ci logs --host h.example -R o/r --all -- -wip");
        let quoted = command_with("release view", &["v1 -- beta"], None, None).with_host("h");
        assert_eq!(quoted.to_string(), "gea release view 'v1 -- beta' --host h");
        assert!(quoted.has_host());
        assert_eq!(
            quoted.clone().with_host("other").to_string(),
            "gea release view 'v1 -- beta' --host other"
        );
        let flags = Command::new("run view 6442").flags(["--log-failed", "--verbose"]);
        assert_eq!(flags.to_string(), "gea run view 6442 --log-failed --verbose");
        assert!(!flags.has_host());
    }

    /// Bug this prevents: a hint carrying a value the user named as `--head -x`, which a pasted
    /// command reads as `--head` with no value and a flag `-x`. A value that starts with `-` is
    /// joined to its flag with `=`; any value is quoted where a shell would split it.
    #[test]
    fn a_flag_value_that_starts_with_a_dash_is_joined_to_its_flag() {
        let at = |value: &str| {
            command_with("pr list", &[], Some("h"), None).flag_value("--head", value).to_string()
        };
        assert_eq!(at("feature"), "gea pr list --host h --head feature");
        assert_eq!(at("a b"), "gea pr list --host h --head 'a b'");
        assert_eq!(at("-x"), "gea pr list --host h --head=-x");
        assert_eq!(at("-x y"), "gea pr list --host h --head='-x y'");
        assert_eq!(at(""), "gea pr list --host h --head ''");
        // Before the `--` that ends the flags, like any flag.
        let dashed = command_with("ci", &["-wip"], None, None).flag_value("-R", "-o/r");
        assert_eq!(dashed.to_string(), "gea ci -R=-o/r -- -wip");
    }

    /// **Security.** Bug this prevents: a hint naming a ref or a value that holds a control
    /// character (an ESC sequence, a C1 CSI) or a line separator, which the terminal reading the
    /// advice would obey. Quoting keeps a word one word for a shell; it does nothing for a
    /// terminal, so every part of a printed command is defanged too.
    #[test]
    fn a_printed_command_shows_bidi_controls_as_text() {
        let text = command_with("branch delete", &["\u{202e}niam\u{2066}"], None, None).to_string();
        assert_eq!(text, "gea branch delete '\\u{202e}niam\\u{2066}'");
    }

    /// A name in prose shows a bidi control as an escape, as a command does.
    #[test]
    fn a_prose_name_shows_bidi_controls_as_escapes() {
        assert_eq!(prose_name("\u{202e}niam"), r#""\u{202e}niam""#);
        assert_eq!(prose_name("plain"), "plain");
    }

    #[test]
    fn a_printed_command_shows_control_characters_as_text() {
        let cmd = command_with("commit status", &["a\u{1b}]0;owned\u{7}b"], Some("h"), None)
            .flag_value("--head", "x\u{9b}2Jy\u{2028}z");
        let text = cmd.to_string();
        assert!(!text.chars().any(|c| c.is_control() || c == '\u{2028}'), "{text:?}");
        assert_eq!(
            text,
            "gea commit status 'a^[]0;owned^Gb' --host h --head 'x\\u{9b}2Jy\\u{2028}z'"
        );
    }

    /// A wait that reached its deadline: the headline says what and for how long, in the
    /// duration grammar, and the remedy is the command that resumes it.
    #[test]
    fn snapshot_still_pending() {
        let out = snap(
            ErrorKind::StillPending {
                what: "run 6442".into(),
                waited: Duration::from_secs(3_900),
                resume: Command::new("run watch 6442 -R perf3ct/gea --timeout 1h5m"),
            },
            RequestCtx::default(),
        );
        assert!(out.contains("run 6442 is still pending after 1h5m"), "{out}");
        assert!(out.contains("gea run watch 6442 -R perf3ct/gea --timeout 1h5m"), "{out}");
        insta::assert_snapshot!(out);
    }

    #[test]
    fn a_span_is_written_as_a_duration_flag_takes_it() {
        let secs = |n| span(Duration::from_secs(n));
        assert_eq!(secs(0), "0s");
        assert_eq!(secs(45), "45s");
        assert_eq!(secs(600), "10m");
        assert_eq!(secs(5_400), "1h30m");
        assert_eq!(secs(7_205), "2h5s");
    }

    /// Every line of git's stderr survives, one physical line each.
    #[test]
    fn snapshot_git_failed_keeps_every_line_of_stderr() {
        insta::assert_snapshot!(snap(
            ErrorKind::GitFailed {
                command: "git push origin HEAD:refs/for/main/my-topic".into(),
                stderr: "remote: Permission to perf3ct/gea.git denied.\nfatal: unable to access 'https://git.example.org/perf3ct/gea.git/': The requested URL returned error: 403"
                    .into(),
                status: Some(128),
            },
            RequestCtx::default()
        ));
    }

    /// The wording here is a contract with `http::paginate`'s rule-(f) test, which asserts on
    /// this rendering rather than on the variant.
    #[test]
    fn snapshot_pagination_did_not_terminate() {
        let mut c = ctx();
        c.method = Some("GET".into());
        c.path = Some("/api/v1/repos/perf3ct/gea/issues".into());
        c.status = Some(200);
        insta::assert_snapshot!(snap(
            ErrorKind::PaginationDidNotTerminate { pages: 10_000, items: 500_000 },
            c
        ));
    }

    /// The case that cost a round trip through CI: the port was right and the advice said to
    /// change it. A plain-HTTP instance on a container or LAN address hits this every time,
    /// because `scheme_for` assumes https for anything that is not loopback.
    #[test]
    fn snapshot_connect_to_a_plaintext_server() {
        insta::assert_snapshot!(snap(
            ErrorKind::Tls {
                host: "172.17.0.1:39683".into(),
                cause: "received corrupt message of type InvalidContentType".into(),
                problem: TlsProblem::Plaintext,
            },
            RequestCtx {
                host: Some("172.17.0.1".into()),
                method: Some("GET".into()),
                path: Some("/api/v1/repos/geatest/agit".into()),
                ..Default::default()
            },
        ));
    }

    /// Bug this prevents: a server that wants a client certificate (mutual TLS) reported as an
    /// expired or mismatched *server* certificate, with advice to renew it. The remedy is about
    /// the certificate this end did not present, and the command shows what the server asks for.
    #[test]
    fn a_missing_client_certificate_is_not_the_servers_certificate() {
        let out = snap(
            ErrorKind::Tls {
                host: "git.example.org".into(),
                cause: "received fatal alert: CertificateRequired".into(),
                problem: TlsProblem::ClientCertificate,
            },
            RequestCtx::default(),
        );
        assert!(out.contains("client certificate"), "{out}");
        assert!(!out.contains("renew"), "{out}");
        assert!(out.contains("Acceptable client certificate CA names"), "{out}");
        // Bug this prevents: steps that read "see which authorities the server takes client
        // certificates from" and "a proxy that presents it", with no "it" to present.
        insta::assert_snapshot!(out);
    }

    /// The two branches must not converge: telling someone to check the port when the port is
    /// correct is the failure this split exists to prevent.
    #[test]
    fn a_plaintext_connect_does_not_blame_the_port() {
        let plain = snap(
            ErrorKind::Tls {
                host: "172.17.0.1:39683".into(),
                cause: "received corrupt message of type InvalidContentType".into(),
                problem: TlsProblem::Plaintext,
            },
            RequestCtx::default(),
        );
        assert!(plain.contains("http://172.17.0.1:39683"), "{plain}");
        assert!(!plain.contains(":3000"), "must not suggest a different port:\n{plain}");

        let refused = snap(
            ErrorKind::Connect {
                host: "git.example.org".into(),
                port: 443,
                cause: "connection refused".into(),
                scheme: "https".into(),
            },
            RequestCtx::default(),
        );
        assert!(refused.contains("the connection failed"), "{refused}");
    }

    /// Bug this prevents: the advice for a refused connection asserting `https://` whatever the
    /// request actually used, and then suggesting a re-login with a bare `<host>:3000`.
    ///
    /// For a plain-HTTP instance on a private address the first is merely wrong — it sends the
    /// reader to curl a URL the server does not serve. The second is worse: a bare host makes
    /// `config::hosts::scheme_for` guess https for anything that is not loopback, so a reader
    /// who followed it would arrive at the *plaintext* failure the sibling branch above exists
    /// to explain. Two remedies, each walking the reader into the other's error.
    ///
    /// The renderer must repeat the scheme it was handed rather than choose one.
    #[test]
    fn a_refused_connect_repeats_the_scheme_the_request_used() {
        let http = snap(
            ErrorKind::Connect {
                host: "192.168.1.5".into(),
                port: 8080,
                cause: "tcp connect error: Connection refused (os error 111)".into(),
                scheme: "http".into(),
            },
            RequestCtx::default(),
        );
        assert!(
            !http.contains("https://"),
            "the request was plain HTTP; no part of the advice may switch the reader to \
             https:\n{http}"
        );
        assert!(http.contains("http://192.168.1.5:8080/api/v1/version"), "{http}");
        assert!(
            http.contains("--host http://192.168.1.5:3000"),
            "the login suggestion has to carry the scheme, or scheme_for guesses https for this \
             non-loopback host and the reader lands in the plaintext branch:\n{http}"
        );

        // And https is still https: the fix is to repeat the scheme, not to prefer http.
        let https = snap(
            ErrorKind::Connect {
                host: "git.example.org".into(),
                port: 443,
                cause: "connection refused".into(),
                scheme: "https".into(),
            },
            RequestCtx::default(),
        );
        assert!(https.contains("https://git.example.org"), "{https}");
        assert!(!https.contains("http://git.example.org"), "{https}");
    }

    #[test]
    fn snapshot_network_failure() {
        insta::assert_snapshot!(snap(
            ErrorKind::Connect {
                host: "git.example.org".into(),
                port: 443,
                cause: "tcp connect error: Connection refused (os error 111)".into(),
                scheme: "https".into(),
            },
            RequestCtx {
                host: Some("git.example.org".into()),
                method: Some("GET".into()),
                path: Some("/api/v1/user".into()),
                ..RequestCtx::default()
            }
        ));
    }

    #[test]
    fn snapshot_keyring_unavailable() {
        insta::assert_snapshot!(snap(
            ErrorKind::KeyringUnavailable { cause: KeyringCause::NoBackend },
            RequestCtx::default()
        ));
    }

    /// Bug this prevents: a host with an explicit port rendered as `localhost:8443:443`, a
    /// command that cannot run.
    #[test]
    fn the_s_client_hint_keeps_the_port_and_sends_sni_only_for_a_name() {
        assert_eq!(
            s_client_command("localhost:8443"),
            "openssl s_client -connect localhost:8443 -servername localhost </dev/null | head -20"
        );
        assert_eq!(
            s_client_command("git.example.org"),
            "openssl s_client -connect git.example.org:443 -servername git.example.org \
             </dev/null | head -20"
        );
        // IP literals, v4 and v6: no SNI name to send.
        assert_eq!(
            s_client_command("192.0.2.7:8443"),
            "openssl s_client -connect 192.0.2.7:8443 </dev/null | head -20"
        );
        assert_eq!(
            s_client_command("[::1]:8443"),
            "openssl s_client -connect [::1]:8443 </dev/null | head -20"
        );
        assert_eq!(
            s_client_command("[2001:db8::1]"),
            "openssl s_client -connect [2001:db8::1]:443 </dev/null | head -20"
        );
    }

    /// Bug this prevents: the advice suggesting `--host <where the redirect pointed>`. That
    /// address came over a connection nobody verified, and running it would send the user's
    /// token (`$GEA_TOKEN` included) to whoever chose it.
    #[test]
    fn an_insecure_redirect_never_suggests_its_target_as_a_host() {
        let out = snap(
            ErrorKind::InsecureRedirectRefused {
                from: "https://git.example.org:443".into(),
                to: "https://elsewhere.example:443".into(),
                source: InsecureSource::Flag,
            },
            RequestCtx::default(),
        );
        let (_, todo) = out.split_once("what to do:").expect("advice");
        assert!(!todo.contains("elsewhere.example"), "{out}");
        assert!(!out.contains("--host https://elsewhere"), "{out}");
        assert!(todo.contains("redirected"), "{out}");
    }

    /// Bug this prevents: checks off because of the host's stored `insecure` setting, and the
    /// advice speaking only of the flag, with a check step it said would run with checks on —
    /// which, with the setting still stored, it would not.
    #[test]
    fn an_insecure_redirect_from_the_stored_setting_names_how_to_unset_it() {
        let host: crate::config::HostKey = "git.example.org".parse().expect("a host");
        let out = snap(
            ErrorKind::InsecureRedirectRefused {
                from: "https://git.example.org:443".into(),
                to: "https://elsewhere.example:443".into(),
                source: InsecureSource::Setting { host },
            },
            RequestCtx { instance: Some("git.example.org".into()), ..RequestCtx::default() },
        );
        assert!(out.contains("gea config unset insecure --host git.example.org"), "{out}");
        assert!(!out.contains("with checks on"), "{out}");
        assert!(!out.contains("--insecure-skip-tls-verify"), "{out}");
    }

    #[test]
    fn snapshot_insecure_redirect_refused() {
        insta::assert_snapshot!(snap(
            ErrorKind::InsecureRedirectRefused {
                from: "https://git.example.org:443".into(),
                to: "https://elsewhere.example:443".into(),
                source: InsecureSource::Flag,
            },
            RequestCtx::default()
        ));
    }

    #[test]
    fn snapshot_redirect_refused_too_many() {
        insta::assert_snapshot!(snap(
            ErrorKind::RedirectRefused {
                reason: RedirectRefusal::TooMany { limit: 10 },
                location: "https://git.example.org/user/login?redirect_to=%2F".into(),
            },
            ctx()
        ));
    }

    #[test]
    fn snapshot_redirect_target_unreachable() {
        let kind = ErrorKind::RedirectTargetUnreachable {
            url: "https://objects.example-cdn.net/bucket/asset.tar.gz".into(),
            failure: Box::new(ErrorKind::Connect {
                host: "objects.example-cdn.net".into(),
                port: 443,
                cause: "connection refused".into(),
                scheme: "https".into(),
            }),
        };
        let text = snap(kind, ctx());
        // Auth and the instance's settings are for the instance: never at the storage host.
        assert!(!text.contains("gea auth") && !text.contains("--host"), "{text}");
        insta::assert_snapshot!(text);
    }

    #[test]
    fn snapshot_redirect_refused_downgrade() {
        insta::assert_snapshot!(snap(
            ErrorKind::RedirectRefused {
                reason: RedirectRefusal::Downgrade,
                location: "http://objects.example.org/bucket/asset.tar.gz".into(),
            },
            ctx()
        ));
    }

    #[test]
    fn snapshot_redirect_refused_signed() {
        let refused = |renamed: Option<&str>, to: &str| {
            let reason = RedirectRefusal::Signed { renamed: renamed.map(|r| r.parse().unwrap()) };
            let location = format!("https://git.example.org/api/v1/{to}");
            snap(ErrorKind::RedirectRefused { reason, location }, ctx())
        };
        insta::assert_snapshot!(format!(
            "{}\n{}",
            refused(None, "user/emails"),
            refused(Some("perf3ct/new"), "repos/perf3ct/new/issues"),
        ));
    }

    #[test]
    fn snapshot_redirect_refused_not_http() {
        insta::assert_snapshot!(snap(
            ErrorKind::RedirectRefused {
                reason: RedirectRefusal::NotHttp { scheme: "file".into() },
                location: "file:///etc/gitea/app.ini".into(),
            },
            ctx()
        ));
    }

    #[test]
    fn snapshot_tls_verification_disabled() {
        insta::assert_snapshot!(snap(
            ErrorKind::TlsVerificationDisabled { source: InsecureSource::Flag },
            RequestCtx::default()
        ));
    }

    #[test]
    fn snapshot_ssh_signing_with_a_clock_too_far_off() {
        let mut ctx = ctx();
        ctx.method = Some("POST".into());
        insta::assert_snapshot!(snap(
            ErrorKind::SshSigning {
                host: "git.example.org".into(),
                key: "SHA256:abc".into(),
                failure: SignFailure::ClockSkew { ahead_secs: -45 },
            },
            ctx
        ));
    }

    #[test]
    fn snapshot_ssh_signing_with_two_agent_keys() {
        insta::assert_snapshot!(snap(
            ErrorKind::SshSigning {
                host: "git.example.org".into(),
                key: "ssh-agent".into(),
                failure: SignFailure::AgentKeyAmbiguous(vec![
                    "SHA256:aaaa".into(),
                    "SHA256:bbbb".into(),
                ]),
            },
            RequestCtx::default()
        ));
    }

    #[test]
    fn snapshot_basic_auth_refused_for_a_security_key() {
        insta::assert_snapshot!(snap(
            ErrorKind::BasicAuthRefused {
                host: "git.example.org".into(),
                reason: BasicRefusal::WebAuthnEnrolled,
            },
            RequestCtx::default()
        ));
    }

    /// Bug this prevents: a wrong password on `--with-password --create-token` reported as a
    /// rejected token, whose advice (make a new token) is no way out for a password.
    #[test]
    fn snapshot_basic_auth_refused_for_a_wrong_password() {
        insta::assert_snapshot!(snap(
            ErrorKind::BasicAuthRefused {
                host: "git.example.org".into(),
                reason: BasicRefusal::WrongPassword,
            },
            RequestCtx::default()
        ));
    }

    #[test]
    fn snapshot_tls_verification_disabled_by_setting() {
        let host = crate::config::HostKey::parse("git.example.org").unwrap();
        insta::assert_snapshot!(snap(
            ErrorKind::TlsVerificationDisabled { source: InsecureSource::Setting { host } },
            RequestCtx::default()
        ));
    }

    #[test]
    fn snapshot_connection_setting() {
        insta::assert_snapshot!(snap(
            ErrorKind::ConnectionSetting {
                host: "git.example.org".into(),
                key: crate::config::InstanceKey::ClientKey,
                path: Some(PathBuf::from("/home/u/key.pem")),
                reason: "the key is encrypted, and rustls needs an unencrypted PEM key; convert \
                         it with: openssl pkey -in key.pem -out key-plain.pem"
                    .into(),
            },
            RequestCtx::default()
        ));
    }

    #[test]
    fn snapshot_tls_client_certificate_required() {
        insta::assert_snapshot!(snap(
            ErrorKind::Tls {
                host: "git.internal.corp".into(),
                cause: "received fatal alert: CertificateRequired".into(),
                problem: TlsProblem::ClientCertificateRequired,
            },
            RequestCtx::default()
        ));
    }

    #[test]
    fn snapshot_decode_names_the_pointer() {
        let mut c = ctx();
        c.method = Some("GET".into());
        c.path = Some("/api/v1/repos/perf3ct/gea/pulls".into());
        c.status = Some(200);
        insta::assert_snapshot!(snap(
            ErrorKind::Decode {
                pointer: "/3/head/repo/owner/login".into(),
                expected: "invalid type: null, expected a string".into(),
                body_excerpt: r#"[{"head":{"repo":{"owner":{"login":null}}}}]"#.into(),
            },
            c
        ));
    }

    #[test]
    fn snapshot_unknown_json_field() {
        insta::assert_snapshot!(snap(
            ErrorKind::UnknownJsonField {
                given: "titel".into(),
                available: vec!["number".into(), "title".into(), "state".into(), "url".into()],
                suggest: Some("title".into()),
            },
            RequestCtx::default()
        ));
    }

    #[test]
    fn snapshot_forbidden_is_not_a_scope_problem() {
        insta::assert_snapshot!(snap(
            ErrorKind::Forbidden {
                server_message: "user is not a collaborator on this repository".into()
            },
            ctx()
        ));
    }

    #[test]
    fn snapshot_rate_limited() {
        let mut c = ctx();
        c.status = Some(429);
        insta::assert_snapshot!(snap(
            ErrorKind::RateLimited {
                host: "git.example.org".into(),
                retry_after: Some(Duration::from_secs(30)),
            },
            c
        ));
    }

    #[test]
    fn snapshot_two_factor_required() {
        insta::assert_snapshot!(snap(
            ErrorKind::TwoFactorRequired { host: "git.example.org".into() },
            ctx()
        ));
    }

    /// The private-CA case, which is the one a self-hosted user actually hits.
    #[test]
    fn snapshot_tls_private_ca() {
        insta::assert_snapshot!(snap(
            ErrorKind::Tls {
                host: "git.internal.corp".into(),
                cause: "invalid peer certificate: UnknownIssuer".into(),
                problem: TlsProblem::UntrustedIssuer,
            },
            RequestCtx {
                host: Some("git.internal.corp".into()),
                method: Some("GET".into()),
                path: Some("/api/v1/user".into()),
                ..RequestCtx::default()
            }
        ));
    }

    /// The caret must land under the reported column, which only the `cont` fact alignment makes
    /// possible.
    #[test]
    fn snapshot_jq_compile_error_points_at_the_column() {
        insta::assert_snapshot!(snap(
            ErrorKind::JqCompile {
                expr: ".[] | .titel".into(),
                message: "undefined variable".into(),
                col: Some(6),
            },
            RequestCtx::default()
        ));
    }

    #[test]
    fn snapshot_ambiguous_remote() {
        insta::assert_snapshot!(snap(
            ErrorKind::AmbiguousRemote {
                candidates: vec![
                    RemoteCandidate {
                        remote: "fork".into(),
                        host: "git.example.org".into(),
                        slug: "me/gea".into(),
                    },
                    RemoteCandidate {
                        remote: "mirror".into(),
                        host: "codeberg.org".into(),
                        slug: "perf3ct/gea".into(),
                    },
                ],
            },
            RequestCtx::default()
        ));
    }

    #[test]
    fn snapshot_repo_not_resolved_shows_its_work() {
        insta::assert_snapshot!(snap(
            ErrorKind::RepoNotResolved {
                tried: vec![
                    Attempt::new("-R/--repo", "not given"),
                    Attempt::new("GEA_REPO / GITEA_REPO", "not set"),
                    Attempt::new("git config remote.*.gea-resolved", "no value"),
                    Attempt::new("remote name scoring", "no remote matched a configured host"),
                ],
            },
            RequestCtx::default()
        ));
    }

    /// Bug this prevents: `gea --host other.example run view 6442 -R o/r --exit-status` advising
    /// `gea run view 6442 -R o/r --log-failed`, which reaches the default host, and `pr checks`
    /// advising a bare `-R o/r` under a footer that names `--host`. Every remedy that names the
    /// repository carries the host as saved, quoted for a shell, through [`command`].
    #[test]
    fn check_and_run_remedies_name_the_host() {
        let repo = Some(RepoRef {
            host: Some("bücher.example:3000".into()),
            slug: RepoSlug::new("o", "r"),
        });
        let scope = " --host 'bücher.example:3000' -R o/r";
        let out = |kind| render(&Error::new(kind), Color::Never);
        let run = out(ErrorKind::RunFailed {
            repo: repo.clone(),
            run: "6442".into(),
            conclusion: "failure".into(),
            failed_jobs: vec![],
            url: None,
        });
        assert!(run.contains(&format!("gea run view 6442{scope} --log-failed")), "{run}");
        assert!(run.contains(&format!("gea run logs 6442{scope}")), "{run}");
        let pending = out(ErrorKind::ChecksPending {
            repo: repo.clone(),
            subject: CheckSubject::PullRequest { index: "42".into() },
            pending: vec![],
        });
        assert!(pending.contains(&format!("gea pr checks 42{scope}")), "{pending}");
        assert!(pending.contains(&format!("gea pr merge 42{scope} --auto")), "{pending}");
        let failed = out(ErrorKind::ChecksFailed {
            repo,
            subject: CheckSubject::PullRequest { index: "42".into() },
            failed: vec![],
        });
        assert!(failed.contains(&format!("gea pr checks 42{scope} --web")), "{failed}");
        // The note wraps; the command in it is whole once the lines are joined.
        let joined = failed.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(joined.contains(&format!("gea ci logs 42{scope}")), "{failed}");
    }

    /// Bug this prevents: a missing pull request or an archived repository on `--host
    /// other.example` advising `gea pr list --state all -R o/r` or `gea issue list -R o/r`,
    /// which reach the default host. Once the instance the command ran against is known, every
    /// `-R` a remedy prints comes with its `--host`, as saved and quoted for a shell; until then
    /// it is the bare `-R` it was.
    #[test]
    fn list_remedies_name_the_instance_they_ran_against() {
        let missing = || ErrorKind::ResourceNotFound {
            kind: Resource::PullRequest,
            id: "42".into(),
            slug: Some(RepoSlug::new("o", "r")),
            org: None,
            server_message: None,
        };
        let archived = || ErrorKind::Archived { slug: "o/r".into(), host: "h.example".into() };
        let out = |kind, instance: Option<&str>| {
            let e = Error::new(kind);
            let e = match instance {
                Some(i) => e.on_instance(i),
                None => e,
            };
            render(&e, Color::Never)
        };
        let scope = " --host 'bücher.example:3000' -R o/r";
        let text = out(missing(), Some("bücher.example:3000"));
        assert!(text.contains(&format!("gea pr list --state all{scope}")), "{text}");
        let text = out(archived(), Some("bücher.example:3000"));
        assert!(text.contains(&format!("gea issue list{scope}")), "{text}");
        let text = out(missing(), None);
        assert!(text.contains("gea pr list --state all -R o/r\n"), "{text}");
        // Not recorded: the host the error names.
        let text = out(archived(), None);
        assert!(text.trim_end().ends_with("gea issue list --host h.example -R o/r"), "{text}");
        // An instance already attached is the one that stays.
        let e = Error::new(missing()).on_instance("first.example").on_instance("second.example");
        assert_eq!(e.ctx.instance.as_deref(), Some("first.example"));
    }

    /// Bug this prevents: a `gea ci` advice naming another host's repository as
    /// `-R host/owner/name`, which for a subpath install (`h.example/gitea`) `-R` reads as the
    /// repository `gitea/o` on `h.example`. The host goes in `--host`, as saved and quoted for a
    /// shell, and the repository in `-R owner/name`.
    #[test]
    fn ci_commands_name_another_host_with_host() {
        let slug = RepoSlug::new("o", "r");
        for (host, repo, want) in [
            (None, None, "gea ci logs main"),
            (None, Some(&slug), "gea ci logs main -R o/r"),
            (Some("h.example"), None, "gea ci logs main --host h.example"),
            (
                Some("h.example/gitea"),
                Some(&slug),
                "gea ci logs main --host h.example/gitea -R o/r",
            ),
            (
                Some("bücher.example:3000"),
                Some(&slug),
                "gea ci logs main --host 'bücher.example:3000' -R o/r",
            ),
        ] {
            assert_eq!(
                ci_command("logs", Some("main"), host, repo).to_string(),
                want,
                "{host:?} {repo:?}"
            );
        }
    }

    /// A target quoted in the punctuation a URL was pasted with is printed as the URL inside,
    /// without its userinfo: a pasteable command never carries the password.
    #[test]
    fn a_wrapped_url_target_is_printed_as_the_url_without_its_password() {
        let printed =
            ci_command("logs", Some("<https://u:s3cret@h.example/o/r/actions/runs/5>"), None, None)
                .to_string();
        assert_eq!(printed, "gea ci logs https://h.example/o/r/actions/runs/5");
    }

    /// Bug this prevents: an operand the user named that starts with `-` (a milestone `-rc1`, a
    /// branch `-wip`) read as a flag when the printed command is pasted. `--host` and `-R` then
    /// come first and `--` ends the flags; an ordinary operand keeps its place before them.
    #[test]
    fn an_operand_that_looks_like_a_flag_follows_a_double_dash() {
        let slug = RepoSlug::new("o", "r");
        let host = Some("h.example");
        assert_eq!(
            command_with("milestone view", &["-rc1"], host, Some(&slug)).to_string(),
            "gea milestone view --host h.example -R o/r -- -rc1"
        );
        assert_eq!(
            command_with("package view", &["web", "-rc 1"], None, None).to_string(),
            "gea package view -- web '-rc 1'"
        );
        assert_eq!(
            command_with("package view", &["web", "1.0"], host, None).to_string(),
            "gea package view web 1.0 --host h.example"
        );
        assert_eq!(
            command_with("repo view", &[], host, None).to_string(),
            command("repo view", host, None)
        );
        assert_eq!(
            ci_command("logs", Some("-wip"), host, Some(&slug)).to_string(),
            "gea ci logs --host h.example -R o/r -- -wip"
        );
    }

    /// A placeholder the user fills in (`<TITLE>`) is an operand in its place, printed as
    /// written: quoting it would make it look like a value to keep. It never puts the operands
    /// behind `--`, and follows the `--` an operand that looks like a flag does.
    #[test]
    fn a_placeholder_is_an_unquoted_operand_in_its_place() {
        let slug = RepoSlug::new("o", "r");
        let host = Some("h.example");
        assert_eq!(
            command_with("project column add", &["Roadmap"], host, Some(&slug))
                .placeholder("<TITLE>")
                .to_string(),
            "gea project column add Roadmap <TITLE> --host h.example -R o/r"
        );
        assert_eq!(
            command_with("project column add", &["-wip"], host, Some(&slug))
                .placeholder("<TITLE>")
                .to_string(),
            "gea project column add --host h.example -R o/r -- -wip <TITLE>"
        );
    }

    /// A host spelled by its address is so spelled in every printed `--host`, and only that host.
    #[test]
    fn a_host_spelled_by_its_address_is_printed_so() {
        spell_host_as("h.example:3000", "http://h.example:3000");
        assert_eq!(
            command("repo view", Some("h.example:3000"), None),
            "gea repo view --host http://h.example:3000"
        );
        assert_eq!(command("repo view", Some("h.example"), None), "gea repo view --host h.example");
    }

    /// Commands that reach no instance, or name the one they mean themselves, and so carry no
    /// `--host`: signing in and out (which name their host when they know it) and the list of
    /// every configured host, the local help and operation search, a checkout's saved default,
    /// local aliases, and upgrading gea itself or naming its version.
    const HOST_FREE: &[&str] = &[
        "gea auth ",
        "gea --help",
        "gea raw search",
        "gea repo set-default",
        "gea alias ",
        "gea upgrade",
        "gea --version",
    ];

    /// Every `gea` command in a remedy's "what to do" lines.
    fn commands(advice: &Advice) -> Vec<String> {
        advice
            .todo
            .iter()
            .flat_map(|l| &l.frags)
            .filter_map(|f| match f {
                Frag::Cmd(c) if c.starts_with("gea ") => Some(c.clone()),
                Frag::Cmd(_)
                | Frag::Template(_)
                | Frag::Plain(_)
                | Frag::Url(_)
                | Frag::Literal(_) => None,
            })
            .collect()
    }

    /// Bug this prevents: a failure on `--host other.example` advising `gea api …`, `gea pr
    /// checks 42` or `gea issue list -R o/r`, each of which reaches the default host from
    /// wherever it is pasted. Once the instance is known, every command a remedy names carries
    /// it, for every variant — so a new remedy cannot forget it either.
    #[test]
    fn every_command_a_remedy_names_reaches_the_instance_it_ran_against() {
        let ctx = RequestCtx { instance: Some("inst.example".into()), ..ctx() };
        for kind in all_variants() {
            let name = variant_name(&kind);
            for cmd in commands(&advise(&kind, &ctx)) {
                if HOST_FREE.iter().any(|free| cmd.starts_with(free)) {
                    continue;
                }
                assert!(cmd.contains(" --host "), "{name}: {cmd}");
            }
        }
    }

    /// Bug this prevents: a wait that timed out on `--host other.example` advising the resume
    /// its caller wrote, `gea run watch 6442 -R o/r`, which waits on the default host's run 6442.
    /// A command a variant carries gets the instance too, unless it already names a host.
    #[test]
    fn a_carried_command_reaches_the_instance_too() {
        let on = RequestCtx { instance: Some("bücher.example:3000".into()), ..ctx() };
        let printed = |ctx: &RequestCtx, cmd: Command| reaching(ctx, &cmd).to_string();
        assert_eq!(
            printed(&on, Command::new("run watch 6442 -R o/r")),
            "gea run watch 6442 -R o/r --host 'bücher.example:3000'"
        );
        assert_eq!(
            printed(&on, Command::new("api version").with_host("h")),
            "gea api version --host h"
        );
        assert_eq!(printed(&ctx(), Command::new("run watch 1")), "gea run watch 1");
        let other = Carried::Other("git push origin main".into());
        assert_eq!(reaching_carried(&on, &other), Step::Cmd("git push origin main".into()));
    }

    /// Bug this prevents: a carried command whose operand starts with `-` (`gea ci rerun --
    /// -wip`) given its `--host` after the `--`, where a pasted command reads it as two more
    /// operands; one whose quoted operand contains ` -- ` (`'v1 -- beta'`) given its `--host`
    /// inside the quotes, found by searching the printed text for the `--`; and a plain-http host
    /// named by the bare name a later run reads as https. The host goes in among the flags of the
    /// command's parts, so every operand stays one word after the real `--`, if any.
    #[test]
    fn a_carried_command_names_its_host_among_the_flags_and_as_printed_everywhere() {
        let on = RequestCtx { instance: Some("h.example:3000".into()), ..ctx() };
        let printed = |cmd: Command| reaching(&on, &cmd).to_string();
        assert_eq!(
            printed(command_with("ci rerun", &["-wip"], None, None)),
            "gea ci rerun --host h.example:3000 -- -wip"
        );
        assert_eq!(
            printed(command_with("release view", &["v1 -- beta"], None, None)),
            "gea release view 'v1 -- beta' --host h.example:3000"
        );
        assert_eq!(
            printed(command_with("release view", &["-v1 -- beta"], None, None)),
            "gea release view --host h.example:3000 -- '-v1 -- beta'"
        );
        let named = command_with("ci rerun", &["-wip"], Some("other.example"), None);
        assert_eq!(printed(named.clone()), named.to_string());
        spell_host_as("h.example:3000", "http://h.example:3000");
        assert_eq!(
            printed(Command::new("run watch 6442 -R o/r")),
            "gea run watch 6442 -R o/r --host http://h.example:3000"
        );
    }

    /// A partly done write's retries: each `gea` one names the instance, among its flags; another
    /// program's prints as written.
    #[test]
    fn a_partly_done_write_names_the_instance_in_its_gea_retries_only() {
        let out = snap(
            ErrorKind::PartlyDone {
                what: "the release v1 -- beta was created".into(),
                done: vec![],
                failed: vec![("upload a.bin".into(), "the server answered 413".into())],
                retry: vec![
                    command_with("release upload", &["v1 -- beta", "a.bin"], None, None).into(),
                    Carried::Other("git push origin 'v1 -- beta'".into()),
                ],
            },
            RequestCtx { instance: Some("h.example".into()), ..ctx() },
        );
        assert!(out.contains("1. gea release upload 'v1 -- beta' a.bin --host h.example"), "{out}");
        assert!(out.contains("2. git push origin 'v1 -- beta'"), "{out}");
    }

    /// Bug this prevents: a conflict on `--host other.example` advising `gea api …` with no
    /// `--host`, and a path with a query in it pasted unquoted, which a shell splits at the `&`.
    #[test]
    fn the_api_command_a_remedy_names_carries_the_instance() {
        let ctx = RequestCtx { instance: Some("bücher.example:3000".into()), ..ctx() };
        let text = render(
            &Error {
                kind: Box::new(ErrorKind::Conflict { server_message: "m".into() }),
                ctx: Box::new(ctx.clone()),
            },
            Color::Never,
        );
        assert!(
            text.contains("1. gea api repos/perf3ct/gea/issues --host 'bücher.example:3000'"),
            "{text}"
        );
        let ctx = RequestCtx {
            method: Some("GET".into()),
            path: Some("/api/v1/repos/o/r/issues?state=all&page=2".into()),
            ..ctx
        };
        let api = |ctx: &RequestCtx| match api_request(ctx) {
            Some(Step::Api(c)) => Some(c.to_string()),
            _ => None,
        };
        assert_eq!(
            api(&ctx).as_deref(),
            Some("gea api 'repos/o/r/issues?state=all&page=2' --host 'bücher.example:3000'")
        );
        // Not known yet: as it was.
        assert_eq!(
            api(&RequestCtx { instance: None, ..ctx }).as_deref(),
            Some("gea api 'repos/o/r/issues?state=all&page=2'")
        );
    }

    /// Bug this prevents: "request a limited number of items" advising `gea api <path> --limit
    /// 500`, which reads one page whatever `--limit` says: `--limit` caps what `--paginate`
    /// fetches, and without it there are no further pages to cap.
    #[test]
    fn a_runaway_listing_is_capped_with_paginate() {
        let ctx = RequestCtx {
            method: Some("GET".into()),
            path: Some("/api/v1/repos/o/r/issues".into()),
            ..RequestCtx::default()
        };
        let text = render(
            &Error {
                kind: Box::new(ErrorKind::PaginationDidNotTerminate { pages: 1000, items: 50000 }),
                ctx: Box::new(ctx),
            },
            Color::Never,
        );
        assert!(text.contains("gea api repos/o/r/issues --paginate --limit 500\n"), "{text}");
    }

    /// Bug this prevents: a remedy for an error that names no request (a listing that never
    /// ended, as `gea api --paginate` raised it; a cancelled operation) falling back to `gea auth
    /// status`, which reads nothing the step is about. Without a path there is no command step.
    #[test]
    fn a_remedy_with_no_request_names_no_command_for_it() {
        let ctx = RequestCtx { path: None, method: None, ..ctx() };
        for kind in [
            ErrorKind::PaginationDidNotTerminate { pages: 10_000, items: 30_000 },
            ErrorKind::Cancelled,
            ErrorKind::Conflict { server_message: "busy".into() },
            ErrorKind::UnexpectedStatus { status: 418, body_excerpt: "teapot".into() },
        ] {
            let name = variant_name(&kind);
            let text =
                render(&Error { kind: Box::new(kind), ctx: Box::new(ctx.clone()) }, Color::Never);
            assert!(!text.contains("gea auth status"), "{name}: {text}");
            assert!(!text.contains("gea api"), "{name}: {text}");
        }
    }

    /// Bug this prevents: a dry run's remedy rebuilding the withheld write as a `gea api`
    /// command, which dropped the query string (`admin/users/x?purge=true` replayed without the
    /// purge), named `gea auth status` for a web-route write, and gave no warning when a value
    /// was only partly masked. The remedy shows the request as the dry run recorded it, as data:
    /// its method, its whole redacted URL and its redacted body, said not to be a command.
    #[test]
    fn a_withheld_write_is_shown_as_data_not_as_a_command() {
        use crate::dry_run::{DryRunLog, Withheld, WithheldBody, WithheldRequest};
        let withheld = |method: http::Method, url: &str, path: &str, body: WithheldBody| {
            let log = DryRunLog::new();
            let err = log.withhold(Withheld::Request(WithheldRequest {
                method: method.clone(),
                url: url.into(),
                body,
            }));
            // As the client attaches the request on the way out: the body survives it.
            let err = err.with_ctx(RequestCtx {
                method: Some(method.as_str().into()),
                path: Some(path.into()),
                instance: Some("git.example.org".into()),
                ..RequestCtx::default()
            });
            let advice = advise(&err.kind, &err.ctx);
            assert!(commands(&advice).is_empty(), "a command in {:?}", commands(&advice));
            render(&err, Color::Never)
        };
        let json = |s: &str| WithheldBody::Json(serde_json::from_str(s).unwrap());

        // The query is part of the request: a purge stays a purge.
        let text = withheld(
            http::Method::DELETE,
            "https://git.example.org/api/v1/admin/users/x?purge=true",
            "/api/v1/admin/users/x?purge=true",
            WithheldBody::None,
        );
        assert!(
            text.starts_with(
                "error: dry run: withheld DELETE https://git.example.org/api/v1/admin/users/x?purge=true\n"
            ),
            "{text}"
        );
        // The headline shows the request; the remedy does not say it twice, and has no body.
        let remedy = |text: &str| text.split_once("what to do:").map(|(_, r)| r.to_owned());
        assert!(remedy(&text).is_some_and(|r| !r.contains("admin/users/x")), "{text}");
        assert!(!text.contains("as data"), "{text}");
        assert!(!text.contains("gea "), "{text}");

        // The body as the report shows it, a partly masked value pointed out.
        let text = withheld(
            http::Method::POST,
            "https://git.example.org/api/v1/repos/o/r/hooks",
            "/api/v1/repos/o/r/hooks",
            json(r#"{"config":{"url":"https://ci:<redacted>@ci.example/hook"},"active":true}"#),
        );
        assert!(
            text.contains(
                "not a command to run):\n    {\n      \"config\": {\n        \"url\": \"https://ci:<redacted>@ci.example/hook\"\n"
            ),
            "{text}"
        );
        assert!(remedy(&text).is_some_and(|r| !r.contains("repos/o/r/hooks")), "{text}");
        assert!(text.contains("<redacted>, the real value is not shown"), "{text}");
        assert!(!text.contains("gea "), "{text}");

        // A web route is shown as the URL it is, with no `gea` command for it.
        let text = withheld(
            http::Method::POST,
            "https://git.example.org/user/settings/applications/oauth2",
            "/user/settings/applications/oauth2",
            WithheldBody::Form(vec![("name".into(), "ci".into())]),
        );
        assert!(text.contains("not a command to run):\n    name=ci\n"), "{text}");
        assert!(!text.contains("gea "), "{text}");
        assert!(!text.contains("<redacted>, the real value"), "{text}");

        // A body value is data: an escape sequence or a newline in it cannot reach the terminal.
        let text = withheld(
            http::Method::POST,
            "https://git.example.org/user/settings/applications/oauth2",
            "/user/settings/applications/oauth2",
            WithheldBody::Form(vec![("name".into(), "ci\u{1b}[2J\nx\u{7f}\u{9b}".into())]),
        );
        assert!(text.contains("    name=ci^[[2J^Jx^?\\u{9b}\n"), "{text:?}");
        assert!(!text.contains('\u{1b}') && !text.contains('\u{9b}'), "{text:?}");
    }

    /// Bug this prevents: a web route whose query names an API path, such as a sign-in
    /// redirect's `?next=/api/v1/y`, read as that API path, and a `gea api` step built for a
    /// request that was never an API request. Only the path is searched for the API prefix.
    #[test]
    fn the_api_prefix_is_found_in_the_path_not_the_query() {
        let api = |path: &str| RequestCtx { path: Some(path.into()), ..ctx() };
        assert_eq!(api_rel(&api("/x?next=/api/v1/y")), None);
        assert_eq!(api_rel(&api("/x#/api/v1/y")), None);
        assert_eq!(
            api_rel(&api("/api/v1/repos/o/r?next=/api/v1/y")),
            Some("repos/o/r?next=/api/v1/y")
        );
        assert_eq!(api_rel(&api("/gitea/api/v1/repos/o/r#frag")), Some("repos/o/r#frag"));
        assert_eq!(api_rel(&api("/api/v1/version")), Some("version"));
    }

    /// Bug this prevents: a request on the web root read as an API request because its path
    /// holds `/api/v1/`, as every path of a repository `v1` owned by `api` does: a failed
    /// release download from `/api/v1/releases/download/x` advised `gea api
    /// releases/download/x`. Which root a request was sent to is recorded when it is sent, so
    /// the remedy no longer guesses it from the text.
    #[test]
    fn a_web_route_names_no_gea_api_step_whatever_its_path_says() {
        let api = RequestCtx {
            method: Some("GET".into()),
            path: Some("/api/v1/repos/api/v1/issues".into()),
            ..ctx()
        };
        assert_eq!(api_rel(&api), Some("repos/api/v1/issues"));
        assert!(
            matches!(api_request(&api), Some(Step::Api(ref s)) if s.to_string().contains("api repos/api/v1/issues")),
            "{:?}",
            api_request(&api)
        );

        let web = RequestCtx {
            path: Some("/api/v1/releases/download/v1/a.tgz".into()),
            route: crate::error::Route::Web,
            ..api
        };
        assert_eq!(api_rel(&web), None);
        assert!(api_request(&web).is_none());
        assert!(matches!(api_command(&web), Step::Prose(_)));
    }

    /// Bug this prevents: a remedy step reading the failed request back as
    /// `gea api 'repos/o/r/issues?token=<redacted>'` with nothing to say the masked value is not
    /// the one to send. The note comes with the step, so no variant can show the mask without it.
    #[test]
    fn every_remedy_step_that_shows_a_masked_value_says_so() {
        use crate::http::redact::MASK;
        let note = format!("{MASK}, the real value is not shown here");
        for method in ["GET", "POST", "PATCH", "DELETE"] {
            let ctx = RequestCtx {
                method: Some(method.into()),
                path: Some(format!("/api/v1/repos/o/r/issues?state=open&token={MASK}")),
                ..ctx()
            };
            let mut masked = Vec::new();
            for kind in all_variants() {
                let name = variant_name(&kind);
                // A `gea api` command is the one built from the request, whose path is where the
                // mask comes from; a saved host name with credentials in it is masked too, and
                // its remedy says what to do with that itself.
                let shows_mask = commands(&advise(&kind, &ctx))
                    .iter()
                    .any(|c| c.starts_with("gea api ") && c.contains(MASK));
                let err = Error { kind: Box::new(kind), ctx: Box::new(ctx.clone()) };
                let text = render(&err, Color::Never);
                if shows_mask {
                    masked.push(name);
                    assert_eq!(text.matches(&note).count(), 1, "{method} {name}: {text}");
                }
            }
            if method == "GET" {
                for name in [
                    "Conflict",
                    "StateConflict",
                    "UnexpectedStatus",
                    "Decode",
                    "PaginationDidNotTerminate",
                    "Cancelled",
                ] {
                    assert!(masked.contains(&name), "{name} no longer reads the request back");
                }
            }
        }
    }

    /// Bug this prevents: a listing that never ended advising `gea api 'repos/o/r/x?token=<redacted>'`
    /// with nothing to say the masked value is not the one to send. The note the withheld-request
    /// remedy carries is carried here too.
    #[test]
    fn a_pagination_remedy_with_a_masked_value_says_so() {
        let kind = || ErrorKind::PaginationDidNotTerminate { pages: 3, items: 9 };
        let at = |path: &str| RequestCtx { path: Some(path.into()), ..ctx() };
        let text = render(
            &Error::new(kind()).with_ctx(at("/api/v1/repos/o/r/issues?token=<redacted>")),
            Color::Never,
        );
        assert!(text.contains("<redacted>, the real value is not shown here"), "{text}");
        let text = render(
            &Error::new(kind()).with_ctx(at("/api/v1/repos/o/r/issues?state=closed")),
            Color::Never,
        );
        assert!(!text.contains("the real value"), "{text}");
    }

    /// Bug this prevents: after a cancelled `DELETE` or a refused `PATCH`/`POST`, "read the
    /// current state" or "check whether the request went through" advising `gea api -X DELETE
    /// …`, which sends the write again. A read is a `GET` of the resource, whatever failed.
    #[test]
    fn a_remedy_that_reads_never_repeats_the_write() {
        for method in ["DELETE", "PATCH", "POST", "PUT"] {
            let ctx = RequestCtx {
                method: Some(method.into()),
                path: Some("/api/v1/repos/o/r/issues/5".into()),
                ..ctx()
            };
            for kind in [
                ErrorKind::Cancelled,
                ErrorKind::StateConflict {
                    resource: None,
                    state: None,
                    server_message: "closed".into(),
                },
            ] {
                let text = render(
                    &Error { kind: Box::new(kind), ctx: Box::new(ctx.clone()) },
                    Color::Never,
                );
                assert!(text.contains("1. gea api repos/o/r/issues/5  ("), "{method}: {text}");
                assert!(!text.contains(" -X "), "{method}: {text}");
            }
        }
    }

    /// Bug this prevents: an archived repository advising `gea issue list -R o/r` on the
    /// default host when the instance was not recorded, though the error names its host, and
    /// `gea issue list -R ''` for a repository it could not name.
    #[test]
    fn archived_reads_reach_the_archived_repository() {
        let out = |slug: &str| {
            render(
                &Error::new(ErrorKind::Archived { slug: slug.into(), host: "h.example".into() }),
                Color::Never,
            )
        };
        let text = out("o/r");
        assert!(text.trim_end().ends_with("gea issue list --host h.example -R o/r"), "{text}");
        let text = out("");
        assert!(!text.contains("reads still work"), "{text}");
        assert!(!text.contains("-R ''"), "{text}");
    }

    /// Bug this prevents: a `run rerun 5` whose answer did not decode, a `PATCH` answered with
    /// an unexpected status, or a `POST` refused as a conflict advising `gea api -X POST …` as
    /// its first step, which sends the write again though it may have gone through. No remedy
    /// names a write: not even a dry run's, which shows the withheld one as data.
    #[test]
    fn no_remedy_repeats_a_write_that_may_have_been_sent() {
        for method in ["DELETE", "PATCH", "POST", "PUT"] {
            let ctx = RequestCtx {
                method: Some(method.into()),
                path: Some("/api/v1/repos/o/r/actions/runs/5/rerun".into()),
                ..ctx()
            };
            for kind in all_variants() {
                let name = variant_name(&kind);
                let cmds = commands(&advise(&kind, &ctx));
                for cmd in cmds {
                    assert!(!cmd.contains(" -X "), "{name} after {method}: {cmd}");
                }
            }
            for kind in [
                ErrorKind::Decode {
                    pointer: "/id".into(),
                    expected: "integer".into(),
                    body_excerpt: "{}".into(),
                },
                ErrorKind::UnexpectedStatus { status: 418, body_excerpt: "teapot".into() },
                ErrorKind::Conflict { server_message: "already running".into() },
            ] {
                let name = variant_name(&kind);
                let text = render(
                    &Error { kind: Box::new(kind), ctx: Box::new(ctx.clone()) },
                    Color::Never,
                );
                assert!(
                    text.contains("1. gea api repos/o/r/actions/runs/5 "),
                    "{name} after {method}: {text}"
                );
                assert!(!text.contains("gea api repos/o/r/actions/runs/5/rerun"), "{name}: {text}");
            }
        }
    }

    /// Bug this prevents: "read the current state" after a refused `pulls/12/merge` or a
    /// cancelled `…/dispatches` advising `gea api` of the action's own path, which takes only a
    /// write and answers a `GET` with 404 or 405. The read goes to the resource acted on, and
    /// where nothing reads that, the step says to check it and names no command.
    #[test]
    fn a_read_after_an_action_reads_what_it_acted_on() {
        let kinds = || {
            [
                ErrorKind::Cancelled,
                ErrorKind::Conflict { server_message: "busy".into() },
                ErrorKind::StateConflict {
                    resource: None,
                    state: None,
                    server_message: "x".into(),
                },
                ErrorKind::Decode {
                    pointer: "/id".into(),
                    expected: "integer".into(),
                    body_excerpt: "{}".into(),
                },
                ErrorKind::UnexpectedStatus { status: 418, body_excerpt: "teapot".into() },
            ]
        };
        let rendered = |method: &str, path: &str, kind: ErrorKind| {
            let ctx = RequestCtx {
                method: Some(method.into()),
                path: Some(format!("/api/v1/{path}")),
                ..ctx()
            };
            render(&Error { kind: Box::new(kind), ctx: Box::new(ctx) }, Color::Never)
        };
        for (method, path, read) in [
            ("POST", "repos/o/r/pulls/12/merge", "repos/o/r/pulls/12"),
            (
                "POST",
                "repos/o/r/actions/workflows/ci.yml/dispatches",
                "repos/o/r/actions/workflows/ci.yml",
            ),
            ("POST", "repos/o/r/actions/runs/5/jobs/9/rerun", "repos/o/r/actions/runs/5"),
            ("POST", "repos/o/r/transfer/accept", "repos/o/r"),
            ("POST", "repos/o/r/issues/5/stopwatch/stop", "repos/o/r/issues/5"),
            ("PATCH", "repos/o/r/issues/5", "repos/o/r/issues/5"),
        ] {
            for kind in kinds() {
                let text = rendered(method, path, kind);
                assert!(text.contains(&format!("1. gea api {read} ")), "{method} {path}: {text}");
            }
        }
        for kind in kinds() {
            let text = rendered("POST", "repos/o/r/pulls/comments/4/resolve", kind);
            assert!(text.contains("1. check the resource the request acted on  ("), "{text}");
            assert!(!text.contains("gea api"), "{text}");
        }
    }

    /// Bug this prevents: a missing team advising `gea team list --host h`, which refuses to run
    /// without the organization whose teams it lists. With the organization known it is named,
    /// quoted as a shell needs it; without one, the organizations are what there is to list.
    #[test]
    fn a_missing_team_lists_its_organizations_teams() {
        let ctx = RequestCtx { instance: Some("h.example".into()), ..RequestCtx::default() };
        let team = |org: Option<&str>| {
            render(
                &Error {
                    kind: Box::new(ErrorKind::ResourceNotFound {
                        kind: Resource::Team,
                        id: "devs".into(),
                        slug: None,
                        org: org.map(str::to_owned),
                        server_message: None,
                    }),
                    ctx: Box::new(ctx.clone()),
                },
                Color::Never,
            )
        };
        let text = team(Some("acme"));
        assert!(text.contains("there is no team devs in acme"), "{text}");
        assert!(text.contains("1. gea team list acme --host h.example"), "{text}");
        let text = team(Some("my org"));
        assert!(text.contains("1. gea team list 'my org' --host h.example"), "{text}");
        let text = team(None);
        assert!(text.contains("1. gea org list --host h.example"), "{text}");
        assert!(!text.contains("team list"), "{text}");
    }

    /// Bug this prevents: a team gea found missing from the organization's list, with no request
    /// answered 404, headlined `there is no team devs in acme (HTTP 404)`, and a name with a
    /// space in it read as two words: `there is no team my team in my org`. The status is said
    /// only when a server said it; a name that is not one plain word is quoted, Rust-string
    /// style (`"my team"`), which also shows a control character as an escape.
    #[test]
    fn a_missing_resource_found_locally_claims_no_status() {
        let missing = |id: &str, org: &str, status: Option<u16>| Error {
            kind: Box::new(ErrorKind::ResourceNotFound {
                kind: Resource::Team,
                id: id.into(),
                slug: None,
                org: Some(org.into()),
                server_message: None,
            }),
            ctx: Box::new(RequestCtx { status, ..RequestCtx::default() }),
        };
        let local = missing("devs", "acme", None);
        assert_eq!(error_headline(&local), "there is no team devs in acme");
        assert_eq!(local.to_string(), "there is no team devs in acme");
        assert!(render(&local, Color::Never).starts_with("error: there is no team devs in acme\n"));
        let served = missing("devs", "acme", Some(404));
        assert_eq!(error_headline(&served), "there is no team devs in acme (HTTP 404)");
        assert_eq!(
            error_headline(&missing("my team", "my org", None)),
            r#"there is no team "my team" in "my org""#
        );
        assert_eq!(
            error_headline(&missing("a\u{1b}[31m", "acme", None)),
            r#"there is no team "a\u{1b}[31m" in acme"#
        );
    }
}
