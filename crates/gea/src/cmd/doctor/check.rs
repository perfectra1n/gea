//! One check's result, how a report of them is printed, and the exit code it ends in.

use gitea_core::error::{Error, ErrorKind, Result, render};
use serde::ser::SerializeStruct;
use serde::{Serialize, Serializer};

use crate::cmd::support::{Emit, Shown};
use crate::output::color::paint;
use crate::output::project::{FieldKind, FieldSpec};
use crate::output::table::Cell;
use crate::output::{Table, Term};

/// What `gea doctor` checks, in the order the report lists them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CheckName {
    /// This executable: its version, the API it was built for, where it is.
    Gea,
    /// `config.toml` and `hosts.toml`.
    Config,
    /// The environment variables gea reads that are set.
    Environment,
    /// Which host a command here would use, and why.
    Host,
    /// That host's connection settings: CA, client certificate, headers, timeout.
    Connection,
    /// Whether the host answers `GET /version`.
    Instance,
    /// Whether the credential works (`GET /user`).
    Account,
    /// The repository a command here would act on.
    Repository,
    /// git, and whether gea is its credential helper for the host.
    Git,
    /// Where SSH remotes connect.
    Ssh,
    /// The installed shell completion scripts.
    Completion,
}

impl CheckName {
    /// Every check, in report order.
    pub const ALL: &'static [Self] = &[
        Self::Gea,
        Self::Config,
        Self::Environment,
        Self::Host,
        Self::Connection,
        Self::Instance,
        Self::Account,
        Self::Repository,
        Self::Git,
        Self::Ssh,
        Self::Completion,
    ];

    /// The names, for `--json`'s field listing.
    pub const VALUES: &'static [&'static str] = &[
        "gea",
        "config",
        "environment",
        "host",
        "connection",
        "instance",
        "account",
        "repository",
        "git",
        "ssh",
        "completion",
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Gea => "gea",
            Self::Config => "config",
            Self::Environment => "environment",
            Self::Host => "host",
            Self::Connection => "connection",
            Self::Instance => "instance",
            Self::Account => "account",
            Self::Repository => "repository",
            Self::Git => "git",
            Self::Ssh => "ssh",
            Self::Completion => "completion",
        }
    }
}

/// How a check came out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Status {
    Ok,
    /// Works, but something deserves a look; the exit code stays 0.
    Warning,
    /// Broken: a command here would fail. Any one makes the exit code 1.
    Failed,
    /// Not run, and the detail says why (`--offline`, no host selected).
    Skipped,
}

impl Status {
    pub const VALUES: &'static [&'static str] = &["ok", "warning", "failed", "skipped"];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warning => "warning",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
        }
    }

    /// The mark a terminal shows, and its colour.
    fn mark(self) -> (&'static str, anstyle::Style) {
        use anstyle::AnsiColor;
        match self {
            Self::Ok => ("✓", AnsiColor::Green.on_default()),
            Self::Warning => ("!", AnsiColor::Yellow.on_default()),
            Self::Failed => ("✗", AnsiColor::Red.on_default()),
            Self::Skipped => ("-", anstyle::Style::new().dimmed()),
        }
    }
}

/// A remedy a reader can run: command lines, each quoted for a shell when it was built, and
/// advice, said as a shell comment (`# …`). Never bare prose, so a script can hand `fix` to a
/// shell and a person can paste it, and what is pasted either does what it says or nothing.
///
/// The parts are kept apart, by kind, so the line is always built the same way: the commands
/// first, run in turn (`a; b`), and all the advice after them in one comment, which can then
/// comment out nothing but itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fix {
    steps: Vec<Step>,
    /// The line, as [`Fix::line`] builds it from `steps`.
    text: String,
}

/// One part of a [`Fix`].
#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    /// A command line, run as it is.
    Command(String),
    /// What to do, said rather than run: one line, without its `#`.
    Advice(String),
}

impl Fix {
    fn of(steps: Vec<Step>) -> Self {
        let text = Self::line(&steps);
        Self { steps, text }
    }

    fn command(line: String) -> Self {
        Self::of(vec![Step::Command(line)])
    }

