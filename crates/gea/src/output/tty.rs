//! Terminal detection, copied from `gh` on purpose.
//!
//! Every rule here is observable from a shell script, so "improving" one is a breaking
//! change. `gh` users pipe `gh` into `cut`, set `NO_COLOR` in CI, and set `GH_FORCE_TTY` to
//! get padded output inside `less`. `gea` answers the same knobs with the same semantics so
//! that the muscle memory transfers and so that a wrapper script written against `gh` keeps
//! working when it is repointed at `gea`.
//!
//! Two deliberate implementation choices:
//!
//! * TTY detection uses [`std::io::IsTerminal`], **not** the `is-terminal` crate. `atty` had
//!   a soundness bug, `is-terminal` superseded it, and then the standard library absorbed
//!   the functionality; `deny.toml` bans both so nobody re-adds them.
//! * Environment access goes through the [`Env`] trait rather than [`std::env::var`]. Rust
//!   test binaries run threads in one process, so a test that mutated the real environment
//!   would race every other test in the file. Injecting the environment makes the
//!   `GEA_FORCE_TTY` / `NO_COLOR` / `CLICOLOR_FORCE` matrix testable in parallel.

use std::io::IsTerminal;

use super::Stream;

/// Fallback terminal width. 80 is what `gh`, `git`, and `less` assume, and matching them
/// means a golden test of piped-with-forced-TTY output does not depend on the developer's
/// window size.
pub const DEFAULT_WIDTH: usize = 80;

/// The environment the detection rules read: [`gitea_core::config::Env`], the same trait every
/// other part of gea reads through, so `GEA_FORCE_TTY` gets the same fallbacks and the same
/// empty-is-unset rule as every other variable (see [`crate::env`]). Tests pass a `MapEnv`.
pub use gitea_core::config::{Env, MapEnv};

/// Everything the renderers need to know about where output is going.
///
/// Construct once in `main` and thread it down. Recomputing it per row would call
/// `isatty` and `ioctl(TIOCGWINSZ)` thousands of times in a large table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Term {
    /// Whether to use the human layout: padded columns, headers, banners, pager.
    /// **When this is false the table renderer emits raw TSV**, which is the contract that
    /// makes `gea pr list | cut -f2` work.
    pub tty: bool,
    /// Usable width in columns. Meaningful even when `tty` is false, because
    /// `GEA_FORCE_TTY=100` asks for padded 100-column output into a pipe.
    pub width: usize,
    /// Whether to emit SGR escapes. Separate from `tty` because `CLICOLOR_FORCE=1` colors a
    /// pipe and `NO_COLOR=1` de-colors a terminal.
    pub color: bool,
    /// Whether the terminal understands OSC 8 hyperlinks. Emitting them blindly leaves
    /// literal `\e]8;;` garbage in terminals that do not, so this is an allowlist.
    pub hyperlinks: bool,
}

impl Default for Term {
    /// The safe default is "a pipe": no padding, no color, no links. If detection is
    /// skipped by mistake, the failure mode is machine-readable output, not corrupted
    /// output.
    fn default() -> Self {
        Self { tty: false, width: DEFAULT_WIDTH, color: false, hyperlinks: false }
    }
}

/// Whether the stream a command's output reaches ([`super::stdout`]: stdout, or stderr while a
/// dry run's JSON report owns stdout) really is a terminal, ignoring `GEA_FORCE_TTY` — for a
/// decision about where a secret may be written, where a request for terminal *rendering* must
/// not count.
pub fn stdout_is_terminal() -> bool {
    is_terminal(Stream::current())
}

