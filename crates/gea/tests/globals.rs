//! The global foundations, end to end through the real binary: `--dry-run`, `--csv`,
//! `GEA_ERROR_FORMAT`, `--no-input`, `--cwd`, `--page` and the environment fallbacks.
//!
//! No test here reaches a server. The ones that need a host name `https://127.0.0.1:9`, a port
//! nothing listens on: a dry run must never connect for a write, and the fallbacks are proven by
//! the error naming the host they selected.

use assert_cmd::Command;
use predicates::prelude::PredicateBooleanExt;
use predicates::str::contains;

/// An empty configuration, with every variable that could select a host or token removed —
/// including the compatibility names, which would otherwise leak a developer's (or a Gitea
/// Actions runner's) setup into the test.
fn cmd(dir: &std::path::Path) -> Command {
    let mut c = Command::from_std(gea_testenv::command(env!("CARGO_BIN_EXE_gea")));
    // Never the checkout the tests are run from: a command could act on it and its remotes.
    c.current_dir(dir);
    c.env("GEA_CONFIG_DIR", dir).env("GEA_CREDENTIAL_STORE", "env");
    for var in [
        "GEA_HOST",
        "GITEA_HOST",
        "GITEA_CLI_HOST",
        "GITEA_INSTANCE_URL",
        "GITEA_SERVER_URL",
        "GITEA_ACTIONS",
        "GEA_TOKEN",
        "GITEA_TOKEN",
        "GEA_REPO",
        "GITEA_REPO",
        "GEA_USER",
        "GITEA_USER",
        "GEA_ERROR_FORMAT",
        "GITEA_CLI_ERROR_FORMAT",
        "XDG_CONFIG_HOME",
        "NO_COLOR",
        "CLICOLOR_FORCE",
    ] {
        c.env_remove(var);
    }
    c
}

fn tmp() -> tempfile::TempDir {
    tempfile::tempdir().expect("a temporary directory")
}

const NOWHERE: &str = "https://127.0.0.1:9";

/// The promise `--dry-run` makes, at the process boundary: a write to a host that does not
/// exist exits 0 with the request on stdout, because nothing tried to connect.
#[test]
fn a_dry_run_write_prints_the_request_and_never_connects() {
    let dir = tmp();
    cmd(dir.path())
        .env("GEA_HOST", NOWHERE)
        .env("GEA_TOKEN", "a-token-that-must-not-appear")
        .args(["api", "-X", "POST", "repos/o/r/labels", "-f", "name=bug", "--dry-run"])
        .assert()
        .success()
        .stdout(contains("Dry run: would send POST https://127.0.0.1:9/api/v1/repos/o/r/labels"))
        .stdout(contains("\"name\": \"bug\""))
        .stdout(contains("a-token-that-must-not-appear").not());
}

/// Bug this prevents: a bare `--json` under `--dry-run` being answered as field discovery (or,
/// on `gea api`, refused) instead of asking for the report as JSON.
#[test]
fn a_bare_json_under_a_dry_run_is_the_json_report() {
    let dir = tmp();
    let out = cmd(dir.path())
        .env("GEA_HOST", NOWHERE)
        .env("GEA_TOKEN", "t")
        .args(["api", "-X", "DELETE", "repos/o/r", "--dry-run", "--json"])
        .output()
        .expect("runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("the JSON report");
    assert_eq!(v["requests"][0]["method"], "DELETE");
}

/// Bug this prevents: a read under `--dry-run --json` printing its human output, because the
/// bare `--json` was taken as a request for a report a read never produces.
#[test]
fn a_read_under_a_dry_run_keeps_its_bare_json() {
    let dir = tmp();
    let plain = cmd(dir.path()).args(["issue", "list", "--json"]).output().expect("runs");
    let dry =
        cmd(dir.path()).args(["issue", "list", "--json", "--dry-run"]).output().expect("runs");
    assert!(dry.status.success(), "{}", String::from_utf8_lossy(&dry.stderr));
    assert!(!plain.stdout.is_empty());
    assert_eq!(plain.stdout, dry.stdout, "the same field list");
}

/// Bug this prevents: `--output FILE` ignored by a dry run, its report printed on stdout while
/// the file the user named stayed empty.
#[test]
fn a_dry_run_report_honours_output() {
    let dir = tmp();
    let file = dir.path().join("report.json");
    std::fs::write(&file, "stale").unwrap();
    cmd(dir.path())
        .env("GEA_HOST", NOWHERE)
        .env("GEA_TOKEN", "t")
        .args(["api", "-X", "DELETE", "repos/o/r", "--dry-run", "--json", "--output"])
        .arg(&file)
        .assert()
        .success()
        .stdout("");
    let v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).expect("the JSON report");
    assert_eq!(v["requests"][0]["method"], "DELETE");
}

#[test]
fn a_dry_run_report_is_json_with_jq() {
    let dir = tmp();
    cmd(dir.path())
        .env("GEA_HOST", NOWHERE)
        .env("GEA_TOKEN", "t")
        .args(["api", "-X", "DELETE", "repos/o/r", "--dry-run", "--jq", ".requests[0].method"])
        .assert()
        .success()
        .stdout("DELETE\n");
}

/// Bug this prevents: a dry run whose report could not be written exiting 0, as though the
/// preview had been shown.
#[test]
fn a_dry_run_report_that_cannot_be_written_is_a_failure() {
    let dir = tmp();
    cmd(dir.path())
        .env("GEA_HOST", NOWHERE)
        .env("GEA_TOKEN", "t")
        .args([
            "api",
            "-X",
            "DELETE",
            "repos/o/r",
            "--dry-run",
            "--jq",
            ".requests[0].method | error",
        ])
        .assert()
        .failure()
        .code(predicates::ord::ne(0));
}

#[test]
fn a_dry_run_refuses_what_it_cannot_withhold() {
    let dir = tmp();
    cmd(dir.path())
        .args(["config", "set", "editor", "vi", "--dry-run"])
        .assert()
        .code(2)
        .stderr(contains("--dry-run cannot preview `gea config set`"));
    assert!(!dir.path().join("config.toml").exists(), "nothing was written");
}

/// Bug this prevents: a dry run writing `hosts.toml`. Finding the token records which store
/// answered (`credential_store`), and that bookkeeping was saved even with `--dry-run` on the line,
/// which promises to write nothing. A real run still records it.
#[test]
fn a_dry_run_writes_nothing_to_hosts_toml() {
    let dir = tmp();
    let (host, _) = counting_host();
    let name = host.trim_start_matches("http://");
    let hosts = format!(
        "active = \"{name}\"\n\n[[hosts]]\nname = \"{name}\"\nurl = \"{host}\"\n\
         active_login = \"me\"\n\n[[hosts.logins]]\nuser = \"me\"\ntoken = \"a-file-token\"\n"
    );
    let path = dir.path().join("hosts.toml");
    std::fs::write(&path, &hosts).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    std::fs::write(dir.path().join("config.toml"), "credential_store = \"file\"\n").unwrap();
    let run = |extra: &[&str]| {
        cmd(dir.path())
            .env_remove("GEA_CREDENTIAL_STORE")
            .args(["api", "-X", "DELETE", "repos/o/r"])
            .args(extra)
            .timeout(std::time::Duration::from_secs(60))
            .output()
            .expect("runs")
    };
    let out = run(&["--dry-run"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), hosts, "the dry run wrote hosts.toml");
    // A read under a dry run, and the auth commands that read a credential, write nothing either.
    for argv in [&["auth", "token"][..], &["auth", "status"], &["api", "user"]] {
        let _ = cmd(dir.path())
            .env_remove("GEA_CREDENTIAL_STORE")
            .args(argv)
            .args(["--dry-run", "--no-retry"])
            .timeout(std::time::Duration::from_secs(60))
            .output()
            .expect("runs");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), hosts, "{argv:?} wrote hosts.toml");
    }
    // The same command for real does record it: the test would pass vacuously otherwise.
    let _ = run(&["--no-retry"]);
    assert!(
        std::fs::read_to_string(&path).unwrap().contains("credential_store"),
        "a real run records the store"
    );
}