    /// The commands joined with `;`, which separates commands in every shell gea writes for
    /// (PowerShell 5.1, which has no `&&`, included), then the advice in one trailing comment.
    fn line(steps: &[Step]) -> String {
        let commands: Vec<&str> = steps
            .iter()
            .filter_map(|s| match s {
                Step::Command(c) => Some(c.as_str()),
                Step::Advice(_) => None,
            })
            .collect();
        let advice: Vec<&str> = steps
            .iter()
            .filter_map(|s| match s {
                Step::Advice(a) => Some(a.as_str()),
                Step::Command(_) => None,
            })
            .collect();
        match (commands.is_empty(), advice.is_empty()) {
            (_, true) => commands.join("; "),
            (true, false) => format!("# {}", advice.join("; ")),
            (false, false) => format!("{} # {}", commands.join("; "), advice.join("; ")),
        }
    }

    /// Each command step changed by `f`; advice is left as it is.
    fn map_commands(self, f: impl Fn(&str) -> String) -> Self {
        let steps = self
            .steps
            .into_iter()
            .map(|s| match s {
                Step::Command(c) => Step::Command(f(&c)),
                advice @ Step::Advice(_) => advice,
            })
            .collect();
        Self::of(steps)
    }

    /// A `gea` command, as every hint gea prints builds one.
    pub fn gea(command: render::Command) -> Self {
        Self::command(command.to_string())
    }

    /// Another program's command (`chmod`, `git`), each word quoted where a shell would split it.
    pub fn shell(words: &[&str]) -> Self {
        let quoted: Vec<String> =
            words.iter().map(|w| gitea_core::dry_run::shell_word(w)).collect();
        Self::command(quoted.join(" "))
    }

    /// Clear the environment variable `var` in the shell the user runs gea from: `unset VAR`,
    /// or on Windows, where that shell is PowerShell, `Remove-Item Env:VAR`.
    pub fn unset(var: &str) -> Self {
        Self::unset_on(var, cfg!(windows))
    }

    fn unset_on(var: &str, windows: bool) -> Self {
        match windows {
            true => Self::command(format!("Remove-Item Env:{var}")),
            false => Self::shell(&["unset", var]),
        }
    }

    /// This command with its output written to `path`: `gea completion bash > path`.
    #[must_use]
    pub fn to_file(self, path: &std::path::Path) -> Self {
        let path = gitea_core::dry_run::shell_word(&path.to_string_lossy());
        self.map_commands(|c| format!("{c} > {path}"))
    }

    /// Several fixes as one: their commands run in turn, and their advice after all of them.
    /// `None` when there are none.
    pub fn all(fixes: impl IntoIterator<Item = Fix>) -> Option<Self> {
        let steps: Vec<Step> = fixes.into_iter().flat_map(|f| f.steps).collect();
        (!steps.is_empty()).then(|| Self::of(steps))
    }

    /// This PowerShell pipeline's output saved to `path` as UTF-8, which is what the script must
    /// be: `… | Set-Content -Encoding utf8 'path'`. PowerShell 5.1's `>` writes UTF-16.
    #[must_use]
    pub fn to_file_powershell(self, path: &std::path::Path) -> Self {
        let path =
            crate::cmd::completion::engine::powershell_single_quoted(&path.to_string_lossy());
        self.map_commands(|c| format!("{c} | Set-Content -Encoding utf8 {path}"))
    }

    /// A command gea's error renderer already wrote out ([`render::first_remedy`]), kept from
    /// an error that could not be. One that cannot run as it is shown is [advice](Fix::advice).
    pub fn rendered(command: String) -> Self {
        if runs_as_shown(&command) { Self::command(command) } else { Self::advice(&command) }
    }

    /// The first command of the remedy gea prints for `err`, so a check and a command that fails
    /// the same way say the same thing. `None` when that remedy has no command in it; advice
    /// when it cannot run as it is shown ([`Fix::rendered`]).
    pub fn from_error(err: &Error) -> Option<Self> {
        render::first_remedy(err).map(Self::rendered)
    }

    /// What to do, said rather than a command: a shell comment (`# …`), which does nothing if
    /// pasted, so a `fix` is never something that runs other than as meant.
    pub fn advice(text: &str) -> Self {
        let text = text.replace(['\n', '\r'], " ");
        Self::of(vec![Step::Advice(text.trim().to_owned())])
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }
}

/// The words a remedy writes for something the reader fills in.
const PLACEHOLDERS: &[&str] = &[
    // An example one-time code.
    "123456", "VALUE", "FILE", "NAME", "ALIAS", "TITLE", "REMOTE", "NEW-URL", "PATH", "TOKEN",
    "HOST", "NUMBER", "KEY", "OWNER", "REPO",
];