/// Whether the file `--output` names is a terminal device (`/dev/tty`, or `/dev/stdout` in one),
/// so text a contributor chose is written to it defanged. Opened for writing without creating or
/// truncating it, and only when it is a character device, so a regular file is never touched and
/// a FIFO never blocks; with `O_NOCTTY`, so the probe never makes a terminal the process's
/// controlling one.
///
/// Decided once per path for the process: every write that asks how to draw gets the same
/// answer, from one probe.
#[cfg(unix)]
pub fn path_is_terminal(path: &std::path::Path) -> bool {
    static DECIDED: std::sync::Mutex<std::collections::BTreeMap<std::path::PathBuf, bool>> =
        std::sync::Mutex::new(std::collections::BTreeMap::new());
    let mut decided = DECIDED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    *decided.entry(path.to_path_buf()).or_insert_with(|| probe(path))
}

#[cfg(unix)]
fn probe(path: &std::path::Path) -> bool {
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
    #[cfg(test)]
    {
        let mut probes = PROBES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *probes.entry(path.to_path_buf()).or_insert(0) += 1;
    }
    std::fs::metadata(path).is_ok_and(|m| m.file_type().is_char_device())
        && std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(PROBE_FLAGS)
            .open(path)
            .is_ok_and(|f| f.is_terminal())
}

/// The probe's open flags: without waiting (a serial line with no carrier would hold `open`
/// for ever) and without becoming the process's controlling terminal. The probe only asks;
/// nothing is written through it.
#[cfg(unix)]
const PROBE_FLAGS: i32 = libc::O_NONBLOCK | libc::O_NOCTTY;

#[cfg(all(unix, test))]
static PROBES: std::sync::Mutex<std::collections::BTreeMap<std::path::PathBuf, usize>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// How many times this process has probed `path`.
#[cfg(all(unix, test))]
fn probes(path: &std::path::Path) -> usize {
    let probes = PROBES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    probes.get(path).copied().unwrap_or(0)
}

/// Whether the file `--output` names is a terminal device: never, off Unix.
#[cfg(not(unix))]
pub fn path_is_terminal(_path: &std::path::Path) -> bool {
    false
}

/// Whether `stream` really is a terminal, ignoring `GEA_FORCE_TTY`.
pub fn stream_is_terminal(stream: Stream) -> bool {
    #[cfg(test)]
    if let Some(answer) = testing::STREAMS.with(std::cell::Cell::get) {
        return answer;
    }
    is_terminal(stream)
}

/// Whether `stream` is a regular file (`> out.txt`), by its descriptor: where output is
/// written as its exact bytes, whatever terminal it is drawn for.
pub fn stream_is_a_file(stream: Stream) -> bool {
    #[cfg(test)]
    if let Some(answer) = testing::FILE.with(std::cell::Cell::get) {
        return answer;
    }
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        let stat = match stream {
            Stream::Stdout => rustix::fs::fstat(std::io::stdout().as_fd()),
            Stream::Stderr => rustix::fs::fstat(std::io::stderr().as_fd()),
        };
        stat.is_ok_and(|st| rustix::fs::FileType::from_raw_mode(st.st_mode).is_file())
    }
    #[cfg(not(unix))]
    {
        let _ = stream;
        false
    }
}

/// Test seams for the process's own streams.
#[cfg(test)]
pub mod testing {
    thread_local! {
        pub(super) static STREAMS: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
        pub(super) static FILE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    }

    /// Have [`super::stream_is_a_file`] answer `answer` on this thread.
    pub fn stdout_is_a_file(answer: bool) {
        FILE.with(|f| f.set(Some(answer)));
    }

    /// Have [`super::stream_is_terminal`] answer `answer` on this thread, whatever the real
    /// stdout and stderr are, so a test does not depend on how `cargo test` was run.
    pub fn streams_are_terminals(answer: bool) {
        STREAMS.with(|s| s.set(Some(answer)));
    }
}

/// The process's stdin, for the commands that read a value or a body from it: the one place
/// gea takes hold of it, so a unit test reads nothing from it, as it would from `/dev/null`
/// under nextest. Under `cargo test` run from a terminal it is that terminal, and a test that
/// reached a read of it (a password, a body) waited for ever on a keyboard nobody was at.
pub fn stdin() -> Input {
    if cfg!(test) { Input::Empty(std::io::empty()) } else { Input::Process(std::io::stdin()) }
}