/// Bug this prevents: a dry run that renews an OAuth session leaving `hosts.toml` wrong about it.
/// Saving the renewed session, and the store it now lives in, is the one write a dry run makes,
/// since the old one may be spent; a record pointing elsewhere would have the next run read the
/// stale copy.
#[test]
fn a_dry_run_that_renews_a_session_saves_it_and_where_it_is() {
    let (server, _) = recording_host_answering(
        r#"{"access_token":"renewed-access","token_type":"bearer","expires_in":3600,"refresh_token":"renewed-refresh"}"#,
    );
    let dir = tmp();
    let soon = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(5);
    let blob = format!(
        r#"{{"v":1,"kind":"oauth2","access_token":"old-access","refresh_token":"old-refresh","expires_at":"{soon}","client_id":"c","token_endpoint":"{server}/login/oauth/access_token"}}"#
    );
    saved_active_host(
        dir.path(),
        &server,
        &format!(
            "active_login = \"me\"\n\n[[hosts.logins]]\nuser = \"me\"\nkind = \"oauth2\"\ntoken = '{blob}'\n"
        ),
    );
    let out = cmd(dir.path())
        .env_remove("GEA_CREDENTIAL_STORE")
        .args(["api", "-X", "DELETE", "repos/o/r", "--dry-run"])
        .timeout(std::time::Duration::from_secs(60))
        .output()
        .expect("runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let saved = std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap();
    assert!(saved.contains("renewed-refresh"), "the renewed session is saved: {saved}");
    assert!(saved.contains("credential_store = \"file\""), "with where it is: {saved}");
    assert!(!saved.contains("old-refresh"), "and no stale copy: {saved}");
}

#[test]
fn bare_csv_lists_the_same_fields_as_bare_json() {
    let dir = tmp();
    let json = cmd(dir.path()).args(["issue", "list", "--json"]).output().expect("runs");
    let csv = cmd(dir.path()).args(["issue", "list", "--csv"]).output().expect("runs");
    assert!(json.status.success() && csv.status.success());
    assert!(!json.stdout.is_empty());
    assert_eq!(json.stdout, csv.stdout);
}

#[test]
fn csv_cannot_be_combined_with_another_output_format() {
    let dir = tmp();
    cmd(dir.path())
        .args(["issue", "list", "--csv", "number", "--jq", "."])
        .assert()
        .code(2)
        .stderr(contains("--csv cannot be combined"));
    cmd(dir.path())
        .args(["issue", "list", "--csv", "nosuchfield"])
        .assert()
        .code(2)
        .stderr(contains("nosuchfield"));
}

/// Bug this prevents: a refusal of `--csv` telling the user to change their `--json`.
#[test]
fn a_csv_refusal_names_csv() {
    let dir = tmp();
    for argv in [&["api", "user", "--csv"][..], &["wiki", "view", "Home", "--csv"]] {
        cmd(dir.path())
            .args(argv)
            .assert()
            .code(2)
            .stderr(contains("--csv"))
            .stderr(contains("--json").not());
    }
}

/// The contract a program parses: one JSON line on stderr, the usual exit code, stdout clean.
#[test]
fn gea_error_format_json_reports_one_line_on_stderr() {
    let dir = tmp();
    let out = cmd(dir.path())
        .env("GEA_ERROR_FORMAT", "json")
        .args(["api", "user"])
        .output()
        .expect("runs");
    assert_eq!(out.status.code(), Some(4), "no host configured is an auth-class failure");
    assert!(out.stdout.is_empty());
    let stderr = String::from_utf8(out.stderr).expect("utf-8");
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    let v: serde_json::Value = serde_json::from_str(&stderr).expect("one JSON document");
    assert_eq!(v["error"]["code"], 4);
    assert_eq!(v["error"]["kind"], "authentication");

    // clap's own refusals take the same shape, and the gt spelling of the variable works.
    let out = cmd(dir.path())
        .env("GITEA_CLI_ERROR_FORMAT", "json")
        .args(["nosuchcommand"])
        .output()
        .expect("runs");
    assert_eq!(out.status.code(), Some(2));
    let v: serde_json::Value = serde_json::from_slice(&out.stderr).expect("JSON");
    assert_eq!(v["error"]["kind"], "usage");
}

#[test]
fn an_unknown_error_format_is_a_usage_error() {
    let dir = tmp();
    cmd(dir.path()).env("GEA_ERROR_FORMAT", "yaml").arg("--version").assert().success();
    // The real failure (no host is set up: 4) is still reported, after a note on the variable.
    cmd(dir.path())
        .env("GEA_ERROR_FORMAT", "yaml")
        .args(["api", "user"])
        .assert()
        .code(4)
        .stderr(contains("GEA_ERROR_FORMAT"))
        .stderr(contains("no Gitea host"));
    // A dry run that withheld its write printed no failure, so the variable never mattered.
    cmd(dir.path())
        .env("GEA_ERROR_FORMAT", "yaml")
        .env("GEA_HOST", NOWHERE)
        .env("GEA_TOKEN", "t")
        .args(["api", "-X", "DELETE", "repos/o/r", "--dry-run"])
        .assert()
        .success();
}

/// `GITEA_INSTANCE_URL` names the host, and inside Gitea Actions so does `GITEA_SERVER_URL`:
/// the connection failure naming 127.0.0.1 is the proof the variable was used.
#[test]
fn the_compatibility_variables_select_the_host() {
    let dir = tmp();
    for (var, value, actions) in [
        ("GITEA_INSTANCE_URL", NOWHERE, false),
        ("GITEA_CLI_HOST", NOWHERE, false),
        ("GITEA_SERVER_URL", NOWHERE, true),
    ] {
        let mut c = cmd(dir.path());
        c.env(var, value).env("GITEA_TOKEN", "t");
        if actions {
            c.env("GITEA_ACTIONS", "true");
        }
        c.args(["api", "version"]).assert().code(6).stderr(contains("127.0.0.1"));
    }
    // The other direction: they are a last resort, so a host hosts.toml already names wins
    // over them, where GITEA_HOST would win over hosts.toml.
    std::fs::write(
        dir.path().join("hosts.toml"),
        "active = \"127.0.0.2:9\"\n\n[[hosts]]\nname = \"127.0.0.2:9\"\nurl = \"http://127.0.0.2:9\"\n",
    )
    .expect("write hosts.toml");
    for (var, actions) in [("GITEA_INSTANCE_URL", false), ("GITEA_SERVER_URL", true)] {
        let mut c = cmd(dir.path());
        c.env(var, NOWHERE).env("GITEA_TOKEN", "t");
        if actions {
            c.env("GITEA_ACTIONS", "true");
        }
        // The token is for the instance the variable names, so the saved host goes without it,
        // and says so.
        c.args(["api", "version"])
            .assert()
            .code(6)
            .stderr(contains("cannot connect to 127.0.0.2"))
            .stderr(contains("cannot connect to 127.0.0.1").not())
            .stderr(contains("so gea did not send it to 127.0.0.2:9"));
    }
    cmd(dir.path())
        .env("GITEA_HOST", NOWHERE)
        .env("GITEA_TOKEN", "t")
        .args(["api", "version"])
        .assert()
        .stderr(contains("127.0.0.1"));
    std::fs::remove_file(dir.path().join("hosts.toml")).expect("remove hosts.toml");

    // Outside Actions, GITEA_SERVER_URL is not trusted.
    cmd(dir.path())
        .env("GITEA_SERVER_URL", NOWHERE)
        .env("GITEA_TOKEN", "t")
        .args(["api", "version"])
        .assert()
        .stderr(contains("127.0.0.1").not());
}

#[test]
fn cwd_must_be_a_directory_and_page_must_be_a_page() {
    let dir = tmp();
    cmd(dir.path()).args(["--cwd", "/no/such/dir", "repo", "view"]).assert().code(2);
    cmd(dir.path()).args(["label", "list", "--page", "0"]).assert().code(2);
    cmd(dir.path())
        .args(["pr", "view", "1", "--page", "2"])
        .assert()
        .code(2)
        .stderr(contains("does not take --page"));
}

#[test]
fn no_input_refuses_an_explicit_editor() {
    let dir = tmp();
    cmd(dir.path())
        .args(["issue", "comment", "4", "-e", "--no-input"])
        .assert()
        .code(2)
        .stderr(contains("--no-input cannot be combined with --editor"));
}

/// A loopback instance that answers `GET /api/v1/repos/o/r` with a repository cloned from itself,
/// and every git request with `401` and a Basic challenge: git asks for a password.
fn asks_for_a_password() -> String {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let base = format!("http://{}", listener.local_addr().expect("an address"));
    let repo = format!(
        r#"{{"id":1,"name":"r","full_name":"o/r","owner":{{"login":"o"}},"fork":false,"clone_url":"{base}/o/r.git","ssh_url":"git@127.0.0.1:o/r.git","html_url":"{base}/o/r","default_branch":"main"}}"#
    );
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
            let target = head.split_whitespace().nth(1).unwrap_or("/");
            let reply = if target.starts_with("/api/v1/repos/o/r") {
                format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\n\r\n{repo}",
                    repo.len()
                )
            } else {
                "HTTP/1.1 401 Unauthorized\r\nConnection: close\r\n\
                 WWW-Authenticate: Basic realm=\"x\"\r\nContent-Length: 0\r\n\r\n"
                    .to_owned()
            };
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    base
}