/// Whether `command`, as a remedy shows it, can be run as it is: not when it holds a placeholder
/// to fill in ([`PLACEHOLDERS`], `/path/to/`), and not `config set headers`, which replaces every
/// header with the one given. (An upper-case word that is a real argument, `-X POST`, is not a
/// placeholder.)
fn runs_as_shown(command: &str) -> bool {
    // `<CODE>`, `<key file>`: something to fill in, and a redirect to a shell. A real value with
    // `<` or `>` in it is quoted, and rare enough in a remedy that advice costs nothing.
    let angled = command.contains(['<', '>']);
    let placeholder = command.split_whitespace().any(|word| {
        // `SHA256:…`: a key's fingerprint, to be filled in.
        if word.starts_with("SHA256:") || names_an_example_host(word) {
            return true;
        }
        let word = word.trim_matches(|c: char| !c.is_alphanumeric() && c != '_' && c != '-');
        PLACEHOLDERS.contains(&word)
    });
    let placeholder = angled || placeholder;
    !placeholder && !command.contains("/path/to/") && !command.contains("config set headers")
}

/// Whether `word` names one of the hosts reserved for examples (RFC 2606: `example.org`,
/// `.com`, `.net`, and any name under them), which a remedy writes for a host to fill in.
fn names_an_example_host(word: &str) -> bool {
    word.split(['/', ':', '=', '@', '\'', '"'])
        .map(|part| part.trim_end_matches('.').to_ascii_lowercase())
        .any(|part| {
            ["example.org", "example.com", "example.net"]
                .iter()
                .any(|e| part == *e || part.ends_with(&format!(".{e}")))
        })
}

impl std::fmt::Display for Fix {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

/// One check, as the report shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub name: CheckName,
    pub status: Status,
    /// One line, for a person. Never a secret: names and places only.
    pub detail: String,
    /// What to run, for a check that is not `ok`.
    pub fix: Option<Fix>,
}

impl Check {
    pub fn ok(name: CheckName, detail: impl Into<String>) -> Self {
        Self { name, status: Status::Ok, detail: detail.into(), fix: None }
    }

    pub fn warning(name: CheckName, detail: impl Into<String>, fix: Option<Fix>) -> Self {
        Self { name, status: Status::Warning, detail: detail.into(), fix }
    }

    pub fn failed(name: CheckName, detail: impl Into<String>, fix: Option<Fix>) -> Self {
        Self { name, status: Status::Failed, detail: detail.into(), fix }
    }

    pub fn skipped(name: CheckName, why: impl Into<String>) -> Self {
        Self { name, status: Status::Skipped, detail: why.into(), fix: None }
    }

    /// A check that failed because of `err`: its headline as the detail, prefixed with
    /// `context` when given, and the remedy gea gives for it as the fix.
    pub fn from_error(name: CheckName, context: Option<&str>, err: &Error) -> Self {
        let headline = render::error_headline(err);
        let detail = match context {
            Some(c) => format!("{c}: {headline}"),
            None => headline,
        };
        Self::failed(name, detail, Fix::from_error(err))
    }
}

impl Serialize for Check {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        let mut st = s.serialize_struct("Check", 4)?;
        st.serialize_field("name", self.name.as_str())?;
        st.serialize_field("status", self.status.as_str())?;
        st.serialize_field("detail", &self.detail)?;
        st.serialize_field("fix", &self.fix.as_ref().map(Fix::as_str))?;
        st.end()
    }
}

/// `--json` selectable fields: one object per check.
pub(crate) const FIELDS: &[FieldSpec] = &[
    FieldSpec { name: "name", kind: FieldKind::Enum(CheckName::VALUES), doc: "what was checked" },
    FieldSpec { name: "status", kind: FieldKind::Enum(Status::VALUES), doc: "how it came out" },
    FieldSpec {
        name: "detail",
        kind: FieldKind::Str,
        doc: "what was found; names and places, never a secret",
    },
    FieldSpec {
        name: "fix",
        kind: FieldKind::Str,
        doc: "a command that fixes it, for a check that is not ok; else null",
    },
];

