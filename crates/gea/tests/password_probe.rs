//! Every command, handed an address with a password in it, never prints the password.
//!
//! A message masks the credentials of an address it quotes by reading the address, and an
//! address can always be read another way than the one it was typed with: a password with a
//! space, a `/`, a `,` or a `://` in it, a scheme with a slash missing, an address with no scheme
//! at all, one in the middle of a sentence. This runs the real binary over every leaf of the
//! command tree, with such an address in each of its positionals and value-taking flags, and in
//! the variables that name a host or a repository, and looks for any piece of the password on
//! either stream.
//!
//! Offline: the one server is a local one that knows a version and a user and answers 404 to
//! everything else, every other connection goes to a proxy that is not there, and git may not
//! leave the machine.
//!
//! Each argument is given a few of the shapes, a different few for each; `GEA_PROBE_FULL=1` gives
//! each many more. `GEA_PROBE_REPORT=DIR` writes every leak there, a file a shard, and prints them
//! all rather than one a leaf.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// The two halves of the password, joined by each of [`BETWEEN`]. Neither can be spelled any
/// other way: percent-encoding, a JSON string and a shell's quotes all leave letters and digits
/// alone, so finding neither half finds no spelling of either.
const HEAD: &str = "s3cr3t";
const TAIL: &str = "z9tail";

/// What may stand between the halves, each a character some reading of an address stops at.
/// A control character among them: a message shows one in caret form (`^A`, `^[`, `^?`).
const BETWEEN: &[&str] = &[
    "", " ", "/", "?", "#", ",", "\\", "%2F", "%40", "\"", "'", "://", ":", "@", "-", "&", ";",
    "\u{1}", "\u{1b}", "\u{7f}",
];

/// Where the password is typed. `PW` is replaced by it.
const SHAPES: &[&str] = &[
    "https://u:PW@h.example/o/r",
    "//u:PW@h.example/o/r",
    "u:PW@h.example/o/r",
    "x=https://u:PW@h.example/o/r",
    "see https://u:PW@h.example/o/r ok",
    "https:/u:PW@h.example/o/r",
    "https:///u:PW@h.example/o/r",
    "ssh://u:PW@h.example/o/r",
    "'https://u:PW@h.example/o/r'",
    "\"https://u:PW@h.example/o/r\"",
    "https://u:PW@h.example/My Page Title",
    "https://h.example/a?next=https://u:PW@h.example/o/r",
    "https://u:PW@h.example:3000",
    "o/r@https://u:PW@h.example",
    // A login with a dot and a password that starts as a port would: no host and port.
    "john.doe:2024/PW@h.example/o/r",
    "https://john.doe:2024/PW@h.example/o/r",
    // A one-word host, a docker service's (`gitea`, `gitea_web:3000`), and a port and no path.
    "ada:PW@gitea/o/r",
    "ada:PW@gitea_web:3000/o/r",
    "ada:PW@h.example:3000",
    "https://u:PW@gitea/o/r",
    // A host and a port, read as a login and a password before a host and a path.
    "john.doe:2024/PW@gitea/o/r",
    "https://john.doe:2024/PW@gitea/o/r",
    // A login that is a mail address, and a dotted host with nothing after it.
    "alice@corp.com:PW@h.example/o/r",
    "https://alice@corp.com:PW@h.example/o/r",
    "u:PW@h.example",
];

/// A token where a login goes, as Gitea's are: no separator can be in one, so it is one shape.
const TOKEN: &str = "s3cr3t0123456789abcdef0123456789z9tail";

fn shapes() -> Vec<String> {
    let mut out = vec![format!("https://{TOKEN}@h.example/o/r")];
    for between in BETWEEN {
        for shape in SHAPES {
            if counts(shape, between) {
                out.push(shape.replace("PW", &format!("{HEAD}{between}{TAIL}")));
            }
        }
    }
    out
}

/// Whether `shape` with `between` in its password is one gea reads a password from: after a
/// `//`, any; with none, `user:pass@host/path` as a whole value with no space in it. A password
/// with a space in it is one only after a `//`, and an address with no `//` in a sentence is
/// prose (`gitea_core::http::redact::Typed`).
fn counts(shape: &str, between: &str) -> bool {
    let slashed = shape.find("u:PW").is_some_and(|at| shape[..at].ends_with('/'));
    slashed || (!between.contains(char::is_whitespace) && !shape.contains(' '))
}