/// Bug this prevents: `gea repo clone --no-input` hanging on a terminal, because git asks for a
/// password on `/dev/tty` (or through an askpass program) whatever gea was told. When gea may not
/// prompt, no git it runs may either: the clone fails at once and no askpass program is run.
#[cfg(unix)]
#[test]
fn no_input_stops_git_asking_for_a_password() {
    use std::os::unix::fs::PermissionsExt;
    let host = asks_for_a_password();
    let dir = tmp();
    let marker = dir.path().join("asked");
    let askpass = dir.path().join("askpass.sh");
    std::fs::write(&askpass, format!("#!/bin/sh\necho asked >> '{}'\necho x\n", marker.display()))
        .unwrap();
    std::fs::set_permissions(&askpass, std::fs::Permissions::from_mode(0o755)).unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir(&work).unwrap();
    for how in ["GIT_ASKPASS", "SSH_ASKPASS", "core.askPass"] {
        let mut c = cmd(dir.path());
        c.env("GEA_HOST", &host)
            .env("GEA_TOKEN", "t")
            .env("HOME", dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_ASKPASS")
            .env_remove("SSH_ASKPASS")
            .env_remove("GIT_TERMINAL_PROMPT")
            .env_remove("GIT_CONFIG_PARAMETERS");
        match how {
            "core.askPass" => {
                c.env("GIT_CONFIG_COUNT", "1")
                    .env("GIT_CONFIG_KEY_0", "core.askPass")
                    .env("GIT_CONFIG_VALUE_0", &askpass);
            }
            var => {
                c.env(var, &askpass).env("SSH_ASKPASS_REQUIRE", "force");
            }
        }
        let out = c
            .args(["--no-input", "--cwd"])
            .arg(&work)
            .args(["repo", "clone", "o/r", how])
            .timeout(std::time::Duration::from_secs(60))
            .output()
            .expect("runs");
        assert!(!out.status.success(), "{how}: the clone cannot succeed");
        assert!(
            !marker.exists(),
            "{how}: git ran the askpass program under --no-input: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// Bug this prevents: git's password prompt switched off whenever gea's own streams were not a
/// terminal. git asks on `/dev/tty` or through an askpass program, which is how an IDE
/// authenticates a push, so only an explicit refusal (`--no-input`, a dry run, …) may stop it: a
/// piped stdout leaves an inherited askpass program in place.
#[cfg(unix)]
#[test]
fn a_piped_gea_leaves_git_its_askpass_program() {
    use std::os::unix::fs::PermissionsExt;
    let host = asks_for_a_password();
    let dir = tmp();
    let marker = dir.path().join("asked");
    let askpass = dir.path().join("askpass.sh");
    std::fs::write(&askpass, format!("#!/bin/sh\necho asked >> '{}'\necho x\n", marker.display()))
        .unwrap();
    std::fs::set_permissions(&askpass, std::fs::Permissions::from_mode(0o755)).unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir(&work).unwrap();
    let out = cmd(dir.path())
        .env("GEA_HOST", &host)
        .env("GEA_TOKEN", "t")
        .env("HOME", dir.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ASKPASS", &askpass)
        .env_remove("GIT_TERMINAL_PROMPT")
        .env_remove("GEA_PROMPT_DISABLED")
        .args(["--cwd"])
        .arg(&work)
        .args(["repo", "clone", "o/r"])
        .timeout(std::time::Duration::from_secs(60))
        .output()
        .expect("runs");
    assert!(!out.status.success(), "the clone cannot succeed");
    assert!(
        marker.exists(),
        "git did not run the inherited askpass program: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Bug this prevents: `--no-input` stopping git's own prompts but not ssh's, which asks for a
/// passphrase, a password or a host key itself. When prompting is refused, every program git runs
/// is pointed at an askpass that answers no (gea itself), and ssh is told to use it even on a
/// terminal (`SSH_ASKPASS_REQUIRE=force`), so it fails at once. The stand-in ssh does what
/// OpenSSH 8.4 and later do with those variables.
#[cfg(unix)]
#[test]
fn no_input_has_ssh_ask_an_askpass_that_answers_no() {
    use std::os::unix::fs::PermissionsExt;
    let host = asks_for_a_password();
    let dir = tmp();
    let log = dir.path().join("asked");
    let ssh = dir.path().join("ssh");
    std::fs::write(
        &ssh,
        format!(
            "#!/bin/sh\nif [ \"$SSH_ASKPASS_REQUIRE\" = force ] && [ -n \"$SSH_ASKPASS\" ]; then\n  \
             out=$(\"$SSH_ASKPASS\" \"Enter passphrase for key 'k': \"); echo \"rc=$? out=[$out]\" >> '{log}'\n\
             else echo 'no askpass' >> '{log}'; fi\nexit 255\n",
            log = log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    for (flag, want) in [(&["--no-input"][..], "rc=1 out=[]"), (&[], "no askpass")] {
        let _ = std::fs::remove_file(&log);
        let work = tempfile::tempdir().unwrap();
        let started = std::time::Instant::now();
        let _ = cmd(dir.path())
            .env("GEA_HOST", &host)
            .env("GEA_TOKEN", "t")
            .env("HOME", dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_SSH_COMMAND", &ssh)
            .env_remove("SSH_ASKPASS")
            .env_remove("SSH_ASKPASS_REQUIRE")
            .env_remove("GEA_PROMPT_DISABLED")
            .args(flag)
            .arg("--cwd")
            .arg(work.path())
            .args(["repo", "clone", "o/r", "--ssh"])
            .timeout(std::time::Duration::from_secs(60))
            .output()
            .expect("runs");
        assert!(started.elapsed() < std::time::Duration::from_secs(60));
        let said = std::fs::read_to_string(&log).unwrap_or_default();
        assert_eq!(said.trim(), want, "{flag:?}");
    }
}

/// Bug this prevents: setup-git refusing a host because its keyring could not be reached at that
/// moment. The helper runs later, in a session that may have it, so an unreachable store is no
/// reason to refuse; only what no store can change is.
#[test]
fn setup_git_does_not_refuse_for_a_keyring_out_of_reach() {
    let dir = tmp();
    saved_active_host(
        dir.path(),
        "http://127.0.0.1:9",
        "active_login = \"me\"\n\n[[hosts.logins]]\nuser = \"me\"\n",
    );
    cmd(dir.path())
        .env("GEA_CREDENTIAL_STORE", "keyring")
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent/bus")
        .env("HOME", dir.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["auth", "setup-git", "--host", "http://127.0.0.1:9"])
        .assert()
        .success();
}

/// Bug this prevents: `setup-git --all` with every host skipped blaming one reason when hosts
/// were skipped for two: an SSH-key login, and no token the helper would give git.
#[test]
fn setup_git_all_names_every_reason_it_skipped_a_host() {
    let dir = tmp();
    let hosts = "[[hosts]]\nname = \"127.0.0.1:9\"\nurl = \"http://127.0.0.1:9\"\nactive_login = \"signer\"\n\n\
                 [[hosts.logins]]\nuser = \"signer\"\nkind = \"ssh-signature\"\n\
                 token = '{\"v\":1,\"kind\":\"ssh-signature\",\"key\":\"agent\",\"key_id\":\"SHA256:abc\"}'\n\n\
                 [[hosts]]\nname = \"127.0.0.1:10\"\nurl = \"http://127.0.0.1:10\"\nactive_login = \"me\"\n\n\
                 [[hosts.logins]]\nuser = \"me\"\n";
    let path = dir.path().join("hosts.toml");
    std::fs::write(&path, hosts).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let out = cmd(dir.path())
        .env("GEA_CREDENTIAL_STORE", "file")
        .env("HOME", dir.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["auth", "setup-git", "--all"])
        .output()
        .expect("runs");
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    let error = stderr.lines().find(|l| l.starts_with("error:")).unwrap_or_default();
    assert!(error.contains("SSH key") && error.contains("no token"), "{stderr}");
}

/// Bug this prevents: setup-git saying `hosts.toml`'s load warnings twice, once for itself and
/// once for the helper's lookup it asks, which loaded the files again.
#[test]
fn setup_git_says_a_load_warning_once() {
    let dir = tmp();
    let path = dir.path().join("hosts.toml");
    std::fs::write(
        &path,
        "[[hosts]]\nname = \"127.0.0.1:9\"\nurl = \"http://127.0.0.1:9\"\ninsecure = \"yes\"\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let out = cmd(dir.path())
        .env("GEA_TOKEN", "t")
        .env("HOME", dir.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["auth", "setup-git", "--host", "127.0.0.1:9"])
        .output()
        .expect("runs");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stderr.matches("the insecure setting for").count(), 1, "{stderr}");
}

/// Bug this prevents: `gea auth logout --host H` resolving its host apart from every other
/// command, so a token held back from an unsaved host went unsaid.
#[test]
fn auth_logout_resolves_its_host_as_every_command_does() {
    let dir = tmp();
    let out = cmd(dir.path())
        .env("GITEA_ACTIONS", "true")
        .env("GITEA_SERVER_URL", "https://ci.example")
        .env("GITEA_TOKEN", "t")
        .args(["auth", "logout", "--host", "unsaved.example"])
        .output()
        .expect("runs");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("$GITEA_TOKEN is for https://ci.example"), "{stderr}");
}

/// The askpass a git that may not prompt is given is `false`: a program that answers no, found
/// on PATH as git and ssh look one up, or, where there is none, one that cannot be run, which
/// both read as no answer too. Never gea itself, which a hook or the credential helper, run with
/// the same environment, could be mistaken for.
#[cfg(unix)]
#[test]
fn the_refusing_askpass_is_false() {
    use std::os::unix::fs::PermissionsExt;
    let host = asks_for_a_password();
    let dir = tmp();
    let log = dir.path().join("env");
    let ssh = dir.path().join("ssh");
    std::fs::write(
        &ssh,
        format!(
            "#!/bin/sh\necho \"$GIT_ASKPASS|$SSH_ASKPASS|$SSH_ASKPASS_REQUIRE\" > '{}'\nexit 255\n",
            log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let work = tempfile::tempdir().unwrap();
    let _ = cmd(dir.path())
        .env("GEA_HOST", &host)
        .env("GEA_TOKEN", "t")
        .env("HOME", dir.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_SSH_COMMAND", &ssh)
        .arg("--no-input")
        .arg("--cwd")
        .arg(work.path())
        .args(["repo", "clone", "o/r", "--ssh"])
        .timeout(std::time::Duration::from_secs(60))
        .output()
        .expect("runs");
    assert_eq!(std::fs::read_to_string(&log).unwrap_or_default().trim(), "false|false|force");
}

/// Bug this prevents: setup-git judging the helper with `--login`, which the helper git runs is
/// never given, so the two answered differently. setup-git configures the helper for the host's
/// active login, and refuses `--login`.
#[test]
fn setup_git_refuses_login() {
    let dir = tmp();
    cmd(dir.path())
        .env("GEA_HOST", "http://127.0.0.1:9")
        .env("GEA_TOKEN", "t")
        .env("HOME", dir.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["--login", "bob", "auth", "setup-git"])
        .assert()
        .code(2)
        .stderr(contains("--login").and(contains("auth switch")));
    assert!(!dir.path().join(".gitconfig").exists());
}

/// Bug this prevents: setup-git refusing a host without the real reason: several logins with
/// none active read as "no token".
#[test]
fn setup_git_says_why_the_helper_would_not_answer() {
    let dir = tmp();
    saved_active_host(
        dir.path(),
        "http://127.0.0.1:9",
        "\n[[hosts.logins]]\nuser = \"a\"\ntoken = \"ta\"\n\n[[hosts.logins]]\nuser = \"b\"\ntoken = \"tb\"\n",
    );
    cmd(dir.path())
        .env_remove("GEA_CREDENTIAL_STORE")
        .env("HOME", dir.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["auth", "setup-git", "--host", "http://127.0.0.1:9"])
        .assert()
        .code(2)
        .stderr(contains("none is active").and(contains("auth switch")));
}

/// Bug this prevents: a held-back token's warning naming `$GEA_HOST` for an instance named by
/// the official Gitea CLI's spelling, `GITEA_CLI_HOST`, which is the variable the user set.
#[test]
fn a_held_back_token_names_the_variable_that_was_set() {
    let dir = tmp();
    saved_active_host(dir.path(), "http://127.0.0.1:9", "");
    let out = cmd(dir.path())
        .env_remove("GEA_CREDENTIAL_STORE")
        .env("GITEA_CLI_HOST", "https://ci.example")
        .env("GITEA_TOKEN", "t")
        .args(["api", "user", "--no-retry", "--host", "http://127.0.0.1:9"])
        .output()
        .expect("runs");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("($GITEA_CLI_HOST names it)"), "{stderr}");
}

/// The helper's fallback for a saved login whose own stores hold nothing: the environment's token,
/// only when the environment names this very instance, as documented.
#[test]
fn the_helper_falls_back_to_a_bound_environment_token_for_an_empty_login() {
    let dir = tmp();
    saved_active_host(
        dir.path(),
        "http://127.0.0.1:9",
        "active_login = \"me\"\n\n[[hosts.logins]]\nuser = \"me\"\n",
    );
    let get = |env: &[(&str, &str)]| {
        let mut c = cmd(dir.path());
        c.env_remove("GEA_CREDENTIAL_STORE");
        for (k, v) in env {
            c.env(k, v);
        }
        let out = c
            .args(["auth", "git-credential", "get"])
            .write_stdin("protocol=http\nhost=127.0.0.1:9\n\n")
            .output()
            .expect("runs");
        String::from_utf8(out.stdout).unwrap()
    };
    assert!(
        get(&[("GEA_HOST", "http://127.0.0.1:9"), ("GEA_TOKEN", "bound")])
            .contains("password=bound")
    );
    assert_eq!(get(&[("GEA_TOKEN", "bare")]), "");
}

/// Bug this prevents: the user's own `GEA_TOKEN` held back from a host typed in `-R
/// host/owner/name`, though it follows the same host typed with `--host`: both name the instance
/// on the command line.
#[test]
fn the_users_token_follows_a_host_typed_in_repo() {
    const TOKEN: &str = "the-users-own-token";
    let (other, seen) = recording_host();
    let dir = tmp();
    saved_active_host(dir.path(), &other, "");
    let name = other.trim_start_matches("http://");
    let _ = cmd(dir.path())
        .env_remove("GEA_CREDENTIAL_STORE")
        .env("GITEA_ACTIONS", "true")
        .env("GITEA_SERVER_URL", "https://ci.example")
        .env("GEA_TOKEN", TOKEN)
        .args(["api", "repos/{owner}/{repo}", "--no-retry", "-R", &format!("{name}/o/r")])
        .output()
        .expect("runs");
    assert!(seen.lock().unwrap().iter().any(|h| h.contains(TOKEN)), "{:?}", seen.lock().unwrap());
}

/// Bug this prevents: every setup-git refusal suggesting `GEA_HOST`, which helps only when an
/// environment token was held back. Each reason gets its own remedy.
#[test]
fn setup_git_gives_the_remedy_for_its_reason() {
    let dir = tmp();
    saved_active_host(
        dir.path(),
        "http://127.0.0.1:9",
        "active_login = \"me\"\n\n[[hosts.logins]]\nuser = \"me\"\n",
    );
    let out = cmd(dir.path())
        .env_remove("GEA_CREDENTIAL_STORE")
        .env("HOME", dir.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["auth", "setup-git", "--host", "http://127.0.0.1:9"])
        .output()
        .expect("runs");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("auth login") && !stderr.contains("GEA_HOST"), "{stderr}");
}

/// Bug this prevents: `gea auth token` and `gea auth status` saying "not logged in" to an
/// instance known only from the environment (a job's `GITEA_SERVER_URL` and `GITEA_TOKEN`),
/// which every other command uses with that token; and `auth export --web` failing on one
/// without saying why.
#[test]
fn an_instance_known_only_from_the_environment_answers_auth_token_and_status() {
    let dir = tmp();
    let job = |c: &mut Command| {
        c.env("GITEA_ACTIONS", "true")
            .env("GITEA_SERVER_URL", "http://127.0.0.1:9")
            .env("GITEA_TOKEN", "the-jobs-token");
    };
    let mut token = cmd(dir.path());
    job(&mut token);
    token.args(["auth", "token"]).assert().success().stdout(contains("the-jobs-token"));
    let mut status = cmd(dir.path());
    job(&mut status);
    let out =
        status.args(["auth", "status", "--json", "host,token_source"]).output().expect("runs");
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        said.contains("127.0.0.1:9") && said.contains("GITEA_TOKEN"),
        "{said}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut export = cmd(dir.path());
    job(&mut export);
    export
        .args(["auth", "export", "--web"])
        .assert()
        .failure()
        .stderr(contains("known only from the environment"));
}

/// Bug this prevents: an environment token for `https://h` adopting a `--host http://h` it is not
/// for, because the scheme was checked only against saved entries, and the candidate was not yet
/// one.
#[test]
fn an_unsaved_host_on_another_scheme_is_not_adopted() {
    let (plain, seen) = recording_host();
    let https = plain.replacen("http://", "https://", 1);
    let dir = tmp();
    let out = cmd(dir.path())
        .env("GITEA_HOST", &https)
        .env("GITEA_TOKEN", "an-https-token")
        .args(["api", "user", "--no-retry", "--host", &plain])
        .output()
        .expect("runs");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("is not configured"), "{stderr}");
    assert!(seen.lock().unwrap().iter().all(|h| !h.contains("an-https-token")));
}

/// Bug this prevents: a held-back token's warning said twice, once for each time resolution
/// considered adopting the host.
#[test]
fn a_held_back_token_is_said_once() {
    let dir = tmp();
    let out = cmd(dir.path())
        .env("GITEA_ACTIONS", "true")
        .env("GITEA_SERVER_URL", "https://ci.example")
        .env("GITEA_TOKEN", "t")
        .args(["api", "user", "--host", "unsaved.example"])
        .output()
        .expect("runs");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stderr.matches("$GITEA_TOKEN is for").count(), 1, "{stderr}");
}

/// Bug this prevents: `GEA_WEB_SESSION` held back from a host typed with `--host`, though the
/// user's own `GEA_TOKEN` follows it there: the web session was read without the typed host, so
/// a last-resort `GITEA_SERVER_URL` vetoed it.
#[test]
fn the_users_web_session_follows_an_explicit_host() {
    let (other, seen) = recording_host();
    let dir = tmp();
    saved_active_host(
        dir.path(),
        &other,
        "active_login = \"me\"\n\n[[hosts.logins]]\nuser = \"me\"\n",
    );
    let session = r#"{"v":1,"kind":"web-session","user":"me","remember":"Rem3mberXyz","remember_expires_at":"2099-01-01T00:00:00Z","session":"S3ssionXyz"}"#;
    let _ = cmd(dir.path())
        .env_remove("GEA_CREDENTIAL_STORE")
        .env("GITEA_ACTIONS", "true")
        .env("GITEA_SERVER_URL", "https://ci.example")
        .env("GEA_WEB_SESSION", session)
        .args(["--host", other.as_str(), "web", "GET", "user/settings", "--no-retry"])
        .timeout(std::time::Duration::from_secs(60))
        .output()
        .expect("runs");
    let heads = seen.lock().unwrap();
    assert!(
        heads.iter().any(|h| h.contains("S3ssionXyz") || h.contains("Rem3mberXyz")),
        "the session did not reach the typed host: {heads:?}"
    );
}

/// Bug this prevents: the credential helper giving git an environment token for a host the
/// environment never named, or for a login it was never asked for. git runs the helper for any
/// host it is configured for, so it answers with the environment's token only for the instance
/// the environment names, only when that instance has no saved login, and never in place of a
/// `--login` it cannot find.
#[test]
fn the_credential_helper_never_answers_with_a_token_meant_for_someone_else() {
    const ENV_TOKEN: &str = "an-environment-token";
    let get = |dir: &std::path::Path, env: &[(&str, &str)], extra: &[&str], host: &str| {
        let mut c = cmd(dir);
        c.env_remove("GEA_CREDENTIAL_STORE");
        for (k, v) in env {
            c.env(k, v);
        }
        let out = c
            .args(extra)
            .args(["auth", "git-credential", "get"])
            .write_stdin(format!("protocol=http\nhost={host}\n\n"))
            .output()
            .expect("runs");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };

    // B is saved with no login. A bare token names no instance, and A's token is A's: B gets
    // neither.
    let dir = tmp();
    saved_active_host(dir.path(), "http://127.0.0.1:10", "");
    for env in [
        &[("GEA_TOKEN", ENV_TOKEN)][..],
        &[
            ("GITEA_ACTIONS", "true"),
            ("GITEA_SERVER_URL", "http://127.0.0.1:9"),
            ("GITEA_TOKEN", ENV_TOKEN),
        ],
    ] {
        assert_eq!(get(dir.path(), env, &[], "127.0.0.1:10"), "", "{env:?}");
    }
    // Named by the environment, B with no login gets the environment's token.
    let named = [("GITEA_HOST", "http://127.0.0.1:10"), ("GITEA_TOKEN", ENV_TOKEN)];
    assert!(get(dir.path(), &named, &[], "127.0.0.1:10").contains(ENV_TOKEN));

    // B with a saved login: `--login bob`, who is not saved, is not answered with the
    // environment's token, even though the environment names B.
    let dir = tmp();
    saved_active_host(
        dir.path(),
        "http://127.0.0.1:10",
        "active_login = \"me\"\n\n[[hosts.logins]]\nuser = \"me\"\ntoken = \"me-token\"\n",
    );
    assert_eq!(get(dir.path(), &named, &["--login", "bob"], "127.0.0.1:10"), "");
    assert!(get(dir.path(), &named, &[], "127.0.0.1:10").contains("password=me-token"));
}

/// Bug this prevents: a `--host` the environment's token is not for adopted as though it were,
/// so a job naming its own instance and asking another sent an unauthenticated request there,
/// instead of saying that host is not configured.
#[test]
fn an_unsaved_host_the_token_is_not_for_is_not_configured() {
    let dir = tmp();
    cmd(dir.path())
        .env("GITEA_ACTIONS", "true")
        .env("GITEA_SERVER_URL", "https://ci.example")
        .env("GITEA_TOKEN", "t")
        .args(["api", "user", "--host", NOWHERE])
        .assert()
        .failure()
        .stderr(contains("is not configured"));
}

/// A loopback instance that answers every request with `{}` and keeps each request's head, so a
/// test can see which credential reached it.
fn recording_host() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    recording_host_answering("{}")
}

/// [`recording_host`], answering every request with `body`.
fn recording_host_answering(
    body: &'static str,
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let base = format!("http://{}", listener.local_addr().expect("an address"));
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let heads = std::sync::Arc::clone(&seen);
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
            heads.lock().unwrap().push(head);
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (base, seen)
}

/// `hosts.toml` (mode 0600) and `config.toml` in `dir`, saving `host` as the active instance with
/// `logins` and reading credentials from the file store, so no keyring is consulted.
fn saved_active_host(dir: &std::path::Path, host: &str, logins: &str) {
    let name = host.trim_start_matches("http://");
    let path = dir.join("hosts.toml");
    std::fs::write(
        &path,
        format!("active = \"{name}\"\n\n[[hosts]]\nname = \"{name}\"\nurl = \"{host}\"\n{logins}"),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    std::fs::write(dir.join("config.toml"), "credential_store = \"file\"\n").unwrap();
}

/// Bug this prevents: an Actions job on a runner whose `hosts.toml` has another active instance
/// sending the job's token to that instance. A token from the environment is for the instance the
/// environment names (`GITEA_SERVER_URL` in Actions), and never reaches another one, whatever
/// selected it; that instance gets its own saved credential or none.
#[test]
fn an_environment_token_never_reaches_an_instance_it_was_not_issued_for() {
    const JOB_TOKEN: &str = "the-jobs-own-token";
    for logins in ["", "active_login = \"me\"\n\n[[hosts.logins]]\nuser = \"me\"\n"] {
        let (other, seen) = recording_host();
        let dir = tmp();
        saved_active_host(dir.path(), &other, logins);
        for extra in [&[][..], &["--host", other.as_str()]] {
            let _ = cmd(dir.path())
                .env_remove("GEA_CREDENTIAL_STORE")
                .env("GITEA_ACTIONS", "true")
                .env("GITEA_SERVER_URL", NOWHERE)
                .env("GITEA_TOKEN", JOB_TOKEN)
                .args(["api", "user", "--no-retry"])
                .args(extra)
                .timeout(std::time::Duration::from_secs(60))
                .output()
                .expect("runs");
        }
        let heads = seen.lock().unwrap();
        assert!(!heads.is_empty(), "{logins:?}: the saved instance was asked");
        assert!(
            heads.iter().all(|h| !h.contains(JOB_TOKEN)),
            "{logins:?}: the job's token reached another instance: {heads:?}"
        );
    }

    // The instance the environment names does get it, saved or not.
    let (server, seen) = recording_host();
    let dir = tmp();
    let out = cmd(dir.path())
        .env("GITEA_ACTIONS", "true")
        .env("GITEA_SERVER_URL", &server)
        .env("GITEA_TOKEN", JOB_TOKEN)
        .args(["api", "user", "--no-retry"])
        .timeout(std::time::Duration::from_secs(60))
        .output()
        .expect("runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(seen.lock().unwrap().iter().any(|h| h.contains(JOB_TOKEN)), "the job's own instance");
}

/// Bug this prevents: the environment's token reaching another instance by a path that picks a
/// credential differently: a store forced with `GEA_CREDENTIAL_STORE`, or `auth status`, which
/// checks every saved instance. Each one asks the same "is this token for this host" rule.
#[test]
fn no_credential_path_sends_the_environments_token_elsewhere() {
    const ENV_TOKEN: &str = "the-environments-own-token";
    for logins in ["", "active_login = \"me\"\n\n[[hosts.logins]]\nuser = \"me\"\n"] {
        let (other, seen) = recording_host();
        let dir = tmp();
        saved_active_host(dir.path(), &other, logins);
        for store in ["env", "file", "keyring"] {
            for argv in [&["api", "user", "--no-retry"][..], &["auth", "status"]] {
                for named in [
                    &[
                        ("GITEA_ACTIONS", "true"),
                        ("GITEA_SERVER_URL", NOWHERE),
                        ("GITEA_TOKEN", ENV_TOKEN),
                    ][..],
                    &[("GEA_HOST", NOWHERE), ("GEA_TOKEN", ENV_TOKEN)],
                ] {
                    let mut c = cmd(dir.path());
                    // No real keyring is reached: the session bus is one that does not exist.
                    c.env("GEA_CREDENTIAL_STORE", store)
                        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent/bus");
                    for (k, v) in named {
                        c.env(k, v);
                    }
                    let _ = c
                        .args(argv)
                        .args(["--host", other.as_str()])
                        .timeout(std::time::Duration::from_secs(60))
                        .output()
                        .expect("runs");
                }
            }
        }
        let heads = seen.lock().unwrap();
        assert!(!heads.is_empty(), "{logins:?}: the other instance was asked");
        assert!(
            heads.iter().all(|h| !h.contains(ENV_TOKEN)),
            "{logins:?}: the environment's token reached another instance: {heads:?}"
        );
    }
}

/// Bug this prevents: an environment token dropped in silence, and an explicit `--host` with the
/// user's own `GEA_TOKEN` vetoed by a last-resort instance variable. A token is held back from a
/// host it is not for with a warning naming the variable and the instance it is for. `--host`
/// with `GEA_TOKEN` is the user's own pairing and is honoured unless `GEA_HOST`/`GITEA_HOST`
/// names another instance; `GITEA_TOKEN`, which a CI platform may set, never follows a `--host`
/// to an instance the environment did not name.
#[test]
fn an_environment_token_is_held_back_aloud_and_an_explicit_host_is_honoured() {
    const TOKEN: &str = "an-environment-token-xyz";
    let run = |dir: &std::path::Path, env: &[(&str, &str)], host: Option<&str>| {
        let mut c = cmd(dir);
        c.env_remove("GEA_CREDENTIAL_STORE");
        for (k, v) in env {
            c.env(k, v);
        }
        if let Some(h) = host {
            c.args(["--host", h]);
        }
        c.args(["api", "user", "--no-retry"])
            .timeout(std::time::Duration::from_secs(60))
            .output()
            .expect("runs")
    };
    let actions = |var: &'static str| {
        vec![("GITEA_ACTIONS", "true"), ("GITEA_SERVER_URL", "https://ci.example"), (var, TOKEN)]
    };

    // A saved host, chosen by hosts.toml or by --host.
    for (env, typed, sent) in [
        (actions("GITEA_TOKEN"), false, false),
        (actions("GITEA_TOKEN"), true, false),
        (actions("GEA_TOKEN"), false, false),
        (actions("GEA_TOKEN"), true, true),
        (vec![("GEA_HOST", "https://ci.example"), ("GEA_TOKEN", TOKEN)], true, false),
    ] {
        let (other, seen) = recording_host();
        let dir = tmp();
        saved_active_host(dir.path(), &other, "");
        let out = run(dir.path(), &env, typed.then_some(other.as_str()));
        let stderr = String::from_utf8_lossy(&out.stderr);
        let got = seen.lock().unwrap().iter().any(|h| h.contains(TOKEN));
        assert_eq!(got, sent, "{env:?} typed={typed}: {stderr}");
        if !sent {
            let var = env.iter().find(|(k, _)| k.ends_with("_TOKEN")).unwrap().0;
            assert!(
                stderr.contains(&format!("${var}")) && stderr.contains("ci.example"),
                "{env:?} typed={typed}: no warning naming the variable and its instance: {stderr}"
            );
        }
    }

    // An unsaved --host: adopted for the user's own GEA_TOKEN, refused aloud for GITEA_TOKEN.
    let (unsaved, seen) = recording_host();
    let dir = tmp();
    let out = run(dir.path(), &actions("GEA_TOKEN"), Some(&unsaved));
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(seen.lock().unwrap().iter().any(|h| h.contains(TOKEN)));
    let out = run(dir.path(), &actions("GITEA_TOKEN"), Some(&unsaved));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("is not configured"), "{stderr}");
    assert!(stderr.contains("$GITEA_TOKEN") && stderr.contains("ci.example"), "{stderr}");
}

/// Bug this prevents: `gea auth export --web --host H` holding back the user's own
/// `GEA_WEB_SESSION` from the host they typed, and saying nothing when resolving the host held a
/// token back. It reads the session as every command does, and says what resolution found.
#[test]
fn auth_export_follows_the_typed_host_and_says_what_resolution_held_back() {
    let (other, _) = recording_host();
    let dir = tmp();
    saved_active_host(
        dir.path(),
        &other,
        "active_login = \"me\"\n\n[[hosts.logins]]\nuser = \"me\"\n",
    );
    let session = r#"{"v":1,"kind":"web-session","user":"me","remember":"Rem3mberXyz","remember_expires_at":"2099-01-01T00:00:00Z"}"#;
    let out = cmd(dir.path())
        .env_remove("GEA_CREDENTIAL_STORE")
        .env("GITEA_ACTIONS", "true")
        .env("GITEA_SERVER_URL", "https://ci.example")
        .env("GEA_WEB_SESSION", session)
        .args(["auth", "export", "--web", "--host", other.as_str()])
        .output()
        .expect("runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("Rem3mberXyz"));

    let out = cmd(dir.path())
        .env("GITEA_ACTIONS", "true")
        .env("GITEA_SERVER_URL", "https://ci.example")
        .env("GITEA_TOKEN", "t")
        .args(["auth", "export", "--web", "--host", "unsaved.example"])
        .output()
        .expect("runs");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("is not configured"), "{stderr}");
    assert!(stderr.contains("$GITEA_TOKEN is for https://ci.example"), "{stderr}");
}

/// Bug this prevents: `gea auth setup-git` configuring the credential helper for an instance the
/// helper will then not answer for: a `--host` the environment's token was adopted for, though
/// the token names no instance (or names another), so git got nothing. setup-git asks the
/// helper's own rule, and refuses, saying why and how to pair the two.
#[test]
fn setup_git_refuses_an_instance_the_helper_would_not_answer_for() {
    for env in [
        &[("GEA_TOKEN", "t")][..],
        &[
            ("GITEA_ACTIONS", "true"),
            ("GITEA_SERVER_URL", "https://ci.example"),
            ("GEA_TOKEN", "t"),
        ],
    ] {
        let dir = tmp();
        let mut c = cmd(dir.path());
        for (k, v) in env {
            c.env(k, v);
        }
        c.env("HOME", dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["auth", "setup-git", "--host", "http://127.0.0.1:9"])
            .assert()
            .code(2)
            .stderr(contains("GEA_HOST"));
        assert!(!dir.path().join(".gitconfig").exists(), "{env:?}: nothing was written");
    }
    // Named by the environment, it is configured.
    let dir = tmp();
    cmd(dir.path())
        .env("GEA_HOST", "http://127.0.0.1:9")
        .env("GEA_TOKEN", "t")
        .env("HOME", dir.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["auth", "setup-git"])
        .assert()
        .success();

    // A saved instance, by the helper's own lookup: no login and a token for another instance,
    // a login with no token stored and a token that names no instance, both refused; a login
    // with a token stored, configured.
    let me = "active_login = \"me\"\n\n[[hosts.logins]]\nuser = \"me\"\n";
    let me_with_token = format!("{me}token = \"me-token\"\n");
    for (logins, env, ok) in [
        ("", &[("GITEA_HOST", "https://ci.example"), ("GITEA_TOKEN", "t")][..], false),
        (me, &[("GEA_TOKEN", "t")], false),
        (&me_with_token, &[], true),
    ] {
        let dir = tmp();
        saved_active_host(dir.path(), "http://127.0.0.1:9", logins);
        let mut c = cmd(dir.path());
        for (k, v) in env {
            c.env(k, v);
        }
        let out = c
            .env_remove("GEA_CREDENTIAL_STORE")
            .env("HOME", dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["auth", "setup-git", "--host", "http://127.0.0.1:9"])
            .output()
            .expect("runs");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.success(), ok, "{logins:?} {env:?}: {stderr}");
        if !ok {
            assert!(stderr.contains("GEA_HOST"), "{stderr}");
        }
    }
}

/// Bug this prevents: `gea auth status --host H` neither adopting an unsaved host the
/// environment's token is for nor saying why one was held back, unlike every other command.
#[test]
fn auth_status_resolves_its_host_as_every_command_does() {
    let dir = tmp();
    let out = cmd(dir.path())
        .env("GITEA_ACTIONS", "true")
        .env("GITEA_SERVER_URL", "https://ci.example")
        .env("GITEA_TOKEN", "t")
        .args(["auth", "status", "--host", "unsaved.example"])
        .output()
        .expect("runs");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("$GITEA_TOKEN is for https://ci.example"), "{stderr}");
}

/// Bug this prevents: a remedy that cannot run. The host someone typed is shown masked in the
/// fact line, but the command to paste names it without its credentials, as a later run reads it.
#[test]
fn a_remedy_for_a_typed_host_names_it_without_credentials() {
    let dir = tmp();
    let out = cmd(dir.path())
        .args(["api", "user", "--host", "https://u:Qz8pw@h.example/?new_password=Qz8np"])
        .output()
        .expect("runs");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!said.contains("Qz8"), "{said}");
    assert!(said.contains("gea auth login --host h.example"), "a runnable remedy: {said}");
    let out = cmd(dir.path())
        .env("GEA_HOST", "http://u:Qz8pw@plain.example:3000/?new_password=Qz8np")
        .args(["doctor"])
        .output()
        .expect("runs");
    let said =
        format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(!said.contains("Qz8"), "{said}");
    assert!(
        said.contains("auth login --host http://plain.example:3000"),
        "a runnable remedy: {said}"
    );
}

/// Bug this prevents: a host or URL someone typed echoed in a hint or a warning with a secret in
/// its query in clear, because the echo used the pasteable printer, which leaves out only exact
/// credential names. Everything that quotes a typed host back masks it the broad way.
#[test]
fn a_typed_host_is_echoed_masked() {
    let secret = "Qz8hostSecret";
    let typed = format!("https://h.example/?new_password={secret}");
    let dir = tmp();
    let runs: Vec<Vec<(&str, String)>> = vec![
        vec![],
        vec![
            ("GITEA_ACTIONS", "true".into()),
            ("GITEA_SERVER_URL", typed.clone()),
            ("GITEA_TOKEN", "t".into()),
        ],
    ];
    for env in &runs {
        let mut c = cmd(dir.path());
        for (k, v) in env {
            c.env(k, v);
        }
        let out = c.args(["api", "user", "--host", &typed]).output().expect("runs");
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!said.contains(secret), "{env:?}: {said}");
    }
    let out = cmd(dir.path()).env("GEA_HOST", &typed).args(["doctor"]).output().expect("runs");
    let said =
        format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(!said.contains(secret), "doctor: {said}");
}

/// Bug this prevents: an endpoint written as a URL with backslashes (`https:\\u:pw@h\x`) passing
/// the "is a URL" check, which looked for `//`, and its credentials printed. The path is read with
/// `\` as `/` before that check, as a URL parser reads it.
#[test]
fn an_endpoint_written_as_a_url_with_backslashes_is_refused_masked() {
    let dir = tmp();
    let out = cmd(dir.path())
        .env("GEA_HOST", NOWHERE)
        .env("GEA_TOKEN", "t")
        .args(["api", r"https:\\u:Qz8pw@h.example\api\v1\user", "--dry-run"])
        .output()
        .expect("runs");
    let said =
        format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert_eq!(out.status.code(), Some(2), "{said}");
    assert!(said.contains("is a URL") && !said.contains("Qz8pw"), "{said}");
}

/// Bug this prevents: the credential helper handing a saved `https` instance's token to git asking
/// over plain `http`, or over `https` on another port. The scheme and the effective port (443
/// for https, 80 for http) must both be the saved instance's, or the move to https be the one
/// the transport follows.
#[test]
fn the_credential_helper_matches_the_scheme_and_the_port() {
    let dir = tmp();
    let hosts = "[[hosts]]\nname = \"h.example\"\nurl = \"https://h.example\"\n\
                 active_login = \"me\"\n\n[[hosts.logins]]\nuser = \"me\"\ntoken = \"me-token\"\n\n\
                 [[hosts]]\nname = \"plain.example:3000\"\nurl = \"http://plain.example:3000\"\n\
                 active_login = \"pl\"\n\n[[hosts.logins]]\nuser = \"pl\"\ntoken = \"pl-token\"\n\n\
                 [[hosts]]\nname = \"plainroot.example\"\nurl = \"http://plainroot.example\"\n\
                 active_login = \"pr\"\n\n[[hosts.logins]]\nuser = \"pr\"\ntoken = \"pr-token\"\n\n\
                 [[hosts]]\nname = \"odd.example:443\"\nurl = \"http://odd.example:443\"\n\
                 active_login = \"od\"\n\n[[hosts.logins]]\nuser = \"od\"\ntoken = \"od-token\"\n";
    let path = dir.path().join("hosts.toml");
    std::fs::write(&path, hosts).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let get = |request: &str| {
        let out = cmd(dir.path())
            .env("GEA_CREDENTIAL_STORE", "file")
            .args(["auth", "git-credential", "get"])
            .write_stdin(format!("{request}\n\n"))
            .output()
            .expect("runs");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };
    // An instance saved as http may be reached over https, on its own port (443 when it saved
    // none): a token goes over the safer scheme, never the other way.
    for request in [
        "protocol=https\nhost=h.example",
        "protocol=https\nhost=h.example:443",
        "protocol=http\nhost=plain.example:3000",
        "protocol=https\nhost=plain.example:3000",
        "protocol=https\nhost=plainroot.example",
    ] {
        assert!(get(request).contains("password="), "{request}: answered");
    }
    for request in [
        "protocol=http\nhost=h.example",
        "protocol=http\nhost=h.example:443",
        "protocol=https\nhost=h.example:80",
        "protocol=https\nhost=h.example:8443",
        "protocol=https\nhost=plain.example",
        "protocol=http\nhost=plain.example",
        "protocol=https\nhost=plainroot.example:80",
        // Plain http written out on 443 is no move to https, as the transport judges a
        // redirect from it: a port written out against a default is another origin.
        "protocol=https\nhost=odd.example",
        "protocol=https\nhost=odd.example:443",
        "host=h.example",
    ] {
        assert_eq!(get(request), "", "{request}: answered");
    }
}

/// Bug this prevents: `gea api` showing one path and sending another. A URL parser reads `\` as
/// `/`, drops a tab or a line break, and resolves `.` and `..`, so `admin\actions\…` was reported
/// (and judged) as one path and sent as another, and `repos/o/r/../../../x` left `/api/v1`. The
/// endpoint is read as the parser will read it before anything sees it, and a dot segment or a
/// control character is refused.
#[test]
fn an_api_endpoint_is_reported_as_it_is_sent() {
    let dir = tmp();
    cmd(dir.path())
        .env("GEA_HOST", NOWHERE)
        .env("GEA_TOKEN", "t")
        .args(["api", "-X", "POST", r"repos\o\r\labels", "--dry-run"])
        .assert()
        .success()
        .stdout(contains("would send POST https://127.0.0.1:9/api/v1/repos/o/r/labels"));
    let (host, seen) = counting_host();
    for endpoint in [
        "repos/o/r/../../../../x",
        r"a\..\..\..\x",
        "repos/o/r/%2e%2e/x",
        "repos/o/r/la\tbels",
        "repos/o/r/la\nbels",
    ] {
        cmd(dir.path())
            .env("GEA_HOST", &host)
            .env("GEA_TOKEN", "t")
            .args(["api", endpoint, "--no-retry"])
            .assert()
            .code(2);
    }
    assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 0, "nothing was sent");
}

/// Bug this prevents: `gea auth setup-git` in a Gitea Actions job, with nothing but the job's
/// environment, saying git would now authenticate, and then the helper answering git with nothing,
/// so the push asked for a password. The helper answers from the environment as every other
/// command does: for the instance the environment names, and no other.
#[test]
fn the_credential_helper_answers_from_the_jobs_environment() {
    const JOB_TOKEN: &str = "the-jobs-own-token";
    let dir = tmp();
    let job = |c: &mut Command| {
        c.env("HOME", dir.path())
            .env("XDG_CONFIG_HOME", dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_CONFIG_GLOBAL")
            .env("GITEA_ACTIONS", "true")
            .env("GITEA_SERVER_URL", "http://127.0.0.1:9")
            .env("GITEA_TOKEN", JOB_TOKEN);
    };
    let mut setup = cmd(dir.path());
    job(&mut setup);
    setup
        .args(["auth", "setup-git"])
        .assert()
        .success()
        .stderr(contains("git gets the token in $GITEA_TOKEN, and only while it is set"));

    // git itself, through the helper setup-git configured.
    let fill = |host: &str| {
        let mut git = gea_testenv::git();
        git.env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", dir.path())
            .env("GEA_CONFIG_DIR", dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GITEA_ACTIONS", "true")
            .env("GITEA_SERVER_URL", "http://127.0.0.1:9")
            .env("GITEA_TOKEN", JOB_TOKEN)
            .args(["credential", "fill"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = git.spawn().expect("git runs");
        {
            use std::io::Write;
            let mut stdin = child.stdin.take().unwrap();
            write!(stdin, "protocol=http\nhost={host}\npath=o/r.git\n\n").unwrap();
        }
        child.wait_with_output().expect("git finishes")
    };
    let out = fill("127.0.0.1:9");
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{said}{}", String::from_utf8_lossy(&out.stderr));
    assert!(said.contains(&format!("password={JOB_TOKEN}\n")), "{said}");

    // Asked about another instance, the helper says nothing.
    for request in
        ["protocol=http\nhost=127.0.0.1:10\n\n", "protocol=https\nhost=other.example\n\n"]
    {
        let mut c = cmd(dir.path());
        job(&mut c);
        c.args(["auth", "git-credential", "get"])
            .write_stdin(request)
            .assert()
            .success()
            .stdout("");
    }
}

/// Bug this prevents: a global flag after the command words of `gea schema`, `gea man` or
/// `gea help` taken as one more word, so `gea schema issue list --jq …` looked for a command
/// called `issue list --jq …` and `gea man pr create --output FILE` for one called
/// `pr create --output FILE`. Flags are flags wherever they stand.
#[test]
fn a_flag_after_the_command_words_is_a_flag() {
    let dir = tmp();
    cmd(dir.path())
        .args(["schema", "issue", "list", "--jq", ".commands[].command"])
        .assert()
        .success()
        .stdout("gea issue list\n");
    for argv in [&["man", "issue", "list"][..], &["help", "environment"]] {
        let file = dir.path().join(format!("{}.out", argv[0]));
        cmd(dir.path()).args(argv).arg("--output").arg(&file).assert().success().stdout("");
        let written = std::fs::read_to_string(&file).unwrap_or_default();
        assert!(!written.is_empty(), "{argv:?}: nothing written to --output");
    }
}

// ------------------------------------------------------------------------------------------------
// The JSON report owns stdout, against a stub instance that answers the reads.

/// A loopback instance answering `GET path` with fixed JSON, and 404 for anything else. Only reads
/// reach it in these tests: a dry run sends no write.
fn stub(routes: &[(&'static str, &'static str)]) -> String {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let base = format!("http://{}", listener.local_addr().expect("an address"));
    let routes: Vec<(&str, &str)> = routes.to_vec();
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
            let target = head.split_whitespace().nth(1).unwrap_or("/");
            let path = target.split('?').next().unwrap_or("/");
            let (status, body) = routes
                .iter()
                .find(|(p, _)| *p == path)
                .map_or((404, r#"{"message":"not found"}"#), |(_, b)| (200, *b));
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\nConnection: close\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\n\r\n{body}",
                body.len()
            );
        }
    });
    base
}

/// Bug this prevents: a dry run of a write with `--json` putting the command's own output — or
/// nothing at all — on stdout, so `… --dry-run --json | jq` broke depending on the server's
/// state. Stdout is the report and only the report, empty when nothing would be sent.
#[test]
fn the_json_report_is_all_of_stdout_even_when_nothing_is_withheld() {
    let host = stub(&[(
        "/api/v1/repos/o/r/issues/4",
        r#"{"number":4,"title":"t","state":"open","pin_order":3,"html_url":"https://x/o/r/issues/4"}"#,
    )]);
    let dir = tmp();
    let out = cmd(dir.path())
        .env("GEA_HOST", &host)
        .env("GEA_TOKEN", "t")
        .args(["issue", "pin", "4", "-R", "o/r", "--dry-run", "--json"])
        .output()
        .expect("runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("only the report");
    assert_eq!(v, serde_json::json!({"dry_run": true, "requests": []}));

    // A broken --jq on that empty report fails: it always runs.
    cmd(dir.path())
        .env("GEA_HOST", &host)
        .env("GEA_TOKEN", "t")
        .args(["issue", "pin", "4", "-R", "o/r", "--dry-run", "--jq", ".bad["])
        .assert()
        .failure();
}

/// Bug this prevents: `notification list --mark-read --dry-run --json` printing the listing as
/// JSON (or a table) and no report, because the read was classified by its name alone. The table
/// goes to stderr; stdout is the report with one PATCH per listed thread.
#[test]
fn a_read_made_a_write_by_its_flag_reports_its_writes() {
    let host = stub(&[(
        "/api/v1/notifications",
        r#"[{"id":1,"unread":true,"pinned":false,"subject":{"title":"one","type":"Issue"}},
            {"id":2,"unread":true,"pinned":false,"subject":{"title":"two","type":"Issue"}}]"#,
    )]);
    let dir = tmp();
    let out = cmd(dir.path())
        .env("GEA_HOST", &host)
        .env("GEA_TOKEN", "t")
        // `--limit 2`: the stub has no pagination, so without it the same page repeats.
        .args(["notification", "list", "--mark-read", "--limit", "2", "--dry-run", "--json"])
        .output()
        .expect("runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("only the report");
    let methods: Vec<&str> =
        v["requests"].as_array().unwrap().iter().filter_map(|r| r["method"].as_str()).collect();
    assert_eq!(methods, ["PATCH", "PATCH"], "{v}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("two"), "the listing went to stderr");
}

/// Bug this prevents: a dry run that failed before reaching any write printing the empty JSON
/// report, which reads as "nothing to do". The error decides the exit code, stdout stays empty,
/// and the report's `--jq` is not run on a report that was never produced.
#[test]
fn a_dry_run_that_failed_prints_no_json_report() {
    let host = stub(&[]);
    let dir = tmp();
    for filter in [&["--json"][..], &["--jq", ".bad["]] {
        let out = cmd(dir.path())
            .env("GEA_HOST", &host)
            .env("GEA_TOKEN", "t")
            .args(["issue", "pin", "4", "-R", "o/r", "--dry-run"])
            .args(filter)
            .output()
            .expect("runs");
        assert!(!out.status.success(), "{filter:?}");
        assert!(out.stdout.is_empty(), "{filter:?}: {}", String::from_utf8_lossy(&out.stdout));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("error"), "{filter:?}: {stderr}");
        assert!(!stderr.contains("warning:"), "{filter:?}: no report, no report failure: {stderr}");
    }
}

/// Bug this prevents: a global flag's value taken for the command word, because the lists of
/// value-taking flags that alias expansion and layer-2 peeking keep had no `--cwd`: `gea --cwd
/// DIR <alias>` then tried to run DIR, and `gea --cwd DIR raw …` never reached layer 2.
#[test]
fn a_global_value_before_the_command_word_is_skipped_by_aliases_and_raw() {
    let dir = tmp();
    let cwd = dir.path().to_string_lossy().into_owned();
    cmd(dir.path()).args(["alias", "set", "ls", "config list"]).assert().success();
    cmd(dir.path()).args(["--cwd", &cwd, "ls"]).assert().success().stdout(contains("prompt"));
    cmd(dir.path()).args(["--page", "2", "ls"]).assert().code(2).stderr(contains("--page"));
    for words in [
        &["--cwd", cwd.as_str(), "raw", "repo", "get", "--help"][..],
        &["raw", "--cwd", cwd.as_str(), "repo", "get", "--help"],
    ] {
        cmd(dir.path())
            .args(words)
            .assert()
            .success()
            .stdout(contains("GET /repos/{owner}/{repo}"));
    }
}

/// Bug this prevents: `GEA_PROMPT_DISABLED` stopping every prompt but still opening an editor,
/// though the docs say it does what `--no-input` does.
#[test]
fn gea_prompt_disabled_refuses_an_editor_like_no_input() {
    let dir = tmp();
    cmd(dir.path())
        .env("GEA_HOST", NOWHERE)
        .env("GEA_TOKEN", "t")
        .env("GEA_PROMPT_DISABLED", "1")
        .args(["git-hook", "edit", "update", "-e", "-R", "o/r"])
        .assert()
        .code(2)
        .stderr(contains("an editor cannot be opened").and(contains("GEA_PROMPT_DISABLED")));
}

/// A loopback port that counts the connections made to it and answers none: proof that a
/// command sent nothing.
fn counting_host() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let host = format!("http://{}", listener.local_addr().expect("an address"));
    let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = std::sync::Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            drop(stream);
        }
    });
    (host, seen)
}

/// Bug this prevents: `gea web POST … --csv` (or a broken `--jq`) sending the write and only
/// then failing on the output flags, so the change was made and the command exited 2. Every
/// output flag is checked before anything is sent.
#[test]
fn a_bad_output_flag_on_a_web_write_sends_nothing() {
    let (host, seen) = counting_host();
    let dir = tmp();
    for (flags, said) in [
        (&["--csv"][..], "name the columns"),
        (&["--jq", ".bad["], "invalid --jq expression"),
        (&["-t", "{{"], "invalid --template syntax"),
    ] {
        cmd(dir.path())
            .env("GEA_HOST", &host)
            .env("GEA_TOKEN", "t")
            .env("GEA_WEB_SESSION", "not-a-session")
            .args(["web", "POST", "o/r/projects/3/12/move", "-f", "a=b"])
            .args(flags)
            .assert()
            .code(2)
            .stderr(contains(said));
    }
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 0, "nothing was sent");
}