/// The report: every check through `emit`, as a list.
///
/// On a terminal, one row per check (a coloured mark, the name, the detail) and the fix on a row
/// of its own beneath, after an arrow. In a pipe, tab-separated `status name detail fix`, one
/// line per check, so `cut -f` works.
pub fn show(emit: &mut Emit, checks: &[Check]) -> Result<()> {
    let term = *emit.term();
    emit.list(checks, Shown::truncated("checks"), |table| draw(table, checks, &term))
}

fn draw(table: &mut Table, checks: &[Check], term: &Term) {
    for check in checks {
        if !term.tty {
            let fix = check.fix.as_ref().map(Fix::as_str).unwrap_or_default();
            table.name_row([check.status.as_str(), check.name.as_str(), &check.detail, fix]);
            continue;
        }
        let (mark, style) = check.status.mark();
        let detail = crate::output::table::defang_line(&check.detail);
        table.row([
            Cell::drawn(paint(term, style, mark)),
            Cell::name(check.name.as_str()),
            Cell::prose(detail),
        ]);
        if let Some(fix) = check.fix.as_ref().filter(|_| check.status != Status::Ok) {
            table.row([
                Cell::name(String::new()),
                Cell::name(String::new()),
                Cell::name(format!("→ {}", defang(fix.as_str()))),
            ]);
        }
    }
}

fn defang(s: &str) -> String {
    crate::output::table::defang_line(s)
}

