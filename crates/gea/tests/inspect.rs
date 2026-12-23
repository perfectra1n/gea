//! The commands that only look, `gea doctor` and the shell completion engine, driven as a
//! process: what they send, to which host, what they print on which stream, and that the
//! configuration directory is byte-for-byte what it was before.
//!
//! Every instance here is a loopback stub that records each request it is sent, so "no request
//! reached the other host" is an assertion about a socket, not about a fake.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use assert_cmd::Command;

/// A token that is easy to grep for and obviously not real.
const PLANTED: &str = "f1cc0nly-planted-token-77c1e0a2";

fn cmd(dir: &Path) -> Command {
    let mut c = Command::from_std(gea_testenv::command(env!("CARGO_BIN_EXE_gea")));
    // Never the checkout the tests are run from: a command could act on it and its remotes.
    c.current_dir(dir);
    c.env("GEA_CONFIG_DIR", dir)
        .env("GEA_CREDENTIAL_STORE", "file")
        .env("NO_COLOR", "1")
        .env_remove("GEA_HOST")
        .env_remove("GITEA_HOST")
        .env_remove("GEA_TOKEN")
        .env_remove("GITEA_TOKEN")
        .env_remove("GEA_REPO")
        .env_remove("GITEA_REPO")
        .env_remove("GEA_USER")
        .env_remove("GITEA_USER")
        .env_remove("GITEA_INSTANCE_URL")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("GEA_FORCE_TTY")
        .env_remove("GEA_COMPLETE")
        .env_remove("CLICOLOR_FORCE")
        // No installed completion scripts or git configuration of the developer's own.
        .env("HOME", dir)
        .env("XDG_DATA_HOME", dir.join("data"))
        .env("GIT_CONFIG_GLOBAL", dir.join("gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .current_dir(dir);
    c.timeout(Duration::from_secs(30));
    c
}

/// A loopback instance answering `routes` by path (404 otherwise), and the requests it was
/// sent, as `METHOD /path`.
struct Stub {
    base: String,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Stub {
    fn start(routes: &[(&str, u16, &str)]) -> Self {
        Self::start_slow(routes, &[], Duration::ZERO)
    }

    /// [`Stub::start`], answering each of `slow` only after `delay`.
    fn start_slow(routes: &[(&str, u16, &str)], slow: &[&str], delay: Duration) -> Self {
        let slow: Vec<String> = slow.iter().map(|s| (*s).to_owned()).collect();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let base = format!("http://{}", listener.local_addr().expect("an address"));
        let routes: BTreeMap<String, (u16, String)> =
            routes.iter().map(|(p, s, b)| ((*p).to_owned(), (*s, (*b).to_owned()))).collect();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        // Detached: every test is its own process under nextest, and the thread dies with it.
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (routes, log, slow) = (routes.clone(), Arc::clone(&log), slow.clone());
                // One thread per connection, so a slow answer holds up no other.
                std::thread::spawn(move || serve(stream, &routes, &log, &slow, delay));
            }
        });
        Self { base, seen }
    }

    /// A healthy instance where `login` is signed in and `o/r` exists.
    fn healthy() -> Self {
        Self::start(&[
            ("/api/v1/version", 200, r#"{"version":"999.0.0"}"#),
            ("/api/v1/user", 200, r#"{"id":1,"login":"perf3ct","is_admin":false}"#),
            (
                "/api/v1/repos/o/r",
                200,
                r#"{"id":3,"name":"r","full_name":"o/r","default_branch":"main","archived":false,
                    "mirror":false,"permissions":{"admin":true,"push":true,"pull":true}}"#,
            ),
            (
                "/api/v1/repos/o/r/labels",
                200,
                r#"[{"id":1,"name":"kind/bug","description":"a bug","color":"ff0000"}]"#,
            ),
            ("/api/v1/repos/o/r/issues", 200, r#"[{"number":7,"title":"Fix the widget"}]"#),
        ])
    }

    /// The host name `hosts.toml` saves this stub under.
    fn name(&self) -> &str {
        self.base.trim_start_matches("http://")
    }

    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

/// Answer one connection of a [`Stub`].
fn serve(
    mut stream: std::net::TcpStream,
    routes: &BTreeMap<String, (u16, String)>,
    log: &Mutex<Vec<String>>,
    slow: &[String],
    delay: Duration,
) {
    use std::io::{BufRead, BufReader, Write};
    let Ok(clone) = stream.try_clone() else { return };
    let mut reader = BufReader::new(clone);
    let mut head = String::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
            break;
        }
        head.push_str(&line);
    }
    let mut words = head.split_whitespace();
    let method = words.next().unwrap_or("?").to_owned();
    let path = words.next().unwrap_or("/").split('?').next().unwrap_or("/").to_owned();
    log.lock().unwrap().push(format!("{method} {path}"));
    if slow.contains(&path) {
        std::thread::sleep(delay);
    }
    let (status, body) =
        routes.get(&path).cloned().unwrap_or((404, r#"{"message":"not found"}"#.into()));
    let _ = write!(
        stream,
        "HTTP/1.1 {status} X\r\nConnection: close\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
}

/// One `[[hosts]]` entry with a login whose token is in the file.
fn host_entry(stub: &Stub, token: &str) -> String {
    format!(
        "[[hosts]]\nname = \"{name}\"\nurl = \"{url}\"\nactive_login = \"perf3ct\"\n\
         credential_store = \"file\"\n\n[[hosts.logins]]\nuser = \"perf3ct\"\ntoken = '{token}'\n\n",
        name = stub.name(),
        url = stub.base,
    )
}

fn write_hosts(dir: &Path, active: &Stub, entries: &[String]) {
    let text = format!("active = \"{}\"\n\n{}", active.name(), entries.concat());
    std::fs::write(dir.join("hosts.toml"), text).expect("write hosts.toml");
    restrict(&dir.join("hosts.toml"));
}

#[cfg(unix)]
fn restrict(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

#[cfg(not(unix))]
fn restrict(_: &Path) {}

/// Every file under `dir` and its bytes, for a before-and-after comparison.
fn snapshot(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let rel = path.strip_prefix(dir).unwrap().to_string_lossy().into_owned();
                out.insert(rel, std::fs::read(&path).unwrap_or_default());
            }
        }
    }
    out
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// A git checkout of `o/r` whose `origin` is on `stub`.
fn checkout(dir: &Path, stub: &Stub) -> std::path::PathBuf {
    let repo = dir.join("checkout");
    std::fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let out = gea_testenv::git()
            .args(args)
            .current_dir(&repo)
            .env("GIT_CONFIG_GLOBAL", dir.join("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("git runs");
        assert!(out.status.success(), "git {args:?}: {}", text(&out.stderr));
    };
    git(&["init", "-q"]);
    git(&["remote", "add", "origin", &format!("{}/o/r.git", stub.base)]);
    repo
}

// ------------------------------------------------------------------------------------ doctor

/// Two saved hosts; the doctor is pointed at one. The other gets no request — not even a
/// connection — and the configuration directory is exactly what it was.
#[test]
fn doctor_contacts_only_the_selected_host() {
    let dir = tempfile::tempdir().unwrap();
    let chosen = Stub::healthy();
    let other = Stub::healthy();
    write_hosts(dir.path(), &other, &[host_entry(&chosen, PLANTED), host_entry(&other, PLANTED)]);
    let before = snapshot(dir.path());

    let out = cmd(dir.path())
        .args(["doctor", "--host", chosen.name(), "--json", "name,status,detail"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}\n{}", text(&out.stdout), text(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let row = |n: &str| v.as_array().unwrap().iter().find(|c| c["name"] == n).cloned().unwrap();
    assert_eq!(row("instance")["status"], "ok", "{v}");
    assert_eq!(row("account")["status"], "ok", "{v}");
    assert!(row("host")["detail"].as_str().unwrap().contains("from --host"), "{v}");
    assert_eq!(chosen.seen(), ["GET /api/v1/version", "GET /api/v1/user"]);
    assert!(other.seen().is_empty(), "the other host was contacted: {:?}", other.seen());
    assert_eq!(snapshot(dir.path()), before, "doctor changed the configuration directory");
}

/// In a checkout, the repository is checked too, and `--dry-run` changes nothing: the same
/// requests, no report, nothing written.
#[test]
fn doctor_and_dry_run_doctor_read_the_same_and_write_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::healthy();
    write_hosts(dir.path(), &stub, &[host_entry(&stub, PLANTED)]);
    let repo = checkout(dir.path(), &stub);
    let before = snapshot(dir.path());
    let run = |dry: bool| {
        let mut c = cmd(dir.path());
        c.current_dir(&repo);
        if dry {
            c.arg("--dry-run");
        }
        c.args(["doctor", "--json", "name,status"]).output().unwrap()
    };
    let plain = run(false);
    assert!(plain.status.success(), "{}", text(&plain.stderr));
    let first = stub.seen();
    assert!(first.contains(&"GET /api/v1/repos/o/r".to_owned()), "{first:?}");
    let dry = run(true);
    assert!(dry.status.success(), "{}", text(&dry.stderr));
    assert_eq!(text(&dry.stdout), text(&plain.stdout));
    assert!(!text(&dry.stderr).contains("Dry run"), "{}", text(&dry.stderr));
    assert_eq!(stub.seen()[first.len()..], first[..], "the dry run sent other requests");
    assert!(stub.seen().iter().all(|r| r.starts_with("GET ")), "{:?}", stub.seen());
    assert_eq!(snapshot(dir.path()), before, "doctor changed the configuration directory");
}

/// Bug this prevents: the doctor recording which credential store answered, as a command does
/// (`hosts.toml` rewritten). A command here would rewrite it; the doctor must not.
#[test]
fn doctor_does_not_rewrite_hosts_toml() {
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::healthy();
    // No `credential_store` recorded: finding the token in the file dirties the cache.
    let entry = host_entry(&stub, PLANTED).replace("credential_store = \"file\"\n", "");
    write_hosts(dir.path(), &stub, &[entry]);
    // A preference, not `GEA_CREDENTIAL_STORE`: a store forced for one run is never cached.
    std::fs::write(dir.path().join("config.toml"), "credential_store = \"file\"\n").unwrap();
    let before = snapshot(dir.path());
    cmd(dir.path()).env_remove("GEA_CREDENTIAL_STORE").args(["doctor"]).assert().success();
    assert_eq!(snapshot(dir.path()), before, "doctor rewrote hosts.toml");
    // The same configuration, under a command, is rewritten: the doctor's restraint is real.
    cmd(dir.path()).env_remove("GEA_CREDENTIAL_STORE").args(["api", "user"]).assert().success();
    assert_ne!(snapshot(dir.path()), before, "the cache was not dirty after all");
}

/// An OAuth session that lapses in seconds is reported, never renewed: no refresh request, and
/// the stored session untouched.
#[test]
fn doctor_never_refreshes_an_expiring_oauth_session() {
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::healthy();
    let soon = (jiff::Timestamp::now() + jiff::SignedDuration::from_secs(10)).to_string();
    let blob = format!(
        r#"{{"v":1,"kind":"oauth2","access_token":"{PLANTED}","refresh_token":"r-{PLANTED}","expires_at":"{soon}","client_id":"c","token_endpoint":"{}/login/oauth/access_token"}}"#,
        stub.base
    );
    write_hosts(dir.path(), &stub, &[host_entry(&stub, &blob)]);
    let before = snapshot(dir.path());
    let out = cmd(dir.path()).args(["doctor", "--json", "name,status"]).output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(
        !stub.seen().iter().any(|r| r.contains("/login/oauth")),
        "refreshed: {:?}",
        stub.seen()
    );
    assert_eq!(snapshot(dir.path()), before);
}

/// The token appears on no stream, in any form of the report.
#[test]
fn doctor_output_never_contains_the_token() {
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::start(&[
        ("/api/v1/version", 200, r#"{"version":"999.0.0"}"#),
        ("/api/v1/user", 401, r#"{"message":"token is invalid"}"#),
    ]);
    write_hosts(dir.path(), &stub, &[host_entry(&stub, PLANTED)]);
    for args in [
        &["doctor"][..],
        &["doctor", "--json"],
        &["--debug", "doctor"],
        &["doctor", "--csv", "name,detail,fix"],
    ] {
        let mut args = args.to_vec();
        if args == ["doctor", "--json"] {
            args.push("name,status,detail,fix");
        }
        let out = cmd(dir.path()).args(&args).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{args:?}: {}", text(&out.stderr));
        for stream in [&out.stdout, &out.stderr] {
            assert!(
                !text(stream).contains(PLANTED),
                "{args:?} printed the token:\n{}",
                text(stream)
            );
        }
    }
    let out = cmd(dir.path()).args(["doctor"]).output().unwrap();
    assert!(text(&out.stderr).contains("checks failed"), "{}", text(&out.stderr));
}

/// `--offline` sends nothing at all.
#[test]
fn doctor_offline_sends_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::healthy();
    write_hosts(dir.path(), &stub, &[host_entry(&stub, PLANTED)]);
    let out = cmd(dir.path()).args(["doctor", "--offline"]).output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(stub.seen().is_empty(), "{:?}", stub.seen());
}

/// With nothing configured, the host check fails with the login command, and the checks that
/// need no host still run.
#[test]
fn doctor_with_no_host_says_how_to_log_in() {
    let dir = tempfile::tempdir().unwrap();
    let out =
        cmd(dir.path()).args(["doctor", "--json", "name,status,detail,fix"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let host = v.as_array().unwrap().iter().find(|c| c["name"] == "host").unwrap();
    assert_eq!(host["status"], "failed");
    // The login command names an example host to fill in: advice, with the detail, not a fix.
    assert!(host["detail"].as_str().unwrap().contains("gea auth login"), "{v}");
    assert!(host["fix"].is_null(), "{v}");
    let git = v.as_array().unwrap().iter().find(|c| c["name"] == "git").unwrap();
    assert_ne!(git["status"], "skipped", "{v}");
}

// -------------------------------------------------------------------------------- completion

/// `GEA_COMPLETE=bash gea -- <words>` as bash's script runs it, the cursor on the last word.
fn tab(dir: &Path, cwd: &Path, words: &[&str]) -> std::process::Output {
    let mut c = cmd(dir);
    c.current_dir(cwd)
        .env("GEA_COMPLETE", "bash")
        .env("_CLAP_COMPLETE_INDEX", (words.len() - 1).to_string())
        .env("_CLAP_IFS", "\n")
        .arg("--")
        .args(words);
    c.output().unwrap()
}

/// Bug this prevents: completion printing `GEA_USER`'s "no login on this host" note onto the
/// user's prompt, where a TAB must say nothing. The runtime that only looks keeps it with its
/// other warnings, for `doctor` to report.
#[test]
fn completion_says_nothing_of_an_environment_user_that_is_no_login() {
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::healthy();
    write_hosts(dir.path(), &stub, &[host_entry(&stub, PLANTED)]);
    let repo = checkout(dir.path(), &stub);
    let mut c = cmd(dir.path());
    c.current_dir(&repo)
        .env("GEA_USER", "nobody-here")
        .env("GEA_COMPLETE", "bash")
        .env("_CLAP_COMPLETE_INDEX", "3")
        .env("_CLAP_IFS", "\n")
        .args(["--", "gea", "issue", "view", ""]);
    let out = c.output().unwrap();
    assert!(out.status.success());
    assert!(out.stderr.is_empty(), "{}", text(&out.stderr));
}

/// Values from the selected instance, nothing on stderr, and the configuration directory
/// untouched.
#[test]
fn completion_offers_issue_numbers_and_says_nothing_on_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::healthy();
    write_hosts(dir.path(), &stub, &[host_entry(&stub, PLANTED)]);
    let repo = checkout(dir.path(), &stub);
    let before = snapshot(dir.path());
    let out = tab(dir.path(), &repo, &["gea", "issue", "view", ""]);
    assert!(out.status.success());
    assert!(text(&out.stdout).lines().any(|l| l == "7"), "{}", text(&out.stdout));
    assert!(out.stderr.is_empty(), "{}", text(&out.stderr));
    let out = tab(dir.path(), &repo, &["gea", "--debug", "issue", "edit", "7", "--add-label", ""]);
    assert!(text(&out.stdout).lines().any(|l| l == "kind/bug"), "{}", text(&out.stdout));
    assert!(out.stderr.is_empty(), "--debug on the line printed: {}", text(&out.stderr));
    assert!(stub.seen().iter().all(|r| r.starts_with("GET ")), "{:?}", stub.seen());
    assert_eq!(snapshot(dir.path()), before, "completion changed the configuration directory");
    for stream in [&out.stdout, &out.stderr] {
        assert!(!text(stream).contains(PLANTED));
    }
}

/// A warning a command would print (here, a `hosts.toml` others can read) stays off the
/// prompt while completing.
#[cfg(unix)]
#[test]
fn completion_keeps_warnings_off_the_prompt() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::healthy();
    write_hosts(dir.path(), &stub, &[host_entry(&stub, PLANTED)]);
    let hosts = dir.path().join("hosts.toml");
    std::fs::set_permissions(&hosts, std::fs::Permissions::from_mode(0o644)).unwrap();
    let repo = checkout(dir.path(), &stub);
    let out = tab(dir.path(), &repo, &["gea", "issue", "view", ""]);
    assert!(out.stderr.is_empty(), "{}", text(&out.stderr));
    assert!(text(&out.stdout).lines().any(|l| l == "7"), "{}", text(&out.stdout));
}

/// Only the selected host is asked; a host typed on the line that hosts.toml does not save is
/// asked nothing, and neither is any other.
#[test]
fn completion_asks_only_the_selected_saved_host() {
    let dir = tempfile::tempdir().unwrap();
    let chosen = Stub::healthy();
    let other = Stub::healthy();
    write_hosts(dir.path(), &other, &[host_entry(&chosen, PLANTED), host_entry(&other, PLANTED)]);
    let out = tab(
        dir.path(),
        dir.path(),
        &["gea", "--host", chosen.name(), "-R", "o/r", "issue", "view", ""],
    );
    assert!(text(&out.stdout).lines().any(|l| l == "7"), "{}", text(&out.stdout));
    assert!(other.seen().is_empty(), "{:?}", other.seen());

    let before = (chosen.seen().len(), other.seen().len());
    let out =
        tab(dir.path(), dir.path(), &["gea", "-R", "unsaved.example/o/r", "issue", "view", ""]);
    assert!(out.status.success() && out.stderr.is_empty(), "{}", text(&out.stderr));
    assert_eq!((chosen.seen().len(), other.seen().len()), before, "an unsaved host was asked for");
    // Even with a token in the environment, a half-typed --host is not adopted.
    let out = cmd(dir.path())
        .env("GEA_TOKEN", PLANTED)
        .env("GEA_COMPLETE", "fish")
        .args(["--", "gea", "--host", "127.0.0.1:1", "-R", "o/r", "issue", "view", ""])
        .output()
        .unwrap();
    assert!(out.status.success() && out.stderr.is_empty(), "{}", text(&out.stderr));
}

/// `api_completion = "disabled"` turns the instance off and leaves the rest.
#[test]
fn api_completion_disabled_asks_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::healthy();
    write_hosts(dir.path(), &stub, &[host_entry(&stub, PLANTED)]);
    std::fs::write(dir.path().join("config.toml"), "api_completion = \"disabled\"\n").unwrap();
    let repo = checkout(dir.path(), &stub);
    let out = tab(dir.path(), &repo, &["gea", "issue", "view", ""]);
    assert!(!text(&out.stdout).lines().any(|l| l == "7"), "{}", text(&out.stdout));
    assert!(stub.seen().is_empty(), "{:?}", stub.seen());
    let out = tab(dir.path(), &repo, &["gea", "issue", "list", "--json", "num"]);
    assert_eq!(text(&out.stdout).trim(), "number", "offline sources still answer");
}

/// A server that does not answer costs no more than the completion's own request deadline, and
/// what is known locally (the checkout's own branch) is still offered.
///
/// The server answers only long after any run of the completion. The bound is ten times that
/// deadline: far past anything a loaded machine adds to a run that gives up at the deadline, and
/// far short of a completion that waits for the server (which the command's own time limit would
/// cut at thirty seconds).
#[test]
fn a_slow_server_yields_offline_candidates_within_the_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::start_slow(
        &[("/api/v1/repos/o/r/branches", 200, r#"[{"name":"remote-only"}]"#)],
        &["/api/v1/repos/o/r/branches"],
        // The stub thread dies with the test process.
        Duration::from_secs(3_600),
    );
    write_hosts(dir.path(), &stub, &[host_entry(&stub, PLANTED)]);
    let repo = checkout(dir.path(), &stub);
    let git = |args: &[&str]| {
        gea_testenv::git()
            .args(args)
            .current_dir(&repo)
            .env("GIT_CONFIG_GLOBAL", dir.path().join("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap()
    };
    git(&["-c", "user.name=t", "-c", "user.email=t@e", "commit", "-q", "--allow-empty", "-m", "x"]);
    git(&["branch", "-M", "local-one"]);
    let bound = gea::cmd::completion::api::DEADLINE * 10;
    let started = std::time::Instant::now();
    let out = tab(dir.path(), &repo, &["gea", "branch", "view", ""]);
    let took = started.elapsed();
    assert!(took < bound, "the completion waited {took:?} for a server that never answered");
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(text(&out.stdout).lines().any(|l| l == "local-one"), "{}", text(&out.stdout));
    assert!(!text(&out.stdout).contains("remote-only"));
    assert!(out.stderr.is_empty(), "{}", text(&out.stderr));
}

/// An unknown shell is refused, as clap's engine refuses it: a variable set by mistake must not
/// make every command silently do nothing.
#[test]
fn an_unknown_shell_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let out = cmd(dir.path()).env("GEA_COMPLETE", "tcsh").args(["--", "gea", ""]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    assert!(text(&out.stderr).contains("GEA_COMPLETE"), "{}", text(&out.stderr));
    // `0` and empty are "not completing": the command runs as usual.
    let out = cmd(dir.path()).env("GEA_COMPLETE", "0").arg("--version").output().unwrap();
    assert!(text(&out.stdout).starts_with("gea "), "{}", text(&out.stdout));
}

/// Bug this prevents: `source <(GEA_COMPLETE=bash gea)`, the registration clap documents,
/// running gea's usual no-command output instead of printing the script, once only the scripts'
/// own `gea -- WORDS` call was taken for a completion request. A bare `gea`, or `gea --`, with
/// the variable set prints the script; any other command line still runs as itself.
#[test]
fn a_bare_gea_with_the_variable_set_prints_the_script() {
    let dir = tempfile::tempdir().unwrap();
    for args in [&[][..], &["--"][..]] {
        let out = cmd(dir.path()).env("GEA_COMPLETE", "bash").args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        let script = text(&out.stdout);
        assert!(
            script.contains("complete ") && script.contains("dynamic completion"),
            "{args:?}: {script}"
        );
    }
    let out = cmd(dir.path()).env("GEA_COMPLETE", "bash").arg("--version").output().unwrap();
    assert!(text(&out.stdout).starts_with("gea "), "{}", text(&out.stdout));
    // Said where a user looks: a variable left set turns a bare `gea` into the script.
    let help = cmd(dir.path()).args(["completion", "--help"]).output().unwrap();
    let help = text(&help.stdout);
    assert!(help.contains("GEA_COMPLETE") && help.contains("bare `gea`"), "{help}");
    // And which gea the PowerShell script calls.
    assert!(help.contains("PowerShell script calls the `gea` on PATH"), "{help}");
}

/// Bug this prevents: fish (and bash) completing nothing for a path the user started with `~/`,
/// because every candidate starting with `~` was dropped so a server's `~wip` would not be read
/// as a home directory. A `~` the user typed is theirs: what completes it is offered.
#[test]
fn a_path_typed_from_home_completes_in_fish_and_bash() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("Documents")).unwrap();
    for (shell, index) in [("fish", None), ("bash", Some("5")), ("zsh", Some("5"))] {
        let mut c = cmd(dir.path());
        c.env("HOME", dir.path()).env("GEA_COMPLETE", shell);
        if let Some(i) = index {
            c.env("_CLAP_COMPLETE_INDEX", i);
        }
        let out =
            c.args(["--", "gea", "issue", "attachment", "upload", "1", "~/Doc"]).output().unwrap();
        assert!(text(&out.stdout).contains("~/Documents/"), "{shell}: {}", text(&out.stdout));
    }
}

/// Bug this prevents: the release archives shipping a PowerShell script that calls a path
/// on the machine that built them. The guard `mise run dist-completions` runs refuses a script
/// that names any program but the bare `gea`, however the path is written into it.
#[cfg(unix)]
#[test]
fn the_release_guard_refuses_a_powershell_script_that_names_a_path() {
    let dir = tempfile::tempdir().unwrap();
    let guard = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts/check-dist-completions.sh");
    let gea = assert_cmd::cargo::cargo_bin("gea");
    let write = |program: &std::path::Path, path_var: &std::ffi::OsStr| {
        let out = gea_testenv::command(program)
            .args(["completion", "powershell"])
            .env("PATH", path_var)
            .env("GEA_CONFIG_DIR", dir.path())
            .output()
            .unwrap();
        assert!(out.status.success());
        let file = dir.path().join("gea.powershell");
        std::fs::write(&file, &out.stdout).unwrap();
        file
    };
    let run_guard = |file: &std::path::Path| {
        gea_testenv::command("sh").arg(&guard).arg(file).status().unwrap().success()
    };
    // Written where PATH has no gea: the script names this binary's path, and is refused.
    let nowhere = std::ffi::OsString::from(dir.path().join("no-bin"));
    assert!(!run_guard(&write(&gea, &nowhere)), "a script naming a path passed the guard");
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    // Written by a bare `gea` found on PATH, as the task writes them: it names none.
    let bin = gea.parent().unwrap().to_path_buf();
    let mut paths = vec![bin];
    paths.extend(std::env::split_paths(&path_var));
    let joined = std::env::join_paths(paths).unwrap();
    assert!(run_guard(&write(std::path::Path::new("gea"), &joined)), "the release script failed");
}

/// A script `gea completion` writes (as an install or `gea upgrade` writes it) is one the doctor
/// calls current; one an older gea left is a warning with the command that regenerates it.
#[test]
fn doctor_tells_a_current_completion_script_from_a_stale_one() {
    let dir = tempfile::tempdir().unwrap();
    let script = cmd(dir.path()).args(["completion", "bash"]).output().unwrap();
    assert!(script.status.success());
    let installed = dir.path().join("data/bash-completion/completions/gea");
    std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
    std::fs::write(&installed, &script.stdout).unwrap();
    let row = |out: &std::process::Output| -> serde_json::Value {
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        v.as_array().unwrap().iter().find(|c| c["name"] == "completion").cloned().unwrap()
    };
    let args = ["doctor", "--offline", "--json", "name,status,fix"];
    let current = row(&cmd(dir.path()).args(args).output().unwrap());
    assert_eq!(current["status"], "ok", "{current}");
    std::fs::write(&installed, "complete -F _gea gea\n# gea 0.0.1 dynamic completion\n").unwrap();
    let stale = row(&cmd(dir.path()).args(args).output().unwrap());
    assert_eq!(stale["status"], "warning", "{stale}");
    // `gea`, or this executable's path when the `gea` on PATH is another file.
    let fix = stale["fix"].as_str().unwrap();
    let gea = assert_cmd::cargo::cargo_bin("gea");
    let program = gea.to_string_lossy();
    assert!(
        fix.starts_with("gea completion bash > ")
            || fix.starts_with(&format!("{program} completion bash > ")),
        "{stale}"
    );
}

/// A request still on its way when the deadline passes is left behind: the completion ends
/// without the tags, which answer only long after any run of it has.
///
/// Only that direction is asserted here, as it holds however loaded the machine: whether the
/// branches that answer at once make it in depends on this process being scheduled within the
/// deadline, which a busy machine does not promise. That half is
/// `completion::api::tests::each_request_answers_on_its_own_as_it_arrives`, which needs no
/// clock.
#[test]
fn a_slow_request_is_left_behind_at_the_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::start_slow(
        &[
            ("/api/v1/repos/o/r/branches", 200, r#"[{"name":"fast-branch"}]"#),
            ("/api/v1/repos/o/r/tags", 200, r#"[{"name":"slow-tag"}]"#),
        ],
        &["/api/v1/repos/o/r/tags"],
        // Longer than any run of the completion, however slow: the stub thread dies with the
        // test process.
        Duration::from_secs(3_600),
    );
    write_hosts(dir.path(), &stub, &[host_entry(&stub, PLANTED)]);
    let repo = checkout(dir.path(), &stub);
    // The fast branches are offered, given a few tries: a loaded machine may miss the deadline
    // once, but a completion that offers nothing misses it every time.
    let mut offered = false;
    for _ in 0..5 {
        let out = tab(dir.path(), &repo, &["gea", "commit", "view", ""]);
        let found = text(&out.stdout);
        assert!(out.status.success(), "{}", text(&out.stderr));
        assert!(!found.contains("slow-tag"), "{found}");
        if found.lines().any(|l| l == "fast-branch") {
            offered = true;
            break;
        }
    }
    assert!(offered, "the branches that answered at once were never offered");
}

/// Bug this prevents: every TAB reading the keyring (a D-Bus round trip, perhaps a dialog) on a
/// line that was never going to ask the instance. With `api_completion` off, the credential is
/// not looked for at all; with it on, it is (which is what shows the test can tell).
#[cfg(unix)]
#[test]
fn completion_reads_no_credential_when_it_will_not_ask() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::healthy();
    let entry = host_entry(&stub, PLANTED).replace("token = '", "# token = '");
    write_hosts(
        dir.path(),
        &stub,
        &[entry.replace("credential_store = \"file\"", "credential_store = \"keyring\"")],
    );
    let repo = checkout(dir.path(), &stub);
    // A session bus that counts who knocks and answers nobody.
    let socket = dir.path().join("bus");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let knocks = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&knocks);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            count.fetch_add(1, Ordering::SeqCst);
            std::mem::forget(stream);
        }
    });
    let bus = format!("unix:path={}", socket.display());
    let run = |disabled: bool| {
        let config = if disabled { "api_completion = \"disabled\"\n" } else { "" };
        std::fs::write(dir.path().join("config.toml"), config).unwrap();
        let mut c = cmd(dir.path());
        c.current_dir(&repo)
            .env_remove("GEA_CREDENTIAL_STORE")
            .env("DBUS_SESSION_BUS_ADDRESS", &bus)
            .env("GEA_COMPLETE", "fish")
            .args(["--", "gea", "issue", "view", ""]);
        c.output().unwrap()
    };
    let out = run(true);
    assert!(out.status.success() && out.stderr.is_empty(), "{}", text(&out.stderr));
    assert_eq!(knocks.load(Ordering::SeqCst), 0, "the keyring was read with api_completion off");
    run(false);
    assert!(knocks.load(Ordering::SeqCst) > 0, "the test cannot see a keyring read");
}

/// Bug this prevents: a program completion runs (git) inheriting `GEA_COMPLETE`, so a `gea` it
/// started would answer as a completion engine instead of running.
#[cfg(unix)]
#[test]
fn programs_completion_runs_do_not_inherit_the_request() {
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::healthy();
    write_hosts(dir.path(), &stub, &[host_entry(&stub, PLANTED)]);
    let repo = checkout(dir.path(), &stub);
    let real_git = String::from_utf8(
        gea_testenv::command("sh").args(["-c", "command -v git"]).output().unwrap().stdout,
    )
    .unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let seen = dir.path().join("seen");
    let shim = bin.join("git");
    gea_testenv::write_program(
        &shim,
        format!(
            "#!/bin/sh\necho \"[${{GEA_COMPLETE-unset}}]\" >> '{}'\nexec '{}' \"$@\"\n",
            seen.display(),
            real_git.trim()
        ),
    );
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
    let out = cmd(dir.path())
        .current_dir(&repo)
        .env("PATH", path)
        .env("GEA_COMPLETE", "fish")
        .args(["--", "gea", "branch", "view", ""])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let calls = std::fs::read_to_string(&seen).unwrap_or_default();
    assert!(!calls.is_empty(), "completion ran no git, so the test proves nothing");
    assert!(calls.lines().all(|l| l == "[unset]"), "{calls}");
}

/// Complete `line` in a real bash with gea's own script loaded: `COMP_WORDS` split at bash's
/// break characters as readline splits them, and `COMPREPLY` printed one per line.
#[cfg(unix)]
fn bash_tab(dir: &Path, cwd: &Path, line: &str) -> Vec<String> {
    let gea = assert_cmd::cargo::cargo_bin("gea");
    let bin = gea.parent().unwrap().display().to_string();
    let script = r#"source <(gea completion bash)
line="$1"
COMP_LINE="$line"; COMP_POINT=${#line}
# Split as readline does: whitespace, and each break character as a word of its own.
read -r -a COMP_WORDS <<< "$(printf '%s' "$line" | sed -E 's/([:=@])/ \1 /g')"
[[ "$line" == *" " ]] && COMP_WORDS+=("")
COMP_CWORD=$(( ${#COMP_WORDS[@]} - 1 ))
COMP_TYPE=9
_clap_complete_gea gea "${COMP_WORDS[COMP_CWORD]}" "${COMP_WORDS[COMP_CWORD-1]}"
printf '%s\n' "${COMPREPLY[@]}""#;
    let out = gea_testenv::command("bash")
        .args(["--norc", "--noprofile", "-c", script, "bash", line])
        .current_dir(cwd)
        .env("PATH", format!("{bin}:{}", std::env::var("PATH").unwrap_or_default()))
        .env("GEA_CONFIG_DIR", dir)
        .env("GEA_CREDENTIAL_STORE", "file")
        .env("HOME", dir)
        .env("GIT_CONFIG_GLOBAL", dir.join("gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GEA_HOST")
        .env_remove("GEA_TOKEN")
        .output()
        .unwrap();
    assert!(out.stderr.is_empty(), "{}", text(&out.stderr));
    text(&out.stdout).lines().map(str::to_owned).filter(|l| !l.is_empty()).collect()
}

/// Bug this prevents: bash splitting `-R 127.0.0.1:PORT/o/r` at `:` and `--json=num` at `=`, so
/// gea read the wrong words, and handing back whole values readline puts after the break.
#[cfg(unix)]
#[test]
fn bash_reads_values_with_colons_and_equals_whole() {
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::healthy();
    write_hosts(dir.path(), &stub, &[host_entry(&stub, PLANTED)]);
    let line = format!("gea -R {}/o/r issue view ", stub.name());
    assert!(bash_tab(dir.path(), dir.path(), &line).contains(&"7".to_owned()));
    assert_eq!(bash_tab(dir.path(), dir.path(), "gea issue list --json=numb"), ["number"]);
    // A host with a port: readline keeps `127.0.0.1:`, and the candidate is the rest.
    let (address, port) = stub.name().rsplit_once(':').unwrap();
    let found = bash_tab(dir.path(), dir.path(), &format!("gea --host {address}:"));
    assert_eq!(found, [port]);
}

/// `--login` completes the logins of the host the command would use, here the checkout's, not
/// the active one.
#[test]
fn login_completes_for_the_host_the_command_would_use() {
    let dir = tempfile::tempdir().unwrap();
    let active = Stub::healthy();
    let checkout_host = Stub::healthy();
    let other = host_entry(&checkout_host, PLANTED).replace("perf3ct", "other-login");
    write_hosts(dir.path(), &active, &[host_entry(&active, PLANTED), other]);
    let repo = checkout(dir.path(), &checkout_host);
    let out = cmd(dir.path())
        .current_dir(&repo)
        .env("GEA_COMPLETE", "fish")
        .args(["--", "gea", "--login", ""])
        .output()
        .unwrap();
    let found = text(&out.stdout);
    assert!(found.lines().any(|l| l.starts_with("other-login")), "{found}");
    assert!(!found.contains("perf3ct"), "{found}");
}

/// The checkout's remotes are offered as `-R` takes them: `owner/name` on the host the command
/// would use, `host/owner/name` on another saved host.
#[test]
fn checkout_repositories_on_another_host_carry_it() {
    let dir = tempfile::tempdir().unwrap();
    let first = Stub::healthy();
    let second = Stub::healthy();
    write_hosts(dir.path(), &first, &[host_entry(&first, PLANTED), host_entry(&second, PLANTED)]);
    let repo = checkout(dir.path(), &first);
    let git = gea_testenv::git()
        .args(["remote", "add", "upstream", &format!("{}/them/r.git", second.base)])
        .current_dir(&repo)
        .env("GIT_CONFIG_GLOBAL", dir.path().join("gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .status()
        .unwrap();
    assert!(git.success());
    std::fs::write(dir.path().join("config.toml"), "api_completion = \"disabled\"\n").unwrap();
    let out = cmd(dir.path())
        .current_dir(&repo)
        .env("GEA_COMPLETE", "fish")
        .args(["--", "gea", "repo", "view", ""])
        .output()
        .unwrap();
    let found: Vec<String> =
        text(&out.stdout).lines().map(|l| l.split('\t').next().unwrap_or("").to_owned()).collect();
    // Resolution prefers `upstream`, so its host is the one the command would use: its
    // repository is bare, and `origin`'s carries its host.
    assert!(found.contains(&"them/r".to_owned()), "{found:?}");
    assert!(found.contains(&format!("{}/o/r", first.name())), "{found:?}");
}

/// Bug this prevents: an alias saved before gea had a command of the same name (`doctor`)
/// silently replacing the new command. The command runs, the alias is reported once with how to
/// rename it, and completion neither expands nor offers it.
#[test]
fn an_alias_a_new_command_shadows_is_reported_and_not_expanded() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("config.toml"),
        "[aliases]\ndoctor = \"pr list\"\nd = \"doctor --offline\"\n",
    )
    .unwrap();
    let out = cmd(dir.path())
        .args(["doctor", "--offline", "--json", "name,status,detail,fix"])
        .output()
        .unwrap();
    let stderr = text(&out.stderr);
    assert_eq!(stderr.matches("the alias doctor is never used").count(), 1, "{stderr}");
    assert!(stderr.contains("gea alias delete doctor"), "{stderr}");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("doctor ran");
    let config = v.as_array().unwrap().iter().find(|c| c["name"] == "config").unwrap();
    assert!(config["detail"].as_str().unwrap().contains("alias doctor"), "{v}");
    // Its fix is both steps: save it under a free name, then remove it.
    assert_eq!(
        config["fix"].as_str(),
        Some("gea alias set doctor-alias 'pr list'; gea alias delete doctor"),
        "{v}"
    );
    // Reached through another alias, the command still wins, and says so.
    let out = cmd(dir.path()).args(["d", "--json", "name"]).output().unwrap();
    assert!(text(&out.stderr).contains("the alias doctor is never used"), "{}", text(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("doctor ran");
    assert!(v.as_array().unwrap().iter().any(|c| c["name"] == "instance"), "{v}");

    let out =
        cmd(dir.path()).env("GEA_COMPLETE", "fish").args(["--", "gea", "doc"]).output().unwrap();
    assert!(out.stderr.is_empty(), "{}", text(&out.stderr));
    let found = text(&out.stdout);
    assert!(found.lines().any(|l| l.starts_with("doctor\t") && !l.contains("alias:")), "{found}");
}

/// The tests here that run git, run with git's repository variables set, as `git rebase --exec`
/// and a hook set them. Bug this prevents: they changed the repository the variables name.
#[test]
fn the_callers_repository_is_left_alone() {
    gea_testenv::assert_tests_leave_the_callers_repository_alone(&[
        "a_slow_request_is_left_behind_at_the_deadline",
        "a_slow_server_yields_offline_candidates_within_the_deadline",
        "api_completion_disabled_asks_nothing",
        "checkout_repositories_on_another_host_carry_it",
        "completion_keeps_warnings_off_the_prompt",
        "completion_offers_issue_numbers_and_says_nothing_on_stderr",
        "completion_reads_no_credential_when_it_will_not_ask",
        "doctor_and_dry_run_doctor_read_the_same_and_write_nothing",
        "doctor_with_no_host_says_how_to_log_in",
        "login_completes_for_the_host_the_command_would_use",
        "programs_completion_runs_do_not_inherit_the_request",
    ]);
}