/// The same rule for the porcelain that prints what it wrote: `project` checks its output flags
/// before building anything, so a `--csv` on a board change, which prints a confirmation and no
/// document, is refused and sends nothing.
#[test]
fn a_bare_csv_on_a_project_write_sends_nothing() {
    let (host, seen) = counting_host();
    let dir = tmp();
    cmd(dir.path())
        .env("GEA_HOST", &host)
        .env("GEA_TOKEN", "t")
        .args(["project", "close", "3", "-R", "o/r", "--csv"])
        .assert()
        .code(2)
        .stderr(contains("prints a confirmation, not a document").and(contains("drop --csv")));
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 0, "nothing was sent");
}

/// Bug this prevents: `gea issue close 4 --dry-run --json nubmer` succeeding, because the dry
/// run takes the field list for its report before the command could reject the typo — while the
/// same line without `--dry-run` failed. The list is checked first, in both modes.
#[test]
fn a_mistyped_field_fails_with_and_without_a_dry_run() {
    let dir = tmp();
    for dry in [true, false] {
        let mut c = cmd(dir.path());
        c.env("GEA_HOST", NOWHERE)
            .env("GEA_TOKEN", "t")
            .args(["issue", "close", "4", "-R", "o/r", "--json", "nubmer"]);
        if dry {
            c.arg("--dry-run");
        }
        c.assert().code(2).stderr(contains("nubmer"));
    }
    cmd(dir.path())
        .env("GEA_HOST", NOWHERE)
        .env("GEA_TOKEN", "t")
        .args(["api", "-X", "DELETE", "repos/o/r", "--dry-run", "--json", "a,,b"])
        .assert()
        .code(2)
        .stderr(contains("empty name"));
}