/// What [`stdin`] reads: the process's stdin, or nothing at all in a unit test.
pub enum Input {
    Process(std::io::Stdin),
    Empty(std::io::Empty),
}

impl Input {
    /// A buffered reader over it, sharing stdin's own buffer, so a line read here leaves the
    /// rest for whatever reads stdin next.
    pub fn lock(&self) -> Box<dyn std::io::BufRead + '_> {
        match self {
            Input::Process(stdin) => Box::new(stdin.lock()),
            Input::Empty(_) => Box::new(std::io::empty()),
        }
    }
}

impl std::io::Read for Input {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Input::Process(stdin) => stdin.read(buf),
            Input::Empty(empty) => empty.read(buf),
        }
    }
}

/// Whether the process's stdin is a terminal: the half of the prompt gate that is not output.
pub fn stdin_is_terminal() -> bool {
    real_terminal(|| std::io::stdin().is_terminal())
}

/// Whether the process's stderr is a terminal, where diagnostics go.
pub fn stderr_is_terminal() -> bool {
    real_terminal(|| std::io::stderr().is_terminal())
}

fn is_terminal(stream: Stream) -> bool {
    real_terminal(|| match stream {
        Stream::Stdout => std::io::stdout().is_terminal(),
        Stream::Stderr => std::io::stderr().is_terminal(),
    })
}

/// The one place a real stream's terminal-ness is read. Never a terminal in a unit test: nobody
/// is at the keyboard there, whichever runner started it. nextest hands each test `/dev/null`
/// and pipes, but `cargo test` run from a terminal hands them that terminal, and a confirmation
/// test then asked its question and waited for ever. A test that wants a terminal describes one
/// ([`Term::detect_with`], the interaction tests' own seams) instead of inheriting the runner's.
fn real_terminal(is: impl FnOnce() -> bool) -> bool {
    !cfg!(test) && is()
}

impl Term {
    /// Detect from the real process, for the stream a command's output reaches (see
    /// [`stdout_is_terminal`]): its TTY-ness, the real window size, and the real environment.
    pub fn detect() -> Self {
        Self::detect_for(Stream::current())
    }

    /// [`Term::detect`] for the process's own stdout, whoever else is printing: the dry-run
    /// report's terminal, written there after the command.
    pub fn detect_stdout() -> Self {
        Self::detect_for(Stream::Stdout)
    }

    fn detect_for(stream: Stream) -> Self {
        Self::detect_with(&crate::env::PROCESS, is_terminal(stream), real_width(stream))
    }

    /// The testable core of [`Term::detect`].
    ///
    /// `real_tty` and `real_width` are what the OS says; the environment can then override
    /// both. Order matters: `GEA_FORCE_TTY` is applied first (it can *create* a TTY), then
    /// color, then hyperlink capability, because both of the latter depend on whether we
    /// ended up in TTY mode.
    pub fn detect_with(env: &dyn Env, real_tty: bool, real_width: Option<usize>) -> Self {
        let natural_width = real_width.unwrap_or_else(|| columns_env(env).unwrap_or(DEFAULT_WIDTH));

        let (tty, width) = match force_tty(env) {
            Some(ForceTty::Width(w)) => (true, w),
            Some(ForceTty::Percent(p)) => (true, percent_of(natural_width, p)),
            Some(ForceTty::Plain) => (true, natural_width),
            None => (real_tty, natural_width),
        };

        // `gh`'s exact expression, including the precedence: a forced color wins over a
        // disabled one. Someone who sets both CLICOLOR_FORCE and NO_COLOR asked the more
        // specific question last.
        let color = color_forced(env) || (!color_disabled(env) && tty);

        Self { tty, width: width.max(1), color, hyperlinks: tty && hyperlink_capable(env) }
    }

    /// A `Term` that behaves like a pipe. Use in tests and for `--output <file>`.
    pub fn piped() -> Self {
        Self::default()
    }