/// How many shapes each argument gets: `(porcelain, layer 2, global flag on each of a few leaves,
/// variable on each of a few leaves)`. Each is a different shape, rotating so that every shape is
/// used by many arguments. A layer-2 operation's arguments all reach one generic path, so fewer
/// do there. `GEA_PROBE_FULL=1` gives each several times as many.
fn per_argument() -> (usize, usize, usize, usize) {
    match std::env::var_os("GEA_PROBE_FULL") {
        Some(_) => (12, 2, 4, 36),
        None => (3, 1, 2, 9),
    }
}

/// A command line to run, and the variables it runs with besides the common ones.
struct Run {
    argv: Vec<String>,
    env: Vec<(String, String)>,
    /// An alias `probed` saved with this expansion, which the run's argv names.
    alias: Option<String>,
}

/// One place a value goes: a positional, by its position among them, or a flag.
#[derive(Clone)]
enum Slot {
    Positional(usize),
    Flag(String),
}

/// The leaves of the derive root, as `main` builds it, with `raw`'s stub left out.
fn porcelain_leaves() -> Vec<(String, clap::Command)> {
    let root = gea::cli::command();
    let mut out = Vec::new();
    for path in gea::cli::leaf_paths(&root) {
        if path == "help" || path == "raw" {
            continue;
        }
        let cmd = gea::cli::find_command(&root, &path).expect("a leaf is in its tree").clone();
        out.push((path, cmd));
    }
    out
}

/// Every layer-2 operation, each in the tree `main` builds for it.
fn raw_leaves() -> Vec<(String, clap::Command)> {
    let stubs = gea::raw::root(None, None);
    let raw = stubs.find_subcommand("raw").expect("the raw root");
    let mut out = Vec::new();
    for group in raw.get_subcommands().map(|g| g.get_name().to_owned()).collect::<Vec<_>>() {
        if group == "search" || group == "help" {
            continue;
        }
        let built = gea::raw::root(Some(&group), None);
        let names: Vec<String> = built
            .find_subcommand("raw")
            .and_then(|r| r.find_subcommand(&group))
            .map(|g| g.get_subcommands().map(|c| c.get_name().to_owned()).collect())
            .unwrap_or_default();
        for leaf in names.into_iter().filter(|n| n != "help") {
            let tree = gea::raw::root(Some(&group), Some(&leaf));
            let path = format!("raw {group} {leaf}");
            let cmd = gea::cli::find_command(&tree, &path).expect("an operation").clone();
            out.push((path, cmd));
        }
    }
    out
}

/// A value clap takes for `arg` where nothing is under test.
fn filler(arg: &clap::Arg) -> String {
    arg.get_possible_values().first().map_or_else(|| "1".to_owned(), |v| v.get_name().to_owned())
}

fn takes_a_value(arg: &clap::Arg) -> bool {
    use clap::ArgAction::{Append, Set};
    matches!(arg.get_action(), Set | Append)
        && arg.get_num_args().is_none_or(|n| n.takes_values())
        && arg.get_id() != "help"
        && arg.get_id() != "version"
}

/// The command lines that put `value` into `slot` of the leaf at `path`.
fn argv_for(
    path: &str,
    cmd: &clap::Command,
    slot: &Slot,
    value: &str,
    attached: bool,
) -> Vec<String> {
    let mut argv: Vec<String> = path.split(' ').map(str::to_owned).collect();
    let positionals: Vec<&clap::Arg> = cmd.get_positionals().collect();
    let mut tail = Vec::new();
    match slot {
        Slot::Positional(at) => {
            for (i, arg) in positionals.iter().enumerate() {
                if i == *at {
                    tail.push(value.to_owned());
                } else if i < *at || arg.is_required_set() {
                    tail.push(filler(arg));
                }
            }
        }
        Slot::Flag(flag) => {
            for arg in positionals.iter().filter(|a| a.is_required_set()) {
                tail.push(filler(arg));
            }
            if attached {
                argv.push(format!("{flag}={value}"));
            } else {
                argv.push(flag.clone());
                argv.push(value.to_owned());
            }
        }
    }
    // After `--`, so a shape is never read as a flag.
    if !tail.is_empty() {
        argv.push("--".to_owned());
        argv.extend(tail);
    }
    argv
}

