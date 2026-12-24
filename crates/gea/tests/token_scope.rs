//! Which instance a credential goes to, end to end through the real binary: a host or a
//! repository named on the command line, in the environment, by a pasted URL or by git, and the
//! credential helper.
//!
//! Every server here is a loopback listener that records each request's head, so a test sees
//! which token reached which path. Nothing reaches a real host.

use assert_cmd::Command;

/// An empty configuration in `dir`, with every variable that could select a host, a repository
/// or a token removed.
fn cmd(dir: &std::path::Path) -> Command {
    let mut c = Command::from_std(std_cmd(dir));
    c.timeout(std::time::Duration::from_secs(60));
    c
}

/// [`cmd`], as a `std::process::Command`, for a test that runs several at once.
fn std_cmd(dir: &std::path::Path) -> std::process::Command {
    let mut c = gea_testenv::command(env!("CARGO_BIN_EXE_gea"));
    // Outside any git checkout, so no test reads the repository this one runs in.
    c.current_dir(dir).env("GEA_CONFIG_DIR", dir).env("GEA_PROMPT_DISABLED", "1");
    // Never the git configuration of whoever runs the tests.
    c.env("GIT_CONFIG_GLOBAL", dir.join("gitconfig")).env("GIT_CONFIG_NOSYSTEM", "1");
    for var in [
        "GEA_CREDENTIAL_STORE",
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
        "GEA_WEB_SESSION",
        "GEA_ERROR_FORMAT",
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

type Heads = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

/// A loopback server answering every request with `{}`, keeping each request's head.
fn recording_host() -> (String, Heads) {
    recording_host_answering("200 OK", "")
}

/// A loopback server answering every request with `status` (`302 Found`), the header lines
/// `extra` (each ending in `\r\n`) and `{}`, and keeping each request's head (its request line
/// and headers), so a test sees which credential reached which path. Returns
/// `http://127.0.0.1:PORT` and the heads.
fn recording_host_answering(status: &'static str, extra: &'static str) -> (String, Heads) {
    recording_host_routing(move |_| (status, extra.to_owned(), "{}"))
}

/// [`recording_host_answering`], answering each request with what `route` makes of its request
/// line (`GET /api/v1/user HTTP/1.1`): a status, header lines and a body.
fn recording_host_routing(
    route: impl Fn(&str) -> (&'static str, String, &'static str) + Send + 'static,
) -> (String, Heads) {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let base = format!("http://{}", listener.local_addr().expect("an address"));
    let seen: Heads = std::sync::Arc::default();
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
            let (status, extra, body) = route(head.lines().next().unwrap_or_default());
            heads.lock().unwrap().push(head);
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: application/json\r\n\
                 {extra}Content-Length: {}\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (base, seen)
}

/// One `[[hosts]]` entry for `url`, saved as `name`, with login `me` holding `token`.
fn host_entry(name: &str, url: &str, token: &str) -> String {
    format!(
        "[[hosts]]\nname = \"{name}\"\nurl = \"{url}\"\nactive_login = \"me\"\n\n\
         [[hosts.logins]]\nuser = \"me\"\ntoken = \"{token}\"\n\n"
    )
}

/// `hosts.toml` (mode 0600) in `dir`, holding `entries`, with `active` as the active host.
fn write_hosts(dir: &std::path::Path, active: Option<&str>, entries: &[String]) {
    let path = dir.join("hosts.toml");
    let head = active.map(|a| format!("active = \"{a}\"\n\n")).unwrap_or_default();
    std::fs::write(&path, head + &entries.concat()).unwrap();
    std::fs::write(dir.join("config.toml"), "credential_store = \"file\"\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}

fn heads(seen: &Heads) -> Vec<String> {
    seen.lock().unwrap().clone()
}

/// Bug this prevents: a host named with `https://` used over plain http because `hosts.toml`
/// saved it as http, so the token went in the clear to whatever answered there. A host named
/// over https is reached over https or refused.
#[test]
fn a_host_named_over_https_is_never_reached_over_http() {
    let (base, seen) = recording_host();
    let name = base.trim_start_matches("http://").to_owned();
    let dir = tmp();
    write_hosts(dir.path(), None, &[host_entry(&name, &base, "the-token")]);
    let https = format!("https://{name}");
    let repo = format!("{https}/o/r");
    let api = ["api", "repos/{owner}/{repo}", "--no-retry"];
    let mut runs = vec![
        cmd(dir.path()).args(api).args(["--host", &https, "-R", "o/r"]).output(),
        cmd(dir.path()).args(api).args(["-R", &repo]).output(),
        cmd(dir.path()).env("GEA_REPO", &repo).args(api).output(),
    ];
    for var in ["GEA_HOST", "GITEA_HOST"] {
        runs.push(cmd(dir.path()).env(var, &https).args(api).args(["-R", "o/r"]).output());
    }
    for out in runs {
        let out = out.expect("runs");
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{said}");
        assert!(said.contains("over plain http"), "{said}");
        let got = heads(&seen);
        assert!(got.is_empty(), "sent in the clear: {got:?}\n{said}");
    }
    // Named as saved, or with nothing to say which scheme, it is used as saved.
    for host in [base.as_str(), name.as_str()] {
        let out = cmd(dir.path()).args(api).args(["--host", host, "-R", "o/r"]).output();
        assert!(out.expect("runs").status.success(), "{host}");
    }
}

/// Bug this prevents: `gea web -i` printing a `Set-Cookie` it was answered with as it came, a
/// fresh session cookie among them, and `gea api -i` masking only what followed its first word.
#[test]
fn include_masks_a_session_cookie() {
    let (base, _) = recording_host_answering(
        "200 OK",
        "Set-Cookie: i_like_gitea=the-session-secret; Path=/; HttpOnly\r\n\
         Set-Cookie: gitea_incredible=the-remember-secret; Path=/\r\n",
    );
    let name = base.trim_start_matches("http://").to_owned();
    let dir = tmp();
    write_hosts(dir.path(), Some(&name), &[host_entry(&name, &base, "t")]);
    let session = r#"{"v":1,"kind":"web-session","user":"me","remember":"r","remember_expires_at":"2099-01-01T00:00:00Z","session":"s"}"#;
    for args in [&["web", "-i", "o/r/projects"][..], &["api", "-i", "user", "--no-retry"]] {
        let out =
            cmd(dir.path()).env("GEA_WEB_SESSION", session).args(args).output().expect("runs");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let said = format!("{args:?}: {stdout}\n{}", String::from_utf8_lossy(&out.stderr));
        assert!(stdout.contains("set-cookie: i_like_gitea=<redacted>; Path=/; HttpOnly"), "{said}");
        assert!(!stdout.contains("the-session-secret"), "{said}");
        assert!(!stdout.contains("the-remember-secret"), "{said}");
    }
}

/// Bug this prevents: a secret from the environment written down. A web session in
/// `GEA_WEB_SESSION` renewed by a command was stored in `hosts.toml` (or the keyring) of the
/// machine that ran it, and a token read from the environment recorded
/// `credential_store = "env"`, which hid the stored credentials from every later run.
#[test]
fn a_secret_from_the_environment_is_written_nowhere() {
    // Every answer is a sign-in that took: a redirect away from the login page with a session.
    let (base, _) = recording_host_answering(
        "302 Found",
        "Location: /\r\nSet-Cookie: i_like_gitea=the-renewed-session; Path=/; HttpOnly\r\n\
         Set-Cookie: gitea_incredible=the-renewed-remember; Path=/; Max-Age=86400\r\n",
    );
    let name = base.trim_start_matches("http://").to_owned();
    let dir = tmp();
    let entry = format!(
        "[[hosts]]\nname = \"{name}\"\nurl = \"{base}\"\nactive_login = \"me\"\n\n\
         [[hosts.logins]]\nuser = \"me\"\n"
    );
    write_hosts(dir.path(), Some(&name), &[entry]);
    let session = r#"{"v":1,"kind":"web-session","user":"me","remember":"the-remember-token","remember_expires_at":"2099-01-01T00:00:00Z"}"#;
    let out = cmd(dir.path())
        .env("GEA_WEB_SESSION", session)
        .args(["web", "o/r/projects"])
        .output()
        .expect("runs");
    let _ = cmd(dir.path())
        .env("GEA_TOKEN", "the-env-token")
        .args(["api", "user", "--no-retry"])
        .output()
        .expect("runs");
    let saved = std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap();
    for secret in [
        "the-renewed-session",
        "the-renewed-remember",
        "the-remember-token",
        "the-env-token",
        "\"env\"",
    ] {
        assert!(
            !saved.contains(secret),
            "{secret} written down: {saved}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// Bug this prevents: a `user:password@` in an address saved in `hosts.toml` printed by every
/// command that names the address: `auth status`, `browse`, `doctor`.
#[test]
fn a_password_in_a_saved_address_is_never_printed() {
    let dir = tmp();
    write_hosts(
        dir.path(),
        Some("h.invalid"),
        &[host_entry("h.invalid", "https://me:s3cret@127.0.0.1:9", "t")],
    );
    for args in [
        &["auth", "status"][..],
        &["browse", "-R", "o/r", "--no-browser"],
        &["doctor"],
        &["api", "user", "--no-retry"],
        &["api", "user", "--no-retry", "--debug"],
    ] {
        let out = cmd(dir.path()).args(args).output().expect("runs");
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!said.contains("s3cret"), "{args:?}: {said}");
    }
}

/// Bug this prevents: the credential helper answering git, which named no path, with the token
/// of the instance at the root of an address another saved instance shares under a prefix. git
/// leaves the path out unless asked for it, which `setup-git` does for every instance under a
/// prefix: a request without one is the root's, or, with none at the root, could be any.
#[test]
fn the_credential_helper_does_not_guess_between_instances_on_one_address() {
    let dir = tmp();
    write_hosts(
        dir.path(),
        None,
        &[
            host_entry("h.test", "https://h.test", "root-token"),
            host_entry("h.test/sub", "https://h.test/sub", "sub-token"),
            host_entry("one.test", "https://one.test", "one-token"),
            host_entry("two.test/a", "https://two.test/a", "a-token"),
            host_entry("two.test/b", "https://two.test/b", "b-token"),
        ],
    );
    let get = |request: &str| {
        let out = cmd(dir.path())
            .args(["auth", "git-credential", "get"])
            .write_stdin(format!("{request}\n\n"))
            .output()
            .expect("runs");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        (String::from_utf8(out.stdout).unwrap(), String::from_utf8(out.stderr).unwrap())
    };
    // No path on an address with an instance at its root and one under a prefix: about either,
    // while git does not send the path for the one under the prefix, and nothing is answered.
    let (said, why) = get("protocol=https\nhost=h.test");
    assert_eq!(said, "", "answered a request that may be about h.test/sub");
    assert!(why.contains("does not send the path for https://h.test/sub"), "{why}");
    // The one command that repairs it, for the instance at the root.
    assert!(why.contains("run `gea auth setup-git --host h.test`"), "{why}");
    // Once git sends it, a request without one is the root's.
    let ok = gea_testenv::git()
        .args(["config", "--file"])
        .arg(dir.path().join("gitconfig"))
        .args(["credential.https://h.test/sub.useHttpPath", "true"])
        .status()
        .expect("git runs")
        .success();
    assert!(ok);
    let (said, _) = get("protocol=https\nhost=h.test");
    assert!(said.contains("password=root-token\n"), "{said}");
    // With none at the root, no path could mean any of them, and nothing is answered.
    let (said, why) = get("protocol=https\nhost=two.test");
    assert_eq!(said, "", "answered without a path");
    assert!(why.contains("setup-git"), "{why}");
    for (request, token) in [
        ("protocol=https\nhost=h.test\npath=o/r.git", Some("root-token")),
        ("protocol=https\nhost=h.test\npath=sub/o/r.git", Some("sub-token")),
        ("protocol=https\nhost=one.test", Some("one-token")),
        // `host` is a host and a port; anything else in it names something git did not.
        ("protocol=https\nhost=h.test/sub", None),
        ("protocol=https\nhost=one.test?.evil.test", None),
        ("protocol=https\nhost=one.test#.evil.test", None),
        ("protocol=https\nhost=evil.test@one.test", None),
    ] {
        let (said, why) = get(request);
        match token {
            Some(t) => assert!(said.contains(&format!("password={t}\n")), "{request}: {said}"),
            None => {
                assert_eq!(said, "", "{request}");
                // Said why, where git shows a helper's stderr.
                assert!(why.contains("more than a host and a port"), "{request}: {why}");
            }
        }
    }
}

/// Bug this prevents: the token of the instance at the root of an address sent to another saved
/// instance under a path prefix there, because "on the instance" was read as "on its origin".
/// A redirect into the other instance, or an asset URL the server names there, went with the
/// root's credential. The root instance owns every path of its address but those of the
/// instances saved below it.
#[test]
fn the_root_instances_token_never_reaches_one_saved_below_it() {
    let (base, seen) = recording_host_routing(|line| {
        if line.starts_with("GET /api/v1/user ") {
            ("302 Found", "Location: /sub/api/v1/user\r\n".to_owned(), "{}")
        } else {
            ("200 OK", String::new(), "{}")
        }
    });
    let name = base.trim_start_matches("http://").to_owned();
    let dir = tmp();
    write_hosts(
        dir.path(),
        Some(&name),
        &[
            host_entry(&name, &base, "root-token"),
            host_entry(&format!("{name}/sub"), &format!("{base}/sub"), "sub-token"),
        ],
    );
    let out = cmd(dir.path()).args(["api", "user", "--no-retry"]).output().expect("runs");
    let got = heads(&seen);
    assert!(got.iter().any(|h| h.starts_with("GET /sub/")), "{got:?}");
    for head in got.iter().filter(|h| h.starts_with("GET /sub/")) {
        assert!(!head.contains("root-token"), "{head}\n{}", String::from_utf8_lossy(&out.stderr));
    }

    // A web route under the other instance's prefix is not one of the root's.
    let session = r#"{"v":1,"kind":"web-session","user":"me","remember":"r","remember_expires_at":"2099-01-01T00:00:00Z","session":"the-root-session"}"#;
    seen.lock().unwrap().clear();
    let out = cmd(dir.path())
        .env("GEA_WEB_SESSION", session)
        .args(["web", "sub/o/r/projects"])
        .output()
        .expect("runs");
    assert!(!out.status.success());
    assert!(heads(&seen).is_empty(), "{:?}", heads(&seen));
}

/// Two saved instances, each a recorder; `a` is active. Returns the config dir and both.
fn two_instances() -> (tempfile::TempDir, (String, Heads), (String, Heads)) {
    let a = recording_host();
    let b = recording_host();
    let dir = tmp();
    let name = |base: &str| base.trim_start_matches("http://").to_owned();
    write_hosts(
        dir.path(),
        Some(&name(&a.0)),
        &[host_entry(&name(&a.0), &a.0, "a-token"), host_entry(&name(&b.0), &b.0, "b-token")],
    );
    (dir, a, b)
}

/// Whether any request in `heads` changed something.
fn wrote(heads: &[String]) -> bool {
    heads.iter().any(|h| !h.starts_with("GET "))
}

/// `dir/clone`, a git repository whose `origin` is `remote`.
fn checkout(dir: &std::path::Path, remote: &str) -> std::path::PathBuf {
    let clone = dir.join("clone");
    std::fs::create_dir_all(&clone).unwrap();
    for args in [&["init", "-q"][..], &["remote", "add", "origin", remote]] {
        let ok = gea_testenv::git()
            .args(args)
            .current_dir(&clone)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .expect("git runs")
            .success();
        assert!(ok, "git {args:?}");
    }
    clone
}

/// Bug this prevents: two sources that name different instances or repositories, one of them
/// silently winning. `--host A` with `$GEA_REPO` or a checkout naming B acted on B's
/// `owner/name` on A; a run URL for `x/y` acted on the checkout's repository. Such a conflict is
/// refused, naming both.
#[test]
fn conflicting_host_or_repository_sources_are_refused() {
    let (dir, (a, a_seen), (b, b_seen)) = two_instances();
    let a_name = a.trim_start_matches("http://");
    let b_name = b.trim_start_matches("http://");

    // --host A with $GEA_REPO on B.
    for repo in [format!("{b}/o/r"), format!("{b_name}/o/r")] {
        let out = cmd(dir.path())
            .env("GEA_REPO", &repo)
            .args(["api", "repos/{owner}/{repo}", "--no-retry", "--host", a_name])
            .output()
            .expect("runs");
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && said.contains("must agree"), "{repo}: {said}");
        assert!(heads(&a_seen).is_empty() && heads(&b_seen).is_empty(), "{repo}");
    }

    // --host A inside a checkout of B.
    let work = tmp();
    let clone = checkout(work.path(), &format!("{b}/c/d.git"));
    let out = cmd(dir.path())
        .current_dir(&clone)
        .args(["run", "delete", "--yes", "5", "--host", a_name])
        .output()
        .expect("runs");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && said.contains("must agree"), "{said}");
    assert!(!wrote(&heads(&a_seen)) && !wrote(&heads(&b_seen)));

    // A run URL for x/y, inside a checkout of c/d on the same instance: the URL names its own
    // repository, and nothing is asked of c/d.
    let work = tmp();
    let clone = checkout(work.path(), &format!("{a}/c/d.git"));
    let run = format!("{a}/x/y/actions/runs/5");
    let _ = cmd(dir.path()).current_dir(&clone).args(["run", "view", &run]).output().expect("runs");
    let asked = heads(&a_seen);
    assert!(asked.iter().all(|h| !h.contains("/repos/c/d/")), "{asked:?}");
    assert!(asked.iter().any(|h| h.contains("/repos/x/y/actions/runs/5")), "{asked:?}");

    // Named for this command as c/d, by -R or the environment, it is refused with the way out;
    // a set-default pin is only a default, which the URL overrides.
    a_seen.lock().unwrap().clear();
    let set = tmp();
    let pinned = checkout(set.path(), &format!("{a}/c/d.git"));
    let ok = gea_testenv::git()
        .args(["config", "remote.origin.gea-resolved", "c/d"])
        .current_dir(&pinned)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .status()
        .expect("git runs")
        .success();
    assert!(ok);
    let delete = ["run", "delete", "--yes", run.as_str()];
    for (out, remedy) in [
        (cmd(dir.path()).args(delete).args(["-R", "c/d"]).output(), "pass -R x/y, or drop -R"),
        (cmd(dir.path()).env("GEA_REPO", "c/d").args(delete).output(), "unset GEA_REPO"),
    ] {
        let out = out.expect("runs");
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && said.contains("must agree"), "{said}");
        assert!(said.contains(remedy), "{said}");
        assert!(!wrote(&heads(&a_seen)), "{:?}", heads(&a_seen));
    }
    let _ = cmd(dir.path()).current_dir(&pinned).args(["run", "view", &run]).output();
    let asked = heads(&a_seen);
    assert!(asked.iter().any(|h| h.contains("/repos/x/y/actions/runs/5")), "{asked:?}");

    // A pull request URL of x/y with -R naming c/d.
    let out = cmd(dir.path())
        .args(["pr", "close", &format!("{a}/x/y/pulls/5"), "-R", "c/d", "--host", a_name])
        .output()
        .expect("runs");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && said.contains("must agree"), "{said}");
    assert!(!wrote(&heads(&a_seen)), "{:?}", heads(&a_seen));
}

/// Bug this prevents: `--host NAME -R https://NAME/o/r` against a host saved over http reaching
/// it over http, because only `--host` was looked up when both named the instance; and the
/// refusal's own remedy, `auth login --host https://NAME`, refused the same way, as did
/// `auth logout` and `config set`, which send the host nothing.
#[test]
fn a_host_named_over_https_by_any_source_is_refused_and_the_remedy_works() {
    let (base, seen) = recording_host();
    let name = base.trim_start_matches("http://").to_owned();
    let dir = tmp();
    write_hosts(dir.path(), None, &[host_entry(&name, &base, "the-token")]);
    let https = format!("https://{name}");
    let out = cmd(dir.path())
        .args(["api", "repos/{owner}/{repo}", "--no-retry", "--host", &name])
        .args(["-R", &format!("{https}/o/r")])
        .output()
        .expect("runs");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && said.contains("over plain http"), "{said}");
    assert!(heads(&seen).is_empty(), "{:?}", heads(&seen));

    // The remedy is reached: nothing here answers https, so the login fails on the connection,
    // not on the scheme.
    let out = cmd(dir.path())
        .args(["auth", "login", "--host", &https, "--with-token"])
        .write_stdin("the-new-token\n")
        .output()
        .expect("runs");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!said.contains("over plain http"), "{said}");
    let saved = std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap();
    assert!(saved.contains(&format!("url = \"{base}\"")), "nothing saved on a failure: {saved}");

    // A setting written for it over https moves it to https.
    let out = cmd(dir.path())
        .args(["config", "set", "ssh_host", "work-forge", "--host", &https])
        .output()
        .expect("runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let saved = std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap();
    assert!(saved.contains(&format!("url = \"{https}\"")), "{saved}");

    // Logging out of it over https removes it.
    write_hosts(dir.path(), None, &[host_entry(&name, &base, "the-token")]);
    let out =
        cmd(dir.path()).args(["auth", "logout", "--host", &https, "--yes"]).output().expect("runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let saved = std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap();
    assert!(!saved.contains("the-token"), "{saved}");
}

/// Bug this prevents: a client built outside the runtime (`auth status`'s token check, a login,
/// a token refresh) not told of the instances saved below its own, so a redirect took the root
/// instance's token to one of them. Every client is told where it is built.
#[test]
fn every_client_keeps_the_root_token_from_an_instance_below_it() {
    let (base, seen) = recording_host_routing(|line| {
        if line.starts_with("GET /api/v1/user ") {
            ("302 Found", "Location: /sub/api/v1/user\r\n".to_owned(), "{}")
        } else {
            ("200 OK", String::new(), "{}")
        }
    });
    let name = base.trim_start_matches("http://").to_owned();
    let dir = tmp();
    write_hosts(
        dir.path(),
        Some(&name),
        &[
            host_entry(&name, &base, "root-token"),
            host_entry(&format!("{name}/sub"), &format!("{base}/sub"), "sub-token"),
        ],
    );
    let _ = cmd(dir.path()).args(["auth", "status", "--host", &name]).output().expect("runs");
    let got = heads(&seen);
    assert!(got.iter().any(|h| h.starts_with("GET /sub/")), "{got:?}");
    for head in got.iter().filter(|h| h.starts_with("GET /sub/")) {
        assert!(!head.contains("root-token"), "{head}");
    }
}

/// Bug this prevents: an instance at the root of an address, set up for git before another was
/// saved under a prefix of it, left without `useHttpPath`, so git kept asking about it without
/// the path and the helper, unable to tell the two apart, answered nothing: every push to the
/// root instance failed. Logging in to the second has git send the path for the first, and
/// `auth status` says when it does not.
#[test]
fn saving_an_instance_beside_one_set_up_for_git_keeps_git_answered() {
    let (base, _) = recording_host_routing(|line| {
        if line.contains("/api/v1/user ") {
            ("200 OK", String::new(), r#"{"id":1,"login":"me"}"#)
        } else {
            ("200 OK", String::new(), "{}")
        }
    });
    let name = base.trim_start_matches("http://").to_owned();
    let dir = tmp();
    write_hosts(dir.path(), Some(&name), &[host_entry(&name, &base, "root-token")]);
    let gitconfig = dir.path().join("gitconfig");
    let gea = || {
        let mut c = cmd(dir.path());
        c.env("HOME", dir.path())
            .env("GIT_CONFIG_GLOBAL", &gitconfig)
            .env("GIT_CONFIG_NOSYSTEM", "1");
        c
    };
    let use_path = || {
        let out = gea_testenv::git()
            .args(["config", "--file"])
            .arg(&gitconfig)
            .args(["--get", &format!("credential.{base}/sub.useHttpPath")])
            .output()
            .expect("git runs");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    let out = gea().args(["auth", "setup-git", "--host", &name]).output().expect("runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(use_path(), "", "one instance on the address needs no path");

    // Saved beside it by hand: auth status says so.
    let saved = std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap();
    let sub = host_entry(&format!("{name}/sub"), &format!("{base}/sub"), "sub-token");
    std::fs::write(dir.path().join("hosts.toml"), format!("{saved}{sub}")).unwrap();
    let out = gea().args(["auth", "status"]).output().expect("runs");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains(&format!("git asks gea about {base}/sub without")), "{said}");
    std::fs::write(dir.path().join("hosts.toml"), saved).unwrap();

    // A dry run of the login is refused before anything, git's configuration included.
    let out = gea()
        .args(["auth", "login", "--host", &format!("{base}/sub"), "--with-token", "--dry-run"])
        .write_stdin("sub-token\n")
        .output()
        .expect("runs");
    assert!(!out.status.success());
    assert_eq!(use_path(), "", "a dry run writes no git configuration");

    // Saved by logging in: git is told to send the path.
    let out = gea()
        .args(["auth", "login", "--host", &format!("{base}/sub"), "--with-token"])
        .write_stdin("sub-token\n")
        .output()
        .expect("runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(use_path(), "true");
    let out = gea().args(["auth", "status"]).output().expect("runs");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!said.contains("without the repository's path"), "{said}");
}

/// Bug this prevents: a URL given as a name (`raw repo get o https://me:pw@h/r`) printed with
/// its password by `--debug`, the request line and the connection failure's cause, all of which
/// quote the request's path, where the URL is percent-encoded.
#[test]
fn a_url_given_as_a_name_is_masked_wherever_the_request_is_quoted() {
    let dir = tmp();
    write_hosts(
        dir.path(),
        Some("127.0.0.1:1"),
        &[host_entry("127.0.0.1:1", "http://127.0.0.1:1", "t")],
    );
    for args in [
        &["raw", "repo", "get", "o", "https://me:s3cret@h.test/r", "--debug", "--no-retry"][..],
        &["api", "repos/o/https:%2F%2Fme:s3cret@h.test%2Fr", "--debug", "--no-retry"],
    ] {
        let out = cmd(dir.path()).args(args).output().expect("runs");
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && said.contains("cause:"), "{args:?}: {said}");
        assert!(!said.contains("s3cret"), "{args:?}: {said}");
    }
}

/// Bug this prevents: a pasted run URL refused because the checkout it was run in would not
/// resolve (a remote on a host gea does not know, or on another instance than `--host`), and
/// a run URL of `x/y` refused in a checkout whose remote was only pinned with `set-default`'s
/// `base`. The URL names its own repository; only one named outright can contradict it.
#[test]
fn a_run_url_needs_no_checkout_that_resolves() {
    let (dir, (a, a_seen), (b, _)) = two_instances();
    let a_name = a.trim_start_matches("http://");
    let run = format!("{a}/x/y/actions/runs/5");
    let elsewhere = tmp();
    let github = checkout(elsewhere.path(), "https://github.com/me/proj.git");
    let other = tmp();
    let on_b = checkout(other.path(), &format!("{b}/c/d.git"));
    let based = tmp();
    let pinned = checkout(based.path(), &format!("{a}/c/d.git"));
    let ok = gea_testenv::git()
        .args(["config", "remote.origin.gea-resolved", "base"])
        .current_dir(&pinned)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .status()
        .expect("git runs")
        .success();
    assert!(ok);
    for (clone, host) in [(&github, None), (&on_b, Some(a_name)), (&pinned, None)] {
        a_seen.lock().unwrap().clear();
        let mut c = cmd(dir.path());
        c.current_dir(clone).args(["run", "view", &run]);
        if let Some(h) = host {
            c.args(["--host", h]);
        }
        let out = c.output().expect("runs");
        let asked = heads(&a_seen);
        assert!(
            asked.iter().any(|h| h.contains("/repos/x/y/actions/runs/5")),
            "{clone:?}: {asked:?}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// Bug this prevents: a pull request or run URL written with `https://` acted on through a
/// host saved over plain http, its token in the clear.
#[test]
fn an_https_url_is_never_acted_on_over_plain_http() {
    let (base, seen) = recording_host();
    let name = base.trim_start_matches("http://").to_owned();
    let dir = tmp();
    write_hosts(dir.path(), Some(&name), &[host_entry(&name, &base, "the-token")]);
    for url in [format!("https://{name}/o/r/pulls/1"), format!("https://{name}/o/r/actions/runs/5")]
    {
        let verb = if url.contains("pulls") { "pr" } else { "run" };
        let out = cmd(dir.path()).args([verb, "view", &url]).output().expect("runs");
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && said.contains("over plain http"), "{url}: {said}");
        assert!(heads(&seen).is_empty(), "{url}: {:?}", heads(&seen));
    }
}

/// Bug this prevents: `auth login` writing `useHttpPath` into the user's global git
/// configuration whatever had set gea up as the helper. It is written only where gea's helper
/// for the instance is set (this checkout's configuration after `setup-git --local`), and
/// nowhere when another helper (`store`) answers git.
#[test]
fn the_path_is_sent_only_where_gea_answers_git() {
    let (base, _) = recording_host_routing(|line| {
        if line.contains("/api/v1/user ") {
            ("200 OK", String::new(), r#"{"id":1,"login":"me"}"#)
        } else {
            ("200 OK", String::new(), "{}")
        }
    });
    let name = base.trim_start_matches("http://").to_owned();
    let key = format!("credential.{base}/sub.useHttpPath");
    let git_in = |dir: &std::path::Path, home: &std::path::Path, args: &[&str]| {
        let out = gea_testenv::git()
            .args(args)
            .current_dir(dir)
            .env("HOME", home)
            .env("GIT_CONFIG_GLOBAL", home.join("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("git runs");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    for case in ["local", "store"] {
        let dir = tmp();
        write_hosts(dir.path(), Some(&name), &[host_entry(&name, &base, "root-token")]);
        let home = dir.path();
        let work = tmp();
        let clone = checkout(work.path(), &format!("{base}/o/r.git"));
        let gea = || {
            let mut c = cmd(dir.path());
            c.current_dir(&clone)
                .env("HOME", home)
                .env("GIT_CONFIG_GLOBAL", home.join("gitconfig"))
                .env("GIT_CONFIG_NOSYSTEM", "1");
            c
        };
        if case == "local" {
            let out = gea().args(["auth", "setup-git", "--host", &name, "--local"]).output();
            let out = out.expect("runs");
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        } else {
            git_in(
                &clone,
                home,
                &["config", "--global", &format!("credential.{base}.helper"), "store"],
            );
        }
        let out = gea()
            .args(["auth", "login", "--host", &format!("{base}/sub"), "--with-token"])
            .write_stdin("sub-token\n")
            .output()
            .expect("runs");
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{case}: {said}");
        let global = git_in(&clone, home, &["config", "--global", "--get", &key]);
        let local = git_in(&clone, home, &["config", "--local", "--get", &key]);
        assert_eq!(global, "", "{case}: the global configuration is not changed");
        let want = if case == "local" { "true" } else { "" };
        assert_eq!(local, want, "{case}: {said}");
        if case == "local" {
            assert!(said.contains("in the local git configuration"), "{said}");
        }
    }
}

/// Bug this prevents: `doctor` reporting a missing `useHttpPath` in place of what its helper
/// check found (a helper path that is gone), and `auth status` and `doctor` taking a
/// `useHttpPath` written `yes` or `1`, which git reads as true, for one not set.
#[test]
fn a_missing_path_is_said_beside_the_helper_check_and_read_as_git_reads_it() {
    let (base, _) = recording_host();
    let name = base.trim_start_matches("http://").to_owned();
    let dir = tmp();
    let entries = [
        host_entry(&name, &base, "root-token"),
        host_entry(&format!("{name}/sub"), &format!("{base}/sub"), "sub-token"),
    ];
    write_hosts(dir.path(), Some(&name), &entries);
    let home = dir.path();
    let gitconfig = home.join("gitconfig");
    let set = |key: &str, value: &str| {
        let ok = gea_testenv::git()
            .args(["config", "--file"])
            .arg(&gitconfig)
            .args([key, value])
            .status()
            .expect("git runs")
            .success();
        assert!(ok);
    };
    let gea = |args: &[&str]| {
        let out = cmd(dir.path())
            .env("HOME", home)
            .env("GIT_CONFIG_GLOBAL", &gitconfig)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .output()
            .expect("runs");
        format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
    };
    set(&format!("credential.{base}.helper"), "!/nonexistent/bin/gea auth git-credential");
    let said = gea(&["doctor"]);
    assert!(said.contains("not an executable file"), "{said}");
    assert!(said.contains("without the repository's path"), "{said}");

    set(&format!("credential.{base}/sub.useHttpPath"), "yes");
    for args in [&["doctor"][..], &["auth", "status"]] {
        let said = gea(args);
        assert!(!said.contains("without the repository's path"), "{args:?}: {said}");
    }
}

/// Bug this prevents: a checkout whose remote names its instance over https, when `hosts.toml`
/// saves it over plain http, refused only for commands that need the repository: `api user`
/// fell back to the saved host and reached that same instance in the clear.
#[test]
fn an_https_checkout_never_falls_back_to_its_instance_over_http() {
    let (base, seen) = recording_host();
    let name = base.trim_start_matches("http://").to_owned();
    let dir = tmp();
    write_hosts(dir.path(), Some(&name), &[host_entry(&name, &base, "the-token")]);
    let work = tmp();
    let clone = checkout(work.path(), &format!("https://{name}/o/r.git"));
    let out = cmd(dir.path())
        .current_dir(&clone)
        .args(["api", "user", "--no-retry"])
        .output()
        .expect("runs");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && said.contains("over plain http"), "{said}");
    assert!(heads(&seen).is_empty(), "{:?}", heads(&seen));
}

/// Bug this prevents: `setup-git --local` for an instance under a prefix writing the root
/// instance's `useHttpPath` into this checkout's configuration, though the root's helper is set
/// in the global one. Only the prefixed instance's own path is written, in setup-git's scope.
#[test]
fn setting_up_an_instance_below_the_root_writes_nothing_of_the_roots() {
    let (base, _) = recording_host();
    let name = base.trim_start_matches("http://").to_owned();
    let dir = tmp();
    let entries = [
        host_entry(&name, &base, "root-token"),
        host_entry(&format!("{name}/sub"), &format!("{base}/sub"), "sub-token"),
    ];
    write_hosts(dir.path(), Some(&name), &entries);
    let home = dir.path();
    let work = tmp();
    let clone = checkout(work.path(), &format!("{base}/sub/o/r.git"));
    let git_get = |scope: &str, key: &str| {
        let out = gea_testenv::git()
            .args(["config", scope, "--get", key])
            .current_dir(&clone)
            .env("HOME", home)
            .env("GIT_CONFIG_GLOBAL", home.join("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("git runs");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    let out = cmd(dir.path())
        .current_dir(&clone)
        .env("HOME", home)
        .env("GIT_CONFIG_GLOBAL", home.join("gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["auth", "setup-git", "--host", &format!("{name}/sub"), "--local"])
        .output()
        .expect("runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(git_get("--local", &format!("credential.{base}/sub.useHttpPath")), "true");
    assert_eq!(git_get("--local", &format!("credential.{base}.useHttpPath")), "");
    assert_eq!(git_get("--global", &format!("credential.{base}.useHttpPath")), "");
}

/// Bug this prevents: `setup-git` for the instance at the root of an address reporting success
/// while another saved instance under a prefix there had no `useHttpPath`: git asks about the
/// root without a path, which the helper then refuses as possibly the other's, so every push to
/// the root asked for a password. setup-git has git send the path for the instances under a
/// prefix, in its own scope, and claims nothing when git still would not.
#[test]
fn setting_up_the_root_has_git_send_the_path_for_the_instances_below_it() {
    let dir = tmp();
    let base = "http://127.0.0.1:9";
    let name = "127.0.0.1:9";
    write_hosts(
        dir.path(),
        Some(name),
        &[
            host_entry(name, base, "root-token"),
            host_entry(&format!("{name}/sub"), &format!("{base}/sub"), "sub-token"),
        ],
    );
    let gitconfig = dir.path().join("gitconfig");
    let git_get = |key: &str| {
        let out = gea_testenv::git()
            .args(["config", "--file"])
            .arg(&gitconfig)
            .args(["--get", key])
            .output()
            .expect("git runs");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    let gea = |at: &std::path::Path| {
        let mut c = cmd(dir.path());
        c.current_dir(at).env("HOME", dir.path());
        c
    };
    // Where git, in a checkout, is told never to send the path for the one below: nothing
    // setup-git writes globally changes that, and it does not say git will now authenticate.
    let work = tmp();
    let clone = checkout(work.path(), &format!("{base}/o/r.git"));
    let ok = gea_testenv::git()
        .args(["config", "--local", &format!("credential.{base}/sub.useHttpPath"), "false"])
        .current_dir(&clone)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .status()
        .expect("git runs")
        .success();
    assert!(ok);
    let out = gea(&clone).args(["auth", "setup-git", "--host", name]).output().expect("runs");
    let said = String::from_utf8_lossy(&out.stdout);
    let why = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{said}{why}");
    assert!(!said.contains("git will now authenticate"), "{said}");
    assert!(why.contains(&format!("{base}/sub")), "{why}");

    // Elsewhere, the path is sent for the one below, in the global file the root's helper is
    // written to, and git's request for the root, which has no path, is answered.
    let out = gea(dir.path()).args(["auth", "setup-git", "--host", name]).output().expect("runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("git will now authenticate"));
    assert_eq!(git_get(&format!("credential.{base}/sub.useHttpPath")), "true");
    assert_eq!(git_get(&format!("credential.{base}.useHttpPath")), "");
    let out = gea(dir.path())
        .args(["auth", "git-credential", "get"])
        .write_stdin("protocol=http\nhost=127.0.0.1:9\n\n")
        .output()
        .expect("runs");
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        said.contains("password=root-token\n"),
        "{said}{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Bug this prevents: a saved address whose userinfo gea cannot read around (kept as written)
/// printed with its password by `auth status`, `doctor` and the refusal of a host named over
/// https that is saved over http.
#[test]
fn a_saved_address_is_printed_masked_everywhere() {
    let dir = tmp();
    let url = "http://me:s3cr/et@127.0.0.1:9";
    write_hosts(dir.path(), Some("127.0.0.1:9"), &[host_entry("127.0.0.1:9", url, "t")]);
    for args in [
        &["auth", "status"][..],
        &["doctor"],
        &["api", "user", "--no-retry", "--host", "https://127.0.0.1:9"],
    ] {
        let out = cmd(dir.path())
            .env("HOME", dir.path())
            .env("GIT_CONFIG_GLOBAL", dir.path().join("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .output()
            .expect("runs");
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!said.contains("s3cr"), "{args:?}: {said}");
    }
}

/// What `auth status` and `doctor` say of git's `useHttpPath`, with `hosts.toml` saving `entries`
/// and the global git configuration set by `set` (each a `git config --file` argument list).
fn said_about_paths(entries: &[String], active: &str, set: &[&[&str]], args: &[&str]) -> String {
    let dir = tmp();
    write_hosts(dir.path(), Some(active), entries);
    let gitconfig = dir.path().join("gitconfig");
    for args in set {
        let ok = gea_testenv::git()
            .args(["config", "--file"])
            .arg(&gitconfig)
            .args(*args)
            .status()
            .expect("git runs")
            .success();
        assert!(ok, "{args:?}");
    }
    let out = cmd(dir.path())
        .env("HOME", dir.path())
        .env("GIT_CONFIG_GLOBAL", &gitconfig)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(args)
        .output()
        .expect("runs");
    format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
}

/// Bug this prevents: gea's helper set under a URL pattern git matches but gea's own reading
/// did not (an explicit default port here; a `*` in the host and a user name are others), read as
/// no helper at all: `doctor` said none was set, and a missing `useHttpPath` went unreported.
/// git's own match decides when gea's finds nothing.
#[test]
fn a_helper_set_under_a_pattern_git_matches_is_found() {
    let gea = env!("CARGO_BIN_EXE_gea");
    let helper = format!("!{gea} auth git-credential");
    let entries = [
        host_entry("127.0.0.1", "http://127.0.0.1", "root-token"),
        host_entry("127.0.0.1/sub", "http://127.0.0.1/sub", "sub-token"),
    ];
    let set: [&[&str]; 1] = [&["credential.http://127.0.0.1:80.helper", &helper]];
    let said = said_about_paths(&entries, "127.0.0.1", &set, &["auth", "status"]);
    assert!(said.contains("git asks gea about http://127.0.0.1/sub without"), "{said}");
    let said = said_about_paths(&entries, "127.0.0.1", &set, &["doctor"]);
    assert!(!said.contains("no credential helper is set"), "{said}");
    // Beside another tool's helper that gea's reading does find, gea's is found all the same.
    let beside: [&[&str]; 2] =
        [&["credential.helper", "store"], &["credential.http://127.0.0.1:80.helper", &helper]];
    let said = said_about_paths(&entries, "127.0.0.1", &beside, &["auth", "status"]);
    assert!(said.contains("git asks gea about http://127.0.0.1/sub without"), "{said}");
}

/// Bug this prevents: a missing `useHttpPath` reported for an instance no other saved one shares
/// an address with, and missed when gea's helper was one of several git runs (the URL match
/// gives only the last, `store` here); and `doctor` pointing its fix at the selected instance
/// rather than the one that lacks the path.
#[test]
fn a_missing_path_is_reported_for_what_shares_an_address_and_fixed_there() {
    let gea = env!("CARGO_BIN_EXE_gea");
    let helper = format!("!{gea} auth git-credential");
    let base = "http://127.0.0.1:9";
    let sub = host_entry("127.0.0.1:9/sub", &format!("{base}/sub"), "sub-token");
    let root = host_entry("127.0.0.1:9", base, "root-token");

    // Alone on its address, nothing to tell it from.
    let said = said_about_paths(
        std::slice::from_ref(&sub),
        "127.0.0.1:9/sub",
        &[&[&format!("credential.{base}.helper"), &helper]],
        &["auth", "status"],
    );
    assert!(!said.contains("without the repository's path"), "{said}");

    // gea's helper among several: found, and the path reported missing.
    let both = [root.clone(), sub.clone()];
    let set: [&[&str]; 2] =
        [&["--add", "credential.helper", &helper], &["--add", "credential.helper", "store"]];
    let said = said_about_paths(&both, "127.0.0.1:9", &set, &["auth", "status"]);
    assert!(said.contains(&format!("git asks gea about {base}/sub without")), "{said}");

    // auth status for an instance on another address says nothing of this one.
    let other = host_entry("127.0.0.2:9", "http://127.0.0.2:9", "other-token");
    let three = [root.clone(), sub.clone(), other];
    let said =
        said_about_paths(&three, "127.0.0.1:9", &set, &["auth", "status", "--host", "127.0.0.2:9"]);
    assert!(!said.contains("without the repository's path"), "{said}");
    let said =
        said_about_paths(&three, "127.0.0.1:9", &set, &["auth", "status", "--host", "127.0.0.1:9"]);
    assert!(said.contains(&format!("git asks gea about {base}/sub without")), "{said}");

    // doctor, for the selected root: the fix is setup-git for the instance under the prefix.
    let said = said_about_paths(&both, "127.0.0.1:9", &set, &["doctor"]);
    assert!(said.contains(&format!("gea auth setup-git --host {base}/sub")), "{said}");
    // And for that instance itself: its own missing path, fixed for it.
    let said = said_about_paths(&both, "127.0.0.1:9/sub", &set, &["doctor"]);
    assert!(said.contains(&format!("git asks gea about {base}/sub without")), "{said}");
    assert!(said.contains("gea auth setup-git --host 127.0.0.1:9/sub"), "{said}");
}

/// Bug this prevents: on a git older than 2.26, which has no `config --show-scope`, gea's
/// helper read as absent: `doctor` said no helper was set, and a missing `useHttpPath` went
/// unreported. The helpers are read without the option then.
#[cfg(unix)]
#[test]
fn an_old_git_without_show_scope_still_shows_gea_as_the_helper() {
    let real = String::from_utf8(
        gea_testenv::command("sh").args(["-c", "command -v git"]).output().unwrap().stdout,
    )
    .unwrap();
    let stub = tmp();
    let script = format!(
        "#!/bin/sh\nfor a in \"$@\"; do if [ \"$a\" = --show-scope ]; then \
         echo \"error: unknown option \\`show-scope'\" >&2; exit 129; fi; done\nexec {} \"$@\"\n",
        real.trim()
    );
    let git = stub.path().join("git");
    gea_testenv::write_program(&git, script);
    let path = format!("{}:{}", stub.path().display(), std::env::var("PATH").unwrap_or_default());

    let gea = env!("CARGO_BIN_EXE_gea");
    let helper = format!("!{gea} auth git-credential");
    let base = "http://127.0.0.1:9";
    let entries = [
        host_entry("127.0.0.1:9", base, "root-token"),
        host_entry("127.0.0.1:9/sub", &format!("{base}/sub"), "sub-token"),
    ];
    let dir = tmp();
    write_hosts(dir.path(), Some("127.0.0.1:9"), &entries);
    let gitconfig = dir.path().join("gitconfig");
    let ok = gea_testenv::command(real.trim())
        .args(["config", "--file"])
        .arg(&gitconfig)
        .args(["credential.helper", &helper])
        .status()
        .unwrap()
        .success();
    assert!(ok);
    let run = |args: &[&str]| {
        let out = cmd(dir.path())
            .env("PATH", &path)
            .env("HOME", dir.path())
            .env("GIT_CONFIG_GLOBAL", &gitconfig)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .output()
            .expect("runs");
        format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
    };
    let said = run(&["auth", "status"]);
    assert!(said.contains(&format!("git asks gea about {base}/sub without")), "{said}");
    let said = run(&["doctor"]);
    assert!(!said.contains("no credential helper is set"), "{said}");
}

/// A directory holding a `git` that refuses every option in `unknown`, as a git too old to know
/// it does (exit 129), and runs the real git otherwise; and `PATH` with it first.
#[cfg(unix)]
fn older_git(unknown: &[&str]) -> (tempfile::TempDir, String) {
    let real = String::from_utf8(
        gea_testenv::command("sh").args(["-c", "command -v git"]).output().unwrap().stdout,
    )
    .unwrap();
    let checks: String = unknown
        .iter()
        .map(|opt| {
            format!(
                "if [ \"$a\" = {opt} ]; then echo \"error: unknown option \\`{}'\" >&2; \
                 exit 129; fi; ",
                opt.trim_start_matches('-')
            )
        })
        .collect();
    let script =
        format!("#!/bin/sh\nfor a in \"$@\"; do {checks}done\nexec {} \"$@\"\n", real.trim());
    let stub = tmp();
    let git = stub.path().join("git");
    gea_testenv::write_program(&git, script);
    let path = format!("{}:{}", stub.path().display(), std::env::var("PATH").unwrap_or_default());
    (stub, path)
}

/// Bug this prevents: on a git older than 2.18, which has no `config --type`, every check of
/// `useHttpPath` read as "not sent": the helper refused the instance at the root of an address
/// another shares, and setup-git for it always failed. Read with `--bool`, which every git has;
/// a git that fails is not taken for "not sent".
#[cfg(unix)]
#[test]
fn an_old_git_without_config_type_still_sends_the_root_its_token() {
    let (_stub, path) = older_git(&["--type=bool", "--type"]);
    let base = "http://127.0.0.1:9";
    let dir = tmp();
    write_hosts(
        dir.path(),
        Some("127.0.0.1:9"),
        &[
            host_entry("127.0.0.1:9", base, "root-token"),
            host_entry("127.0.0.1:9/sub", &format!("{base}/sub"), "sub-token"),
        ],
    );
    let gea = || {
        let mut c = cmd(dir.path());
        c.env("PATH", &path).env("HOME", dir.path());
        c
    };
    let out = gea().args(["auth", "setup-git", "--host", "127.0.0.1:9"]).output().expect("runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let out = gea()
        .args(["auth", "git-credential", "get"])
        .write_stdin("protocol=http\nhost=127.0.0.1:9\n\n")
        .output()
        .expect("runs");
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        said.contains("password=root-token\n"),
        "{said}{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // A value git cannot read is git's error, said as such, not "not sent".
    let ok = gea_testenv::git()
        .args(["config", "--file"])
        .arg(dir.path().join("gitconfig"))
        .args([&format!("credential.{base}/sub.useHttpPath"), "maybe"])
        .status()
        .expect("git runs")
        .success();
    assert!(ok);
    let out = gea()
        .args(["auth", "git-credential", "get"])
        .write_stdin("protocol=http\nhost=127.0.0.1:9\n\n")
        .output()
        .expect("runs");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
    let why = String::from_utf8_lossy(&out.stderr);
    assert!(why.contains("could not read credential.useHttpPath"), "{why}");
}

/// Bug this prevents: `config get` and `config unset` naming a host over https moving its
/// entry, saved over http, to https: only `config set` writes a setting and may move it.
#[test]
fn reading_or_removing_a_setting_never_moves_a_host_to_https() {
    let (base, _) = recording_host();
    let name = base.trim_start_matches("http://").to_owned();
    let dir = tmp();
    write_hosts(dir.path(), None, &[host_entry(&name, &base, "t")]);
    let https = format!("https://{name}");
    for args in [
        &["config", "get", "ssh_host", "--host", https.as_str()][..],
        &["config", "unset", "ssh_host", "--host", https.as_str()],
    ] {
        let _ = cmd(dir.path()).args(args).output().expect("runs");
        let saved = std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap();
        assert!(saved.contains(&format!("url = \"{base}\"")), "{args:?}: {saved}");
    }
}

/// Bug this prevents: `config set --host https://NAME` moving NAME's saved http address to
/// https silently, and making it the active host on the way. Only the entry's address changes,
/// and that is said.
#[test]
fn setting_a_value_over_https_moves_only_the_address_and_says_so() {
    let dir = tmp();
    let base = "http://127.0.0.1:9";
    write_hosts(dir.path(), None, &[host_entry("127.0.0.1:9", base, "t")]);
    let out = cmd(dir.path())
        .args(["config", "set", "ssh_host", "ssh.example", "--host", "https://127.0.0.1:9"])
        .output()
        .expect("runs");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{said}");
    let saved = std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap();
    assert!(saved.contains("url = \"https://127.0.0.1:9\""), "{saved}");
    assert!(!saved.lines().any(|l| l.starts_with("active =")), "made active: {saved}");
    assert!(said.contains("from http://127.0.0.1:9 to https://127.0.0.1:9"), "{said}");
    // Already https: nothing more said.
    let out = cmd(dir.path())
        .args(["config", "set", "ssh_host", "ssh2.example", "--host", "https://127.0.0.1:9"])
        .output()
        .expect("runs");
    assert!(!String::from_utf8_lossy(&out.stderr).contains("from http://"));
}

/// Bug this prevents: `workflow run FILE -R host/o/r` failing where no git can be run, because
/// asking whether this is a checkout of o/r spawned git: no git is no checkout, and the
/// default branch is the ref, as it was.
#[test]
fn a_workflow_runs_on_the_default_branch_with_no_git_to_ask() {
    let (base, seen) = recording_host();
    let name = base.trim_start_matches("http://").to_owned();
    let dir = tmp();
    write_hosts(dir.path(), Some(&name), &[host_entry(&name, &base, "t")]);
    let no_git = tmp();
    let out = cmd(dir.path())
        .env("PATH", no_git.path())
        .args(["workflow", "run", "ci.yml", "--no-retry", "-R", &format!("{name}/o/r")])
        .output()
        .expect("runs");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!said.to_ascii_lowercase().contains("git"), "{said}");
    assert!(heads(&seen).iter().any(|h| h.starts_with("GET /api/v1/repos/o/r ")), "{said}");
}

/// Bug this prevents: gea's helper set on git's command line or in its environment (`command`
/// scope) answered with advice to run `git config --command …`, which no git has.
#[test]
fn a_helper_set_outside_any_file_gets_advice_git_can_take() {
    let gea = env!("CARGO_BIN_EXE_gea");
    let (base, _) = recording_host_routing(|line| {
        if line.contains("/api/v1/user ") {
            ("200 OK", String::new(), r#"{"id":1,"login":"me"}"#)
        } else {
            ("200 OK", String::new(), "{}")
        }
    });
    let name = base.trim_start_matches("http://").to_owned();
    let dir = tmp();
    write_hosts(dir.path(), Some(&name), &[host_entry(&name, &base, "root-token")]);
    let out = cmd(dir.path())
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", format!("credential.{base}.helper"))
        .env("GIT_CONFIG_VALUE_0", format!("!{gea} auth git-credential"))
        .args(["auth", "login", "--host", &format!("{base}/sub"), "--with-token"])
        .write_stdin("sub-token\n")
        .output()
        .expect("runs");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("in the command git configuration"), "{said}");
    assert!(!said.contains("git config --command"), "{said}");
}

/// Bug this prevents: `ssh -G`, asked whether an SSH remote on an unknown host is an alias for
/// the instance, hanging the command (a `Match exec` that waits, a prompt). It has a few
/// seconds, no stdin and batch mode, and is then taken for no answer.
#[cfg(unix)]
#[test]
fn a_slow_ssh_configuration_never_hangs_a_command() {
    let (base, _) = recording_host();
    let name = base.trim_start_matches("http://").to_owned();
    let dir = tmp();
    write_hosts(dir.path(), Some(&name), &[host_entry(&name, &base, "t")]);
    let stub = tmp();
    let ssh = stub.path().join("ssh");
    gea_testenv::write_program(&ssh, "#!/bin/sh\nsleep 30\n");
    let path = format!("{}:{}", stub.path().display(), std::env::var("PATH").unwrap_or_default());
    let work = tmp();
    let clone = checkout(work.path(), "git@alias-only.invalid:o/r.git");
    let started = std::time::Instant::now();
    let out = cmd(dir.path())
        .current_dir(&clone)
        .env("PATH", &path)
        .args(["pr", "view", "-R", "o/r", "--no-retry"])
        .output()
        .expect("runs");
    let took = started.elapsed();
    assert!(took < std::time::Duration::from_secs(15), "{took:?}");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("not a checkout of o/r"), "{said}");
}

/// Bug this prevents: `ssh -G` run again for every remote naming the same alias, each run up to
/// a few seconds. ssh is asked once per alias for a run.
#[cfg(unix)]
#[test]
fn ssh_is_asked_once_per_alias() {
    let (base, _) = recording_host();
    let name = base.trim_start_matches("http://").to_owned();
    let dir = tmp();
    write_hosts(dir.path(), Some(&name), &[host_entry(&name, &base, "t")]);
    let stub = tmp();
    let log = stub.path().join("asked");
    let ssh = stub.path().join("ssh");
    gea_testenv::write_program(
        &ssh,
        format!(
            "#!/bin/sh
echo \"$@\" >> '{}'
echo 'hostname not-it.invalid'
",
            log.display()
        ),
    );
    let path = format!("{}:{}", stub.path().display(), std::env::var("PATH").unwrap_or_default());
    let work = tmp();
    let clone = checkout(work.path(), "git@alias-only.invalid:o/r.git");
    let ok = gea_testenv::git()
        .args(["remote", "add", "upstream", "git@alias-only.invalid:o/r.git"])
        .current_dir(&clone)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .status()
        .expect("git runs")
        .success();
    assert!(ok);
    let out = cmd(dir.path())
        .current_dir(&clone)
        .env("PATH", &path)
        .args(["pr", "view", "-R", "o/r", "--no-retry"])
        .output()
        .expect("runs");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("not a checkout of o/r"), "{said}");
    let asked = std::fs::read_to_string(&log).unwrap_or_default();
    assert_eq!(asked.lines().count(), 1, "{asked}");
}

/// Bug this prevents: on a git older than 2.22, which has no `branch --show-current`, every
/// checkout read as a detached HEAD, so a command that takes the current branch (`pr view` with
/// no argument) refused for want of one. The branch is read with `symbolic-ref`, which every git
/// has.
#[cfg(unix)]
#[test]
fn an_old_git_without_show_current_still_reads_the_branch() {
    let (_stub, path) = older_git(&["--show-current"]);
    let (base, seen) = recording_host();
    let name = base.trim_start_matches("http://").to_owned();
    let dir = tmp();
    write_hosts(dir.path(), Some(&name), &[host_entry(&name, &base, "t")]);
    let work = tmp();
    let clone = checkout(work.path(), &format!("{base}/o/r.git"));
    let ok = gea_testenv::git()
        .args(["checkout", "-q", "-b", "topic-branch"])
        .current_dir(&clone)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .status()
        .expect("git runs")
        .success();
    assert!(ok);
    let out = cmd(dir.path())
        .current_dir(&clone)
        .env("PATH", &path)
        .args(["pr", "view", "--no-retry"])
        .output()
        .expect("runs");
    // Read as the branch it is: its pull request is looked for, not refused for want of one.
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!said.contains("no branch is checked out"), "{said}");
    let got = heads(&seen);
    assert!(got.iter().any(|h| h.starts_with("GET /api/v1/repos/o/r/pulls")), "{got:?}\n{said}");
}

/// The tests here that run git, run with git's repository variables set, as `git rebase --exec`
/// and a hook set them. Bug this prevents: they changed the repository the variables name.
#[test]
fn the_callers_repository_is_left_alone() {
    gea_testenv::assert_tests_leave_the_callers_repository_alone(&[
        "a_bare_name_with_host_is_pinned_with_the_host",
        "a_user_git_names_who_is_no_login_here_gets_nothing",
        "a_helper_set_under_a_pattern_git_matches_is_found",
        "a_missing_path_is_reported_for_what_shares_an_address_and_fixed_there",
        "a_missing_path_is_said_beside_the_helper_check_and_read_as_git_reads_it",
        "a_guessed_host_is_refused_before_its_session_is_renewed",
        "a_new_pin_clears_every_older_one",
        "completion_and_doctor_ask_no_guessed_instance",
        "local_pull_requests_take_the_checkouts_own_repository_however_named",
        "a_pin_marks_the_remote_that_names_the_repository_on_its_host",
        "a_pin_records_no_host_the_environment_named",
        "a_pin_set_outside_the_checkout_is_said_to_still_apply",
        "a_pin_with_a_host_agrees_with_host_and_its_scheme",
        "a_pin_with_its_host_settles_a_tied_checkout_for_either_instance",
        "a_run_url_needs_no_checkout_that_resolves",
        "a_slow_ssh_configuration_never_hangs_a_command",
        "a_workflow_runs_on_the_default_branch_with_no_git_to_ask",
        "an_environment_user_not_saved_here_does_not_stop_a_command_in_a_checkout",
        "an_https_checkout_never_falls_back_to_its_instance_over_http",
        "an_old_git_without_config_type_still_sends_the_root_its_token",
        "an_old_git_without_show_current_still_reads_the_branch",
        "an_old_git_without_show_scope_still_shows_gea_as_the_helper",
        "conflicting_host_or_repository_sources_are_refused",
        "nothing_names_a_repository_on_a_guessed_instance",
        "saving_an_instance_beside_one_set_up_for_git_keeps_git_answered",
        "setting_up_an_instance_below_the_root_reads_its_own_path_back",
        "setting_up_an_instance_below_the_root_writes_nothing_of_the_roots",
        "setting_up_the_root_has_git_send_the_path_for_the_instances_below_it",
        "ssh_is_asked_once_per_alias",
        "the_credential_helper_does_not_guess_between_instances_on_one_address",
        "the_path_is_sent_only_where_gea_answers_git",
    ]);
}

/// Bug this prevents: git naming a user (`https://bob@host/…`, `credential.username`) and the
/// helper answering with the active login's token, so the push went out as someone else. The
/// user git names is answered with that login's token when it is saved for the host, and with
/// nothing otherwise; never with another user's. An environment token is answered the same way.
#[test]
fn the_credential_helper_answers_only_for_the_user_git_names() {
    let dir = tmp();
    let entry = "[[hosts]]\nname = \"127.0.0.1:9\"\nurl = \"http://127.0.0.1:9\"\n\
                 active_login = \"me\"\n\n[[hosts.logins]]\nuser = \"me\"\ntoken = \"me-token\"\n\n\
                 [[hosts.logins]]\nuser = \"bob\"\ntoken = \"bob-token\"\n\n";
    write_hosts(dir.path(), Some("127.0.0.1:9"), &[entry.to_owned()]);
    let get = |request: &str| {
        let out = cmd(dir.path())
            .args(["auth", "git-credential", "get"])
            .write_stdin(format!("protocol=http\nhost=127.0.0.1:9\n{request}\n"))
            .output()
            .expect("runs");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };
    let said = get("");
    assert!(said.contains("username=me\n") && said.contains("password=me-token\n"), "{said}");
    let said = get("username=bob\n");
    assert!(said.contains("username=bob\n") && said.contains("password=bob-token\n"), "{said}");
    assert_eq!(get("username=eve\n"), "", "answered for a user not saved");
    // Gitea's logins are alike in any case: the saved login answers, under the name it is saved
    // as.
    let said = get("username=BOB\n");
    assert!(said.contains("username=bob\n") && said.contains("password=bob-token\n"), "{said}");
    // A name that stands for nobody, where the token is what counts (`git` from an SSH address,
    // `oauth2` and `x-access-token` that scripts and Gitea write), is answered with the active
    // login.
    for nobody in ["git", "oauth2", "token", "x-access-token", "gea", "OAuth2"] {
        let said = get(&format!("username={nobody}\n"));
        assert!(said.contains("password=me-token\n"), "{nobody}: {said}");
    }

    // An environment token, for an instance with no saved login: only without a user named,
    // or for the user it is answered as.
    let job = tmp();
    let env_get = |request: &str| {
        let out = cmd(job.path())
            .env("GITEA_ACTIONS", "true")
            .env("GITEA_SERVER_URL", "http://127.0.0.1:9")
            .env("GITEA_TOKEN", "job-token")
            .args(["auth", "git-credential", "get"])
            .write_stdin(format!("protocol=http\nhost=127.0.0.1:9\n{request}\n"))
            .output()
            .expect("runs");
        String::from_utf8(out.stdout).unwrap()
    };
    assert!(env_get("").contains("password=job-token\n"));
    assert_eq!(env_get("username=bob\n"), "", "the job's token answered as bob");
}

/// Bug this prevents: settings lost, with success said of each, when a script runs several gea
/// commands that save hosts.toml at once: each wrote back the file as it had read it at its
/// start, so the last undid the others.
#[test]
fn hosts_saved_at_once_are_all_there() {
    let dir = tmp();
    let hosts: String = (0..12)
        .map(|n| format!("[[hosts]]\nname = \"h{n}.test\"\nurl = \"https://h{n}.test\"\n\n"))
        .collect();
    std::fs::write(dir.path().join("hosts.toml"), hosts).unwrap();
    let mut running = Vec::new();
    for n in 0..12 {
        let mut c = std_cmd(dir.path());
        c.args(["config", "set", "ssh_host", &format!("ssh{n}"), "--host", &format!("h{n}.test")]);
        c.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        running.push(c.spawn().expect("gea starts"));
    }
    for mut gea in running {
        assert!(gea.wait().unwrap().success());
    }
    let saved = std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap();
    for n in 0..12 {
        assert!(saved.contains(&format!("ssh_host = \"ssh{n}\"")), "ssh{n} lost:\n{saved}");
    }
}

/// Bug this prevents: `setup-git` for an instance under a path prefix saying git will now
/// authenticate while a setting it did not write (this checkout's) keeps git from sending the
/// path, without which the helper cannot answer for it. Its own address is read back too.
#[test]
fn setting_up_an_instance_below_the_root_reads_its_own_path_back() {
    let dir = tmp();
    let base = "http://127.0.0.1:9";
    let name = "127.0.0.1:9/sub";
    write_hosts(dir.path(), Some(name), &[host_entry(name, &format!("{base}/sub"), "sub-token")]);
    let work = tmp();
    let clone = checkout(work.path(), &format!("{base}/sub/o/r.git"));
    let ok = gea_testenv::git()
        .args(["config", "--local", &format!("credential.{base}/sub.useHttpPath"), "false"])
        .current_dir(&clone)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .status()
        .expect("git runs")
        .success();
    assert!(ok);
    let out = cmd(dir.path())
        .current_dir(&clone)
        .env("HOME", dir.path())
        .args(["auth", "setup-git", "--host", name])
        .output()
        .expect("runs");
    let said = String::from_utf8_lossy(&out.stdout);
    let why = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{said}{why}");
    assert!(!said.contains("git will now authenticate"), "{said}");
    assert!(why.contains(&format!("{base}/sub")), "{why}");
}

/// Bug this prevents: the refusal of a host named over https, saved over http, telling the user
/// to log in to `https://` and the saved name, which need not be the saved address (a path the
/// name leaves out): the login it named was to another instance. It names the saved address,
/// over https, without credentials.
#[test]
fn the_https_remedy_names_the_saved_address() {
    let dir = tmp();
    write_hosts(dir.path(), None, &[host_entry("127.0.0.1:9", "http://127.0.0.1:9/gitea", "t")]);
    let out = cmd(dir.path())
        .args(["api", "user", "--no-retry", "--host", "https://127.0.0.1:9"])
        .output()
        .expect("runs");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{said}");
    assert!(said.contains("auth login --host https://127.0.0.1:9/gitea"), "{said}");
}

/// Bug this prevents: `auth login` while another gea logged the host out losing the new login:
/// it was marked as this run's only after the save that stores it, so that save took it for
/// one the other gea had removed. The login is this run's before anything is saved.
#[test]
fn a_login_made_while_another_gea_logs_the_host_out_is_kept() {
    let dir = tmp();
    let file = dir.path().join("hosts.toml");
    let watched = file.clone();
    let (base, _) = recording_host_routing(move |line| {
        if line.contains("/api/v1/user ") {
            // Another gea logs every login on the host out while this one asks who it is.
            std::fs::write(&watched, "").unwrap();
            ("200 OK", String::new(), r#"{"id":1,"login":"ada"}"#)
        } else {
            ("200 OK", String::new(), "{}")
        }
    });
    let name = base.trim_start_matches("http://").to_owned();
    let entry = format!(
        "[[hosts]]\nname = \"{name}\"\nurl = \"{base}\"\nactive_login = \"ada\"\n\n\
         [[hosts.logins]]\nuser = \"ada\"\ntoken = \"old\"\n\n\
         [[hosts.logins]]\nuser = \"bob\"\ntoken = \"bob-token\"\n\n"
    );
    write_hosts(dir.path(), Some(&name), &[entry]);
    let out = cmd(dir.path())
        .args(["auth", "login", "--host", &base, "--with-token"])
        .write_stdin("new-token\n")
        .output()
        .expect("runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let saved = std::fs::read_to_string(&file).unwrap();
    assert!(saved.contains("new-token"), "the login was lost:\n{saved}");
    assert!(!saved.contains("bob"), "a login the other gea removed came back:\n{saved}");
}

/// Bug this prevents: `auth logout` with hosts.toml a link to a read-only file (one a dotfiles
/// or secrets tool renders) replacing that file all the same, or forgetting the token where it
/// could not record so. It is refused before anything, naming the file, which is left as it was.
#[cfg(unix)]
#[test]
fn a_link_to_a_read_only_hosts_file_is_left_alone() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tmp();
    let managed = tmp();
    write_hosts(
        managed.path(),
        Some("127.0.0.1:9"),
        &[host_entry("127.0.0.1:9", "http://127.0.0.1:9", "t")],
    );
    let target = managed.path().join("hosts.toml");
    let before = std::fs::read_to_string(&target).unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o444)).unwrap();
    std::os::unix::fs::symlink(&target, dir.path().join("hosts.toml")).unwrap();
    std::fs::write(dir.path().join("config.toml"), "credential_store = \"file\"\n").unwrap();
    let out =
        cmd(dir.path()).args(["auth", "logout", "--host", "127.0.0.1:9"]).output().expect("runs");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{said}");
    assert!(said.contains("somebody else's"), "{said}");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), before);
}

/// Bug this prevents: in a checkout whose SSH remote is on a hostname two saved instances share
/// (127.0.0.1 on two ports here), a repository named by a path or without its host taken to the
/// active instance, a guess: `api`, `raw`, `web` and `repo view o/r` asked it. Each is refused,
/// asking nothing; `--host` settles it, and `repo set-default HOST/o/r`, as the refusal says.
#[test]
fn nothing_names_a_repository_on_a_guessed_instance() {
    let (active, active_seen) = recording_host();
    let (other, other_seen) = recording_host();
    let (a, b) = (active.trim_start_matches("http://"), other.trim_start_matches("http://"));
    let dir = tmp();
    write_hosts(dir.path(), Some(a), &[host_entry(a, &active, "t"), host_entry(b, &other, "t")]);
    let work = tmp();
    let clone = checkout(work.path(), "git@127.0.0.1:o/r.git");
    let gea = |args: &[&str]| {
        let out = cmd(dir.path())
            .current_dir(&clone)
            .args(args)
            .arg("--no-retry")
            .output()
            .expect("runs");
        (out.status.success(), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    for args in [
        &["api", "repos/o/r"][..],
        &["api", "-X", "PUT", "user/starred/o/r"],
        &["raw", "repo", "get", "o", "r"],
        // An owner's packages, as the package commands refuse them.
        &["raw", "package", "list-packages", "acme"],
        &["web", "o/r/settings"],
        &["repo", "view", "o/r"],
    ] {
        let (ok, said) = gea(args);
        assert!(!ok, "{args:?}: {said}");
        assert!(said.contains("more than one saved instance"), "{args:?}: {said}");
    }
    let asked = |seen: &Heads| heads(seen).into_iter().filter(|h| h.contains("/repos/")).count();
    assert_eq!(asked(&active_seen), 0, "{:?}", heads(&active_seen));
    assert_eq!(asked(&other_seen), 0, "{:?}", heads(&other_seen));

    // Named with --host, the repository is that instance's.
    let (_, said) = gea(&["--host", b, "api", "repos/o/r"]);
    assert!(asked(&other_seen) > 0, "{said}");
    // Pinned with its host, as the refusal says, it is that instance's from then on.
    let (ok, said) = gea(&["repo", "set-default", &format!("{b}/o/r")]);
    assert!(ok, "{said}");
    let before = asked(&other_seen);
    let _ = gea(&["api", "repos/{owner}/{repo}"]);
    assert!(asked(&other_seen) > before, "{:?}", heads(&other_seen));
    assert_eq!(asked(&active_seen), 0, "{:?}", heads(&active_seen));
}

/// Bug this prevents: `GEA_USER`, which `--help` says selects the login as `--login` does, read
/// only where a repository is resolved, so the request went out with the active login's token.
#[test]
fn gea_user_selects_the_login_as_login_does() {
    let (base, seen) = recording_host();
    let name = base.trim_start_matches("http://").to_owned();
    let entry = format!(
        "[[hosts]]\nname = \"{name}\"\nurl = \"{base}\"\nactive_login = \"me\"\n\n\
         [[hosts.logins]]\nuser = \"me\"\ntoken = \"me-token\"\n\n\
         [[hosts.logins]]\nuser = \"bob\"\ntoken = \"bob-token\"\n\n"
    );
    for var in ["GEA_USER", "GITEA_USER"] {
        let dir = tmp();
        write_hosts(dir.path(), Some(&name), std::slice::from_ref(&entry));
        seen.lock().unwrap().clear();
        let out =
            cmd(dir.path()).env(var, "bob").args(["api", "user", "--no-retry"]).output().unwrap();
        assert!(out.status.success(), "{var}: {}", String::from_utf8_lossy(&out.stderr));
        let got = heads(&seen);
        assert!(
            got.iter().all(|h| h.contains("bob-token") && !h.contains("me-token")),
            "{var}: {got:?}"
        );
    }
}

/// Bug this prevents: `repo set-default HOST/o/r` in a checkout whose SSH remote two saved
/// instances share recording `base` on that remote when HOST was the active instance: a pin
/// that settles nothing, since the remote is still on either. The host is recorded with it, for
/// the active instance as for the other.
#[test]
fn a_pin_with_its_host_settles_a_tied_checkout_for_either_instance() {
    let (active, active_seen) = recording_host();
    let (other, other_seen) = recording_host();
    let (a, b) = (active.trim_start_matches("http://"), other.trim_start_matches("http://"));
    let asked = |seen: &Heads| heads(seen).into_iter().filter(|h| h.contains("/repos/o/r")).count();
    for (pinned, seen) in [(a, &active_seen), (b, &other_seen)] {
        let dir = tmp();
        write_hosts(
            dir.path(),
            Some(a),
            &[host_entry(a, &active, "t"), host_entry(b, &other, "t")],
        );
        let work = tmp();
        let clone = checkout(work.path(), "git@127.0.0.1:o/r.git");
        let gea = |args: &[&str]| {
            let out = cmd(dir.path()).current_dir(&clone).args(args).output().expect("runs");
            (out.status.success(), String::from_utf8_lossy(&out.stderr).into_owned())
        };
        let (ok, said) = gea(&["repo", "set-default", &format!("{pinned}/o/r")]);
        assert!(ok, "{pinned}: {said}");
        let before = asked(seen);
        let (ok, said) = gea(&["api", "repos/{owner}/{repo}", "--no-retry"]);
        assert!(ok, "{pinned}: {said}");
        assert_eq!(asked(seen), before + 1, "{pinned}: {said}");
        // Bug this prevents: `set-default o/r` in the settled checkout pinning `base` on the
        // remote that is on either instance, undoing what settled it, or pinning whichever
        // instance happened to be in use. Refused unless the command names the host (the
        // argument or `--host`; not `GEA_HOST`), and then pinned with it.
        let pinned_now = || {
            let out = gea_testenv::git()
                .args(["config", "--get", "remote.origin.gea-resolved"])
                .current_dir(&clone)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .expect("git runs");
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let (ok, said) = gea(&["repo", "set-default", "o/r"]);
        assert!(!ok && said.contains("more than one saved instance"), "{pinned}: {said}");
        assert_eq!(pinned_now(), format!("{pinned}/o/r"));
        let out = cmd(dir.path())
            .current_dir(&clone)
            .env("GEA_HOST", pinned)
            .args(["repo", "set-default", "o/r"])
            .output()
            .expect("runs");
        assert!(!out.status.success(), "{pinned}: pinned by GEA_HOST");
        assert_eq!(pinned_now(), format!("{pinned}/o/r"));
        let (ok, said) = gea(&["--host", pinned, "repo", "set-default", "o/r"]);
        assert!(ok, "{pinned}: {said}");
        assert_eq!(pinned_now(), format!("{pinned}/o/r"));
    }
}

/// Bug this prevents: a pin for an instance installed under a path (`HOST/gitea`), beside one
/// at the root of the same host, read back as the root one's, so the checkout's requests went
/// there. Pinned by name, from the repository argument or `--host`, it is the path's instance.
#[test]
fn a_pin_for_an_instance_under_a_path_reaches_that_instance() {
    let (root, seen) = recording_host();
    let at = root.trim_start_matches("http://").to_owned();
    let sub = format!("{at}/gitea");
    let dir = tmp();
    write_hosts(
        dir.path(),
        Some(&at),
        &[host_entry(&at, &root, "t"), host_entry(&sub, &format!("{root}/gitea"), "t")],
    );
    let work = tmp();
    let clone = checkout(work.path(), "git@127.0.0.1:o/r.git");
    let gea = |args: &[&str]| {
        let out = cmd(dir.path()).current_dir(&clone).args(args).output().expect("runs");
        (out.status.success(), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    for pin in [
        vec!["repo", "set-default", &format!("{sub}/o/r")],
        vec!["--host", &sub, "repo", "set-default", "o/r"],
    ] {
        let (ok, said) = gea(&pin);
        assert!(ok, "{pin:?}: {said}");
        let before = heads(&seen).len();
        let (ok, said) = gea(&["api", "repos/{owner}/{repo}", "--no-retry"]);
        assert!(ok, "{pin:?}: {said}");
        let asked = heads(&seen)[before..].to_vec();
        assert!(
            asked.iter().any(|h| h.starts_with("GET /gitea/api/v1/repos/o/r ")),
            "{pin:?}: {asked:?}"
        );
    }
}

/// Bug this prevents: `pr list --local` refusing `GEA_REPO` naming the very repository this is
/// a checkout of, as if it were another: the repository's source was asked, not whether the
/// checkout is one of it. Another repository is still refused.
#[test]
fn local_pull_requests_take_the_checkouts_own_repository_however_named() {
    let (base, _) = recording_host_routing(|line| {
        if line.contains("/pulls") {
            ("200 OK", String::new(), "[]")
        } else {
            ("200 OK", String::new(), "{}")
        }
    });
    let name = base.trim_start_matches("http://").to_owned();
    let dir = tmp();
    write_hosts(dir.path(), Some(&name), &[host_entry(&name, &base, "t")]);
    let work = tmp();
    let clone = checkout(work.path(), &format!("{base}/o/r.git"));
    let run = |repo: &str| {
        cmd(dir.path())
            .current_dir(&clone)
            .env("GEA_REPO", repo)
            .args(["pr", "list", "--local", "--no-retry"])
            .output()
            .expect("runs")
    };
    let out = run("o/r");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let out = run("other/repo");
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--local"));
}

/// Bug this prevents: `repo set-default` clearing the other remotes' pins with `--local` while
/// one of them was set outside the checkout (in the global git config), which `--local` cannot
/// clear and which still wins when its remote ranks higher: the new pin said nothing of it. It
/// is said, naming the key.
#[test]
fn a_pin_set_outside_the_checkout_is_said_to_still_apply() {
    let (base, _) = recording_host();
    let name = base.trim_start_matches("http://").to_owned();
    let dir = tmp();
    write_hosts(dir.path(), Some(&name), &[host_entry(&name, &base, "t")]);
    let ok = gea_testenv::git()
        .args(["config", "--file"])
        .arg(dir.path().join("gitconfig"))
        .args(["remote.upstream.gea-resolved", "x/y"])
        .status()
        .expect("git runs")
        .success();
    assert!(ok);
    let work = tmp();
    let clone = checkout(work.path(), &format!("{base}/o/r.git"));
    let ok = gea_testenv::git()
        .args(["remote", "add", "upstream", &format!("{base}/x/y.git")])
        .current_dir(&clone)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .status()
        .expect("git runs")
        .success();
    assert!(ok);
    let out = cmd(dir.path())
        .current_dir(&clone)
        .args(["--host", &name, "repo", "set-default", "o/r"])
        .output()
        .expect("runs");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("remote.upstream.gea-resolved"), "{said}");
    // Where it is set, as git says: its scope, its file, and the command for that scope.
    let file = dir.path().join("gitconfig");
    assert!(said.contains(&file.display().to_string()), "{said}");
    assert!(said.contains("git config --global --unset remote.upstream.gea-resolved"), "{said}");
}

/// Bug this prevents: `auth status` with `GEA_USER` naming no login on several hosts saying
/// the same note once per host. It is said once, naming every host where it is no login.
#[test]
fn auth_status_says_the_environment_users_note_once() {
    let dir = tmp();
    write_hosts(
        dir.path(),
        Some("127.0.0.1:9"),
        &[
            host_entry("127.0.0.1:9", "http://127.0.0.1:9", "t"),
            host_entry("127.0.0.1:8", "http://127.0.0.1:8", "t"),
        ],
    );
    let out = cmd(dir.path()).env("GEA_USER", "nobody").args(["auth", "status"]).output().unwrap();
    let why = String::from_utf8_lossy(&out.stderr);
    assert_eq!(why.matches("GEA_USER names nobody").count(), 1, "{why}");
    assert!(why.contains("127.0.0.1:9") && why.contains("127.0.0.1:8"), "{why}");
}

/// Bug this prevents: a command on a host only guessed (the checkout's remote on either of two
/// saved instances) refused only after the runtime had read its credential, renewing an expired
/// OAuth session on the guessed instance and saving it. Nothing is read, renewed or sent first.
#[test]
fn a_guessed_host_is_refused_before_its_session_is_renewed() {
    let (renewer, renewals) = recording_host();
    let (active, active_seen) = recording_host();
    let (other, _) = recording_host();
    let (a, b) = (active.trim_start_matches("http://"), other.trim_start_matches("http://"));
    let session = format!(
        concat!(
            r#"{{"v":1,"kind":"oauth2","access_token":"at","refresh_token":"rt","#,
            r#""expires_at":"2000-01-01T00:00:00Z","#,
            r#""client_id":"a4792ccc-144e-407e-86c9-5e7d8d9c3269","#,
            r#""token_endpoint":"{}/login/oauth/access_token"}}"#,
        ),
        renewer
    );
    let entry = format!(
        "[[hosts]]\nname = \"{a}\"\nurl = \"{active}\"\nactive_login = \"me\"\n\
         credential_store = \"file\"\n\n[[hosts.logins]]\nuser = \"me\"\nkind = \"oauth2\"\n\
         token = '{session}'\n\n"
    );
    let dir = tmp();
    write_hosts(dir.path(), Some(a), &[entry, host_entry(b, &other, "t")]);
    let work = tmp();
    let clone = checkout(work.path(), "git@127.0.0.1:o/r.git");
    let out = cmd(dir.path())
        .current_dir(&clone)
        .args(["issue", "list", "--no-retry"])
        .output()
        .expect("runs");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && said.contains("more than one saved instance"), "{said}");
    assert!(heads(&renewals).is_empty(), "renewed on a guessed host: {:?}", heads(&renewals));
    assert!(heads(&active_seen).is_empty(), "{:?}", heads(&active_seen));
}

/// Bug this prevents: the credential helper renewing an OAuth session that another gea logged
/// out while the renewal was in flight, and then handing git the old token anyway, a credential
/// of a login that is gone. Nothing is answered.
#[test]
fn the_helper_answers_nothing_for_a_login_logged_out_during_its_renewal() {
    let dir = tmp();
    let path = dir.path().join("hosts.toml");
    let path_for_server = path.clone();
    let (base, _) = recording_host_routing(move |line| {
        if line.starts_with("POST /login/oauth/access_token") {
            // Another gea logs the login out while the renewal is in flight.
            let text = std::fs::read_to_string(&path_for_server).unwrap_or_default();
            let cut = text.find("[[hosts.logins]]").unwrap_or(text.len());
            let _ = std::fs::write(&path_for_server, &text[..cut]);
            (
                "200 OK",
                String::new(),
                r#"{"access_token":"new","refresh_token":"rt2","token_type":"bearer","expires_in":3600}"#,
            )
        } else {
            ("200 OK", String::new(), "{}")
        }
    });
    let name = base.trim_start_matches("http://").to_owned();
    let session = format!(
        concat!(
            r#"{{"v":1,"kind":"oauth2","access_token":"old","refresh_token":"rt","#,
            r#""expires_at":"2000-01-01T00:00:00Z","#,
            r#""client_id":"a4792ccc-144e-407e-86c9-5e7d8d9c3269","#,
            r#""token_endpoint":"{}/login/oauth/access_token"}}"#,
        ),
        base
    );
    let entry = format!(
        "[[hosts]]\nname = \"{name}\"\nurl = \"{base}\"\nactive_login = \"me\"\n\
         credential_store = \"file\"\n\n[[hosts.logins]]\nuser = \"me\"\nkind = \"oauth2\"\n\
         token = '{session}'\n\n"
    );
    write_hosts(dir.path(), Some(&name), &[entry]);
    let out = cmd(dir.path())
        .env("GEA_CREDENTIAL_STORE", "file")
        .args(["auth", "git-credential", "get"])
        .write_stdin(format!("protocol=http\nhost={name}\n\n"))
        .output()
        .expect("runs");
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(!said.contains("password="), "answered: {said}");
}

/// Bug this prevents: shell completion and `gea doctor` in a checkout whose remote may be on
/// either of two saved instances asking the one in use, a guess: completion offered another
/// instance's issues, doctor checked a repository that may not be this one. Completion offers
/// nothing, doctor says why, and neither asks either instance anything.
#[test]
fn completion_and_doctor_ask_no_guessed_instance() {
    let (active, active_seen) = recording_host();
    let (other, other_seen) = recording_host();
    let (a, b) = (active.trim_start_matches("http://"), other.trim_start_matches("http://"));
    let dir = tmp();
    write_hosts(dir.path(), Some(a), &[host_entry(a, &active, "t"), host_entry(b, &other, "t")]);
    let work = tmp();
    let clone = checkout(work.path(), "git@127.0.0.1:o/r.git");
    let out = cmd(dir.path())
        .current_dir(&clone)
        .env("GEA_COMPLETE", "bash")
        .env("_CLAP_COMPLETE_INDEX", "3")
        .env("_CLAP_IFS", "\n")
        .args(["--", "gea", "issue", "view", ""])
        .output()
        .expect("runs");
    let offered = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        heads(&active_seen).is_empty(),
        "completion asked: {:?} {offered}",
        heads(&active_seen)
    );
    let out = cmd(dir.path()).current_dir(&clone).args(["doctor"]).output().expect("runs");
    let said =
        format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(said.contains("more than one saved instance"), "{said}");
    assert!(heads(&active_seen).is_empty(), "{:?}", heads(&active_seen));
    assert!(heads(&other_seen).is_empty(), "{:?}", heads(&other_seen));
}

/// Bug this prevents: `GEA_USER` set in a CI job whose instance is known only from the
/// environment (no saved login at all) failing every command as an unknown login, where the
/// job's token was the answer. The variable selects among saved logins; with none, the
/// environment's token is used, for requests, `auth token` and the credential helper alike.
#[test]
fn gea_user_on_a_host_with_no_saved_login_uses_the_jobs_token() {
    let (base, seen) = recording_host();
    let host = base.trim_start_matches("http://").to_owned();
    let dir = tmp();
    let job = |c: &mut Command| {
        c.env("GITEA_ACTIONS", "true")
            .env("GITEA_SERVER_URL", &base)
            .env("GITEA_TOKEN", "job-token")
            .env("GEA_USER", "bot");
    };
    let mut api = cmd(dir.path());
    job(&mut api);
    let out = api.args(["api", "user", "--no-retry"]).output().expect("runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(heads(&seen).iter().any(|h| h.contains("job-token")), "{:?}", heads(&seen));
    let mut token = cmd(dir.path());
    job(&mut token);
    let out = token.args(["auth", "token"]).output().expect("runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("job-token"));
    let mut helper = cmd(dir.path());
    job(&mut helper);
    let out = helper
        .args(["auth", "git-credential", "get"])
        .write_stdin(format!("protocol=http\nhost={host}\n\n"))
        .output()
        .expect("runs");
    assert!(String::from_utf8_lossy(&out.stdout).contains("password=job-token\n"));
}

/// Bug this prevents: git asking for one user's credential while `--login` selects another
/// answered with nothing and no word why, so git asked for a password with no hint of the
/// conflict: it is said, where git shows a helper's stderr. And `GEA_USER` (a preference set in
/// a shell for every command) refusing the saved login git names in the URL: the name git sends
/// wins over it; only `--login` is a hard choice.
#[test]
fn the_credential_helper_says_when_git_names_another_user_than_the_one_selected() {
    let dir = tmp();
    let entry = "[[hosts]]\nname = \"127.0.0.1:9\"\nurl = \"http://127.0.0.1:9\"\n\
                 active_login = \"me\"\n\n[[hosts.logins]]\nuser = \"me\"\ntoken = \"me-token\"\n\n\
                 [[hosts.logins]]\nuser = \"bob\"\ntoken = \"bob-token\"\n\n";
    write_hosts(dir.path(), Some("127.0.0.1:9"), &[entry.to_owned()]);
    for var in ["GEA_USER", "GITEA_USER", "GITEA_CLI_USER"] {
        let out = cmd(dir.path())
            .env(var, "me")
            .args(["auth", "git-credential", "get"])
            .write_stdin("protocol=http\nhost=127.0.0.1:9\nusername=bob\n\n")
            .output()
            .expect("runs");
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(said.contains("password=bob-token\n"), "{var}: {said}");
    }
    let out = cmd(dir.path())
        .args(["--login", "me", "auth", "git-credential", "get"])
        .write_stdin("protocol=http\nhost=127.0.0.1:9\nusername=bob\n\n")
        .output()
        .expect("runs");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
    let why = String::from_utf8_lossy(&out.stderr);
    assert!(why.contains("bob") && why.contains("--login selects me"), "{why}");
}

/// Bug this prevents: `repo set-default HOST/o/r` recording `base` on the first remote naming o/r
/// (an SSH `origin` two saved instances share) though the remote that names it on HOST alone was
/// another (`mirror`, which `origin` outranks): the pin still settled nothing. `base` goes on the remote that matched.
#[test]
fn a_pin_marks_the_remote_that_names_the_repository_on_its_host() {
    let (active, _) = recording_host();
    let (other, _) = recording_host();
    let (a, b) = (active.trim_start_matches("http://"), other.trim_start_matches("http://"));
    let dir = tmp();
    write_hosts(dir.path(), Some(a), &[host_entry(a, &active, "t"), host_entry(b, &other, "t")]);
    let work = tmp();
    let clone = checkout(work.path(), "git@127.0.0.1:o/r.git");
    let git = |args: &[&str]| {
        let out = gea_testenv::git()
            .args(args)
            .current_dir(&clone)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("git runs");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    git(&["remote", "add", "mirror", &format!("{active}/o/r.git")]);
    let out = cmd(dir.path())
        .current_dir(&clone)
        .args(["repo", "set-default", &format!("{a}/o/r")])
        .output()
        .expect("runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(git(&["config", "--get", "remote.mirror.gea-resolved"]), "base");
    assert_eq!(git(&["config", "--get", "remote.origin.gea-resolved"]), "");
}

/// Bug this prevents: the helper answering with another login's token when git names a user
/// no login here has, on a guess that the name came from a stray `credential.username` rather
/// than the remote's URL: git sends the name alike from either, and every way to tell them apart
/// (a percent-encoded URL, `insteadOf`, a URL on the command line, a submodule's) guessed wrong
/// somewhere. A name no login here has is answered with nothing, whatever set it, and said
/// without the name (it may be a token), with how to unset a global `credential.username`.
#[test]
fn a_user_git_names_who_is_no_login_here_gets_nothing() {
    let dir = tmp();
    write_hosts(
        dir.path(),
        Some("127.0.0.1:9"),
        &[host_entry("127.0.0.1:9", "http://127.0.0.1:9", "me-token")],
    );
    let ok = gea_testenv::git()
        .args(["config", "--file"])
        .arg(dir.path().join("gitconfig"))
        .args(["credential.username", "jdoe"])
        .status()
        .expect("git runs")
        .success();
    assert!(ok);
    let plain = tmp();
    let plain = checkout(plain.path(), "http://127.0.0.1:9/o/r.git");
    let get = |request: &str| {
        let out = cmd(dir.path())
            .current_dir(&plain)
            .env("HOME", dir.path())
            .args(["auth", "git-credential", "get"])
            .write_stdin(format!("protocol=http\nhost=127.0.0.1:9\n{request}\n"))
            .output()
            .expect("runs");
        (
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    // A global `credential.username` naming nobody saved here: nothing, and how to fix it.
    let (said, why) = get("username=jdoe\n");
    assert_eq!(said, "", "{why}");
    assert!(why.contains("no login") && !why.contains("jdoe"), "{why}");
    assert!(why.contains("git config --global --unset credential.username"), "{why}");
    // A token-shaped name is never echoed.
    let token = "9f8e7d6c5b4a39281706f5e4d3c2b1a0f9e8d7c6";
    let (said, why) = get(&format!("username={token}\n"));
    assert_eq!(said, "");
    assert!(!why.contains(token) && why.contains("no login"), "{why}");
    // No name at all is the host's own login, as before.
    let (said, why) = get("");
    assert!(said.contains("password=me-token\n"), "{said}{why}");
}

/// Bug this prevents: `GEA_USER` selecting the login every command uses but not the one
/// `auth logout` acts on, so `GEA_USER=bob gea auth logout` logged out the active login instead;
/// and the environment's pick unsaid. Logout selects as every command does and names the login,
/// `--yes` or not; `auth status` marks the login the environment selects. `auth switch` is a
/// choice made there, by `--login` or the question, never by `GEA_USER`.
#[test]
fn the_environment_user_selects_the_login_logout_acts_on_and_status_shows() {
    let dir = tmp();
    let entry = "[[hosts]]\nname = \"127.0.0.1:9\"\nurl = \"http://127.0.0.1:9\"\n\
                 active_login = \"me\"\ncredential_store = \"file\"\n\n\
                 [[hosts.logins]]\nuser = \"me\"\ntoken = \"me-token\"\n\n\
                 [[hosts.logins]]\nuser = \"bob\"\ntoken = \"bob-token\"\n\n";
    write_hosts(dir.path(), Some("127.0.0.1:9"), &[entry.to_owned()]);
    let out = cmd(dir.path())
        .env("GEA_USER", "BOB")
        .args(["auth", "switch", "--host", "127.0.0.1:9"])
        .output()
        .expect("runs");
    assert!(!out.status.success(), "switched by GEA_USER");
    let hosts = std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap();
    assert!(hosts.contains("active_login = \"me\""), "{hosts}");
    let out = cmd(dir.path()).env("GEA_USER", "BOB").args(["auth", "status"]).output().unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    let bob = said.split("account bob").nth(1).unwrap_or_default();
    assert!(bob.contains("Selected by GEA_USER"), "{said}");
    // Naming nobody saved there, the variable is said to be passed over, as every command says.
    let out = cmd(dir.path()).env("GEA_USER", "nobody").args(["auth", "status"]).output().unwrap();
    let why = String::from_utf8_lossy(&out.stderr);
    assert!(why.contains("GEA_USER names nobody"), "{why}");
    let out = cmd(dir.path())
        .env("GEA_USER", "me")
        .args(["auth", "logout", "--host", "127.0.0.1:9", "--yes"])
        .output()
        .expect("runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let note = String::from_utf8_lossy(&out.stderr);
    assert!(note.contains("GEA_USER selects me"), "{note}");
    let hosts = std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap();
    assert!(!hosts.contains("me-token") && hosts.contains("bob-token"), "{hosts}");
}

/// `hosts.toml`'s lock in `dir`, held until dropped, as another gea saving it holds it: a login
/// run meanwhile waits for it, then gives up, its save refused.
fn hold_the_hosts_lock(dir: &std::path::Path) -> std::fs::File {
    let lock = std::fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(".hosts.toml.lock"))
        .unwrap();
    lock.lock().unwrap();
    lock
}

/// The value of `name` in `url`'s query, `%XX` decoded.
fn query_value(url: &str, name: &str) -> String {
    let raw = url
        .split(['?', '&'])
        .find_map(|kv| kv.strip_prefix(&format!("{name}=")))
        .unwrap_or_else(|| panic!("no {name} in {url}"));
    let mut out = Vec::new();
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() + 1 {
            out.push(u8::from_str_radix(&raw[i + 1..i + 3], 16).unwrap());
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

/// Bug this prevents: a web login whose first save, the one that stores the OAuth session, was
/// refused, saying nothing of the session the instance had just granted: it stayed on the
/// server, saved nowhere. Through the whole login: the authorize URL, the browser's reply, the
/// exchange, and a save that cannot take the lock.
#[test]
fn a_web_login_whose_save_is_refused_says_where_to_revoke_the_session() {
    use std::io::{BufRead, BufReader, Read, Write};
    let (base, _) = recording_host_routing(|line| {
        if line.starts_with("POST /login/oauth/access_token") {
            (
                "200 OK",
                String::new(),
                r#"{"access_token":"at","refresh_token":"rt","token_type":"bearer","expires_in":3600}"#,
            )
        } else if line.starts_with("GET /api/v1/user ") {
            ("200 OK", String::new(), r#"{"id":1,"login":"ada"}"#)
        } else {
            ("404 Not Found", String::new(), "{}")
        }
    });
    let name = base.trim_start_matches("http://").to_owned();
    let dir = tmp();
    write_hosts(dir.path(), Some(&name), &[host_entry(&name, &base, "me-token")]);
    let lock = hold_the_hosts_lock(dir.path());
    let mut child = std_cmd(dir.path())
        .env("GEA_CREDENTIAL_STORE", "file")
        .args(["auth", "login", "--host", &name, "--web", "--timeout", "30"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("runs");
    // The authorize URL, wherever it is printed; then the browser's reply to the callback.
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let said = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    for stream in [
        Box::new(child.stdout.take().unwrap()) as Box<dyn Read + Send>,
        Box::new(child.stderr.take().unwrap()),
    ] {
        let (tx, said) = (tx.clone(), said.clone());
        std::thread::spawn(move || {
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                said.lock().unwrap().push_str(&format!("{line}\n"));
                if let Some(at) = line.find("http") {
                    let url = line[at..].split_whitespace().next().unwrap_or_default().to_owned();
                    if url.contains("redirect_uri=") {
                        let _ = tx.send(url);
                    }
                }
            }
        });
    }
    let url = rx.recv_timeout(std::time::Duration::from_secs(20)).expect("the authorize URL");
    let (callback, state) = (query_value(&url, "redirect_uri"), query_value(&url, "state"));
    let at = callback.trim_start_matches("http://");
    let mut browser = std::net::TcpStream::connect(at).unwrap();
    write!(
        browser,
        "GET /?code=c0de&state={state} HTTP/1.1\r\nHost: {at}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let _ = browser.read_to_end(&mut Vec::new());
    let status = child.wait().unwrap();
    drop(lock);
    let said = said.lock().unwrap().clone();
    assert!(!status.success(), "{said}");
    assert!(
        said.contains("saved nowhere") && said.contains("/user/settings/applications"),
        "{said}"
    );
    assert!(said.contains("auth login --web"), "{said}");
}

/// Bug this prevents: `--create-token` saying the token it made "now exists" and to remove it
/// whatever had happened to the save, even where the save that stores it had gone through. Said
/// as it is: a token saved nowhere, to remove or log in again.
#[test]
fn a_created_token_whose_save_is_refused_is_said_saved_nowhere() {
    let (base, _) = recording_host_routing(|line| {
        if line.starts_with("POST /api/v1/users/ada/tokens") {
            ("201 Created", String::new(), r#"{"id":7,"name":"gea-test","sha1":"minted"}"#)
        } else if line.starts_with("GET /api/v1/user ") {
            ("200 OK", String::new(), r#"{"id":1,"login":"ada"}"#)
        } else {
            ("404 Not Found", String::new(), "{}")
        }
    });
    let name = base.trim_start_matches("http://").to_owned();
    let dir = tmp();
    write_hosts(dir.path(), Some(&name), &[host_entry(&name, &base, "me-token")]);
    let lock = hold_the_hosts_lock(dir.path());
    let out = cmd(dir.path())
        .env("GEA_CREDENTIAL_STORE", "file")
        .args(["--login", "ada", "auth", "login", "--host", &name, "--with-password"])
        .args(["--create-token", "--token-name", "gea-test"])
        .write_stdin("s3cret\n")
        .output()
        .expect("runs");
    drop(lock);
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{said}");
    assert!(said.contains("gea-test") && said.contains("saved nowhere"), "{said}");
    assert!(said.contains("user token delete"), "{said}");
}

/// Bug this prevents: `GEA_USER`, set in a shell for one instance, failing every command on
/// another where no login has that name. The environment's user selects among saved logins; one
/// that is not saved there leaves the active login, with a note. `--login` stays a hard error.
#[test]
fn an_environment_user_not_saved_here_leaves_the_active_login() {
    let (base, seen) = recording_host();
    let name = base.trim_start_matches("http://").to_owned();
    let dir = tmp();
    write_hosts(dir.path(), Some(&name), &[host_entry(&name, &base, "me-token")]);
    let out = cmd(dir.path())
        .env("GEA_USER", "bob")
        .args(["api", "user", "--no-retry"])
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{said}");
    assert!(heads(&seen).iter().all(|h| h.contains("me-token")), "{:?}", heads(&seen));
    assert!(said.contains("GEA_USER") && said.contains("bob"), "{said}");
    // Naming the login used in its place, as the host saves it.
    assert!(said.contains("using its own login me"), "{said}");
    let out =
        cmd(dir.path()).args(["--login", "bob", "api", "user", "--no-retry"]).output().unwrap();
    assert!(!out.status.success());
}

/// Bug this prevents: `GEA_USER` naming no login on the host, which the runtime passes over for
/// the host's own login (or a CI job's token), still failing every command in a checkout, since
/// resolving the repository took the variable as hard as `--login`. Both read it alike.
#[test]
fn an_environment_user_not_saved_here_does_not_stop_a_command_in_a_checkout() {
    let (base, seen) = recording_routing_pulls();
    let name = base.trim_start_matches("http://").to_owned();
    // A host with another saved login, and one known only from a CI job's environment.
    for saved in [true, false] {
        let dir = tmp();
        if saved {
            write_hosts(dir.path(), Some(&name), &[host_entry(&name, &base, "me-token")]);
        }
        let work = tmp();
        let clone = checkout(work.path(), &format!("{base}/o/r.git"));
        let mut c = cmd(dir.path());
        c.current_dir(&clone).env("GEA_USER", "bob");
        if !saved {
            c.env("GITEA_ACTIONS", "true")
                .env("GITEA_SERVER_URL", &base)
                .env("GITEA_TOKEN", "job-token");
        }
        let out = c.args(["pr", "list", "--no-retry"]).output().expect("runs");
        assert!(out.status.success(), "saved {saved}: {}", String::from_utf8_lossy(&out.stderr));
    }
    assert!(heads(&seen).iter().any(|h| h.contains("/repos/o/r/pulls")), "{:?}", heads(&seen));
}

/// A loopback server answering every list with `[]` and anything else with `{}`.
fn recording_routing_pulls() -> (String, Heads) {
    recording_host_routing(|line| {
        if line.contains("/pulls") {
            ("200 OK", String::new(), "[]")
        } else {
            ("200 OK", String::new(), "{}")
        }
    })
}

/// Bug this prevents: `repo set-default` writing its pin on one remote while an older pin on a
/// higher-ranked remote (`upstream`) stayed, and won: the pin just set did nothing. Every other
/// remote's pin is cleared first, as `--unset` clears them.
#[test]
fn a_new_pin_clears_every_older_one() {
    let (base, _) = recording_host();
    let name = base.trim_start_matches("http://").to_owned();
    let dir = tmp();
    write_hosts(dir.path(), Some(&name), &[host_entry(&name, &base, "t")]);
    let work = tmp();
    let clone = checkout(work.path(), &format!("{base}/o/r.git"));
    let git = |args: &[&str]| {
        let out = gea_testenv::git()
            .args(args)
            .current_dir(&clone)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("git runs");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    git(&["remote", "add", "upstream", &format!("{base}/x/y.git")]);
    git(&["config", "remote.upstream.gea-resolved", "base"]);
    for pin in ["o/r", &format!("{name}/o/r")] {
        git(&["config", "remote.upstream.gea-resolved", "base"]);
        let out = cmd(dir.path())
            .current_dir(&clone)
            .args(["repo", "set-default", pin])
            .output()
            .unwrap();
        assert!(out.status.success(), "{pin}: {}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(git(&["config", "--get", "remote.upstream.gea-resolved"]), "", "{pin}");
        let out = cmd(dir.path())
            .current_dir(&clone)
            .args(["repo", "set-default", "--view"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "o/r", "{pin}");
    }
}

/// Bug this prevents: `repo set-default` with a host in the repository and another in `--host`
/// recording the repository's without a word, and one named over https recorded for an instance
/// saved over plain http. Both are refused, as every other repository argument refuses them.
#[test]
fn a_pin_with_a_host_agrees_with_host_and_its_scheme() {
    let (active, _) = recording_host();
    let (other, _) = recording_host();
    let (a, b) = (active.trim_start_matches("http://"), other.trim_start_matches("http://"));
    let dir = tmp();
    write_hosts(dir.path(), Some(a), &[host_entry(a, &active, "t"), host_entry(b, &other, "t")]);
    let work = tmp();
    let clone = checkout(work.path(), &format!("{active}/o/r.git"));
    let pin = |args: &[&str]| {
        let out = cmd(dir.path()).current_dir(&clone).args(args).output().expect("runs");
        (out.status.success(), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    let (ok, said) = pin(&["--host", a, "repo", "set-default", &format!("{b}/o/r")]);
    assert!(!ok, "{said}");
    let (ok, said) = pin(&["repo", "set-default", &format!("https://{b}/o/r")]);
    assert!(!ok && said.contains("plain http"), "{said}");
}

/// Bug this prevents: the credential helper saying `GEA_USER` was passed over when it played no
/// part: git named the user itself, whose token answered. The note is said only when the host's
/// own login answers in its place.
#[test]
fn the_helper_says_gea_user_was_passed_over_only_when_it_was() {
    let dir = tmp();
    write_hosts(
        dir.path(),
        Some("127.0.0.1:9"),
        &[host_entry("127.0.0.1:9", "http://127.0.0.1:9", "me-token")],
    );
    let get = |request: &str| {
        let out = cmd(dir.path())
            .env("GEA_USER", "bob")
            .args(["auth", "git-credential", "get"])
            .write_stdin(format!("protocol=http\nhost=127.0.0.1:9\n{request}\n"))
            .output()
            .expect("runs");
        (
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let (said, why) = get("username=me\n");
    assert!(said.contains("password=me-token\n"), "{said}");
    assert!(!why.contains("GEA_USER"), "{why}");
    let (said, why) = get("");
    assert!(said.contains("password=me-token\n"), "{said}");
    assert!(why.contains("GEA_USER"), "{why}");
}

/// Bug this prevents: `repo set-default --host H NAME` pinning the bare name completed with the
/// user's login but without `H`, so a checkout on two instances still guessed which one. A
/// name `--host` completes is pinned with that host, as `H/OWNER/NAME` is.
#[test]
fn a_bare_name_with_host_is_pinned_with_the_host() {
    let (base, _) = recording_host_routing(|line| {
        if line.starts_with("GET /api/v1/user ") {
            ("200 OK", String::new(), r#"{"id":1,"login":"me"}"#)
        } else {
            ("200 OK", String::new(), "{}")
        }
    });
    let name = base.trim_start_matches("http://").to_owned();
    let dir = tmp();
    write_hosts(dir.path(), Some(&name), &[host_entry(&name, &base, "t")]);
    let work = tmp();
    let clone = checkout(work.path(), "git@work-forge:whatever/thing.git");
    let out = cmd(dir.path())
        .current_dir(&clone)
        .args(["--host", &name, "repo", "set-default", "thing"])
        .output()
        .expect("runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let pinned = gea_testenv::git()
        .args(["config", "--get", "remote.origin.gea-resolved"])
        .current_dir(&clone)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("git runs");
    assert_eq!(String::from_utf8_lossy(&pinned.stdout).trim(), format!("{name}/me/thing"));
}

/// Bug this prevents: `repo set-default o/r` with `GEA_HOST` in the environment recording the
/// variable's instance in the checkout's pin, where it stays when the variable is gone. A host
/// is recorded only when the repository or `--host` names one.
#[test]
fn a_pin_records_no_host_the_environment_named() {
    let (base, _) = recording_host();
    let name = base.trim_start_matches("http://").to_owned();
    let dir = tmp();
    write_hosts(dir.path(), Some(&name), &[host_entry(&name, &base, "t")]);
    let work = tmp();
    let clone = checkout(work.path(), "git@work-forge:whatever/thing.git");
    let out = cmd(dir.path())
        .current_dir(&clone)
        .env("GEA_HOST", &name)
        .args(["repo", "set-default", "o/r"])
        .output()
        .expect("runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let pinned = gea_testenv::git()
        .args(["config", "--get", "remote.origin.gea-resolved"])
        .current_dir(&clone)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("git runs");
    assert_eq!(String::from_utf8_lossy(&pinned.stdout).trim(), "o/r");
}