/// The exit code: [`ErrorKind::DoctorFailed`] when any check failed, after the report is out;
/// warnings alone are success. `rerun` is `gea doctor` with the flags that chose the host.
pub fn verdict(checks: &[Check], rerun: render::Command) -> Result<()> {
    let failed = checks.iter().filter(|c| c.status == Status::Failed).count();
    if failed == 0 {
        return Ok(());
    }
    Err(Error::new(ErrorKind::DoctorFailed { failed, total: checks.len(), rerun }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<Check> {
        vec![
            Check::ok(CheckName::Gea, "gea 0.2.6 (gitea-api 1.25.0) at /usr/local/bin/gea"),
            Check::warning(
                CheckName::Config,
                "hosts.toml can be read by other users",
                Some(Fix::shell(&["chmod", "600", "/home/u/.config/gea/hosts.toml"])),
            ),
            Check::failed(
                CheckName::Account,
                "the token was refused",
                Some(Fix::gea(render::command_with("auth login", &[], Some("forge.test"), None))),
            ),
            Check::skipped(CheckName::Repository, "the account check failed"),
        ]
    }

    #[test]
    fn check_table_renders_symbols_and_fixes() {
        let mut tty = Table::new(&Term::tty(100));
        draw(&mut tty, &sample(), &Term::tty(100));
        let mut piped = Table::new(&Term::piped());
        draw(&mut piped, &sample(), &Term::piped());
        insta::assert_snapshot!(format!(
            "--- tty ---\n{}--- piped ---\n{}",
            tty.render_to_string(),
            piped.render_to_string()
        ));
    }

    #[test]
    fn json_lists_checks_with_null_fix_when_ok() {
        let v = serde_json::to_value(sample()).unwrap();
        assert_eq!(v[0]["name"], "gea");
        assert_eq!(v[0]["status"], "ok");
        assert!(v[0]["fix"].is_null(), "{v}");
        assert_eq!(v[1]["fix"], "chmod 600 /home/u/.config/gea/hosts.toml");
        let keys: Vec<&str> = v[0].as_object().unwrap().keys().map(String::as_str).collect();
        let declared: Vec<&str> = FIELDS.iter().map(|f| f.name).collect();
        assert_eq!(keys, declared);
    }

    #[test]
    fn a_failed_check_is_exit_1_and_warnings_alone_are_not() {
        let rerun = render::command_with("doctor", &[], Some("forge.test"), None);
        let e = verdict(&sample(), rerun.clone()).expect_err("one failed");
        assert_eq!(e.exit_code(), 1);
        assert_eq!(render::error_headline(&e), "1 of 4 checks failed");
        assert!(render::render(&e, render::Color::Never).contains("gea doctor --host forge.test"));
        let warnings: Vec<Check> =
            sample().into_iter().filter(|c| c.status != Status::Failed).collect();
        assert!(verdict(&warnings, rerun).is_ok());
    }

    #[test]
    fn fix_from_error_reuses_the_renderers_remedy() {
        let e = Error::new(ErrorKind::NotAuthenticated { host: "forge.test".into() });
        let fix = Fix::from_error(&e).expect("a command");
        assert!(fix.as_str().starts_with("gea auth login"), "{fix}");
        assert!(fix.as_str().contains("forge.test"), "{fix}");
    }

    /// **Security.** Bug this prevents: a `fix` that pastes into something other than a fix: a
    /// placeholder (`gea config set pager VALUE`, `config set ca_file /path/to/ca.pem`) that sets
    /// the literal word, or `gea config set headers x:`, which replaces every header with one and
    /// so drops the others. A remedy that is not a command to run as it is shown is advice: a
    /// shell comment, which does nothing pasted.
    #[test]
    fn a_remedy_that_cannot_run_as_shown_is_advice() {
        for advice in [
            "gea config set pager VALUE --host forge.test",
            "gea config set ca_file /path/to/ca.pem --host forge.test",
            "gea config set headers x-proxy: --host forge.test",
            "gea config set headers 'NAME:' --host forge.test",
            "gea config set ssh_host ALIAS --host forge.test",
            "gea --otp <CODE> <command>",
            "gea auth login --host git.example.org",
            "NO_PROXY=git.example.org gea auth status",
            "gea auth login --host https://example.org",
            "gea auth login --ssh-key <key file> --host forge.test",
            "ssh-add <key file>",
            "gea auth login --with-password --otp 123456 --host forge.test",
            "gea auth login --ssh-agent-key SHA256:… --host forge.test",
            "gea <command> -R owner/name --host forge.test",
        ] {
            let fix = Fix::rendered(advice.to_owned());
            assert!(fix.as_str().starts_with("# "), "{advice} -> {fix}");
        }
        let fix = Fix::rendered("gea auth login --host 'forge.test'".to_owned());
        assert_eq!(fix.as_str(), "gea auth login --host 'forge.test'");
        // An upper-case word that is a real argument is not a placeholder.
        let api = "gea api -X DELETE repos/o/r/labels/1 --host forge.test";
        assert_eq!(Fix::rendered(api.to_owned()).as_str(), api);
    }

    /// Bug this prevents: several fixes joined with `;` where one is advice (`# …`), so every
    /// command after it was commented out with it and did nothing when pasted. Commands come
    /// first, and the advice after them all, so it comments out only itself.
    #[test]
    fn advice_never_comments_out_a_command() {
        let fix = Fix::all([
            Fix::advice("gea config set pager VALUE"),
            Fix::shell(&["chmod", "600", "/h/hosts.toml"]),
            Fix::advice("set ca_file"),
            Fix::shell(&["unset", "GEA_TOKEN"]),
        ])
        .unwrap();
        assert_eq!(
            fix.as_str(),
            "chmod 600 /h/hosts.toml; unset GEA_TOKEN # gea config set pager VALUE; set ca_file"
        );
        let only = Fix::all([Fix::advice("a"), Fix::advice("b")]).unwrap();
        assert_eq!(only.as_str(), "# a; b");
    }

    #[test]
    fn an_unset_fix_is_the_one_the_platforms_shell_takes() {
        assert_eq!(Fix::unset_on("GEA_TOKEN", false).as_str(), "unset GEA_TOKEN");
        assert_eq!(Fix::unset_on("GEA_TOKEN", true).as_str(), "Remove-Item Env:GEA_TOKEN");
    }

    #[test]
    fn a_shell_fix_quotes_each_word() {
        assert_eq!(
            Fix::shell(&["chmod", "600", "/a b/hosts.toml"]).as_str(),
            "chmod 600 '/a b/hosts.toml'"
        );
    }

    #[test]
    fn names_and_statuses_list_every_variant() {
        let names: Vec<&str> = CheckName::ALL.iter().map(|n| n.as_str()).collect();
        assert_eq!(names, CheckName::VALUES);
        for s in [Status::Ok, Status::Warning, Status::Failed, Status::Skipped] {
            assert!(Status::VALUES.contains(&s.as_str()));
        }
    }

    /// Server text and paths reach a terminal defanged, so a hostile version string cannot
    /// rewrite the report.
    #[test]
    fn escape_sequences_in_a_detail_are_defanged() {
        let checks = [Check::ok(CheckName::Instance, "Gitea \u{1b}]0;owned\u{7}1.25")];
        let mut tty = Table::new(&Term::tty(100));
        draw(&mut tty, &checks, &Term::tty(100));
        assert!(!tty.render_to_string().contains('\u{1b}'), "{:?}", tty.render_to_string());
    }
}
