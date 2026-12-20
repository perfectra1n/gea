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
    let mut c = Command::cargo_bin("gea").expect("the gea binary is built for its own tests");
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
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let base = format!("http://{}", listener.local_addr().expect("an address"));
        let routes: BTreeMap<String, (u16, String)> =
            routes.iter().map(|(p, s, b)| ((*p).to_owned(), (*s, (*b).to_owned()))).collect();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        // Detached: every test is its own process under nextest, and the thread dies with it.
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let Ok(clone) = stream.try_clone() else { continue };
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
                let (status, body) = routes
                    .get(&path)
                    .cloned()
                    .unwrap_or((404, r#"{"message":"not found"}"#.into()));
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nConnection: close\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\n\r\n{body}",
                    body.len()
                );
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
        let out = std::process::Command::new("git")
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
    let out = cmd(dir.path()).args(["doctor", "--json", "name,status,fix"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let host = v.as_array().unwrap().iter().find(|c| c["name"] == "host").unwrap();
    assert_eq!(host["status"], "failed");
    assert!(host["fix"].as_str().unwrap().contains("gea auth login"), "{v}");
    let git = v.as_array().unwrap().iter().find(|c| c["name"] == "git").unwrap();
    assert_ne!(git["status"], "skipped", "{v}");
}