fn slots(cmd: &clap::Command) -> Vec<Slot> {
    let mut out = Vec::new();
    for (i, _) in cmd.get_positionals().enumerate() {
        out.push(Slot::Positional(i));
    }
    for arg in cmd.get_arguments().filter(|a| !a.is_positional() && takes_a_value(a)) {
        let flag = match (arg.get_long(), arg.get_short()) {
            (Some(long), _) => format!("--{long}"),
            (None, Some(short)) => format!("-{short}"),
            (None, None) => continue,
        };
        out.push(Slot::Flag(flag));
    }
    out
}

/// The flags every command takes, from the root `main` builds.
fn global_slots() -> Vec<String> {
    let root = gea::cli::command();
    root.get_arguments()
        .filter(|a| a.is_global_set() && takes_a_value(a))
        .filter_map(|a| a.get_long().map(|l| format!("--{l}")))
        .collect()
}

/// Every run: each argument of each leaf, each global flag on a few leaves, each variable.
fn runs() -> Vec<Run> {
    let shapes = shapes();
    let (per_porcelain, per_raw, per_global, per_variable) = per_argument();
    let mut runs = Vec::new();
    let mut turn = 0usize;
    let mut next = |count: usize, runs: &mut Vec<Run>, make: &dyn Fn(&str, bool) -> Vec<String>| {
        for _ in 0..count {
            let value = &shapes[turn % shapes.len()];
            runs.push(Run { argv: make(value, turn % 2 == 1), env: Vec::new(), alias: None });
            turn += 1;
        }
    };
    let porcelain = porcelain_leaves();
    let raw = raw_leaves();
    // Each tree as `main` builds it, whole: a walk that found next to nothing would pass.
    assert!(porcelain.len() > 200 && raw.len() > 400, "{} {}", porcelain.len(), raw.len());
    for (path, cmd) in porcelain {
        for slot in slots(&cmd) {
            next(per_porcelain, &mut runs, &|v, attached| {
                argv_for(&path, &cmd, &slot, v, attached)
            });
        }
        // A leaf with no argument still gets the password, where clap refuses it.
        next(2, &mut runs, &|v, _| {
            let mut argv: Vec<String> = path.split(' ').map(str::to_owned).collect();
            argv.push(v.to_owned());
            argv
        });
    }
    for (path, cmd) in raw {
        for slot in slots(&cmd) {
            next(per_raw, &mut runs, &|v, attached| argv_for(&path, &cmd, &slot, v, attached));
        }
    }
    let representatives: &[&[&str]] = &[
        &["pr", "list"],
        &["issue", "view", "1"],
        &["api", "user"],
        &["repo", "view"],
        &["raw", "repository", "repo-get", "o", "r"],
        &["doctor"],
    ];
    for flag in global_slots() {
        for leaf in representatives {
            next(per_global, &mut runs, &|v, attached| {
                let mut argv: Vec<String> = leaf.iter().map(|w| (*w).to_owned()).collect();
                if attached {
                    argv.push(format!("{flag}={v}"));
                } else {
                    argv.extend([flag.clone(), v.to_owned()]);
                }
                argv
            });
        }
    }
    // The ways a value is known to have been read wrongly, each with every password: as
    // `owner:branch`, as a list split at its commas, as a wiki page's title with its spaces made
    // `-`, as an endpoint whose `\` is a `/`, in `doctor`'s report on stdout, and by clap as an
    // argument no command takes.
    let named: &[&[&str]] = &[
        &["pr", "view", "{}"],
        &["pr", "checkout", "{}"],
        &["pr", "list", "--json", "{}"],
        &["issue", "list", "--json", "{}"],
        &["wiki", "view", "{}"],
        &["wiki", "delete", "--yes", "{}"],
        &["api", "{}"],
        // Inside a path, only an address with a `//` is read for a password.
        &["api", "repos/o/r/{}"],
        &["doctor", "--host", "{}"],
        &["doctor", "--repo", "{}"],
        &["pr", "list", "{}"],
        &["{}"],
        &["--debug", "tag", "view", "{}"],
    ];
    for argv in named {
        for between in BETWEEN {
            for shape in [
                "u:PW@h.example/o/r",
                "https://u:PW@h.example/My Page",
                "https:/u:PW@h.example/o/r",
            ] {
                let inside = argv.iter().any(|w| w.contains("{}") && w != &"{}");
                if !counts(shape, between) || (inside && !shape.contains("//")) {
                    continue;
                }
                let value = shape.replace("PW", &format!("{HEAD}{between}{TAIL}"));
                let argv = argv.iter().map(|w| w.replace("{}", &value)).collect();
                runs.push(Run { argv, env: Vec::new(), alias: None });
            }
        }
    }
    // Through an alias: the address is in the expansion, not on the command line.
    for (n, value) in shapes.iter().enumerate().filter(|(n, _)| n % 5 == 0) {
        let leaf = ["api", "pr view", "repo view", "issue list --repo"][n % 4];
        // The expansion is split as a shell splits words: one word, in single quotes.
        let expansion = format!("{leaf} '{}'", value.replace('\'', ""));
        runs.push(Run { argv: vec!["probed".to_owned()], env: Vec::new(), alias: Some(expansion) });
    }
    let variables = [
        "GEA_HOST",
        "GITEA_HOST",
        "GITEA_CLI_HOST",
        "GITEA_SERVER_URL",
        "GITEA_INSTANCE_URL",
        "GEA_REPO",
        "GITEA_REPO",
        "GITEA_CLI_REPO",
    ];
    let leaves: &[&[&str]] = &[
        &["pr", "list"],
        &["repo", "view"],
        &["api", "user"],
        &["doctor"],
        &["doctor", "--offline"],
        &["auth", "status"],
        &["issue", "view", "1"],
    ];
    for var in variables {
        for leaf in leaves {
            let step = shapes.len().div_ceil(per_variable);
            for value in shapes.iter().skip(turn % step).step_by(step) {
                let argv = leaf.iter().map(|w| (*w).to_owned()).collect();
                runs.push(Run { argv, env: vec![(var.to_owned(), value.clone())], alias: None });
                turn += 1;
            }
        }
    }
    runs
}