    /// A `Term` that behaves like a colorless terminal of the given width. The workhorse for
    /// layout tests, where color escapes would just make goldens unreadable.
    pub fn tty(width: usize) -> Self {
        Self { tty: true, width, color: false, hyperlinks: false }
    }
}

/// The three shapes `GEA_FORCE_TTY` can take, mirroring `GH_FORCE_TTY`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ForceTty {
    /// `GEA_FORCE_TTY=100` — force TTY mode at exactly 100 columns.
    ///
    /// Note the gotcha, inherited from `GH_FORCE_TTY` deliberately: `GEA_FORCE_TTY=1` is the
    /// *integer* 1, so it forces a one-column terminal rather than acting as a boolean. Use
    /// `GEA_FORCE_TTY=true` for "just force it". Diverging here would break scripts that
    /// already carry `GH_FORCE_TTY=$COLUMNS`-style values.
    Width(usize),
    /// `GEA_FORCE_TTY=80%` — force TTY mode at 80% of the real width.
    Percent(u32),
    /// `GEA_FORCE_TTY=1`, `=true`, `=yes` — force TTY mode, keep the real width.
    Plain,
}

fn force_tty(env: &dyn Env) -> Option<ForceTty> {
    let raw = env.get("GEA_FORCE_TTY")?;
    let v = raw.trim();
    if v.is_empty() {
        // An empty value is treated as unset, so `GEA_FORCE_TTY=` in a wrapper script does
        // not silently force padded output.
        return None;
    }
    if let Some(pct) = v.strip_suffix('%') {
        // A percentage is checked before the integer case; `80%` must not parse as `80`.
        return Some(pct.trim().parse::<u32>().map_or(ForceTty::Plain, ForceTty::Percent));
    }
    if let Ok(w) = v.parse::<usize>() {
        return Some(ForceTty::Width(w));
    }
    Some(ForceTty::Plain)
}

/// Round-half-up percentage, clamped to at least 1 column so `1%` of an 80-column terminal
/// does not produce a zero-width table that panics the layout arithmetic.
fn percent_of(width: usize, pct: u32) -> usize {
    let scaled = width.saturating_mul(pct as usize);
    ((scaled + 50) / 100).max(1)
}

/// `NO_COLOR` (any non-empty value, per no-color.org) or `CLICOLOR=0`.
fn color_disabled(env: &dyn Env) -> bool {
    env.get("NO_COLOR").is_some_and(|v| !v.is_empty())
        || env.get("CLICOLOR").as_deref() == Some("0")
}

/// `CLICOLOR_FORCE` set to anything other than `0`.
fn color_forced(env: &dyn Env) -> bool {
    env.get("CLICOLOR_FORCE").is_some_and(|v| !v.is_empty() && v != "0")
}

/// Terminals known to implement OSC 8. This is an allowlist rather than a feature probe
/// because there is no way to ask a terminal what it supports without writing to it and
/// reading a reply, which would corrupt piped output and hang on terminals that do not
/// answer.
fn hyperlink_capable(env: &dyn Env) -> bool {
    if env.get("FORCE_HYPERLINK").as_deref() == Some("1") {
        return true;
    }
    if env.get("WT_SESSION").is_some_and(|v| !v.is_empty()) {
        return true;
    }
    // VTE gained OSC 8 in 0.50 (VTE_VERSION 5000). Older GNOME Terminals print the escape
    // as literal text, so the comparison must be a real numeric one.
    if env.get("VTE_VERSION").and_then(|v| v.trim().parse::<u32>().ok()).is_some_and(|v| v >= 5000)
    {
        return true;
    }
    matches!(
        env.get("TERM_PROGRAM").as_deref(),
        Some("iTerm.app" | "WezTerm" | "kitty" | "vscode" | "Hyper")
    )
}