/// Passwords for the leak tests, each with the fragments that must not come back: one plain, and
/// one with each character that can end a userinfo early in some reading — `?`, `@`, `/`, `#`,
/// `:` — whose halves on either side of it are distinctive enough to search the output for.
const PASSWORDS: [(&str, &[&str]); 6] = [
    ("hunter2-in-the-url", &["hunter2-in-the-url"]),
    ("S3cr?tZq9", &["S3cr", "tZq9"]),
    ("Pq8x@ssW0rdQ", &["Pq8x", "ssW0rdQ"]),
    ("Ab7k/Cd9Xy", &["Ab7k", "Cd9Xy"]),
    ("Hj4m#Kp2Wz", &["Hj4m", "Kp2Wz"]),
    ("Kx3v:Lm8Ty", &["Kx3v", "Lm8Ty"]),
];

/// Bug this prevents: a password typed inside a URL coming back in the refusal of that URL. Every
/// argument that takes a URL (a pull request, a comment, a `gea ci` target, a repository, a run,
/// an issue, `status --exclude`, an endpoint, a host, a mirror's address) is handed one with
/// `user:password@` in each shape a URL is typed (`https://`, scheme-relative `//`, bare, with
/// whitespace around it), on another instance and on this one, and the password must appear in
/// neither the text nor the JSON form of whatever the command answers.
///
/// Each of [`PASSWORDS`] is tried, and no fragment of it may come back: the masking and the
/// parsers once disagreed on where the userinfo ends, and printed the half of a password the
/// masking took for a host, a query or a path.
#[test]
fn a_password_in_a_url_never_comes_back_in_a_refusal() {
    // The passwords side by side: a `status` case waits out its retries for seconds.
    std::thread::scope(|scope| {
        for (password, fragments) in PASSWORDS {
            scope.spawn(move || {
                no_fragment_comes_back(&url_argument_cases(&format!("user:{password}@")), fragments)
            });
        }
    });
}

