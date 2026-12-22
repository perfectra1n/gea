//! `gea` — a Gitea command-line client.
//!
//! # The two-phase parse
//!
//! Layer 2 is all 506 API operations as clap commands. Building that tree eagerly would cost
//! thousands of `Arg` allocations on **every** invocation, `gea --version` included: five to
//! twenty milliseconds spent constructing a parser the user will never reach, in a tool whose
//! whole pre-network budget is under twenty-five. So `main` looks at `argv` first:
//!
//! * [`gea_raw::peek`] compares a few `OsStr`s. If the first non-flag word is not `raw` (or its
//!   hidden alias `x`), it returns `None` in nanoseconds, having allocated nothing.
//! * When it does match, only the named subtree is built — twelve group stubs for
//!   `gea raw --help`, one full command for `gea raw repo create-pull-request`.
//! * Everything else goes through the small derive tree.
//!
//! Both roots carry the same global flags, from [`gea::global`]. Layer 2's root is built here
//! rather than by [`gea_raw::build`] for exactly that reason: the globals belong to the binary,
//! and hanging the `raw` subtree off our own root is how they reach it.

use gitea_core::error::usage;
use std::ffi::OsString;
use std::process::ExitCode;

use gea::cli::Parsed;
use gea::exit::{self, Fail};
use gea::global::GlobalOpts;
use gitea_client::meta::OPS;
use gitea_client::meta_types::lookup;

fn main() -> ExitCode {
    reset_sigpipe();
    #[cfg(unix)]
    gitea_core::context::git::detach_children_with(detach_from_terminal);
    let argv: Vec<OsString> = std::env::args_os().collect();
    // A TAB in a shell running `gea completion`'s script: one `var_os` when it is not, and
    // before alias expansion, so nothing else is on that path. See `cmd::completion::engine`.
    if let Some(shell) = gea::cmd::completion::engine::requested() {
        forget_completion_request();
        return exit::report(
            gea::cmd::completion::engine::answer(&shell, &argv).map_err(Fail::from),
        );
    }
    exit::report(dispatch(&argv))
}

/// Restore `SIGPIPE` to its default disposition.
///
/// Rust's runtime sets `SIGPIPE` to `SIG_IGN` before `main`, so a write to a closed pipe returns
/// `EPIPE` instead of killing the process — and the standard library's `println!` then panics
/// with "failed printing to stdout". `gea pr list | head -1` is a completely ordinary thing to
/// type, and without this it panics, prints a backtrace hint, and exits 101.
///
/// Restoring the default is what every other Unix CLI does; `crate::exit` additionally treats
/// `BrokenPipe` as success for the writes that do return an error before the signal lands.
#[cfg(unix)]
fn reset_sigpipe() {
    // `signal(2)` on a constant signal number with `SIG_DFL` has no preconditions to violate;
    // it is `unsafe` only because it is `extern "C"`. With `forget_completion_request`,
    // `detach_from_terminal` and `end_children_on_interrupt` below, this is the binary's only
    // `unsafe`: `lib.rs` carries `forbid(unsafe_code)` and is a separate crate root, so nothing
    // else can follow this precedent by accident.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

#[cfg(not(unix))]
fn reset_sigpipe() {}

/// Start a git that may not prompt in a session of its own, with no controlling terminal: then
/// neither git nor anything it runs (ssh asking for a passphrase or a host key, a credential
/// helper) has a `/dev/tty` to open, and each fails at once instead of waiting on a keyboard
/// under `--no-input`. See `gitea_core::context::git::detach_children_with`.
///
/// A session of its own also takes the child out of the terminal's process group, so Ctrl-C no
/// longer reaches it. Two things end it with gea instead. On every Unix, the first such child
/// installs [`end_children_on_interrupt`], which sends `SIGTERM` to the git processes gea is
/// running before gea dies of the `SIGINT` or `SIGTERM` it caught. On Linux the child is also
/// told to take `SIGTERM` when gea goes for any reason (`PR_SET_PDEATHSIG`), a `SIGKILL`
/// included. git handles `SIGTERM` as an interruption, removing a half-made clone.
///
/// The death signal is tied to the thread that spawns the child; every git here is waited for by
/// the thread that started it, so that thread outlives the child.
/// From the first git started with no terminal on: on `SIGINT` or `SIGTERM`, send `SIGTERM` to
/// every git gea is running ([`gitea_core::context::git::detached_children`]), then die of the
/// signal as gea would have with no handler, so the exit status a shell sees is unchanged.
#[cfg(unix)]
fn end_children_on_interrupt() {
    extern "C" fn handler(signal: libc::c_int) {
        for child in gitea_core::context::git::detached_children() {
            let pid = child.load(std::sync::atomic::Ordering::SeqCst);
            if pid > 0 {
                // SAFETY: `kill(2)` is async-signal-safe and takes plain integers.
                unsafe {
                    libc::kill(pid, libc::SIGTERM);
                }
            }
        }
        // SAFETY: `signal(2)` and `raise(3)` are async-signal-safe: restore the default action
        // and take it.
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
            libc::raise(signal);
        }
    }
    // SAFETY: installing a handler that only reads atomics and makes async-signal-safe calls.
    unsafe {
        let handler = handler as extern "C" fn(libc::c_int) as libc::sighandler_t;
        libc::signal(libc::SIGINT, handler);
        libc::signal(libc::SIGTERM, handler);
    }
}

/// Debug builds only: set, a detached git is not given the death signal (see
/// [`detach_from_terminal`]).
#[cfg(all(debug_assertions, any(target_os = "linux", target_os = "android")))]
const NO_PDEATHSIG: &str = "GEA_TEST_NO_PDEATHSIG";