/// A Gitea that knows a version and a user, and nothing else.
fn serve() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a local port");
    let port = listener.local_addr().expect("its address").port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || answer(stream));
        }
    });
    port
}

fn answer(stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut reader = BufReader::new(&stream);
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let target = line.split(' ').nth(1).unwrap_or("/").to_owned();
    let mut length = 0usize;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0; length.min(1 << 20)];
    let _ = reader.read_exact(&mut body);
    let path = target.split('?').next().unwrap_or_default();
    let (status, body) = match path {
        "/api/v1/version" => ("200 OK", r#"{"version":"1.24.0"}"#.to_owned()),
        "/api/v1/user" => ("200 OK", r#"{"id":1,"login":"admin","full_name":"U"}"#.to_owned()),
        _ => (
            "404 Not Found",
            r#"{"message":"The target couldn't be found.","errors":[]}"#.to_owned(),
        ),
    };
    let mut stream = &stream;
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
}

/// The variables every run has: a configuration of its own, the local server, and no way off
/// the machine.
fn common_env(c: &mut Command, home: &Path, port: u16) {
    let server = format!("http://127.0.0.1:{port}");
    c.current_dir(home)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .env("XDG_DATA_HOME", home)
        .env("XDG_CACHE_HOME", home)
        .env("GEA_CONFIG_DIR", home)
        .env("GEA_DATA_DIR", home)
        .env("GEA_CREDENTIAL_STORE", "env")
        .env("GEA_PROMPT_DISABLED", "1")
        .env("GEA_PAGER", "cat")
        .env("GEA_EDITOR", "true")
        .env("BROWSER", "true")
        .env("NO_COLOR", "1")
        .env("GEA_HOST", &server)
        .env("GEA_TOKEN", "t0ken")
        .env("GEA_REPO", "o/r")
        .env("GEA_UPGRADE_TEST_API_URL", &server)
        .env("GEA_UPGRADE_TEST_DOWNLOAD_URL", &server)
        .env("HTTP_PROXY", "http://127.0.0.1:1")
        .env("HTTPS_PROXY", "http://127.0.0.1:1")
        .env("ALL_PROXY", "http://127.0.0.1:1")
        .env("http_proxy", "http://127.0.0.1:1")
        .env("https_proxy", "http://127.0.0.1:1")
        .env("all_proxy", "http://127.0.0.1:1")
        .env("NO_PROXY", "127.0.0.1")
        .env("no_proxy", "127.0.0.1")
        .env("GIT_ALLOW_PROTOCOL", "file")
        .env("GIT_SSH_COMMAND", "false")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    for var in [
        "GITEA_HOST",
        "GITEA_TOKEN",
        "GITEA_REPO",
        "GITEA_SERVER_URL",
        "GITEA_INSTANCE_URL",
        "GITEA_CLI_HOST",
        "GITEA_CLI_REPO",
        "GITEA_CLI_TOKEN",
        "GEA_USER",
        "GITEA_USER",
        "GEA_FORCE_TTY",
        "GEA_ERROR_FORMAT",
        "GITEA_ACTIONS",
        "GEA_WEB_SESSION",
        "CLICOLOR_FORCE",
    ] {
        c.env_remove(var);
    }
}

/// What a run printed, or `None` when it said nothing of the password.
/// How a run says what it says: errors as text or as JSON, in colour or not.
#[derive(Debug, Clone, Copy)]
enum Said {
    Text,
    Json,
    /// `CLICOLOR_FORCE`: colours on a pipe, so a password next to an escape sequence is looked
    /// for there too.
    Coloured,
}

/// What a run printed of the password, or `None` when it printed nothing of it. A run that does
/// not end in time is a failure too: what it would have said is not known.
fn leaked(home: &Path, port: u16, run: &Run, said: Said) -> Option<String> {
    if let Some(expansion) = &run.alias {
        let saved = format!("[aliases]\nprobed = {}\n", toml_string(expansion));
        std::fs::write(home.join("config.toml"), saved).expect("the alias is saved");
    }
    let mut c = gea_testenv::command(env!("CARGO_BIN_EXE_gea"));
    common_env(&mut c, home, port);
    match said {
        Said::Text => {}
        Said::Json => {
            c.env("GEA_ERROR_FORMAT", "json");
        }
        Said::Coloured => {
            c.env("CLICOLOR_FORCE", "1").env_remove("NO_COLOR");
        }
    }
    c.envs(run.env.iter().map(|(k, v)| (k, v)));
    c.args(&run.argv);
    let (out, err, status) = bounded(c, Duration::from_secs(20));
    let out = String::from_utf8_lossy(&out).into_owned();
    let err = String::from_utf8_lossy(&err).into_owned();
    let has = |said: &str| said.contains(HEAD) || said.contains(TAIL);
    (has(&out) || has(&err) || status.is_none()).then(|| {
        let env: Vec<String> = run.env.iter().map(|(k, v)| format!("{k}={v:?}")).collect();
        let (env, argv) = (env.join(" "), &run.argv);
        format!("{env} gea {argv:?} ({status:?}, {said:?}):\n-- stdout\n{out}-- stderr\n{err}")
    })
}

/// What `c` printed on each stream, and how it ended: `None` when it did not end within `limit`,
/// and was killed, with whatever it started. It runs in a process group of its own, so a child
/// that holds its streams open (a pager, a helper) is killed with it, and the reading ends.
fn bounded(
    mut c: Command,
    limit: Duration,
) -> (Vec<u8>, Vec<u8>, Option<std::process::ExitStatus>) {
    use std::os::unix::process::CommandExt;
    c.process_group(0).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = c.spawn().expect("the program starts");
    let (mut out, mut err) = (child.stdout.take().expect("out"), child.stderr.take().expect("err"));
    let reading = std::thread::spawn(move || {
        let mut said = Vec::new();
        let _ = out.read_to_end(&mut said);
        said
    });
    let erring = std::thread::spawn(move || {
        let mut said = Vec::new();
        let _ = err.read_to_end(&mut said);
        said
    });
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().expect("the program runs") {
            break Some(status);
        }
        if started.elapsed() > limit {
            let group = rustix::process::Pid::from_child(&child);
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    // What the program left behind in its group, should it outlive it, is the group's too.
    let group = rustix::process::Pid::from_child(&child);
    let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
    (reading.join().unwrap_or_default(), erring.join().unwrap_or_default(), status)
}

/// Bug this prevents: the probe hanging on a run that timed out, because a child of it still
/// held its streams open and the reading never ended.
#[test]
fn a_run_that_times_out_ends_with_whatever_it_started() {
    let mut sh = gea_testenv::command("sh");
    sh.args(["-c", "sleep 30 & echo started; sleep 30"]);
    let started = Instant::now();
    let (out, _, status) = bounded(sh, Duration::from_millis(500));
    assert!(status.is_none());
    assert_eq!(out, b"started\n");
    assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
}

/// Bug this prevents: `GEA_HOST=http://admin:admin@…` masking `admin`, a word of the document
/// a command printed on stdout: the login. A short password is masked there in its address alone.
#[test]
fn a_short_password_is_no_word_of_what_stdout_says() {
    let port = serve();
    let home = tmp();
    let mut c = gea_testenv::command(env!("CARGO_BIN_EXE_gea"));
    common_env(&mut c, home.path(), port);
    c.env("GEA_HOST", format!("http://admin:admin@127.0.0.1:{port}"));
    c.args(["api", "user", "--jq", ".login"]);
    let (out, err, status) = bounded(c, Duration::from_secs(20));
    let (out, err) = (String::from_utf8_lossy(&out), String::from_utf8_lossy(&err));
    assert!(status.is_some_and(|s| s.success()), "{out}{err}");
    assert_eq!(out, "admin\n", "{err}");
}

/// `s` as a TOML basic string.
fn toml_string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// How many tests the runs are dealt out to, so that each ends well within a test's time limit
/// and a test runner spreads them over the machine.
const SHARDS: usize = 8;

/// Bug this prevents: a password on a terminal, and in every log pasted from it, because of what
/// is in it or because the address it was typed in is a wrong one.
fn probe(shard: usize) {
    let runs: Vec<(usize, Run)> =
        runs().into_iter().enumerate().filter(|(i, _)| i % SHARDS == shard).collect();
    let port = serve();
    let at = AtomicUsize::new(0);
    let leaks = Mutex::new(BTreeMap::<String, Vec<String>>::new());
    std::thread::scope(|scope| {
        for _ in 0..workers() {
            scope.spawn(|| {
                while let Some((i, run)) = runs.get(at.fetch_add(1, Ordering::Relaxed)) {
                    // A home of its own: what one run saves is no other run's.
                    let home = tmp();
                    let said = [Said::Text, Said::Json, Said::Coloured][i % 3];
                    if let Some(said) = leaked(home.path(), port, run, said) {
                        let leaf = run.argv.iter().take_while(|w| !w.contains(HEAD)).take(3);
                        let leaf = leaf.cloned().collect::<Vec<_>>().join(" ");
                        leaks.lock().expect("the leaks").entry(leaf).or_default().push(said);
                    }
                }
            });
        }
    });
    let leaks = leaks.into_inner().expect("the leaks");
    let total: usize = leaks.values().map(Vec::len).sum();
    let report_to = std::env::var_os("GEA_PROBE_REPORT");
    if let Some(dir) = &report_to {
        let every: Vec<&str> = leaks.values().flatten().map(String::as_str).collect();
        let path = Path::new(dir).join(format!("shard-{shard}.txt"));
        std::fs::write(path, every.join("\n=====\n")).expect("the report is written");
    }
    let mut report = String::new();
    for (leaf, said) in &leaks {
        report.push_str(&format!("== {leaf}: {}\n", said.len()));
        for one in said.iter().take(if report_to.is_some() { usize::MAX } else { 1 }) {
            report.push_str(one);
            report.push('\n');
        }
    }
    eprintln!("{} runs, {total} printed a part of the password", runs.len());
    assert_eq!(total, 0, "{report}");
}

#[test]
fn no_command_prints_a_password_typed_in_any_address_0() {
    probe(0);
}

#[test]
fn no_command_prints_a_password_typed_in_any_address_1() {
    probe(1);
}

#[test]
fn no_command_prints_a_password_typed_in_any_address_2() {
    probe(2);
}

#[test]
fn no_command_prints_a_password_typed_in_any_address_3() {
    probe(3);
}

#[test]
fn no_command_prints_a_password_typed_in_any_address_4() {
    probe(4);
}

#[test]
fn no_command_prints_a_password_typed_in_any_address_5() {
    probe(5);
}

#[test]
fn no_command_prints_a_password_typed_in_any_address_6() {
    probe(6);
}

#[test]
fn no_command_prints_a_password_typed_in_any_address_7() {
    probe(7);
}

/// Each shard's share of the machine: together they use about as many processes as it has
/// cores.
fn workers() -> usize {
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    (cores / 4).clamp(2, 6)
}

fn tmp() -> tempfile::TempDir {
    tempfile::tempdir().expect("a temporary directory")
}