/// Bug this prevents: a userinfo whose end no parser reads where the user meant it printed in
/// part, the half after a `/` taken for a path: a password with an `@` and then a `/` in it, a
/// token with a `/` in it, a secret split by `/`s, and, without a scheme, `user:pass@` in front of
/// `owner/name`. Every URL-taking argument is handed each, and no part of it may come back.
#[test]
fn a_userinfo_no_parser_reads_as_meant_never_comes_back() {
    let shapes: [(&str, &[&str]); 3] = [
        ("u:Pw3d@Qs5x/Ry7z@", &["Pw3d", "Qs5x", "Ry7z"]),
        ("Tk9Qm2/Xv7Lp@", &["Tk9Qm2", "Xv7Lp"]),
        ("Ab3q/Cd4w/Ef5z@", &["Ab3q", "Cd4w", "Ef5z"]),
    ];
    std::thread::scope(|scope| {
        for (userinfo, fragments) in shapes {
            scope.spawn(move || no_fragment_comes_back(&url_argument_cases(userinfo), fragments));
        }
        scope.spawn(|| {
            let cases: Vec<Vec<String>> = [
                &["issue", "list", "-R", "u:Pw7Rk3@o/r"][..],
                &["repo", "view", "u:Pw7Rk3@o/r"],
                &["repo", "view", "u:Pw7Rk3@o"],
                &["status", "--exclude", "u:Pw7Rk3@o/r"],
                &["issue", "list", "--host", "u:Pw7Rk3@o/r"],
            ]
            .iter()
            .map(|argv| argv.iter().map(|a| (*a).to_owned()).collect())
            .collect();
            no_fragment_comes_back(&cases, &["Pw7Rk3"]);
        });
    });
}

