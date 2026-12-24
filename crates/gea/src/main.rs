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
use std::io::Write as _;
use std::process::ExitCode;

use gea::cli::Parsed;
use gea::exit::{self, Fail};
use gea::global::GlobalOpts;
use gitea_client::meta::OPS;
use gitea_client::meta_types::lookup;

fn main() -> ExitCode {
    reset_sigpipe();
    let argv: Vec<OsString> = std::env::args_os().collect();
    // A TAB in a shell running `gea completion`'s script: one `var_os` when it is not, and
    // before alias expansion, so nothing else is on that path. See `cmd::completion::engine`.
    if let Some(shell) = gea::cmd::completion::engine::requested(&argv) {
        forget_completion_request();
        return exit::report(
            gea::cmd::completion::engine::answer(&shell, &argv).map_err(Fail::from),
        );
    }
    #[cfg(windows)]
    gea::output::stderr_shows_escapes(enable_vt_on_stderr());
    // User aliases are expanded first, printing nothing, so that the words an alias puts on the
    // command line are read for credentials with the ones typed. See `gea::cmd::alias`.
    let (expanded, shadowed) = gea::cmd::alias::expand_quietly(&argv);
    // Whatever reads an address wrongly, no part of a password typed in one reaches stderr.
    let words = |argv: &[OsString]| -> Vec<String> {
        argv.iter().skip(1).map(|arg| arg.to_string_lossy().into_owned()).collect()
    };
    let mut typed = words(&argv);
    if let Ok(expanded) = &expanded {
        typed.extend(words(expanded));
    }
    if let Err(refused) =
        gea::output::hide_typed(typed.into_iter().chain(gea::env::addresses(&gea::env::PROCESS)))
    {
        // Nothing to mask is installed, so this names nothing typed: it says only that.
        let _ = writeln!(gea::output::stderr(), "{refused}");
        return ExitCode::from(1);
    }
    // A panic, too: the standard hook writes to stderr past the writer that masks it.
    if gea::output::hides_typed() {
        std::panic::set_hook(Box::new(gea::output::report_panic));
    }
    if let Some(warning) = &shadowed {
        gea::cmd::alias::say_shadowed(warning);
    }
    exit::report(expanded.map_err(Fail::from).and_then(|expanded| dispatch(&expanded)))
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
    // it is `unsafe` only because it is `extern "C"`. With `forget_completion_request` and, on
    // Windows, `enable_vt_on_stderr` below, this is the binary's only `unsafe`: `lib.rs` carries `forbid(unsafe_code)` and is a
    // separate crate root, so nothing else can follow this precedent by accident.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

#[cfg(not(unix))]
fn reset_sigpipe() {}

/// Put the console stderr writes to in its VT mode, so the colours gea writes through its own
/// stderr writer show as colours: on stderr's own handle, whatever stdout is (a file, a pipe).
/// `false` when stderr is no console, or the console would not.
#[cfg(windows)]
fn enable_vt_on_stderr() -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Console::{
        CONSOLE_MODE, ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode, SetConsoleMode,
    };
    let handle = std::io::stderr().as_raw_handle();
    if handle.is_null() {
        return false;
    }
    let mut mode: CONSOLE_MODE = 0;
    // SAFETY: `handle` is this process's stderr handle, valid for its life, and `mode` a live
    // local the call writes; both functions only read and set the console's mode, and fail
    // (returning 0) for a handle that is no console.
    unsafe {
        GetConsoleMode(handle.cast(), &mut mode) != 0
            && SetConsoleMode(handle.cast(), mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING) != 0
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

/// Run `argv`, its aliases already expanded: **before** either parse phase, because `gea prs` is
/// not a subcommand either root knows about, and the alias table is only readable once
/// `config.toml` has been (see `main`).
fn dispatch(argv: &[OsString]) -> Result<(), Fail> {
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
        return search(&[group_matches, raw_matches, &matches]);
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
///
/// `chain` is the search's matches, then `raw`'s, then the root's: the global flags may appear
/// at any of the three, and `--output` names where the answer goes.
fn search(chain: &[&clap::ArgMatches]) -> Result<(), Fail> {
    let m = chain[0];
    let globals = GlobalOpts::from_chain(chain);
    let terms: Vec<String> =
        m.get_many::<String>("terms").map(|v| v.cloned().collect()).unwrap_or_default();
    let hits = gea_raw::search::search(OPS, &terms, gea_raw::search::DEFAULT_LIMIT);
    let text = gea_raw::search::render(&hits, &terms);
    gea::cmd::support::Emit::plain(&globals).text(&text).map_err(Fail::from)
}