/// `COLUMNS`, which is what `stty`-less environments and some CI runners set.
fn columns_env(env: &dyn Env) -> Option<usize> {
    env.get("COLUMNS")?.trim().parse().ok().filter(|w| *w > 0)
}

fn real_width(stream: Stream) -> Option<usize> {
    // As [`real_terminal`]: a unit test's width is the one it describes, not its runner's window.
    if cfg!(test) {
        return None;
    }
    let size = match stream {
        Stream::Stdout => terminal_size::terminal_size(),
        // `terminal_size`'s own order with stdout skipped: stderr, then stdin.
        Stream::Stderr => terminal_size::terminal_size_of(std::io::stderr())
            .or_else(|| terminal_size::terminal_size_of(std::io::stdin())),
    };
    size.map(|(terminal_size::Width(w), _)| w as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: `--output /dev/ttyS0`, a serial line with no carrier, hanging the
    /// probe in `open`, which waits for carrier unless told not to. The probe opens without
    /// waiting, and without making the terminal the process's controlling one.
    #[cfg(unix)]
    #[test]
    fn the_probe_opens_without_waiting() {
        assert_eq!(PROBE_FLAGS & libc::O_NONBLOCK, libc::O_NONBLOCK);
        assert_eq!(PROBE_FLAGS & libc::O_NOCTTY, libc::O_NOCTTY);
    }

    /// Bug this prevents: `--output PATH` probed again for every write that asks how to draw
    /// (each probe an `open` of the device), and a probe of a terminal the process has none of
    /// making it the process's controlling terminal. It is probed once per path, without
    /// `O_NOCTTY` left off.
    #[cfg(unix)]
    #[test]
    fn an_output_path_is_probed_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out");
        std::fs::write(&path, "").unwrap();
        // Counted for this path alone: another test probing another path cannot race it.
        assert!(!path_is_terminal(&path));
        assert!(!path_is_terminal(&path));
        assert_eq!(probes(&path), 1);
    }

    /// A file `--output` names is a terminal only when it is one: a regular file (which must not
    /// be created or emptied by the check), a missing path and `/dev/null` are not.
    #[test]
    fn a_path_is_a_terminal_only_when_it_is_one() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let file = dir.path().join("x.patch");
        std::fs::write(&file, "kept").expect("a file");
        assert!(!path_is_terminal(&file));
        assert_eq!(std::fs::read_to_string(&file).expect("still there"), "kept");
        assert!(!path_is_terminal(&dir.path().join("missing")));
        assert!(!dir.path().join("missing").exists(), "the check creates nothing");
        #[cfg(unix)]
        assert!(!path_is_terminal(std::path::Path::new("/dev/null")));
    }

    /// Bug this prevents: `cargo test` run from a terminal (rather than nextest, which gives each
    /// test `/dev/null` and pipes) hanging for good. Every confirmation test found a terminal on
    /// both streams, so asked its question and waited on a keyboard nobody was at; the rendering
    /// tests drew for a terminal and failed their snapshots. The test runs itself again with a
    /// pseudo-terminal as stdin, stdout and stderr, and the child asserts that no gate saw one.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_unit_test_never_sees_a_terminal_even_run_on_one() {
        const CHILD: &str = "GEA_TEST_ON_A_TERMINAL";
        // The variables that force a terminal or colours whatever the streams are.
        const FORCING: &[&str] =
            &["GEA_FORCE_TTY", "GH_FORCE_TTY", "CLICOLOR_FORCE", "FORCE_COLOR"];
        const NAME: &str = "output::tty::tests::a_unit_test_never_sees_a_terminal_even_run_on_one";
        if std::env::var_os(CHILD).is_some() {
            assert!(!crate::cmd::support::interact::streams_are_terminals());
            assert!(!stdout_is_terminal());
            assert!(!stdin_is_terminal());
            assert!(!stderr_is_terminal());
            assert!(!Term::detect().tty);
            // Nor opens the controlling terminal for an editor.
            assert!(crate::cmd::support::interact::controlling_tty().is_none());
            // And reads nothing from it, as from `/dev/null`, rather than wait on the keyboard.
            let mut read = Vec::new();
            std::io::Read::read_to_end(&mut stdin(), &mut read).expect("stdin reads");
            assert!(read.is_empty());
            return;
        }
        // A sandbox without pseudo-terminals cannot run this; that is no failure of gea's.
        let Some((master, path)) = pseudo_terminal() else { return };
        let open = || terminal_side(&path);
        let (Ok(stdin), Ok(stdout), Ok(stderr)) = (open(), open(), open()) else {
            eprintln!("skipped: the terminal side of the pseudo-terminal could not be opened");
            return;
        };
        // Whatever the child writes is read off the master, so it never fills the terminal's
        // buffer and stalls; the thread ends when the last terminal side closes.
        let mut master = std::fs::File::from(master);
        let drain = std::thread::spawn(move || {
            let mut said = Vec::new();
            let _ = std::io::Read::read_to_end(&mut master, &mut said);
            String::from_utf8_lossy(&said).into_owned()
        });
        let mut command = std::process::Command::new(std::env::current_exe().expect("this binary"));
        command.args(["--exact", NAME, "--test-threads=1", "--quiet"]).env(CHILD, "1");
        // What the runner's environment would force is no part of what this tests.
        for forcing in FORCING {
            command.env_remove(forcing);
        }
        for forcing in FORCING {
            assert!(
                command.get_envs().any(|(k, v)| k == *forcing && v.is_none()),
                "the child inherits {forcing}"
            );
        }
        let mut child =
            command.stdin(stdin).stdout(stdout).stderr(stderr).spawn().expect("the child test ran");
        // The command holds this side's copies of the terminal; the master reads end of file only
        // once they are closed.
        drop(command);
        // A child waiting on the terminal is the bug, so it is given a deadline, not for ever.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let status = loop {
            if let Some(status) = child.try_wait().expect("the child's status") {
                break status;
            }
            if std::time::Instant::now() > deadline {
                let _ = child.kill();
                panic!("the child test waited on the terminal");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        assert!(status.success(), "a gate saw the terminal: {status}");
        // The child's terminal sides are closed with it, so the master reads end of file (or
        // EIO, as Linux answers a pty with no other side) and the thread is done.
        let said = drain.join().unwrap_or_default();
        // The child ran this test, not none: an `--exact` name that matched nothing would pass.
        assert!(said.contains("1 passed"), "the child ran no test: {said}");
    }

    /// A new pseudo-terminal's master and the path of its terminal side, or `None` (said on
    /// stderr) where none can be opened.
    #[cfg(target_os = "linux")]
    fn pseudo_terminal() -> Option<(std::os::fd::OwnedFd, String)> {
        use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
        let opened = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).and_then(|master| {
            grantpt(&master)?;
            unlockpt(&master)?;
            let name = ptsname(&master, Vec::new())?;
            Ok((master, name))
        });
        let Ok((master, name)) = opened else {
            eprintln!("skipped: no pseudo-terminal could be opened here");
            return None;
        };
        let Ok(path) = name.into_string() else {
            eprintln!("skipped: the pseudo-terminal's name is not UTF-8");
            return None;
        };
        Some((master, path))
    }

    /// The terminal side of a pseudo-terminal, opened for reading and writing, with `O_NOCTTY`:
    /// never the controlling terminal of the process that opens it.
    #[cfg(target_os = "linux")]
    fn terminal_side(path: &str) -> std::io::Result<std::fs::File> {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new().read(true).write(true).custom_flags(libc::O_NOCTTY).open(path)
    }

    /// Bug this prevents: the pty test opening its terminal side as any `open` does, which in a
    /// process that leads a session with no controlling terminal makes that side its
    /// controlling terminal. The test runs itself again as such a process (`setsid`), opens a
    /// terminal side as the pty test does, and asserts it has no controlling terminal after.
    #[cfg(target_os = "linux")]
    #[test]
    fn opening_a_terminal_side_never_takes_it_for_the_controlling_terminal() {
        const CHILD: &str = "GEA_TEST_NO_CONTROLLING_TERMINAL";
        const NAME: &str = "output::tty::tests::\
                            opening_a_terminal_side_never_takes_it_for_the_controlling_terminal";
        if std::env::var_os(CHILD).is_some() {
            rustix::process::setsid().expect("a session of its own");
            let Some((_master, path)) = pseudo_terminal() else { return };
            let _side = terminal_side(&path).expect("the terminal side opens");
            let controlling = std::fs::OpenOptions::new().read(true).open("/dev/tty");
            assert!(controlling.is_err(), "opening {path} made it the controlling terminal");
            return;
        }
        let out = std::process::Command::new(std::env::current_exe().expect("this binary"))
            .args(["--exact", NAME, "--test-threads=1", "--quiet"])
            .env(CHILD, "1")
            .stdin(std::process::Stdio::null())
            .output()
            .expect("the child test ran");
        let said = String::from_utf8_lossy(&out.stdout);
        // A child that took the terminal is hung up on when its master closes: `SIGHUP`.
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{}: {said}{stderr}", out.status);
        // The child ran this test, not none: an `--exact` name that matched nothing would pass.
        assert!(said.contains("1 passed"), "the child ran no test: {said}");
    }

    /// Bug this prevents: treating `GEA_FORCE_TTY=100` as merely "force" and then padding
    /// to the real window size, so redirected output width depends on the developer's
    /// terminal and goldens differ per machine.
    #[test]
    fn force_tty_integer_is_an_absolute_width() {
        let t = Term::detect_with(&MapEnv::new().with("GEA_FORCE_TTY", "100"), false, Some(37));
        assert!(t.tty);
        assert_eq!(t.width, 100);
    }

    /// Bug this prevents: `80%` parsing as the integer `80` because the `%` was stripped by
    /// a lenient number parser, silently turning "80% of my window" into "80 columns".
    #[test]
    fn force_tty_percent_is_relative_to_the_real_width() {
        let env = MapEnv::new().with("GEA_FORCE_TTY", "50%");
        assert_eq!(Term::detect_with(&env, false, Some(200)).width, 100);
        // and it must not be confused with the absolute form
        let env = MapEnv::new().with("GEA_FORCE_TTY", "80%");
        assert_eq!(Term::detect_with(&env, false, Some(100)).width, 80);
    }

    /// Bug this prevents: a non-numeric force value (`GEA_FORCE_TTY=true`) falling through
    /// to `None` and leaving output in pipe mode, which is the exact opposite of the request.
    #[test]
    fn force_tty_other_value_forces_without_touching_width() {
        for v in ["true", "yes", "always"] {
            let t = Term::detect_with(&MapEnv::new().with("GEA_FORCE_TTY", v), false, Some(42));
            assert!(t.tty, "{v} should force TTY");
            assert_eq!(t.width, 42, "{v} must not override width");
        }
    }

    /// Documents the inherited gotcha rather than letting someone "fix" it: `=1` is the integer
    /// 1, so it forces a one-column terminal. `gh` behaves the same way, and a script written
    /// against `GH_FORCE_TTY` must not change meaning here.
    #[test]
    fn force_tty_one_is_a_width_not_a_boolean() {
        let t = Term::detect_with(&MapEnv::new().with("GEA_FORCE_TTY", "1"), false, Some(42));
        assert!(t.tty);
        assert_eq!(t.width, 1);
    }

    /// Bug this prevents: `GEA_FORCE_TTY=` (set but empty, a very common shell accident)
    /// forcing padded output into a pipe and breaking `cut -f2`.
    #[test]
    fn force_tty_empty_is_unset() {
        let t = Term::detect_with(&MapEnv::new().with("GEA_FORCE_TTY", ""), false, Some(42));
        assert!(!t.tty);
    }

    /// Bug this prevents: getting `gh`'s precedence backwards. `gh` computes
    /// `forced || (!disabled && tty)`, so `CLICOLOR_FORCE` wins over `NO_COLOR`. A script
    /// that sets both is asking for color.
    #[test]
    fn clicolor_force_beats_no_color() {
        let env = MapEnv::new().with("NO_COLOR", "1").with("CLICOLOR_FORCE", "1");
        assert!(Term::detect_with(&env, false, None).color);

        // NO_COLOR alone still wins over a real TTY.
        let env = MapEnv::new().with("NO_COLOR", "1");
        assert!(!Term::detect_with(&env, true, None).color);

        // CLICOLOR_FORCE=0 is not a force.
        let env = MapEnv::new().with("CLICOLOR_FORCE", "0");
        assert!(!Term::detect_with(&env, false, None).color);

        // CLICOLOR=0 disables on a TTY.
        let env = MapEnv::new().with("CLICOLOR", "0");
        assert!(!Term::detect_with(&env, true, None).color);

        // An empty NO_COLOR is not a disable, per no-color.org.
        let env = MapEnv::new().with("NO_COLOR", "");
        assert!(Term::detect_with(&env, true, None).color);
    }

    /// Bug this prevents: colorizing a pipe by default, which puts SGR escapes into TSV
    /// fields and breaks every downstream parser.
    #[test]
    fn pipes_are_colorless_by_default() {
        assert!(!Term::detect_with(&MapEnv::new(), false, None).color);
        assert!(Term::detect_with(&MapEnv::new(), true, None).color);
    }

    /// Bug this prevents: emitting OSC 8 on a terminal that renders it literally, leaving
    /// `\e]8;;https://...` visible in the output.
    #[test]
    fn hyperlinks_need_both_a_tty_and_a_known_terminal() {
        let known = MapEnv::new().with("TERM_PROGRAM", "WezTerm");
        assert!(Term::detect_with(&known, true, None).hyperlinks);
        assert!(!Term::detect_with(&known, false, None).hyperlinks);

        let unknown = MapEnv::new().with("TERM_PROGRAM", "Apple_Terminal");
        assert!(!Term::detect_with(&unknown, true, None).hyperlinks);

        // VTE is a numeric comparison, not a presence check.
        let old_vte = MapEnv::new().with("VTE_VERSION", "4205");
        assert!(!Term::detect_with(&old_vte, true, None).hyperlinks);
        let new_vte = MapEnv::new().with("VTE_VERSION", "5202");
        assert!(Term::detect_with(&new_vte, true, None).hyperlinks);

        let forced = MapEnv::new().with("FORCE_HYPERLINK", "1");
        assert!(Term::detect_with(&forced, true, None).hyperlinks);
    }

    /// Bug this prevents: ignoring `COLUMNS` and defaulting to 80 in environments where
    /// `ioctl(TIOCGWINSZ)` fails (containers, some CI runners), truncating output that had
    /// room.
    #[test]
    fn columns_env_is_the_fallback_before_eighty() {
        let env = MapEnv::new().with("COLUMNS", "120");
        assert_eq!(Term::detect_with(&env, true, None).width, 120);
        assert_eq!(Term::detect_with(&MapEnv::new(), true, None).width, DEFAULT_WIDTH);
        // A real width from the OS wins over COLUMNS, which is often stale.
        assert_eq!(Term::detect_with(&env, true, Some(60)).width, 60);
    }

    /// Bug this prevents: `GEA_FORCE_TTY=0` or `1%` producing width 0, which makes the
    /// column-shrinking arithmetic divide by zero.
    #[test]
    fn width_is_never_zero() {
        let env = MapEnv::new().with("GEA_FORCE_TTY", "0");
        assert_eq!(Term::detect_with(&env, false, None).width, 1);
        let env = MapEnv::new().with("GEA_FORCE_TTY", "1%");
        assert!(Term::detect_with(&env, false, Some(10)).width >= 1);
    }
}