/// Bug this prevents: a token in a URL's query printed back, in any case of its name, followed by
/// a fragment or not, or printed in part from its `?` on. Every URL-taking argument is handed one
/// with the query in place.
#[test]
fn a_token_in_a_query_never_comes_back() {
    let queries: [(&str, &[&str]); 7] = [
        ("?token=Qz8Vt4", &["Qz8Vt4"]),
        ("?page=1&access_token=Qz8Vt4", &["Qz8Vt4"]),
        ("?private_token=Qz8Vt4", &["Qz8Vt4"]),
        ("?ToKeN=Qz8Vt4", &["Qz8Vt4"]),
        ("?a=1?token=Qz8Vt4", &["Qz8Vt4"]),
        ("?token=Ab12?Qz8Vt4", &["Ab12", "Qz8Vt4"]),
        ("?token=Ab12?Qz8Vt4&page=2", &["Ab12", "Qz8Vt4"]),
    ];
    std::thread::scope(|scope| {
        for (query, fragments) in queries {
            scope.spawn(move || {
                let cases: Vec<Vec<String>> = url_argument_cases("")
                    .into_iter()
                    .map(|argv| argv.into_iter().map(|a| with_query(&a, query)).collect())
                    .collect();
                no_fragment_comes_back(&cases, fragments);
            });
        }
    });
    // A dry run prints the request it would send, query and all, with or without a scheme; an
    // endpoint with a fragment is refused, quoted masked.
    for endpoint in
        ["repos/o/r?token=Qz8Vt4", "/repos/o/r?ToKeN=Qz8Vt4#x", "repos/o/r?token=Qz8V?Qz8Vt4"]
    {
        let refused = endpoint.contains('#');
        for format in [&["--dry-run"][..], &["--dry-run", "--json"]] {
            let out = cmd(tmp().path())
                .env("GEA_HOST", NOWHERE)
                .env("GEA_TOKEN", "t")
                .args(["api", "-X", "DELETE", endpoint])
                .args(format)
                .output()
                .expect("runs");
            let said = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(out.status.success(), !refused, "{endpoint} {format:?}: {said}");
            assert!(!said.contains("Qz8Vt4"), "{endpoint} {format:?}: {said}");
        }
    }
}

/// Bug this prevents: `gea api -X POST x --input b.json -f new_password=… --dry-run` printing the
/// field in clear. With `--input` the fields go to the query, which masked only a short list of
/// names while a body masked any credential-ish one.
#[test]
fn a_credential_field_sent_in_the_query_never_comes_back() {
    let dir = tmp();
    let body = dir.path().join("b.json");
    std::fs::write(&body, "{}").unwrap();
    for format in [&["--dry-run"][..], &["--dry-run", "--json"]] {
        let out = cmd(dir.path())
            .env("GEA_HOST", NOWHERE)
            .env("GEA_TOKEN", "t")
            .args(["api", "-X", "POST", "x", "--input"])
            .arg(&body)
            .args(["-f", "password=Qz8Vt1", "-f", "new_password=Qz8Vt2", "-f", "otp=Qz8Vt3"])
            .args(["-f", "user_token=Qz8Vt4", "-f", "page=2"])
            .args(format)
            .output()
            .expect("runs");
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "{format:?}: {said}");
        assert!(!said.contains("Qz8Vt"), "{format:?}: {said}");
        assert!(said.contains("page=2"), "{format:?}: {said}");
    }
}

/// `query` put into `arg` where a URL's query goes, in front of any `#fragment`, when `arg` is a
/// URL on one of the hosts [`url_argument_cases`] names.
fn with_query(arg: &str, query: &str) -> String {
    if !(arg.contains("other.example") || arg.contains("127.0.0.1:9")) {
        return arg.to_owned();
    }
    let trimmed = arg.trim_end();
    let (url, tail) = trimmed.split_at(trimmed.find('#').unwrap_or(trimmed.len()));
    format!("{url}{query}{tail}{}", &arg[trimmed.len()..])
}

/// Every URL-taking argument, handed `userinfo` (`user:secret@`, or nothing) in each shape a URL
/// is typed.
fn url_argument_cases(userinfo: &str) -> Vec<Vec<String>> {
    let other = format!("https://{userinfo}other.example");
    let here = format!("https://{userinfo}127.0.0.1:9");
    let relative = format!("//{userinfo}other.example");
    let bare = format!("{userinfo}other.example");
    let comment = |base: &str, tail: &str| format!("{base}/o/r/pulls/1{tail}");
    vec![
        // A pull request, in every `gea pr` positional.
        vec!["pr".into(), "view".into(), comment(&other, "")],
        vec!["pr".into(), "view".into(), comment(&relative, "")],
        vec!["pr".into(), "view".into(), format!(" {}", comment(&relative, ""))],
        vec!["pr".into(), "checkout".into(), comment(&other, "")],
        vec!["pr".into(), "diff".into(), comment(&other, "/files")],
        vec!["pr".into(), "threads".into(), comment(&other, "")],
        // A comment, in the pull request's slot and in its flag.
        vec!["pr".into(), "resolve".into(), comment(&other, "#issuecomment-2")],
        vec!["pr".into(), "resolve".into(), comment(&here, "#issuecomment-x")],
        vec!["pr".into(), "resolve".into(), comment(&relative, "#issuecomment-2")],
        vec!["pr".into(), "resolve".into(), "--comment".into(), comment(&other, "#issuecomment-2")],
        vec!["pr".into(), "resolve".into(), "--comment".into(), comment(&here, "")],
        vec!["pr".into(), "resolve".into(), "--comment".into(), comment(&relative, "#x")],
        vec!["pr".into(), "resolve".into(), "--comment".into(), format!("{here}/o/r/issues/1")],
        vec![
            "pr".into(),
            "reply".into(),
            "--to".into(),
            comment(&relative, "#issuecomment-2"),
            "-b".into(),
            "hi".into(),
        ],
        // A `gea ci` target: a pull request, and what is left over, a branch.
        vec!["ci".into(), "status".into(), comment(&other, "")],
        vec!["ci".into(), "status".into(), comment(&relative, "")],
        vec!["ci".into(), "logs".into(), format!("{here}/o/r")],
        vec!["ci".into(), "rerun".into(), format!("{relative}/o/r")],
        // A repository, as -R and as a positional.
        vec!["issue".into(), "list".into(), "-R".into(), format!("{other}/o/r")],
        vec!["issue".into(), "list".into(), "-R".into(), format!("{relative}/o/r")],
        vec!["issue".into(), "list".into(), "-R".into(), format!("{bare}/o/r")],
        vec!["issue".into(), "list".into(), "-R".into(), here.clone()],
        vec!["repo".into(), "view".into(), format!("{other}/o/r")],
        vec!["repo".into(), "view".into(), format!(" {bare}/o/r ")],
        vec!["label".into(), "clone".into(), format!("{other}/o/r"), "-R".into(), "o/r".into()],
        // An issue, a run, and the repositories `status` leaves out.
        vec!["issue".into(), "view".into(), format!("{other}/o/r/issues/1")],
        vec!["issue".into(), "view".into(), format!("{here}/o/r/issues/x")],
        vec!["run".into(), "view".into(), format!("{other}/o/r/actions/runs/1")],
        vec!["run".into(), "view".into(), format!("{here}/o/r/actions/nope")],
        vec!["run".into(), "view".into(), format!("{relative}/o/r/actions/runs/1")],
        vec!["status".into(), "--exclude".into(), format!("{here}/o/r")],
        vec!["status".into(), "--exclude".into(), format!(" {bare}/o")],
        // An endpoint, a host, and a mirror's address.
        vec!["api".into(), format!("{other}/api/v1/version")],
        vec!["api".into(), format!("{relative}/api/v1/version")],
        vec!["issue".into(), "list".into(), "--host".into(), other.clone()],
        vec!["issue".into(), "list".into(), "--host".into(), bare.clone()],
        vec!["mirror".into(), "add".into(), format!("{bare}/o/r.git"), "-R".into(), "o/r".into()],
    ]
}

