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

/// A remedy: command lines a reader can run, each quoted for a shell when it was built, and
/// advice, said rather than run (a remedy with a blank to fill in, one that would do more than
/// fix). The two are kept apart by kind, and stay apart in the report: `fix` holds only the
/// commands, run in turn (`a; b`), so a script can hand it to a shell and a person can paste it;
/// the advice goes with the check's detail ([`Check::shown_detail`]). Never a comment in `fix`:
/// an interactive zsh does not take `#` for one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fix {
    steps: Vec<Step>,
    /// The commands, as [`Fix::line`] joins them.
    text: String,
}

/// One part of a [`Fix`].
#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    /// A command line, run as it is.
    Command(String),
    /// What to do, said rather than run: one line.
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
    /// (PowerShell 5.1, which has no `&&`, included). Advice is not in it.
    fn line(steps: &[Step]) -> String {
        let commands: Vec<&str> = steps
            .iter()
            .filter_map(|s| match s {
                Step::Command(c) => Some(c.as_str()),
                Step::Advice(_) => None,
            })
            .collect();
        commands.join("; ")
    }

    /// The advice, joined with `; `, or `None` when there is none.
    pub fn advice_text(&self) -> Option<String> {
        let advice: Vec<&str> = self
            .steps
            .iter()
            .filter_map(|s| match s {
                Step::Advice(a) => Some(a.as_str()),
                Step::Command(_) => None,
            })
            .collect();
        (!advice.is_empty()).then(|| advice.join("; "))
    }

    /// The commands, or `None` when the fix is advice alone.
    pub fn command_text(&self) -> Option<&str> {
        (!self.text.is_empty()).then_some(self.text.as_str())
    }

    /// The last command step changed by `f`; the commands before it and advice are left as they
    /// are, so a redirection gets the output of the command that writes it alone.
    fn map_last_command(mut self, f: impl FnOnce(&str) -> String) -> Self {
        if let Some(Step::Command(c)) =
            self.steps.iter_mut().rev().find(|s| matches!(s, Step::Command(_)))
        {
            *c = f(c);
        }
        Self::of(self.steps)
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

    /// A program's command for PowerShell: a program named by a path is run with `&`, since
    /// PowerShell reads a quoted word first on a line as a string, and every word is in
    /// PowerShell's own single quotes where it needs quoting.
    pub fn powershell(words: &[&str]) -> Self {
        Self::command(powershell_line(words))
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

    /// This command with its output written to `path`: `gea completion bash > path`. Of a fix
    /// of several, the last command's output.
    #[must_use]
    pub fn to_file(self, path: &std::path::Path) -> Self {
        let path = gitea_core::dry_run::shell_word(&path.to_string_lossy());
        self.map_last_command(|c| format!("{c} > {path}"))
    }

    /// Several fixes as one: their commands run in turn, and their advice after all of them.
    /// `None` when there are none.
    pub fn all(fixes: impl IntoIterator<Item = Fix>) -> Option<Self> {
        let steps: Vec<Step> = fixes.into_iter().flat_map(|f| f.steps).collect();
        (!steps.is_empty()).then(|| Self::of(steps))
    }

    /// This PowerShell pipeline's output saved to `path` as UTF-8, which is what the script must
    /// be: `… | Set-Content -LiteralPath 'path' -Encoding utf8`. Of a fix of several, the last
    /// command's output. PowerShell 5.1's `>` writes UTF-16, and `-LiteralPath` takes a path with
    /// `[` or `*` in it as that file, not a pattern.
    #[must_use]
    pub fn to_file_powershell(self, path: &std::path::Path) -> Self {
        let path =
            crate::cmd::completion::engine::powershell_single_quoted(&path.to_string_lossy());
        self.map_last_command(|c| format!("{c} | Set-Content -LiteralPath {path} -Encoding utf8"))
    }

    /// The first command of a remedy gea's error renderer wrote ([`render::first_remedy`]): a
    /// command to run as it is, or, where the remedy has a blank to fill in, [advice](Fix::advice).
    /// Which it is was said where the remedy was written, never guessed from its text.
    pub fn rendered(remedy: render::Remedy) -> Self {
        match remedy {
            render::Remedy::Command(command) => Self::command(command),
            render::Remedy::Template(template) => Self::advice(&template),
        }
    }

    /// The first command of the remedy gea prints for `err`, so a check and a command that fails
    /// the same way say the same thing ([`Fix::rendered`]). `None` when that remedy has no
    /// command in it.
    pub fn from_error(err: &Error) -> Option<Self> {
        render::first_remedy(err).map(Self::rendered)
    }

    /// What to do, said rather than a command: it goes with the check's detail, never in `fix`,
    /// so a `fix` is never something that runs other than as meant.
    pub fn advice(text: &str) -> Self {
        let text = text.replace(['\n', '\r'], " ");
        Self::of(vec![Step::Advice(text.trim().to_owned())])
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }
}

/// `words` as one PowerShell command line; see [`Fix::powershell`].
pub fn powershell_line(words: &[&str]) -> String {
    let word = |w: &str| {
        let plain =
            !w.is_empty() && w.chars().all(|c| c.is_ascii_alphanumeric() || "-_./:\\".contains(c));
        if plain {
            w.to_owned()
        } else {
            crate::cmd::completion::engine::powershell_single_quoted(w)
        }
    };
    let Some((program, args)) = words.split_first() else { return String::new() };
    let mut line = match word(program) {
        bare if bare == *program && !program.contains(['/', '\\']) => bare,
        quoted => format!("& {quoted}"),
    };
    for arg in args {
        line.push(' ');
        line.push_str(&word(arg));
    }
    line
}

impl std::fmt::Display for Fix {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

/// A detail or a fix as the report has it: on standard output, where nothing else masks what was
/// typed ([`crate::output::without_typed`]). Called where they are shown, never where they are
/// built, so a path that builds one cannot skip it.
fn shown(text: impl Into<String>) -> String {
    crate::output::without_typed(text.into())
}

/// One check, as the report shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub name: CheckName,
    pub status: Status,
    /// One line, for a person. Never a secret: names and places only. Masked where it is
    /// shown ([`Check::shown_detail`]).
    pub detail: String,
    /// What to run, for a check that is not `ok`.
    pub fix: Option<Fix>,
}

impl Check {
    /// The detail as the report shows it: with the fix's advice after it (`… ; to do: …`), since
    /// advice is never in `fix`.
    ///
    /// The one place a detail leaves for the report, so what was typed is masked here
    /// ([`shown`]), whichever path built it.
    pub fn shown_detail(&self) -> String {
        shown(match self.fix.as_ref().and_then(Fix::advice_text) {
            Some(advice) => format!("{}; to do: {advice}", self.detail),
            None => self.detail.clone(),
        })
    }

    /// The fix's commands as the report shows them, masked as [`Check::shown_detail`] is.
    pub fn shown_fix(&self) -> Option<String> {
        self.fix.as_ref().and_then(Fix::command_text).map(shown)
    }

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
        st.serialize_field("detail", &self.shown_detail())?;
        st.serialize_field("fix", &self.shown_fix())?;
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
        doc: "commands that fix it, run as they are, for a check that is not ok; else null \
              (advice to fill in is in the detail)",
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
            let fix = check.shown_fix().unwrap_or_default();
            table.name_row([
                check.status.as_str(),
                check.name.as_str(),
                &check.shown_detail(),
                &fix,
            ]);
            continue;
        }
        let (mark, style) = check.status.mark();
        let detail = crate::output::table::defang_line(&check.shown_detail());
        table.row([
            Cell::drawn(paint(term, style, mark)),
            Cell::name(check.name.as_str()),
            Cell::prose(detail),
        ]);
        if let Some(fix) = check.shown_fix().filter(|_| check.status != Status::Ok) {
            table.row([
                Cell::name(String::new()),
                Cell::name(String::new()),
                Cell::name(format!("→ {}", defang(&fix))),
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

    /// Bug this prevents: every command of a fix of several redirected into the file, so the
    /// first truncated it and the last overwrote what it wrote. Only the last one's output is
    /// the file's.
    #[test]
    fn only_the_last_command_of_a_fix_is_written_to_the_file() {
        let two = || Fix::all([Fix::shell(&["mkdir", "-p", "d"]), Fix::shell(&["gea", "x"])]);
        let path = std::path::Path::new("d/out");
        assert_eq!(two().unwrap().to_file(path).command_text(), Some("mkdir -p d; gea x > d/out"));
        assert_eq!(
            two().unwrap().to_file_powershell(path).command_text(),
            Some("mkdir -p d; gea x | Set-Content -LiteralPath 'd/out' -Encoding utf8")
        );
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
        use render::Remedy;
        for template in [
            "gea config set pager VALUE --host forge.test",
            "gea config set ca_file /path/to/ca.pem --host forge.test",
            "ssh-add <key file>",
        ] {
            let fix = Fix::rendered(Remedy::Template(template.to_owned()));
            assert_eq!(fix.command_text(), None);
            assert_eq!(fix.advice_text().as_deref(), Some(template));
        }
        // Bug this prevents: a real host that happens to read like an example, or a word that
        // happens to read like a blank, turned into advice by guessing from the text. A command
        // with nothing to fill in stays a command, whatever it names.
        for real in [
            "gea auth login --host 'forge.test'",
            "gea auth login --host gitea.example.com",
            "gea api -X DELETE repos/o/r/labels/1 --host forge.test",
            "gea issue view 123456 --host forge.test",
        ] {
            assert_eq!(Fix::rendered(Remedy::Command(real.to_owned())).as_str(), real);
        }
        // What the error renderer marks as a template reaches doctor as advice.
        let e = Error::new(gitea_core::error::ErrorKind::NotAGitRepo);
        let fix = Fix::from_error(&e).expect("a remedy");
        assert!(fix.command_text().is_none() && fix.advice_text().is_some(), "{fix:?}");
    }

    /// Bug this prevents: several fixes joined with `;` where one is advice (`# …`), so every
    /// command after it was commented out with it and did nothing when pasted; and advice as a
    /// trailing `# …`, which an interactive zsh does not read as a comment. `fix` holds the
    /// commands alone; the advice goes with the detail.
    #[test]
    fn advice_is_never_in_the_fix() {
        let fix = Fix::all([
            Fix::advice("gea config set pager VALUE"),
            Fix::shell(&["chmod", "600", "/h/hosts.toml"]),
            Fix::advice("set ca_file"),
            Fix::shell(&["unset", "GEA_TOKEN"]),
        ])
        .unwrap();
        assert_eq!(fix.command_text(), Some("chmod 600 /h/hosts.toml; unset GEA_TOKEN"));
        assert_eq!(fix.advice_text().as_deref(), Some("gea config set pager VALUE; set ca_file"));
        let check = Check::warning(CheckName::Config, "found", Some(fix));
        let json = serde_json::to_value(&check).unwrap();
        assert_eq!(json["fix"], "chmod 600 /h/hosts.toml; unset GEA_TOKEN");
        assert_eq!(json["detail"], "found; to do: gea config set pager VALUE; set ca_file");
        let only = Check::warning(CheckName::Config, "found", Fix::all([Fix::advice("a")]));
        let json = serde_json::to_value(&only).unwrap();
        assert!(json["fix"].is_null(), "{json}");
        assert_eq!(json["detail"], "found; to do: a");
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