#[cfg(unix)]
fn detach_from_terminal(cmd: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    static HANDLER: std::sync::Once = std::sync::Once::new();
    HANDLER.call_once(end_children_on_interrupt);
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let parent = libc::pid_t::try_from(std::process::id()).unwrap_or(0);
    // Debug builds only: leave the death signal off, so a test can show that the signal handler
    // every Unix gets ends the child on its own, as it must where there is no such call.
    #[cfg(all(debug_assertions, any(target_os = "linux", target_os = "android")))]
    let death_signal = std::env::var_os(NO_PDEATHSIG).is_none();
    #[cfg(all(not(debug_assertions), any(target_os = "linux", target_os = "android")))]
    let death_signal = true;
    // SAFETY: the closure runs in the child between `fork` and `exec`, where only
    // async-signal-safe functions may be called. It calls `setsid(2)`, `prctl(2)` and
    // `getppid(2)`, all of which are, and allocates nothing: an error is built from an errno.
    // With `reset_sigpipe`, `forget_completion_request` and `end_children_on_interrupt` this
    // is the binary's `unsafe`; `lib.rs` forbids it.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            #[cfg(any(target_os = "linux", target_os = "android"))]
            if death_signal {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                // gea may have gone between `fork` and the call above, and then no signal comes.
                if libc::getppid() != parent {
                    return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
                }
            }
            Ok(())
        });
    }
}

/// Take `GEA_COMPLETE` out of the environment once the shell it names has been read, as clap's
/// own engine does, so no program completion runs (git) and no `gea` it might start answers as a
/// completion engine too.
fn forget_completion_request() {
    // SAFETY: `remove_var` is unsafe because another thread may read the environment at the
    // same moment. This runs first thing in `main`, before any thread exists.
    unsafe {
        std::env::remove_var(gea::cmd::completion::VAR);
    }
}

fn dispatch(argv: &[OsString]) -> Result<(), Fail> {
    // User aliases are expanded **before** either parse phase, because `gea prs` is not a
    // subcommand either root knows about — the alias table is only readable once `config.toml`
    // has been. Returns `argv` unchanged, and reads nothing, when the first command word is not an
    // alias. See `gea::cmd::alias`.
    let expanded = gea::cmd::alias::expand(argv).map_err(Fail::from)?;
    let argv: &[OsString] = &expanded;

    // Nanoseconds, no allocation, and no layer-2 `Command` for anything that is not layer 2.
    if let Some(peeked) = gea_raw::peek(argv) {
        return layer2(argv, peeked.group, peeked.leaf);
    }

    let parsed = Parsed::from_argv(argv)?;
    gea::cli::run_parsed(&parsed, || {
        // `peek` should have caught this; forward rather than assume it cannot happen.
        let peeked = gea_raw::peek(argv).unwrap_or(gea_raw::Peeked { group: None, leaf: None });
        layer2(argv, peeked.group, peeked.leaf)
    })
}

/// Build the layer-2 root and run whatever it parsed.
fn layer2(argv: &[OsString], group: Option<&str>, leaf: Option<&str>) -> Result<(), Fail> {
    // The root is built by `gea::raw::root` so that the 506-operation smoke test builds exactly
    // what runs here — see the comment there on why a duplicate flag name would be a panic.
    let matches = gea::raw::root(group, leaf).try_get_matches_from(argv)?;
    let raw_matches = matches
        .subcommand_matches("raw")
        .or_else(|| matches.subcommand_matches("x"))
        .expect("`raw` is the only subcommand on this root");

    // `subcommand()` rather than `subcommand_matches("search")`: the latter *panics* when the
    // name is not a subcommand of the command that was built, and `search` is only present when
    // no group matched. Asking what was matched cannot be wrong.
    let (group_name, group_matches) = raw_matches
        .subcommand()
        .expect("`raw` sets subcommand_required, so clap has already refused a bare invocation");
    if group_name == "search" {
        return search(group_matches);
    }
    let (command_name, leaf_matches) =
        group_matches.subcommand().expect("each group sets subcommand_required");

    let op = lookup::op(OPS, group_name, command_name).ok_or_else(|| {
        // Unreachable in practice: the subtree was built from this very table, so anything clap
        // accepted is in it. A wrong answer here would be a table sorted differently from what
        // `lookup::op`'s binary search assumes, which is worth naming rather than unwrapping.
        usage(format!(
            "`{group_name} {command_name}` parsed but is not in the operation table; \
             this is a bug in gea — please report it"
        ))
    })?;

    // Globals may appear at any of four depths: `gea --host x raw repo get`,
    // `gea raw --host x repo get`, `gea raw repo --host x get`, `gea raw repo get --host x`.
    let mut globals = GlobalOpts::from_chain(&[leaf_matches, group_matches, raw_matches, &matches]);
    gea::cli::start(&mut globals, &format!("raw {group_name} {command_name}"), leaf_matches)?;
    gea::raw::run(&globals, op, leaf_matches).map_err(Fail::from)
}

/// `gea raw search <words>`: the answer to "506 commands are undiscoverable".
fn search(m: &clap::ArgMatches) -> Result<(), Fail> {
    use std::io::Write;
    let terms: Vec<String> =
        m.get_many::<String>("terms").map(|v| v.cloned().collect()).unwrap_or_default();
    let hits = gea_raw::search::search(OPS, &terms, gea_raw::search::DEFAULT_LIMIT);
    let text = gea_raw::search::render(&hits, &terms);
    let mut out = gea::output::stdout();
    out.write_all(text.as_bytes()).map_err(|e| Fail::from(gitea_core::Error::from(e)))?;
    out.flush().map_err(|e| Fail::from(gitea_core::Error::from(e)))?;
    Ok(())
}