/// Bug this prevents: a host that does not parse (no host after the credentials, a port that is
/// no number) quoted back whole, password and all, in the refusal of it. A host is typed in
/// `--host` (globally, and to `auth login` and `config`), in `$GEA_HOST`, and as the host of a
/// `-R` repository; each is tried with every one of [`PASSWORDS`].
#[test]
fn a_password_in_a_malformed_host_never_comes_back() {
    for (password, fragments) in PASSWORDS {
        let hosts = [
            format!("https://user:{password}@"),
            format!("user:{password}@:99999"),
            format!("https://user:{password}@h:notaport/"),
        ];
        let mut cases: Vec<Vec<String>> = Vec::new();
        for host in &hosts {
            let host = host.clone();
            cases.push(["issue", "list", "-R", "o/r", "--host", &host].map(String::from).into());
            cases.push(["auth", "login", "--host", &host, "--with-token"].map(String::from).into());
            cases.push(["config", "get", "pager", "--host", &host].map(String::from).into());
            cases.push(vec!["issue".into(), "list".into(), "-R".into(), format!("{host}/o/r")]);
        }
        no_fragment_comes_back(&cases, fragments);
        // `$GEA_HOST`, which no flag overrides here.
        for host in &hosts {
            let out = cmd(tmp().path())
                .env("GEA_HOST", host)
                .env("GEA_TOKEN", "t")
                .args(["issue", "list", "-R", "o/r"])
                .output()
                .expect("runs");
            let said = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(!out.status.success(), "{host}: {said}");
            assert!(!fragments.iter().any(|f| said.contains(f)), "{host}: {said}");
        }
    }
}

/// Runs each of `cases` in text and JSON error formats; none may succeed, and none may print any
/// of `fragments`.
fn no_fragment_comes_back(cases: &[Vec<String>], fragments: &[&str]) {
    let dir = tmp();
    // One thread per case: each runs the binary twice, and there are hundreds.
    let found: Vec<String> = std::thread::scope(|scope| {
        let runs: Vec<_> = cases
            .iter()
            .map(|argv| {
                let dir = dir.path();
                scope.spawn(move || {
                    let mut found = Vec::new();
                    for format in ["text", "json"] {
                        let out = cmd(dir)
                            .current_dir(dir)
                            .env("GEA_HOST", NOWHERE)
                            .env("GEA_TOKEN", "t")
                            .env("GEA_ERROR_FORMAT", format)
                            .args(argv)
                            .output()
                            .expect("runs");
                        let said = format!(
                            "{}{}",
                            String::from_utf8_lossy(&out.stdout),
                            String::from_utf8_lossy(&out.stderr)
                        );
                        if out.status.success() {
                            found.push(format!("{format} {argv:?} succeeded:\n{said}"));
                        }
                        if let Some(fragment) = fragments.iter().find(|f| said.contains(*f)) {
                            found.push(format!("{format} {argv:?} kept {fragment:?}:\n{said}"));
                        }
                    }
                    found
                })
            })
            .collect();
        runs.into_iter().flat_map(|run| run.join().expect("a case ran")).collect()
    });
    assert!(found.is_empty(), "the password came back:\n{}", found.join("\n"));
}

/// `gea api` fills `{owner}` and `{repo}` from `-R`, and names the placeholder it cannot fill
/// (or the brace it cannot close) as a usage error before any request.
#[test]
fn api_placeholders_are_filled_from_the_repository_or_refused_by_name() {
    let dir = tmp();
    let run = |endpoint: &str| {
        cmd(dir.path())
            .env("GEA_HOST", NOWHERE)
            .env("GEA_TOKEN", "t")
            .args(["api", "-X", "DELETE", endpoint, "-R", "o.w-n/r_e~p", "--dry-run"])
            .assert()
    };
    run("repos/{owner}/{repo}/topics/{owner}.{repo}").success().stdout(contains(
        "Dry run: would send DELETE https://127.0.0.1:9/api/v1/repos/o.w-n/r_e~p/topics/o.w-n.r_e~p",
    ));
    run("repos/{owner}/{nope}/x").code(2).stderr(contains(
        "{nope} is not a placeholder gea substitutes; it knows {owner}, {repo}, and {branch}",
    ));
    run("repos/{owner}/{repo")
        .code(2)
        .stderr(contains("\"repos/{owner}/{repo\" has an unclosed '{'"));
}

/// Bug this prevents: gea started by a hook, an `!` alias or `rebase --exec` (git has set
/// `GIT_DIR` and `GIT_WORK_TREE` for the checkout it runs in) acting on that checkout when told
/// to work in another one: `--cwd B` wrote, here forgot, `A`'s settings. The repository gea is
/// pointed at is found from the directory, as git finds it by hand.
#[test]
fn a_repository_named_in_the_environment_does_not_follow_gea_into_another_directory() {
    let dir = tmp();
    let git = |at: &std::path::Path, args: &[&str]| {
        let mut c = gea_testenv::git();
        for var in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_PREFIX", "GIT_COMMON_DIR"] {
            c.env_remove(var);
        }
        let out = c
            .current_dir(at)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(args)
            .output()
            .expect("git runs");
        (out.status.success(), String::from_utf8_lossy(&out.stdout).trim().to_owned())
    };
    let [a, b] = ["a", "b"].map(|name| {
        let repo = dir.path().join(name);
        std::fs::create_dir(&repo).unwrap();
        assert!(git(&repo, &["init", "-q"]).0);
        assert!(git(&repo, &["remote", "add", "origin", &format!("{NOWHERE}/o/{name}.git")]).0);
        assert!(git(&repo, &["config", "remote.origin.gea-resolved", "base"]).0);
        repo
    });
    cmd(dir.path())
        .env("GEA_HOST", NOWHERE)
        .env("GEA_TOKEN", "t")
        .env("GIT_DIR", a.join(".git"))
        .env("GIT_WORK_TREE", &a)
        .current_dir(&a)
        .arg("--cwd")
        .arg(&b)
        .args(["repo", "set-default", "--unset"])
        .assert()
        .success();
    let resolved = |repo: &std::path::Path| git(repo, &["config", "remote.origin.gea-resolved"]);
    assert_eq!(resolved(&a), (true, "base".to_owned()), "A, where gea started, is untouched");
    assert!(!resolved(&b).0, "B, where gea was sent, is unset");
}

/// The same from a linked worktree, as an `!` alias, a hook or `rebase --exec` there runs gea:
/// `GIT_DIR` is the worktree's own git directory under `.git/worktrees/`, `GIT_WORK_TREE` the
/// worktree. `--cwd B` acts on B's repository, not on the worktree's.
#[test]
fn a_linked_worktrees_repository_does_not_follow_gea_into_another_directory() {
    let dir = tmp();
    let git = |at: &std::path::Path, args: &[&str]| {
        let mut c = gea_testenv::git();
        for var in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_PREFIX", "GIT_COMMON_DIR"] {
            c.env_remove(var);
        }
        let out = c
            .current_dir(at)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.org"])
            .args(args)
            .output()
            .expect("git runs");
        (out.status.success(), String::from_utf8_lossy(&out.stdout).trim().to_owned())
    };
    let [a, b] = ["a", "b"].map(|name| {
        let repo = dir.path().join(name);
        std::fs::create_dir(&repo).unwrap();
        assert!(git(&repo, &["init", "-q", "-b", "main"]).0);
        assert!(git(&repo, &["commit", "-q", "--allow-empty", "-m", "c"]).0);
        assert!(git(&repo, &["remote", "add", "origin", &format!("{NOWHERE}/o/{name}.git")]).0);
        assert!(git(&repo, &["config", "remote.origin.gea-resolved", "base"]).0);
        repo
    });
    let linked = dir.path().join("a-linked");
    assert!(git(&a, &["worktree", "add", "-q", "-b", "side", linked.to_str().unwrap()]).0);
    cmd(dir.path())
        .env("GEA_HOST", NOWHERE)
        .env("GEA_TOKEN", "t")
        .env("GIT_DIR", a.join(".git/worktrees/a-linked"))
        .env("GIT_WORK_TREE", &linked)
        .current_dir(&linked)
        .arg("--cwd")
        .arg(&b)
        .args(["repo", "set-default", "--unset"])
        .assert()
        .success();
    let resolved = |repo: &std::path::Path| git(repo, &["config", "remote.origin.gea-resolved"]);
    assert_eq!(resolved(&a), (true, "base".to_owned()), "A, the worktree's, is untouched");
    assert!(!resolved(&b).0, "B, where gea was sent, is unset");
}

/// Bug this prevents: `gea doctor` with a `config.toml` that does not parse giving no report at
/// all, only the parse error, because alias expansion read the configuration before any command
/// ran. A command's own name needs no alias table: doctor runs, and says what is wrong with the
/// configuration.
#[test]
fn doctor_reports_a_broken_config_instead_of_failing_before_it() {
    let dir = tmp();
    std::fs::write(dir.path().join("config.toml"), "this is = not [valid toml\n").unwrap();
    let out = cmd(dir.path()).env("HOME", dir.path()).args(["doctor"]).output().expect("runs");
    let said =
        format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(said.contains("config.toml") && said.contains("not valid TOML"), "{said}");
    // The report's own lines: each check, then the git check doctor always runs.
    assert!(said.contains("\tconfig\t") && said.contains("\tgit\t"), "a report: {said}");
}

/// The tests here that run git, run with git's repository variables set, as `git rebase --exec`
/// and a hook set them. Bug this prevents: they changed the repository the variables name.
#[test]
fn the_callers_repository_is_left_alone() {
    gea_testenv::assert_tests_leave_the_callers_repository_alone(&[
        "a_linked_worktrees_repository_does_not_follow_gea_into_another_directory",
        "a_repository_named_in_the_environment_does_not_follow_gea_into_another_directory",
        "the_credential_helper_answers_from_the_jobs_environment",
    ]);
}
