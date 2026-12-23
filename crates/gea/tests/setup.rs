//! The setup surface, driven as a process: `auth`, `config`, `alias`, `completion`, `status`.
//!
//! Everything here runs the real executable, because the properties under test are properties of a
//! *process*: the mode of a file it wrote, which stream a secret did or did not reach, the exit
//! code, and — for the alias loop — that it terminates at all. None of those is observable from a
//! unit test.
//!
//! Nothing here touches the network. Where a host is configured it is deliberately one nothing
//! answers on, or one with no credential at all, so the interesting assertion is reached before a
//! socket would be.

use std::path::Path;
use std::time::Duration;

use assert_cmd::Command;
use predicates::prelude::PredicateBooleanExt;
use predicates::str::contains;

/// A token that is easy to grep for and obviously not real.
const PLANTED_TOKEN: &str = "f1cc0nly-planted-token-9d2b7a4e";

/// Every environment variable that could otherwise leak the developer's own setup — or their real
/// keyring — into a test.
///
/// `GEA_CREDENTIAL_STORE=file` is not laziness: without it these tests would probe the developer's
/// login keyring, which is both slow and rude.
fn cmd(dir: &Path) -> Command {
    let mut c = Command::from_std(gea_testenv::command(env!("CARGO_BIN_EXE_gea")));
    // Never the checkout the tests are run from: a command could act on it and its remotes.
    c.current_dir(dir);
    c.env("GEA_CONFIG_DIR", dir)
        .env("GEA_CREDENTIAL_STORE", "file")
        .env("GEA_PROMPT_DISABLED", "1")
        .env("NO_COLOR", "1")
        .env_remove("GEA_HOST")
        .env_remove("GITEA_HOST")
        .env_remove("GEA_TOKEN")
        .env_remove("GITEA_TOKEN")
        .env_remove("GEA_USER")
        .env_remove("GITEA_USER")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("GEA_FORCE_TTY")
        .env_remove("CLICOLOR_FORCE");
    c.timeout(Duration::from_secs(30));
    c
}

/// The same, but pretending stdout is an 80-column terminal, so the human renderers run.
fn tty(dir: &Path) -> Command {
    let mut c = cmd(dir);
    c.env("GEA_FORCE_TTY", "80");
    c
}

fn tmp() -> tempfile::TempDir {
    tempfile::tempdir().expect("a temporary directory")
}

/// A `hosts.toml` naming one host and one login, with the token in the file store.
///
/// Port 1 is used deliberately: nothing listens there, so any test that got as far as a request
/// would fail loudly rather than silently talking to something.
fn with_file_token(dir: &Path) {
    std::fs::write(
        dir.join("hosts.toml"),
        format!(
            "active = \"localhost:1\"\n\
             \n\
             [[hosts]]\n\
             name = \"localhost:1\"\n\
             url = \"http://localhost:1\"\n\
             active_login = \"perf3ct\"\n\
             credential_store = \"file\"\n\
             \n\
             [[hosts.logins]]\n\
             user = \"perf3ct\"\n\
             token = \"{PLANTED_TOKEN}\"\n\
             scopes = [\"read:repository\", \"write:issue\"]\n"
        ),
    )
    .expect("write hosts.toml");
}

/// A refresh token that is easy to grep for, and must never appear on any stream.
const PLANTED_REFRESH: &str = "f1cc0nly-planted-refresh-4b8e2c7d";

/// A `hosts.toml` holding an OAuth session in the file store.
///
/// The expiry is far in the future on purpose: a session about to lapse would be refreshed, and
/// these tests must not reach the network. Port 1 keeps that honest — nothing listens there, so
/// a test that did try would fail loudly.
fn with_oauth_session(dir: &Path) {
    // A TOML literal string, so the JSON's own quotes need no escaping.
    let blob = format!(
        concat!(
            r#"{{"v":1,"kind":"oauth2","access_token":"{}","refresh_token":"{}","#,
            r#""expires_at":"2099-01-01T00:00:00Z","#,
            r#""client_id":"a4792ccc-144e-407e-86c9-5e7d8d9c3269","#,
            r#""token_endpoint":"http://localhost:1/login/oauth/access_token"}}"#,
        ),
        PLANTED_TOKEN, PLANTED_REFRESH,
    );
    std::fs::write(
        dir.join("hosts.toml"),
        format!(
            "active = \"localhost:1\"\n\
             \n\
             [[hosts]]\n\
             name = \"localhost:1\"\n\
             url = \"http://localhost:1\"\n\
             active_login = \"perf3ct\"\n\
             credential_store = \"file\"\n\
             \n\
             [[hosts.logins]]\n\
             user = \"perf3ct\"\n\
             kind = \"oauth2\"\n\
             token = '{blob}'\n"
        ),
    )
    .expect("write hosts.toml");
}

/// A host with a recorded login but no credential anywhere.
fn without_any_token(dir: &Path) {
    std::fs::write(
        dir.join("hosts.toml"),
        "active = \"git.example.org\"\n\
         \n\
         [[hosts]]\n\
         name = \"git.example.org\"\n\
         url = \"https://git.example.org\"\n\
         active_login = \"perf3ct\"\n\
         credential_store = \"env\"\n\
         \n\
         [[hosts.logins]]\n\
         user = \"perf3ct\"\n\
         scopes = [\"read:repository\", \"write:issue\"]\n",
    )
    .expect("write hosts.toml");
}

#[cfg(unix)]
fn mode_of(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).expect("hosts.toml exists").permissions().mode() & 0o777
}

// ------------------------------------------------------------------------------------- auth

/// The single most important test in this file, and the reason `--show-token` does not exist.
///
/// Bug it prevents: a token reaching `auth status` output. That output is what people paste into
/// bug reports, screenshots and chat, so one convenience field there turns every such paste into a
/// leaked credential. Both streams are checked, because a "helpful" diagnostic on stderr leaks just
/// as thoroughly as a column on stdout.
#[test]
fn auth_status_never_prints_the_token_on_either_stream() {
    let dir = tmp();
    with_file_token(dir.path());
    let out = tty(dir.path()).args(["auth", "status"]).output().expect("gea runs");

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stdout.contains(PLANTED_TOKEN), "token on stdout:\n{stdout}");
    assert!(!stderr.contains(PLANTED_TOKEN), "token on stderr:\n{stderr}");
    // ...while still being a useful report: it found the login, said where the token lives, and
    // pointed at the one command that will print it.
    assert!(stdout.contains("perf3ct"), "{stdout}");
    assert!(stdout.contains("hosts.toml"), "{stdout}");
    assert!(stdout.contains("Token: hidden"), "{stdout}");
}

/// Bug it prevents: a host saved, by hand, under a name written as a URL with a token in it, that
/// name printed wherever the host is named, `auth status` first. The name is used without the
/// credentials, and the one warning about them masks them.
#[test]
fn auth_status_never_prints_credentials_saved_in_a_host_name() {
    let dir = tmp();
    with_file_token(dir.path());
    let path = dir.path().join("hosts.toml");
    let named = "http://me:N4m3T0k3n@localhost:1";
    let text =
        std::fs::read_to_string(&path).unwrap().replace("\"localhost:1\"", &format!("\"{named}\""));
    std::fs::write(&path, text).unwrap();
    for args in [&["auth", "status"][..], &["auth", "status", "--json", "host,login"]] {
        let out = tty(dir.path()).args(args).output().expect("gea runs");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stdout.contains("N4m3T0k3n"), "{args:?}: credentials on stdout:\n{stdout}");
        assert!(!stderr.contains("N4m3T0k3n"), "{args:?}: credentials on stderr:\n{stderr}");
        assert!(stdout.contains("localhost:1"), "{args:?}: {stdout}");
        assert_eq!(stderr.matches("with credentials in its name").count(), 1, "{stderr}");
    }
}

/// `--json` must not become a back door around the previous test.
#[test]
fn auth_status_json_has_no_token_field_at_all() {
    let dir = tmp();
    with_file_token(dir.path());
    // Bare `--json` lists what can be selected. If a token were selectable it would be here.
    let out = cmd(dir.path()).args(["auth", "status", "--json"]).output().expect("gea runs");
    let listed = String::from_utf8_lossy(&out.stdout);
    for forbidden in ["token\n", "password", "secret"] {
        assert!(!listed.contains(forbidden), "{forbidden:?} is selectable:\n{listed}");
    }
    assert!(listed.contains("token_source"), "where it lives is still selectable:\n{listed}");

    let out = cmd(dir.path())
        .args(["auth", "status", "--json", "host,login,token_source,authenticated"])
        .output()
        .expect("gea runs");
    let json = String::from_utf8_lossy(&out.stdout);
    assert!(!json.contains(PLANTED_TOKEN), "{json}");
}

/// Bug this prevents: a `hosts.toml` warning ending in the generic `gea --help` remedy, which
/// cannot clear it. Each says what does: the file to remove a saved name's credentials from, and
/// the logouts that remove an entry whose name no longer reads as a host. A warning is never a
/// JSON error report, so `GEA_ERROR_FORMAT=json` leaves both as they are.
#[test]
fn each_hosts_toml_warning_names_its_own_fix() {
    let dir = tmp();
    with_saved_hosts(
        dir.path(),
        &[
            ("http://me:N4m3T0k3n@localhost:1", "http://localhost:1"),
            ("not a host", "https://h.example"),
        ],
        None,
    );
    let path = dir.path().join("hosts.toml");
    let mut seen = Vec::new();
    for format in ["text", "json"] {
        let out = cmd(dir.path())
            .env("GEA_ERROR_FORMAT", format)
            .args(["config", "get", "pager", "--host", "localhost:1"])
            .output()
            .expect("gea runs");
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "{format}: {stderr}");
        assert!(!stderr.contains("gea --help"), "{format}: {stderr}");
        assert!(!stderr.contains("N4m3T0k3n"), "{format}: {stderr}");
        let credentials = format!(
            "what to do:\n  remove the credentials from `http://<redacted>@localhost:1` in {}\n  \
             a token belongs in gea auth login --host localhost:1\n",
            path.display()
        );
        assert!(stderr.contains(&credentials), "{format}: {stderr}");
        let unreadable = "what to do:\n  rename or remove the entry with \
                          gea auth logout --host 'not a host' --login perf3ct\n";
        assert!(stderr.contains(unreadable), "{format}: {stderr}");
        seen.push(stderr);
    }
    assert_eq!(seen[0], seen[1], "a warning reads the same under GEA_ERROR_FORMAT=json");
}

/// Bug this prevents: a saved name with credentials in it that does not read as a host renamed to
/// its masked form, which no command could select, so the logout its warning named failed. It is
/// kept as written and printed masked everywhere (a listing, `--json`), and the logout its one
/// warning names, carrying the masked form, removes it.
#[test]
fn a_masked_name_that_is_not_a_host_is_logged_out_as_printed() {
    let dir = tmp();
    with_saved_hosts(dir.path(), &[("https://u:Ab7k/Cd9Xy@h.example", "https://h.example")], None);
    let out = cmd(dir.path())
        .args(["auth", "status", "--json", "host,login"])
        .output()
        .expect("gea runs");
    let (stdout, stderr) =
        (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(!format!("{stdout}{stderr}").contains("Cd9Xy"), "{stdout}{stderr}");
    assert!(stdout.contains("\"https://<redacted>@h.example\""), "{stdout}");
    let logout = "gea auth logout --host 'https://<redacted>@h.example' --login perf3ct";
    assert!(stderr.contains(&format!("rename or remove the entry with {logout}")), "{stderr}");
    assert!(!stderr.contains("remove the credentials from"), "only the logout: {stderr}");

    cmd(dir.path())
        .args(["auth", "logout", "--host", "https://<redacted>@h.example", "--yes"])
        .assert()
        .success()
        .stdout(contains("Logged perf3ct out of https://<redacted>@h.example"));
    let after = std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap_or_default();
    assert!(!after.contains("h.example"), "{after}");
}

/// Bug this prevents: a saved name with credentials renamed onto another entry's name, so both
/// answered to one name and one logout removed both. The credential name is kept, printed
/// masked; its warning names the file and the logout that removes it alone, which does.
#[test]
fn a_name_with_credentials_colliding_with_another_entry_is_logged_out_alone() {
    let dir = tmp();
    with_saved_hosts(
        dir.path(),
        &[
            ("http://me:N4m3T0k3n@localhost:1", "http://localhost:1"),
            ("localhost:1", "http://localhost:1"),
        ],
        None,
    );
    let shown = "http://<redacted>@localhost:1";
    let out =
        cmd(dir.path()).args(["auth", "status", "--json", "host"]).output().expect("gea runs");
    let (stdout, stderr) =
        (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(!format!("{stdout}{stderr}").contains("N4m3T0k3n"), "{stdout}{stderr}");
    let fix = format!(
        "what to do:\n  remove the credentials from `{shown}` in {}\n  or remove the entry with \
         gea auth logout --host '{shown}' --login perf3ct\n",
        dir.path().join("hosts.toml").display()
    );
    assert!(stderr.contains(&fix), "{stderr}");

    cmd(dir.path()).args(["auth", "logout", "--host", shown, "--yes"]).assert().success();
    let after = std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap();
    assert!(!after.contains("N4m3T0k3n"), "{after}");
    assert!(after.contains("name = \"localhost:1\""), "the other entry stays: {after}");
}

/// Bug this prevents: a token in a file every local account can read.
///
/// Also covers the repair path: `Hosts::save` writes through a fresh 0600 temporary file plus
/// `rename`, so any command that touches `hosts.toml` fixes a file that had been left loose — which
/// is what makes the permission warning actionable in one step.
#[test]
#[cfg(unix)]
fn hosts_toml_is_written_mode_0600_and_a_loose_file_is_repaired() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tmp();
    with_file_token(dir.path());
    let path = dir.path().join("hosts.toml");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("chmod");

    let out = cmd(dir.path())
        .args(["auth", "switch", "--host", "localhost:1", "--login", "perf3ct"])
        .output()
        .expect("gea runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    assert_eq!(mode_of(&path), 0o600, "hosts.toml must not be readable by other accounts");
    // The loose mode it started with is reported rather than silently fixed, because a token that
    // *was* world-readable may already have been read.
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("can be read by other users"), "{stderr}");
}

/// Bug this prevents: `auth status --json` exiting non-zero when a host fails.
///
/// `gh` exits 0 there and scripts depend on it: the user asked for a machine-readable report and
/// received a correct one, so the *report* succeeded even though the host did not. Without `--json`
/// the failure is reported through the taxonomy, so a shell `if` still works.
#[test]
fn auth_status_reports_a_failure_but_exits_zero_under_json() {
    let dir = tmp();
    without_any_token(dir.path());

    let out = cmd(dir.path())
        .args(["auth", "status", "--json", "host,login,authenticated,error"])
        .output()
        .expect("gea runs");
    assert!(out.status.success(), "--json must exit 0; got {:?}", out.status.code());
    let json: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("valid JSON even on failure");
    assert_eq!(json[0]["authenticated"], serde_json::json!(false), "{json}");
    assert!(json[0]["error"].is_string(), "the reason has to be in the payload: {json}");

    // The same state, without a machine flag, is a failure the shell can see.
    cmd(dir.path()).args(["auth", "status"]).assert().failure();
}

/// Two hosts that both fail, in a chosen order.
///
/// `broken_first` puts the unreachable host at the top of `hosts.toml`. The two failures are
/// deliberately of *different* kinds so the exit code names which one was reported: the host with
/// no credential anywhere fails with `NotAuthenticated` (exit 4) without touching the network,
/// while `localhost:1` — where nothing listens — fails to connect (exit 6).
///
/// The reachable-looking host also carries two logins, so the human report has a host whose
/// stanzas must stay adjacent.
fn two_failing_hosts(dir: &Path, broken_first: bool) {
    let no_token = "[[hosts]]\n\
         name = \"aaa.example.org\"\n\
         url = \"https://aaa.example.org\"\n\
         active_login = \"perf3ct\"\n\
         credential_store = \"file\"\n\
         \n\
         [[hosts.logins]]\n\
         user = \"perf3ct\"\n\
         scopes = [\"read:repository\"]\n\
         \n\
         [[hosts.logins]]\n\
         user = \"alice\"\n\
         scopes = [\"read:repository\"]\n";
    let unreachable = format!(
        "[[hosts]]\n\
         name = \"localhost:1\"\n\
         url = \"http://localhost:1\"\n\
         active_login = \"bob\"\n\
         credential_store = \"file\"\n\
         \n\
         [[hosts.logins]]\n\
         user = \"bob\"\n\
         token = \"{PLANTED_TOKEN}\"\n\
         scopes = [\"read:repository\"]\n"
    );
    let (first, second) = if broken_first {
        (unreachable.as_str(), no_token)
    } else {
        (no_token, unreachable.as_str())
    };
    std::fs::write(
        dir.join("hosts.toml"),
        format!("active = \"aaa.example.org\"\n\n{first}\n{second}"),
    )
    .expect("write hosts.toml");
}

/// Bug this prevents: the concurrent per-host checks deciding which failure the shell sees.
///
/// `auth status` checks every host at once now, because each iteration targets a *different*
/// server and one decommissioned entry used to burn its whole connect-timeout × retry budget
/// before the next host was tried. The order of the *results* is still `hosts.toml` order, and two
/// observable things depend on that: `write_human` opens a new stanza whenever the host changes,
/// so an interleaved result set prints a host header twice; and the process's error is the first
/// failing row's, so an interleaved result set hands a script whichever host happened to answer
/// first. That is precisely what `buffer_unordered` would do and `buffered` does not.
#[test]
fn auth_status_reports_the_first_host_in_the_file_when_several_fail() {
    for (broken_first, expected) in [(false, 4), (true, 6)] {
        let dir = tmp();
        two_failing_hosts(dir.path(), broken_first);
        let out = cmd(dir.path()).args(["auth", "status"]).output().expect("gea runs");
        let stdout = String::from_utf8_lossy(&out.stdout);

        // (a) Stanza order follows the file, and each host opens exactly one stanza.
        let a = stdout.find("aaa.example.org (https://aaa.example.org)").expect(&stdout);
        let b = stdout.find("localhost:1 (http://localhost:1)").expect(&stdout);
        assert_eq!(a < b, !broken_first, "stanzas must follow hosts.toml order:\n{stdout}");
        for header in ["aaa.example.org (https://", "localhost:1 (http://"] {
            assert_eq!(
                stdout.matches(header).count(),
                1,
                "a host's rows must stay together, or its stanza opens twice:\n{stdout}"
            );
        }
        // Both logins of the multi-login host are reported, in the order the file lists them.
        let perf3ct = stdout.find("account perf3ct").expect(&stdout);
        let alice = stdout.find("account alice").expect(&stdout);
        assert!(perf3ct < alice, "logins must follow the file too:\n{stdout}");

        // (b) The first failing row is the one the exit code comes from: 4 when the host with no
        // credential leads, 6 when the unreachable one does.
        assert_eq!(
            out.status.code(),
            Some(expected),
            "broken_first={broken_first}\n{stdout}{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// Bug this prevents: a non-interactive `auth login` hanging on a prompt nobody can answer, or
/// failing with a message that does not name the flag to use instead.
#[test]
fn a_login_with_no_token_and_no_terminal_names_with_token() {
    let dir = tmp();
    cmd(dir.path())
        .args(["auth", "login", "--host", "git.example.org"])
        .assert()
        .code(2)
        .stderr(contains("--with-token"));
}

/// The never-hang guarantee, and it is only observable as a process.
///
/// Bug this prevents: `--web` blocking forever on a loopback socket nothing will ever connect
/// to. On a build server, in a container, or over an SSH session with no browser, the redirect
/// cannot arrive, and a wait with no deadline is indistinguishable from a crash. The deadline is
/// what turns that into an error that names the way out.
///
/// The URL goes to stderr before any of that, because it is the one thing that unblocks a user
/// in every failure mode this command has.
#[test]
fn a_web_login_without_a_browser_prints_the_url_and_does_not_hang() {
    let dir = tmp();
    cmd(dir.path())
        .args(["auth", "login", "--host", "localhost:1", "--web", "--timeout", "1"])
        .assert()
        .code(4)
        .stderr(contains("/login/oauth/authorize").and(contains("code_challenge_method=S256")));
}

/// `--no-browser` hands the reply back by hand, which needs somewhere to type. Without a
/// terminal it must say so rather than wait for input that cannot come.
#[test]
fn a_web_login_with_no_browser_and_no_terminal_says_so() {
    let dir = tmp();
    cmd(dir.path())
        .args(["auth", "login", "--host", "localhost:1", "--web", "--no-browser"])
        .assert()
        .code(2)
        .stderr(contains("--no-browser"));
}

/// The two ways of logging in are alternatives, not a combination, and clap should say so
/// before anything touches the network.
#[test]
fn a_web_login_conflicts_with_a_token_login() {
    let dir = tmp();
    cmd(dir.path())
        .args(["auth", "login", "--host", "localhost:1", "--web", "--with-token"])
        .assert()
        .code(2)
        .stderr(contains("--web").and(contains("--with-token")));
}

/// `--host` is required when there is no terminal to ask on, and the message has to say so.
#[test]
fn a_login_with_no_host_and_no_terminal_names_host() {
    let dir = tmp();
    cmd(dir.path()).args(["auth", "login"]).assert().code(2).stderr(contains("--host"));
}

/// THE bug an OAuth session introduces to this command.
///
/// `auth token` used to print the stored value verbatim, which was right when every stored value
/// was a token. An OAuth session is stored as a document carrying *both* tokens, and the refresh
/// token is the session itself — an access token is one hour of it. Printing the document would
/// put the long-lived half on a terminal, in scrollback, and in whatever the user piped it into.
#[test]
fn auth_token_on_an_oauth_session_prints_the_access_token_and_not_the_refresh_token() {
    let dir = tmp();
    with_oauth_session(dir.path());
    let out = cmd(dir.path()).args(["auth", "token"]).assert().success().get_output().clone();

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stdout.trim(), PLANTED_TOKEN, "the access token is what git and curl want");
    for stream in [&stdout, &stderr] {
        assert!(!stream.contains(PLANTED_REFRESH), "the refresh token escaped: {stream}");
        assert!(!stream.contains("\"v\":1"), "the stored document escaped: {stream}");
    }
}

/// `auth status` reads the credential store, not the advisory `kind` in hosts.toml, and must
/// report an OAuth session as one without letting any part of it reach the output.
#[test]
fn auth_status_reports_an_oauth_session_without_printing_it() {
    let dir = tmp();
    with_oauth_session(dir.path());
    let out = cmd(dir.path())
        .args(["auth", "status", "--json", "credential_kind,expires_at,login"])
        .output()
        .expect("gea runs");

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("oauth2"), "{stdout}");
    assert!(stdout.contains("2099-01-01"), "the expiry is useful and is not a secret: {stdout}");
    assert!(!stdout.contains(PLANTED_REFRESH), "{stdout}");
    assert!(!stdout.contains(PLANTED_TOKEN), "{stdout}");
}

/// Logging out of an OAuth session must remove the whole document. This is the payoff of storing
/// it as one value: there is no second key to forget and no way to leave a live refresh token
/// behind.
#[test]
fn auth_logout_removes_the_whole_oauth_session() {
    let dir = tmp();
    with_oauth_session(dir.path());
    cmd(dir.path()).args(["auth", "logout", "--yes"]).assert().success();

    let left = std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap_or_default();
    assert!(!left.contains(PLANTED_REFRESH), "a live refresh token survived logout: {left}");
    assert!(!left.contains(PLANTED_TOKEN), "{left}");
}

/// Bug this prevents: `auth logout` proceeding without confirmation in a script.
#[test]
fn logout_demands_yes_when_there_is_no_terminal() {
    let dir = tmp();
    with_file_token(dir.path());
    cmd(dir.path())
        .args(["auth", "logout", "--host", "localhost:1"])
        .assert()
        .code(2)
        .stderr(contains("--yes"));
    // ...and the credential is still there afterwards.
    assert!(
        std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap().contains(PLANTED_TOKEN)
    );
}

/// Logout removes the token *and* the login. Leaving either behind is a distinct bug: a token with
/// no login is unreachable dead weight, and a login with no token reports "you are not logged in"
/// on every later command without saying why.
#[test]
fn logout_removes_both_halves_of_the_credential() {
    let dir = tmp();
    with_file_token(dir.path());
    cmd(dir.path())
        .args(["auth", "logout", "--host", "localhost:1", "--yes"])
        .assert()
        .success()
        .stdout(contains("Logged perf3ct out"));

    let after = std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap_or_default();
    assert!(!after.contains(PLANTED_TOKEN), "the token survived logout:\n{after}");
    assert!(!after.contains("perf3ct"), "the login survived logout:\n{after}");
}

/// Bug this prevents: `gea auth logout` in a CI job whose host and token come from the
/// environment alone (no `hosts.toml`) taking the host it adopted for the run for a saved one with
/// no login, "removing" it from a file it was never in (and writing that file), and saying nothing
/// of the token that is still exported. Nothing is saved, so nothing is removed or written, and
/// the exported token is named.
#[test]
fn logout_of_a_host_from_the_environment_removes_nothing_and_names_the_token() {
    let dir = tmp();
    for (var, value) in
        [("GITEA_SERVER_URL", "http://127.0.0.1:1"), ("GITEA_INSTANCE_URL", "http://127.0.0.1:1")]
    {
        let out = cmd(dir.path())
            .env("GITEA_ACTIONS", "true")
            .env(var, value)
            .env("GITEA_TOKEN", PLANTED_TOKEN)
            .args(["auth", "logout", "--yes"])
            .output()
            .unwrap();
        let (stdout, stderr) =
            (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success(), "{var}: {stderr}");
        assert!(stdout.contains("nothing to remove"), "{var}: {stdout}");
        assert!(!stdout.contains("removed from hosts.toml"), "{var}: {stdout}");
        assert!(stderr.contains("a token is still exported"), "{var}: {stderr}");
        assert!(!stderr.contains(PLANTED_TOKEN), "{var}: {stderr}");
        assert!(!dir.path().join("hosts.toml").exists(), "{var}: hosts.toml was written");
    }
}

/// `auth token` is the one deliberate exit for a secret, and it must be exactly the token when
/// piped — no trailing newline, no banner — or `$(gea auth token)` and `curl --config -` disagree.
#[test]
fn auth_token_prints_exactly_the_token_when_piped() {
    let dir = tmp();
    with_file_token(dir.path());
    let out = cmd(dir.path())
        .args(["auth", "token", "--host", "localhost:1"])
        .output()
        .expect("gea runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout), PLANTED_TOKEN);
    // The scrollback warning is for terminals only; in a pipe it would corrupt nothing but it
    // would be noise in every script that uses this.
    assert!(!String::from_utf8_lossy(&out.stderr).contains("scrollback"));
}

/// `setup-git` must name *this* executable, not the bare word `gea`, and its `--dry-run` has to
/// print a line a reader can actually paste.
#[test]
fn setup_git_dry_run_shows_a_pasteable_git_config_command() {
    let dir = tmp();
    with_file_token(dir.path());
    let out = cmd(dir.path())
        .args(["auth", "setup-git", "--host", "localhost:1", "--dry-run"])
        .output()
        .expect("gea runs");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("credential.http://localhost:1.helper"), "{stdout}");
    assert!(stdout.contains("auth git-credential"), "{stdout}");
    // The empty argument of the `--replace-all` step is quoted, or the line looks truncated.
    assert!(stdout.contains("--replace-all credential.http://localhost:1.helper ''"), "{stdout}");
    // Nothing was written: `--dry-run` means dry.
    assert!(!stdout.contains("git will now authenticate"), "{stdout}");
}

/// Bug this prevents: the dry run's `git config` lines printed on stdout while the `--output`
/// file the user named stayed empty.
#[test]
fn setup_git_dry_run_writes_its_report_to_output() {
    let dir = tmp();
    with_file_token(dir.path());
    let file = dir.path().join("setup-git.txt");
    let out = cmd(dir.path())
        .args(["auth", "setup-git", "--host", "localhost:1", "--dry-run", "--output"])
        .arg(&file)
        .output()
        .expect("gea runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(out.stdout.is_empty(), "{}", String::from_utf8_lossy(&out.stdout));
    let written = std::fs::read_to_string(&file).unwrap();
    assert!(written.contains("credential.http://localhost:1.helper"), "{written}");
}

// ----------------------------------------------------------------------------------- config

/// Bug this prevents: rejecting a mistyped key without saying what the real ones are.
#[test]
fn config_rejects_an_unknown_key_by_listing_the_valid_ones() {
    let dir = tmp();
    cmd(dir.path())
        .args(["config", "get", "credentials_store"])
        .assert()
        .code(2)
        .stderr(contains("credential_store"))
        .stderr(contains("editor"))
        .stderr(contains("prompt"));
}

/// A per-host override must win for that host and not leak to any other.
#[test]
fn config_set_get_honours_per_host_overrides() {
    let dir = tmp();
    cmd(dir.path()).args(["config", "set", "editor", "hx"]).assert().success();
    cmd(dir.path())
        .args(["config", "set", "pager", "cat", "--host", "git.example.org"])
        .assert()
        .success();

    let value = |args: &[&str]| -> String {
        let out = cmd(dir.path()).args(args).output().expect("gea runs");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    assert_eq!(value(&["config", "get", "editor"]), "hx");
    // `get` prints the stored value, so an unset key is empty rather than the default. That is what
    // lets a script tell "unset" from "explicitly set to the default".
    assert_eq!(value(&["config", "get", "pager"]), "");
    assert_eq!(value(&["config", "get", "pager", "--host", "git.example.org"]), "cat");
    assert_eq!(value(&["config", "get", "pager", "--host", "codeberg.org"]), "");

    // Tokens are never in config.toml, which is why it is safe to paste into a bug report.
    let text = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
    assert!(!text.contains("token"), "{text}");
}

/// Bug this prevents: a `hosts.toml` that does not load (not TOML, or naming one instance twice)
/// breaking `gea config get/set/unset/list` with no `--host`, which only `config.toml` is read for.
/// With `--host`, `hosts.toml` is read to name the host's section, and its refusal stands.
#[test]
fn config_without_a_host_reads_config_toml_alone() {
    let dir = tmp();
    std::fs::write(dir.path().join("hosts.toml"), "this is not = = toml").unwrap();
    cmd(dir.path()).args(["config", "set", "editor", "hx"]).assert().success();
    cmd(dir.path()).args(["config", "get", "editor"]).assert().success().stdout("hx\n");
    cmd(dir.path()).args(["config", "list"]).assert().success().stdout(contains("hx"));
    cmd(dir.path()).args(["config", "unset", "editor"]).assert().success();
    cmd(dir.path())
        .args(["config", "get", "editor", "--host", "git.example.org"])
        .assert()
        .code(2)
        .stderr(contains("hosts.toml is not valid TOML"));
}

/// Bug this prevents: `config set prompt off` being accepted and silently ignored forever.
#[test]
fn config_set_rejects_a_value_outside_a_keys_vocabulary() {
    let dir = tmp();
    cmd(dir.path())
        .args(["config", "set", "prompt", "off"])
        .assert()
        .code(2)
        .stderr(contains("enabled"));
}

// ------------------------------------------------------------------------------- saved hosts

/// A `hosts.toml` saving each `(name, url)` as written, each with one login whose token is in the
/// file store, and `active` as written.
fn with_saved_hosts(dir: &Path, hosts: &[(&str, &str)], active: Option<&str>) {
    let mut text = active.map(|a| format!("active = \"{a}\"\n\n")).unwrap_or_default();
    for (name, url) in hosts {
        text.push_str(&format!(
            "[[hosts]]\nname = \"{name}\"\nurl = \"{url}\"\nactive_login = \"perf3ct\"\n\
             credential_store = \"file\"\n\n[[hosts.logins]]\nuser = \"perf3ct\"\n\
             token = \"{PLANTED_TOKEN}\"\n\n"
        ));
    }
    let path = dir.join("hosts.toml");
    std::fs::write(&path, text).expect("write hosts.toml");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}

fn stdout_of(dir: &Path, args: &[&str]) -> String {
    let out = cmd(dir).args(args).output().expect("gea runs");
    assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Bug this prevents: `gea config set --host` writing a host saved under an earlier spelling
/// (`bücher.example`) a second section under the spelling typed, which `unset` then missed, so
/// one host had two sections and a setting nothing could remove. Every per-host setting is kept
/// in the saved host's own section, however `--host` spells it.
#[test]
fn config_keeps_a_saved_hosts_settings_in_its_own_section() {
    let dir = tmp();
    with_saved_hosts(dir.path(), &[("bücher.example", "https://bücher.example")], None);
    cmd(dir.path())
        .args(["config", "set", "pager", "cat", "--host", "xn--bcher-kva.example"])
        .assert()
        .success();
    let text = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
    assert!(text.contains("[hosts.\"bücher.example\"]"), "{text}");
    assert_eq!(text.matches("[hosts.").count(), 1, "{text}");
    for spelling in ["bücher.example", "BÜCHER.example", "https://xn--bcher-kva.example/"] {
        assert_eq!(stdout_of(dir.path(), &["config", "get", "pager", "--host", spelling]), "cat");
    }

    cmd(dir.path())
        .args(["config", "unset", "pager", "--host", "BÜCHER.example"])
        .assert()
        .success();
    assert_eq!(stdout_of(dir.path(), &["config", "get", "pager", "--host", "bücher.example"]), "");
}

/// Bug this prevents: `gea config set --host` refusing a saved host whose name no longer reads
/// as a host, which only that exact name selects, so its section could not be written at all.
#[test]
fn config_sets_and_unsets_for_a_saved_name_that_is_no_longer_a_host() {
    let dir = tmp();
    with_saved_hosts(dir.path(), &[("not a host", "https://h.example")], None);
    let host = ["--host", "not a host"];
    cmd(dir.path()).args(["config", "set", "pager", "cat"]).args(host).assert().success();
    let text = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
    assert!(text.contains("[hosts.\"not a host\"]"), "{text}");
    assert_eq!(stdout_of(dir.path(), &["config", "get", "pager", "--host", "not a host"]), "cat");
    cmd(dir.path()).args(["config", "unset", "pager"]).args(host).assert().success();
    assert_eq!(stdout_of(dir.path(), &["config", "get", "pager", "--host", "not a host"]), "");
}

/// A host that is not saved has its section under the parser's spelling, and a hand-written one
/// under another spelling still applies, key by key.
#[test]
fn config_reads_a_hand_written_section_for_a_host_that_is_not_saved() {
    let dir = tmp();
    std::fs::write(
        dir.path().join("config.toml"),
        "[hosts.\"0x7f.1\"]\npager = \"cat\"\n[hosts.\"127.0.0.1\"]\neditor = \"ed\"\n",
    )
    .unwrap();
    assert_eq!(stdout_of(dir.path(), &["config", "get", "pager", "--host", "127.0.0.1"]), "cat");
    cmd(dir.path())
        .args(["config", "set", "browser", "w3m", "--host", "http://0x7f.1/"])
        .assert()
        .success();
    let text = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
    let section = |name: &str| {
        text.split("[hosts.").find(|s| s.starts_with(&format!("\"{name}\"]"))).unwrap_or_default()
    };
    assert!(section("127.0.0.1").contains("browser = \"w3m\""), "{text}");
    assert_eq!(text.matches("browser").count(), 1, "{text}");
}

/// Bug this prevents: `active` written under another spelling of a saved host compared as
/// written, so `auth status` marked no host active and logging it out left `active` naming a
/// host that is gone.
#[test]
fn active_under_another_spelling_is_that_saved_host() {
    let dir = tmp();
    with_saved_hosts(
        dir.path(),
        &[("0x7f.1:1", "http://127.0.0.1:1"), ("localhost:2", "http://localhost:2")],
        Some("127.0.0.1:1"),
    );
    let status = stdout_of(dir.path(), &["auth", "status", "--json", "host,active_host"]);
    let rows: serde_json::Value = serde_json::from_str(&status).unwrap();
    assert_eq!(
        rows,
        serde_json::json!([
            { "host": "0x7f.1:1", "active_host": true },
            { "host": "localhost:2", "active_host": false },
        ])
    );

    cmd(dir.path()).args(["auth", "logout", "--host", "127.0.0.1:1", "--yes"]).assert().success();
    let after = std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap();
    assert!(after.starts_with("active = \"localhost:2\""), "{after}");
    assert!(!after.contains("0x7f.1"), "{after}");
}

/// Bug this prevents: `setup-git` taking a saved host's subpath from its name as written, so a
/// name saved with its scheme (`https://Git.Example.Org/`) read as a subpath install and got
/// `credential.useHttpPath`, and the helper then matched it by path.
#[test]
fn setup_git_reads_a_saved_hosts_subpath_as_the_host_reads() {
    for (name, typed, subpath) in [
        ("https://Git.Example.Org/", "git.example.org", false),
        ("https://Bücher.Example/gitea/", "xn--bcher-kva.example/gitea", true),
    ] {
        let dir = tmp();
        // Saved at the address its name reads as, as `auth login` saves one: the helper, which
        // setup-git asks first, answers only for an instance's own address.
        let url = format!("https://{}", typed);
        with_saved_hosts(dir.path(), &[(name, &url)], None);
        let out = stdout_of(dir.path(), &["auth", "setup-git", "--host", typed, "--dry-run"]);
        assert_eq!(out.contains("useHttpPath"), subpath, "{name}:\n{out}");
    }
}

/// The TLS fixtures gitea-core's tests use: a test CA and a client certificate with its key.
fn tls_fixture(name: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../gitea-core/tests/fixtures/tls").join(name)
}

/// Bug this prevents: a CA path stored relative to wherever `config set` ran, so it stops
/// resolving from any other directory, or hosts.toml left readable by other accounts.
#[test]
fn set_ca_file_stores_an_absolute_path_in_hosts_toml_at_0600() {
    let dir = tmp();
    with_file_token(dir.path());
    let cwd = tmp();
    std::fs::copy(tls_fixture("ca.pem"), cwd.path().join("ca.pem")).unwrap();
    cmd(dir.path())
        .current_dir(cwd.path())
        .args(["config", "set", "ca_file", "ca.pem", "--host", "localhost:1"])
        .assert()
        .success();
    let text = std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap();
    let want = cwd.path().join("ca.pem");
    assert!(text.contains(&format!("ca_file = {:?}", want.display().to_string())), "{text}");
    assert!(text.contains(PLANTED_TOKEN), "the login survives: {text}");
    #[cfg(unix)]
    assert_eq!(mode_of(&dir.path().join("hosts.toml")), 0o600);
    let out = cmd(dir.path())
        .args(["config", "get", "ca_file", "--host", "localhost:1", "--json", "value,source"])
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["source"], "instance");
    assert_eq!(v["value"], want.display().to_string());
}

#[test]
fn instance_settings_are_checked_when_set() {
    let dir = tmp();
    with_file_token(dir.path());
    std::fs::write(dir.path().join("junk.pem"), "not a certificate").unwrap();
    let junk = dir.path().join("junk.pem");
    cmd(dir.path())
        .args(["config", "set", "ca_file", junk.to_str().unwrap(), "--host", "localhost:1"])
        .assert()
        .code(2)
        .stderr(contains("ca_file"));
    cmd(dir.path())
        .args(["config", "set", "ca_file", "/x.pem"])
        .assert()
        .code(2)
        .stderr(contains("--host"))
        .stderr(contains("localhost:1"));
    let key = tls_fixture("client.key");
    cmd(dir.path())
        .args(["config", "set", "client_key", key.to_str().unwrap(), "--host", "localhost:1"])
        .assert()
        .code(2)
        .stderr(contains("client_cert"));
    cmd(dir.path())
        .args(["config", "set", "headers", "Authorization: x", "--host", "localhost:1"])
        .assert()
        .code(2)
        .stderr(contains("login"));
}

#[test]
fn unsetting_client_cert_clears_client_key_and_headers_print_masked() {
    let dir = tmp();
    with_file_token(dir.path());
    let set = |key: &str, value: &str| {
        cmd(dir.path())
            .args(["config", "set", key, value, "--host", "localhost:1"])
            .assert()
            .success();
    };
    set("client_cert", tls_fixture("client.pem").to_str().unwrap());
    set("client_key", tls_fixture("client.key").to_str().unwrap());
    set("headers", "X-Secret: hunter2");
    set("headers", "X-Ref: $SOME_VAR");
    let out = cmd(dir.path())
        .args(["config", "get", "headers", "--host", "localhost:1"])
        .output()
        .unwrap();
    let shown = String::from_utf8_lossy(&out.stdout);
    assert_eq!(shown, "x-ref: $SOME_VAR\nx-secret: <set>\n");
    let out = cmd(dir.path()).args(["config", "list", "--host", "localhost:1"]).output().unwrap();
    assert!(!String::from_utf8_lossy(&out.stdout).contains("hunter2"));
    cmd(dir.path())
        .args(["config", "unset", "client_cert", "--host", "localhost:1"])
        .assert()
        .success();
    let text = std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap();
    assert!(!text.contains("client_key"), "{text}");
}

/// Bug this prevents: `config set ca_file` leaving the user to find out that git, unlike gea,
/// trusts the file in place of the system's CAs rather than beside them.
#[test]
fn setting_ca_file_says_git_trusts_it_alone() {
    let dir = tmp();
    with_file_token(dir.path());
    cmd(dir.path())
        .args(["config", "set", "ca_file", tls_fixture("ca.pem").to_str().unwrap()])
        .args(["--host", "localhost:1"])
        .assert()
        .success()
        .stderr(contains("git"))
        .stderr(contains("alone"));
}

/// Bug this prevents: `config set client_cert` refusing another certificate as a mismatch with
/// the old one's saved key, or clearing that key without a word.
#[test]
fn a_new_client_cert_replaces_the_pair_and_says_the_old_key_was_cleared() {
    let dir = tmp();
    with_file_token(dir.path());
    let set = |key: &str, file: &str| {
        cmd(dir.path())
            .args(["config", "set", key, tls_fixture(file).to_str().unwrap()])
            .args(["--host", "localhost:1"])
            .assert()
            .success()
    };
    set("client_cert", "client.pem");
    set("client_key", "client.key");
    set("client_cert", "server.pem").stderr(contains("client_key cleared"));
    set("client_key", "server.key");
    let text = std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap();
    assert!(text.contains("server.key") && !text.contains("client.key"), "{text}");
}

/// A loopback instance answering every request with `GET /user`'s reply for `login`: enough
/// for `auth login --with-token` to verify a token and save. Detached: every test is its own
/// process under nextest, and the thread dies with it.
fn user_stub(login: &'static str) -> String {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let base = format!("http://{}", listener.local_addr().expect("an address"));
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let Ok(clone) = stream.try_clone() else { continue };
            let mut reader = BufReader::new(clone);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
            }
            let body = format!(r#"{{"id":1,"login":"{login}"}}"#);
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\n\r\n{body}",
                body.len()
            );
        }
    });
    base
}

/// Bug this prevents: `auth login --client-cert` clearing the old certificate's `client_key`
/// without a word, where `config set client_cert` says so; or clearing it when the certificate
/// named is the one already stored, which the key still belongs to.
#[test]
fn a_login_with_a_new_client_cert_says_the_old_key_was_cleared() {
    let dir = tmp();
    let host = user_stub("tester");
    let pem = |f: &str| tls_fixture(f).to_str().unwrap().to_owned();
    let login = |cert: &str, key: Option<&str>| {
        let mut c = cmd(dir.path());
        c.args(["auth", "login", "--host", &host, "--with-token", "--client-cert", cert]);
        if let Some(k) = key {
            c.args(["--client-key", k]);
        }
        c.write_stdin("tok\n").assert().success()
    };
    login(&pem("client.pem"), Some(&pem("client.key")))
        .stderr(contains("client_key cleared").not());
    // The same certificate again: its key still belongs to it, and stays.
    login(&pem("client.pem"), None).stderr(contains("client_key cleared").not());
    let text = std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap();
    assert!(text.contains("client.key"), "{text}");
    // Another certificate, holding its own key: the old key goes, said as `config set` says it.
    let both = dir.path().join("both.pem");
    let read = |f: &str| std::fs::read_to_string(tls_fixture(f)).unwrap();
    std::fs::write(&both, read("server.pem") + &read("server.key")).unwrap();
    login(both.to_str().unwrap(), None).stderr(contains("client_key cleared"));
    let text = std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap();
    assert!(!text.contains("client.key"), "{text}");
}

/// Bug this prevents: a client certificate renewed in place (the same path, a new key) refused
/// by `config set client_cert` because the old key no longer fits it, and refused by
/// `auth login --client-cert --client-key` because the certificate was checked against the old
/// key before the new one was set.
#[test]
fn a_certificate_renewed_in_place_is_taken_by_config_set_and_by_login() {
    let dir = tmp();
    let host = user_stub("tester");
    let copy = |from: &str, to: &str| {
        std::fs::copy(tls_fixture(from), dir.path().join(to)).unwrap();
    };
    let at = |f: &str| dir.path().join(f).to_str().unwrap().to_owned();
    let login = |cert: &str, key: &str| {
        cmd(dir.path())
            .args(["auth", "login", "--host", &host, "--with-token"])
            .args(["--client-cert", cert, "--client-key", key])
            .write_stdin("tok\n")
            .assert()
            .success()
    };
    copy("client.pem", "me.pem");
    copy("client.key", "old.key");
    login(&at("me.pem"), &at("old.key"));
    // Renewed in place, its new key beside it: one login sets the pair, said as no clearing.
    copy("server.pem", "me.pem");
    copy("server.key", "new.key");
    login(&at("me.pem"), &at("new.key")).stderr(contains("client_key cleared").not());
    let text = std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap();
    assert!(text.contains("new.key") && !text.contains("old.key"), "{text}");
    // Renewed again, through config set: the key it no longer fits is cleared, and said.
    copy("client.pem", "me.pem");
    cmd(dir.path())
        .args(["config", "set", "client_cert", &at("me.pem"), "--host", &host])
        .assert()
        .success()
        .stderr(contains("client_key cleared"));
}

/// Bug this prevents: a login that failed leaving its connection flags behind in hosts.toml, or
/// a bad file accepted and only failing the next command.
#[test]
fn login_flags_are_saved_only_on_success() {
    let dir = tmp();
    with_file_token(dir.path());
    let before = std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap();
    cmd(dir.path())
        .args(["auth", "login", "--host", "localhost:1", "--with-token", "--header", "X-A: 1"])
        .write_stdin("tok\n")
        .assert()
        .failure();
    assert_eq!(std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap(), before);

    std::fs::write(dir.path().join("junk.pem"), "not a certificate").unwrap();
    let junk = dir.path().join("junk.pem");
    cmd(dir.path())
        .args(["auth", "login", "--host", "localhost:1", "--with-token", "--ca-file"])
        .arg(&junk)
        .write_stdin("tok\n")
        .assert()
        .code(2)
        .stderr(contains("ca_file"));
    cmd(dir.path())
        .args(["auth", "login", "--host", "localhost:1", "--with-token", "--header", "Cookie: x"])
        .write_stdin("tok\n")
        .assert()
        .code(2)
        .stderr(contains("cannot be configured"));
}

/// `--create-token` needs a password to mint with; without `--with-password` it is a usage
/// error, and without a terminal the account must be named with `--login`.
#[test]
fn create_token_is_refused_before_the_network_when_something_is_missing() {
    let dir = tmp();
    cmd(dir.path())
        .args(["auth", "login", "--host", "localhost:1", "--create-token"])
        .assert()
        .code(2)
        .stderr(contains("--with-password"));
    cmd(dir.path())
        .args(["auth", "login", "--host", "localhost:1", "--with-password", "--create-token"])
        .write_stdin("pw\n")
        .assert()
        .code(2)
        .stderr(contains("--login"));
    cmd(dir.path())
        .args(["auth", "login", "--host", "localhost:1", "--with-password", "--create-token"])
        .args(["--login", "ada", "--token-name", " "])
        .assert()
        .code(2)
        .stderr(contains("token name"));
    // Nothing was written: no login happened.
    assert!(!dir.path().join("hosts.toml").exists());
}

/// Bug this prevents: `--scope` (the spelling `user token create` uses) being rejected, or one of
/// the two spellings silently dropping the other's values.
#[test]
fn scope_and_scopes_are_one_repeatable_flag() {
    let dir = tmp();
    // No network is reached: the default-scope note and the scope parsing happen first, and the
    // password read fails on an empty pipe.
    cmd(dir.path())
        .args(["auth", "login", "--host", "localhost:1", "--with-password", "--create-token"])
        .args(["--login", "ada", "--scope", "read:user", "--scopes", "read:issue,read:repository"])
        .write_stdin("")
        .assert()
        .code(2)
        .stderr(contains("no --scope given").not())
        .stderr(contains("printf"));
    cmd(dir.path())
        .args(["auth", "login", "--host", "localhost:1", "--with-password", "--create-token"])
        .args(["--login", "ada"])
        .write_stdin("")
        .assert()
        .code(2)
        .stderr(contains("no --scope given; the token gets write:activitypub"));
}

#[test]
fn setup_git_all_with_host_is_a_usage_error() {
    let dir = tmp();
    with_file_token(dir.path());
    cmd(dir.path())
        .args(["auth", "setup-git", "--all", "--host", "localhost:1"])
        .assert()
        .code(2)
        .stderr(contains("drop --host"));
}

/// Bug this prevents: `--local` outside a checkout writing to whatever repository git finds, or
/// failing with git's own "not in a git directory".
#[test]
fn setup_git_local_outside_a_checkout_names_cwd() {
    let dir = tmp();
    with_file_token(dir.path());
    let outside = tmp();
    cmd(dir.path())
        .current_dir(outside.path())
        .env("GIT_CEILING_DIRECTORIES", outside.path().parent().unwrap())
        .args(["auth", "setup-git", "--local", "--dry-run"])
        .assert()
        .code(2)
        .stderr(contains("--cwd"));
}

/// A `hosts.toml` whose one login signs its requests: the file store holds the signer document
/// where a token would be.
fn with_signed_login(dir: &Path) {
    std::fs::write(
        dir.join("hosts.toml"),
        "active = \"localhost:1\"\n\n[[hosts]]\nname = \"localhost:1\"\n\
         url = \"http://localhost:1\"\nactive_login = \"perf3ct\"\ncredential_store = \"file\"\n\n\
         [[hosts.logins]]\nuser = \"perf3ct\"\nkind = \"ssh-signature\"\n\
         token = '{\"v\":1,\"kind\":\"ssh-signature\",\"key\":\"agent\",\"key_id\":\"SHA256:abc\"}'\n",
    )
    .expect("write hosts.toml");
}

#[test]
fn auth_token_refuses_a_signed_login() {
    let dir = tmp();
    with_signed_login(dir.path());
    cmd(dir.path())
        .args(["auth", "token", "--host", "localhost:1"])
        .assert()
        .code(2)
        .stdout("")
        .stderr(contains("SSH key"));
}

/// git reads the helper's stdout as the protocol: a signing login answers nothing there, and
/// says why on stderr, which git shows.
#[test]
fn git_credential_is_silent_for_a_signed_login() {
    let dir = tmp();
    with_signed_login(dir.path());
    cmd(dir.path())
        .args(["auth", "git-credential", "get"])
        .write_stdin("protocol=http\nhost=localhost:1\n\n")
        .assert()
        .success()
        .stdout("")
        .stderr(contains("SSH key"));
    cmd(dir.path())
        .args(["auth", "setup-git", "--host", "localhost:1"])
        .assert()
        .code(2)
        .stderr(contains("git_protocol ssh"))
        .stderr(contains("replaces the SSH-key login"));
    // With every host skipped, `--all` says why, not that no host is configured.
    cmd(dir.path())
        .args(["auth", "setup-git", "--all"])
        .assert()
        .code(2)
        .stderr(contains("every host's active login signs"));
}

/// The signer is built before anything is sent: no agent, or a key that is not there, is
/// reported at once and names what to do.
#[test]
fn a_signed_login_without_a_usable_key_fails_before_the_network() {
    let dir = tmp();
    cmd(dir.path())
        .env_remove("SSH_AUTH_SOCK")
        .args(["auth", "login", "--host", "localhost:1", "--ssh-agent-key"])
        .assert()
        .code(4)
        .stderr(contains("ssh-agent"));
    cmd(dir.path())
        .args(["auth", "login", "--host", "localhost:1", "--ssh-key", "/nonexistent/id_ed25519"])
        .assert()
        .code(4)
        .stderr(contains("/nonexistent/id_ed25519"));
    cmd(dir.path())
        .args(["auth", "login", "--host", "localhost:1", "--ssh-agent-key", "id_rsa"])
        .assert()
        .code(2)
        .stderr(contains("SHA256"));
    assert!(!dir.path().join("hosts.toml").exists());
}

// ------------------------------------------------------------------------------------ alias

/// The end-to-end claim this whole feature makes: `gea alias set X '<command>'` then `gea X`.
///
/// `completion fish` is the expansion because it is the only layer-3 command that needs neither a
/// network nor a configured host, so the test proves expansion rather than anything about the
/// command it expanded to.
#[test]
fn an_alias_is_expanded_before_the_command_line_is_parsed() {
    let dir = tmp();
    cmd(dir.path()).args(["alias", "set", "shell", "completion fish"]).assert().success();
    cmd(dir.path()).arg("shell").assert().success().stdout(contains("GEA_COMPLETE=fish"));
    // And a global flag before the alias must not stop it being found.
    cmd(dir.path()).args(["--color", "never", "shell"]).assert().success();
}

/// Bug this prevents: `gea alias set pr 'pr list'` succeeding, after which `gea pr create`
/// expands to `pr list create` and the only clue is a clap error about `create`.
#[test]
fn an_alias_that_shadows_a_real_command_is_refused_by_name() {
    let dir = tmp();
    cmd(dir.path())
        .args(["alias", "set", "pr", "pr list"])
        .assert()
        .code(2)
        .stderr(contains("already a real gea command"))
        .stderr(contains("gea pr --help"));
    cmd(dir.path()).args(["alias", "set", "raw", "api version"]).assert().code(2);
}

/// Bug this prevents: `alias set` silently replacing an alias someone tuned by hand.
#[test]
fn alias_set_over_a_different_expansion_needs_clobber() {
    let dir = tmp();
    cmd(dir.path()).args(["alias", "set", "shell", "completion fish"]).assert().success();
    cmd(dir.path()).args(["alias", "set", "shell", "completion fish"]).assert().success();
    cmd(dir.path())
        .args(["alias", "set", "shell", "completion bash"])
        .assert()
        .code(2)
        .stderr(contains("already expands to \"completion fish\""))
        .stderr(contains("--clobber"));
    cmd(dir.path()).arg("shell").assert().success().stdout(contains("GEA_COMPLETE=fish"));
    cmd(dir.path())
        .args(["alias", "set", "shell", "completion bash", "--clobber"])
        .assert()
        .success();
    cmd(dir.path()).arg("shell").assert().success().stdout(contains("GEA_COMPLETE=fish").not());
}

/// `alias delete` checks every name before deleting any, and `--all` needs `--yes` with no
/// terminal to ask.
#[test]
fn alias_delete_takes_several_names_or_all() {
    let dir = tmp();
    for (name, expansion) in [("a", "pr list"), ("b", "issue list"), ("c", "repo view")] {
        cmd(dir.path()).args(["alias", "set", name, expansion]).assert().success();
    }
    let names = || {
        let out = cmd(dir.path()).args(["alias", "list", "--json", "name"]).output().unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    cmd(dir.path())
        .args(["alias", "delete", "a", "nope", "b"])
        .assert()
        .code(2)
        .stderr(contains("\"nope\""))
        .stderr(contains("nothing was deleted"));
    assert_eq!(names(), r#"[{"name":"a"},{"name":"b"},{"name":"c"}]"#.to_owned() + "\n");

    cmd(dir.path()).args(["alias", "delete", "a", "b"]).assert().success();
    assert_eq!(names(), "[{\"name\":\"c\"}]\n");

    cmd(dir.path()).args(["alias", "delete", "--all"]).assert().code(2).stderr(contains("--yes"));
    cmd(dir.path()).args(["alias", "delete", "--all", "--yes"]).assert().success();
    assert_eq!(names(), "[]\n");
    // Nothing left is not an error.
    cmd(dir.path()).args(["alias", "delete", "--all"]).assert().success();
    cmd(dir.path()).args(["alias", "delete"]).assert().code(2);
}

/// The worst failure this file guards against: an alias loop hanging the process before it prints
/// anything. Detected at `set` time, and again at expansion time because `config.toml` can be
/// hand-edited — which is exactly what this test does.
///
/// The 30-second `Command::timeout` is the assertion: without the cycle check this never returns.
#[test]
fn a_hand_edited_alias_loop_fails_instead_of_hanging() {
    let dir = tmp();
    std::fs::write(dir.path().join("config.toml"), "[aliases]\na = \"b --x\"\nb = \"a --y\"\n")
        .expect("write config.toml");
    cmd(dir.path())
        .arg("a")
        .assert()
        .code(2)
        .stderr(contains("loop"))
        .stderr(contains("a -> b -> a"));
    // Set-time refusal covers the ordinary case.
    cmd(dir.path()).args(["alias", "set", "c", "a"]).assert().code(2).stderr(contains("loop"));
}

/// `$1` is positional, and arguments no placeholder consumed are appended — otherwise
/// `gea co 42 --force` would silently drop `--force`.
#[test]
fn placeholders_consume_positionally_and_the_rest_is_appended() {
    let dir = tmp();
    cmd(dir.path()).args(["alias", "set", "shell", "completion $1"]).assert().success();
    cmd(dir.path())
        .args(["shell", "fish"])
        .assert()
        .success()
        .stdout(contains("GEA_COMPLETE=fish"));
    // A missing placeholder names the alias and how many arguments it wants, rather than sending
    // a literal `$1` on to the command.
    cmd(dir.path()).arg("shell").assert().code(2).stderr(contains("$1"));
}

/// Import installs what it can and reports what it could not, rather than refusing the whole file
/// over one bad entry.
#[test]
fn alias_import_skips_what_it_cannot_use_and_keeps_the_rest() {
    let dir = tmp();
    let file = dir.path().join("aliases.toml");
    std::fs::write(
        &file,
        "[aliases]\n\
         mine = \"issue list --assignee @me\"\n\
         pr = \"pr list\"\n",
    )
    .expect("write");

    let out = cmd(dir.path()).args(["alias", "import"]).arg(&file).output().expect("gea runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("skipped pr"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Named fields, not bare `--json`: a bare one is field discovery and prints names, which is
    // gea's documented divergence from `gh` (docs/output.md, divergence 2).
    let listed = cmd(dir.path())
        .args(["alias", "list", "--json", "name,expansion"])
        .output()
        .expect("gea runs");
    let json: serde_json::Value = serde_json::from_slice(&listed.stdout).expect("valid JSON");
    assert_eq!(json.as_array().map(Vec::len), Some(1), "{json}");
    assert_eq!(json[0]["name"], serde_json::json!("mine"));
}

// ------------------------------------------------------------------------------- completion

/// Bug this prevents: silently omitting layer 2 from completions. The default script calls back
/// into gea, which completes every layer; the `--static` one omits raw operations, deliberately,
/// and the help text has to say so — a completion that quietly covers half the tool teaches users
/// the other half does not exist.
#[test]
fn completion_covers_layers_one_and_three_and_admits_what_it_omits() {
    let dir = tmp();
    for shell in ["bash", "zsh", "fish", "powershell", "elvish"] {
        let out = cmd(dir.path()).args(["completion", shell]).output().expect("gea runs");
        assert!(out.status.success(), "{shell}: {}", String::from_utf8_lossy(&out.stderr));
        assert!(String::from_utf8_lossy(&out.stdout).contains("GEA_COMPLETE"), "{shell}");
        let out =
            cmd(dir.path()).args(["completion", shell, "--static"]).output().expect("gea runs");
        assert!(out.status.success(), "{shell}: {}", String::from_utf8_lossy(&out.stderr));
        let script = String::from_utf8_lossy(&out.stdout);
        for word in ["auth", "config", "alias", "status", "upgrade", "api", "raw"] {
            assert!(script.contains(word), "{shell} script omits {word}");
        }
    }
    cmd(dir.path())
        .args(["completion", "--help"])
        .assert()
        .success()
        .stdout(contains("Individual raw operations are not included"))
        .stdout(contains("gea raw search"));
}

/// Completions must be generatable with no configuration at all — it is the first thing a user
/// runs, often before `auth login`.
#[test]
fn completion_needs_no_host_no_token_and_no_network() {
    let dir = tmp();
    cmd(dir.path()).args(["completion", "fish"]).assert().success();
    assert!(!dir.path().join("hosts.toml").exists());
}

// ---------------------------------------------------------------------------------- goldens

/// Human output for the three commands that render without a network, as one snapshot.
///
/// A golden rather than assertions because layout is the thing being fixed: column alignment, the
/// order of the stanza's fields, and the fact that an unset key still gets a row.
#[test]
fn human_output_goldens() {
    let dir = tmp();
    without_any_token(dir.path());
    std::fs::write(
        dir.path().join("config.toml"),
        "editor = \"hx\"\n\n[aliases]\nprs = \"pr list --json number,title\"\nco = \"pr checkout $1\"\n\n[hosts.\"git.example.org\"]\npager = \"cat\"\n",
    )
    .expect("write config.toml");

    let mut report = String::new();
    for args in [
        &["auth", "status"][..],
        &["config", "list"][..],
        &["config", "list", "--host", "git.example.org"][..],
        &["alias", "list"][..],
    ] {
        let out = tty(dir.path()).args(args).output().expect("gea runs");
        report.push_str(&format!("== gea {}\n", args.join(" ")));
        report.push_str(&String::from_utf8_lossy(&out.stdout));
        report.push('\n');
    }
    insta::assert_snapshot!(report);
}

/// The same three commands piped, which is the stable machine-readable contract: TSV with no
/// header, no padding, and empty cells preserved.
#[test]
fn piped_output_goldens() {
    let dir = tmp();
    without_any_token(dir.path());
    std::fs::write(
        dir.path().join("config.toml"),
        "editor = \"hx\"\n\n[aliases]\nprs = \"pr list\"\n",
    )
    .expect("write config.toml");

    let mut report = String::new();
    for args in [
        &["config", "list"][..],
        &["alias", "list"][..],
        &["auth", "status", "--json", "host,login,authenticated,scopes"][..],
    ] {
        let out = cmd(dir.path()).args(args).output().expect("gea runs");
        report.push_str(&format!("== gea {}\n", args.join(" ")));
        report.push_str(&String::from_utf8_lossy(&out.stdout));
        report.push('\n');
    }
    insta::assert_snapshot!(report);
}

/// What every local leaf prints in each output mode: human (piped), `--json <fields>`, `--jq`,
/// bare `--json`, and the leaves that ignore the output flags, with the exit code.
#[test]
fn local_leaves_in_every_output_mode() {
    let dir = tmp();
    with_file_token(dir.path());
    std::fs::write(
        dir.path().join("config.toml"),
        "editor = \"hx\"\n\n[aliases]\nprs = \"pr list\"\n",
    )
    .expect("write config.toml");

    let mut report = String::new();
    for args in [
        &["alias", "list"][..],
        &["alias", "list", "--json", "name"][..],
        &["alias", "list", "--jq", ".[].expansion"][..],
        &["alias", "list", "--json"][..],
        &["config", "list", "--json", "key,value"][..],
        &["config", "list", "--jq", ".[0].key"][..],
        &["config", "list", "--json"][..],
        &["config", "get", "editor"][..],
        &["config", "get", "editor", "--json", "value,source"][..],
        &["auth", "status", "--json"][..],
        &["auth", "status", "--jq", ".[].login"][..],
        &["auth", "token", "--jq", "."][..],
        &["auth", "switch", "--host", "localhost:1", "--login", "perf3ct"][..],
        &["auth", "switch", "--host", "localhost:1", "--login", "perf3ct", "--json", "x"][..],
        &["schema", "topic", "list"][..],
        &["schema", "topic", "list", "--jq", ".commands[0].command"][..],
        &["help", "environment", "--json", "x"][..],
    ] {
        let out = cmd(dir.path()).args(args).output().expect("gea runs");
        report.push_str(&format!("== gea {}\n", args.join(" ")));
        report.push_str(&String::from_utf8_lossy(&out.stdout).replace(PLANTED_TOKEN, "<token>"));
        report.push_str(&format!("-> {:?}\n\n", out.status.code()));
    }
    insta::assert_snapshot!(report);
}

/// `--output` receives exactly what stdout would have, and stdout receives nothing, for every
/// local leaf that prints something.
#[test]
fn local_leaves_write_to_output_what_they_would_print() {
    let runs: &[&[&str]] = &[
        &["alias", "list"],
        &["alias", "list", "--json", "name"],
        &["config", "list"],
        &["config", "get", "editor"],
        &["auth", "status", "--json", "host,login"],
        &["auth", "token"],
        &["auth", "switch", "--host", "localhost:1", "--login", "perf3ct"],
        &["auth", "logout", "--host", "localhost:1", "--yes"],
        &["schema"],
        &["help", "environment"],
        &["completion", "bash"],
        &["man", "pr", "list"],
    ];
    for args in runs {
        let setup = || {
            let dir = tmp();
            with_file_token(dir.path());
            std::fs::write(
                dir.path().join("config.toml"),
                "editor = \"hx\"\n\n[aliases]\nprs = \"pr list\"\n",
            )
            .expect("write config.toml");
            dir
        };
        let dir = setup();
        let printed = cmd(dir.path()).args(*args).output().expect("gea runs");
        assert!(
            printed.status.success(),
            "gea {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&printed.stderr)
        );
        assert!(!printed.stdout.is_empty(), "gea {} printed nothing", args.join(" "));

        let dir = setup();
        let file = dir.path().join("out");
        let saved =
            cmd(dir.path()).arg("--output").arg(&file).args(*args).output().expect("gea runs");
        assert!(
            saved.status.success(),
            "gea {} --output: {}",
            args.join(" "),
            String::from_utf8_lossy(&saved.stderr)
        );
        assert!(saved.stdout.is_empty(), "gea {} --output still printed", args.join(" "));
        assert_eq!(
            std::fs::read(&file).expect("--output was written"),
            printed.stdout,
            "gea {}",
            args.join(" ")
        );
    }
}

/// An unencrypted ed25519 key file in `dir`, made from a fixed seed: one key every login in a
/// test signs with.
fn ed25519_key(dir: &Path) -> std::path::PathBuf {
    let pair = ssh_key::private::Ed25519Keypair::from_seed(&[7u8; 32]);
    let key = ssh_key::PrivateKey::from(pair);
    let text = key.to_openssh(ssh_key::LineEnding::LF).expect("an OpenSSH key");
    let path = dir.join("id_ed25519");
    std::fs::write(&path, text.as_bytes()).expect("write the key");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("chmod");
    }
    path
}

/// Bug this prevents: nobody told that a server a key logs in to can use its signatures on any
/// other instance that has the key (Gitea compares neither the signed `Host` nor the digest),
/// least of all when gea itself has such a login on another host.
#[test]
fn a_login_with_a_key_another_host_has_names_that_host() {
    let dir = tmp();
    let key = ed25519_key(dir.path());
    let key = key.to_str().unwrap();
    let (one, two) = (user_stub("me"), user_stub("me"));
    let login = |host: &str| {
        let out = cmd(dir.path())
            .args(["auth", "login", "--host", host, "--ssh-key", key, "--insecure-storage"])
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "{err}");
        err
    };
    let first = login(&one);
    assert!(first.contains("note: use a key that is only on"), "{first}");
    let again = login(&one);
    assert!(!again.contains("also signs for"), "its own login is no other: {again}");
    // The fingerprint is public, and is what is compared: no other login's stored credential
    // is read (a keyring would ask for it), so one gone from the store is still found.
    let hosts = dir.path().join("hosts.toml");
    let text = std::fs::read_to_string(&hosts).unwrap();
    assert!(text.contains("ssh_key = \"SHA256:"), "{text}");
    let unread: String = text
        .lines()
        .filter(|l| !l.trim_start().starts_with("token ="))
        .map(|l| format!("{l}\n"))
        .collect();
    std::fs::write(&hosts, unread).unwrap();
    let second = login(&two);
    let port = one.rsplit(':').next().unwrap();
    assert!(second.contains("warning: this key also signs for"), "{second}");
    assert!(second.contains(&format!(":{port}")), "names the other host: {second}");
}

/// A loopback instance that moved to https: every request answered with a 301 to the same
/// path over https on the same port. Its address, and each request head it read.
fn moved_to_https() -> (std::net::SocketAddr, std::sync::mpsc::Receiver<String>) {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("an address");
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let Ok(clone) = stream.try_clone() else { continue };
            let mut reader = BufReader::new(clone);
            let mut head = String::new();
            let mut path = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if path.is_empty() {
                    path = line.split(' ').nth(1).unwrap_or("/").to_owned();
                }
                head.push_str(&line);
            }
            let _ = tx.send(head);
            let _ = write!(
                stream,
                "HTTP/1.1 301 Moved Permanently\r\nLocation: https://{addr}{path}\r\n\
                 Connection: close\r\nContent-Length: 0\r\n\r\n"
            );
        }
    });
    (addr, rx)
}

/// Bug this prevents: `auth login` at an `http://` address of an instance that moved to https
/// sending the token over plain http before the redirect, and saving the `http://` address.
/// fjo's login asks first, with no credential, and logs in at the https address.
#[test]
fn a_login_at_http_of_an_instance_on_https_sends_no_token_over_http() {
    let (addr, rx) = moved_to_https();
    let dir = tmp();
    let out = cmd(dir.path())
        .args(["auth", "login", "--host", &format!("http://{addr}"), "--with-token"])
        .write_stdin("sekrit-token\n")
        .output()
        .unwrap();
    let heads: Vec<String> = rx.try_iter().collect();
    assert!(!heads.is_empty(), "the instance was never asked");
    for head in &heads {
        assert!(!head.contains("sekrit-token"), "the token crossed plain http:\n{head}");
        assert!(!head.to_ascii_lowercase().contains("authorization"), "{head}");
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains(&format!("https://{addr}")), "{stderr}");
    assert!(
        !dir.path().join("hosts.toml").exists() || {
            let saved = std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap();
            !saved.contains("http://")
        }
    );
}

/// Bug this prevents: logging in again to a host saved as `http://` sending the token over
/// plain http, as only a new host's address was asked about first. Any `http://` address is.
#[test]
fn a_login_again_at_a_saved_http_host_on_https_sends_no_token_over_http() {
    let (addr, rx) = moved_to_https();
    let dir = tmp();
    let hosts = format!(
        "[[hosts]]\nname = \"{addr}\"\nurl = \"http://{addr}\"\nactive_login = \"me\"\n\n\
         [[hosts.logins]]\nuser = \"me\"\ntoken = \"old-token\"\n"
    );
    let path = dir.path().join("hosts.toml");
    std::fs::write(&path, hosts).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let out = cmd(dir.path())
        .args(["auth", "login", "--host", &format!("http://{addr}"), "--with-token"])
        .write_stdin("sekrit-token\n")
        .output()
        .unwrap();
    let heads: Vec<String> = rx.try_iter().collect();
    assert!(!heads.is_empty(), "the instance was never asked");
    for head in &heads {
        assert!(!head.contains("sekrit-token"), "the token crossed plain http:\n{head}");
        assert!(!head.to_ascii_lowercase().contains("authorization"), "{head}");
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains(&format!("https://{addr}")), "{stderr}");
}

/// A loopback instance on `localhost` that moved to https on the same port: a plain request is
/// answered with a 301 to its https address, and one over TLS (the test CA's `server.pem`) with
/// `GET /user`'s reply for `login`. Its port, and each plain request head it read.
fn moved_to_tls(login: &'static str) -> (u16, std::sync::mpsc::Receiver<String>) {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    use std::io::{BufRead, BufReader, Write};
    let provider = std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let certs: Vec<CertificateDer<'static>> =
        CertificateDer::pem_file_iter(tls_fixture("server.pem"))
            .expect("server.pem")
            .collect::<Result<_, _>>()
            .expect("certs");
    let key = PrivateKeyDer::from_pem_file(tls_fixture("server.key")).expect("server.key");
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("versions")
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .expect("server config");
    let config = std::sync::Arc::new(config);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("an address").port();
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        for tcp in listener.incoming().flatten() {
            let mut first = [0u8; 1];
            if tcp.peek(&mut first).is_err() {
                continue;
            }
            let body = format!(r#"{{"id":1,"login":"{login}"}}"#);
            if first[0] == 0x16 {
                let Ok(conn) = rustls::ServerConnection::new(config.clone()) else { continue };
                let mut tls = rustls::StreamOwned::new(conn, tcp);
                let mut reader = BufReader::new(&mut tls);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                }
                let _ = write!(
                    tls,
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                tls.conn.send_close_notify();
                let _ = tls.flush();
                continue;
            }
            let mut tcp = tcp;
            let Ok(clone) = tcp.try_clone() else { continue };
            let mut reader = BufReader::new(clone);
            let (mut head, mut path) = (String::new(), String::new());
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if path.is_empty() {
                    path = line.split(' ').nth(1).unwrap_or("/").to_owned();
                }
                head.push_str(&line);
            }
            let _ = tx.send(head);
            let _ = write!(
                tcp,
                "HTTP/1.1 301 Moved Permanently\r\nLocation: https://localhost:{port}{path}\r\n\
                 Connection: close\r\nContent-Length: 0\r\n\r\n"
            );
        }
    });
    (port, rx)
}

/// `hosts.toml` in `dir`, at 0600, as `text` writes it.
fn write_hosts_toml(dir: &Path, text: &str) {
    let path = dir.join("hosts.toml");
    std::fs::write(&path, text).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}

/// A saved `http://` host on `localhost:{port}` with a client certificate and key and the test
/// CA, logged in to again with a new certificate holding its own key; git's global file in `dir`
/// has gea's helper for the old address. The login's stderr, and git's `config --file` on that
/// file.
fn log_in_again_after_the_move(
    dir: &Path,
    port: u16,
) -> (String, impl Fn(&[&str]) -> String + use<>) {
    let pem = |f: &str| tls_fixture(f).to_str().unwrap().to_owned();
    let old = format!("http://localhost:{port}");
    write_hosts_toml(
        dir,
        &format!(
            "[[hosts]]\nname = \"localhost:{port}\"\nurl = \"{old}\"\nca_file = \"{}\"\n\
             client_cert = \"{}\"\nclient_key = \"{}\"\nactive_login = \"me\"\n\n\
             [[hosts.logins]]\nuser = \"me\"\ntoken = \"old-token\"\n",
            pem("ca.pem"),
            pem("client.pem"),
            pem("client.key"),
        ),
    );
    let gitconfig = dir.join("gitconfig");
    let file = gitconfig.clone();
    let git = move |args: &[&str]| {
        let out = gea_testenv::git()
            .args(["config", "--file"])
            .arg(&file)
            .args(args)
            .output()
            .expect("git runs");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    git(&["--add", &format!("credential.{old}.helper"), ""]);
    git(&["--add", &format!("credential.{old}.helper"), "!/usr/local/bin/gea auth git-credential"]);
    let both = dir.join("both.pem");
    let read = |f: &str| std::fs::read_to_string(tls_fixture(f)).unwrap();
    std::fs::write(&both, read("server.pem") + &read("server.key")).unwrap();
    let out = cmd(dir)
        .env("HOME", dir)
        .env("GIT_CONFIG_GLOBAL", &gitconfig)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["auth", "login", "--host", &old, "--with-token", "--client-cert"])
        .arg(&both)
        .write_stdin("new-token\n")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "{stderr}");
    let saved = std::fs::read_to_string(dir.join("hosts.toml")).unwrap();
    assert!(saved.contains(&format!("url = \"https://localhost:{port}\"")), "{saved}");
    (stderr, git)
}

/// Bug this prevents: the note that a saved host's old client key was cleared lost when it
/// moved to https, as the login's settings were applied again after the move.
#[test]
fn a_saved_host_that_moved_to_https_says_its_client_key_was_cleared() {
    let (port, _) = moved_to_tls("me");
    let dir = tmp();
    let (stderr, _) = log_in_again_after_the_move(dir.path(), port);
    assert!(stderr.contains("client_key cleared"), "{stderr}");
}

/// Bug this prevents: a saved `http://` host that moved to https left git calling gea for the
/// old address only, through the `credential.<url>` entries `setup-git` wrote for it.
#[test]
fn a_saved_host_that_moved_to_https_takes_its_git_entries_along() {
    let (port, _) = moved_to_tls("me");
    let dir = tmp();
    let (stderr, git) = log_in_again_after_the_move(dir.path(), port);
    assert_eq!(git(&["--get-all", &format!("credential.http://localhost:{port}.helper")]), "");
    let moved = git(&["--get-all", &format!("credential.https://localhost:{port}.helper")]);
    assert!(moved.contains("auth git-credential"), "{moved}\n{stderr}");
    // Bug this prevents: git given gea's helper for the https address, but not the CA and
    // client certificate it needs to reach it at all.
    let ssl = git(&["--get-regexp", r"^http\..*\.ssl"]);
    assert!(ssl.contains(&format!("https://localhost:{port}/.sslcainfo")), "{ssl}\n{stderr}");
    assert!(ssl.contains("ca.pem") && ssl.contains("both.pem"), "{ssl}");
}

/// Bug this prevents: gea's helper for a saved host that moved to https set in a file
/// `setup-git` does not write (one the global file includes), left at the old address with
/// nothing said. It is left, and the command that sets the new address up is said.
#[test]
fn a_helper_gea_does_not_rewrite_is_said_when_its_host_moves() {
    let (port, _) = moved_to_tls("me");
    let dir = tmp();
    let included = dir.path().join("included.gitconfig");
    let old = format!("http://localhost:{port}");
    let set = |file: &Path, args: &[&str]| {
        let ok = gea_testenv::git()
            .args(["config", "--file"])
            .arg(file)
            .args(args)
            .status()
            .expect("git runs");
        assert!(ok.success());
    };
    set(
        &included,
        &["--add", &format!("credential.{old}.helper"), "!/opt/gea auth git-credential"],
    );
    set(&dir.path().join("gitconfig"), &["include.path", included.to_str().unwrap()]);
    let (stderr, _) = log_in_again_after_the_move(dir.path(), port);
    assert!(stderr.contains(&format!("gea auth setup-git --host localhost:{port}")), "{stderr}");
    let still = std::fs::read_to_string(&included).unwrap();
    assert!(still.contains(&old), "{still}");
}

/// Bug this prevents: a saved `http://` host moved to an https address another saved entry is
/// already at, leaving one instance saved twice under two names.
#[test]
fn a_saved_host_is_not_moved_onto_another() {
    let (port, rx) = moved_to_tls("me");
    let dir = tmp();
    let (old, new) = (format!("http://localhost:{port}"), format!("https://localhost:{port}"));
    write_hosts_toml(
        dir.path(),
        &format!(
            "[[hosts]]\nname = \"localhost:{port}\"\nurl = \"{old}\"\nactive_login = \"me\"\n\n\
             [[hosts.logins]]\nuser = \"me\"\ntoken = \"a\"\n\n\
             [[hosts]]\nname = \"box\"\nurl = \"{new}\"\nactive_login = \"me\"\n\n\
             [[hosts.logins]]\nuser = \"me\"\ntoken = \"b\"\n"
        ),
    );
    let out = cmd(dir.path())
        .args(["auth", "login", "--host", &old, "--with-token"])
        .write_stdin("new-token\n")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("box") && stderr.contains(&format!("localhost:{port}")), "{stderr}");
    // Bug this prevents: "logging in there" said of a move that was then refused.
    assert!(!stderr.contains("logging in there"), "{stderr}");
    for head in rx.try_iter() {
        assert!(!head.contains("new-token"), "{head}");
    }
}

/// Bug this prevents: a saved `http://` host moved to https by naming it over https (`auth login
/// --host https://NAME`, `config set --host https://NAME`) leaving git calling gea for the old
/// address only: only a move found by asking the instance took git's entries along.
#[test]
fn a_host_moved_to_https_by_name_takes_its_git_entries_along() {
    let (port, _) = moved_to_tls("me");
    for how in ["login", "config"] {
        let dir = tmp();
        let pem = |f: &str| tls_fixture(f).to_str().unwrap().to_owned();
        let (old, new) = (format!("http://localhost:{port}"), format!("https://localhost:{port}"));
        write_hosts_toml(
            dir.path(),
            &format!(
                "[[hosts]]\nname = \"localhost:{port}\"\nurl = \"{old}\"\nca_file = \"{}\"\n\
                 active_login = \"me\"\n\n[[hosts.logins]]\nuser = \"me\"\ntoken = \"t\"\n",
                pem("ca.pem"),
            ),
        );
        let gitconfig = dir.path().join("gitconfig");
        let git = |args: &[&str]| {
            let out = gea_testenv::git()
                .args(["config", "--file"])
                .arg(&gitconfig)
                .args(args)
                .output()
                .expect("git runs");
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        git(&[
            "--add",
            &format!("credential.{old}.helper"),
            "!/usr/local/bin/gea auth git-credential",
        ]);
        let mut c = cmd(dir.path());
        c.env("HOME", dir.path())
            .env("GIT_CONFIG_GLOBAL", &gitconfig)
            .env("GIT_CONFIG_NOSYSTEM", "1");
        match how {
            "login" => {
                c.args(["auth", "login", "--host", &new, "--with-token"]).write_stdin("t2\n")
            }
            _ => c.args(["config", "set", "ca_file", &pem("ca.pem"), "--host", &new]),
        };
        let out = c.output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{how}: {stderr}");
        let moved = git(&["--get-all", &format!("credential.{new}.helper")]);
        assert!(moved.contains("auth git-credential"), "{how}: {moved}\n{stderr}");
    }
}

/// Bug this prevents: an `HTTP://` address (the scheme in capitals) not asked whether the
/// instance moved to https, so the token crossed plain http.
#[test]
fn a_login_at_an_http_address_in_capitals_sends_no_token_over_http() {
    let (addr, rx) = moved_to_https();
    let dir = tmp();
    // As typed, and as hosts.toml may save it, written by hand.
    let _ = cmd(dir.path())
        .args(["auth", "login", "--host", &format!("HTTP://{addr}"), "--with-token"])
        .write_stdin("sekrit-token\n")
        .output()
        .unwrap();
    write_hosts_toml(
        dir.path(),
        &format!(
            "[[hosts]]\nname = \"{addr}\"\nurl = \"HTTP://{addr}\"\nactive_login = \"me\"\n\n\
             [[hosts.logins]]\nuser = \"me\"\ntoken = \"old\"\n"
        ),
    );
    let _ = cmd(dir.path())
        .args(["auth", "login", "--host", &addr.to_string(), "--with-token"])
        .write_stdin("sekrit-token\n")
        .output()
        .unwrap();
    let heads: Vec<String> = rx.try_iter().collect();
    assert!(!heads.is_empty(), "the instance was never asked");
    for head in &heads {
        assert!(!head.contains("sekrit-token"), "the token crossed plain http:\n{head}");
    }
}

/// Bug this prevents: a new `http://` address that moves to an https address another entry is
/// saved at saved a second time, under a second name.
#[test]
fn a_new_host_that_moves_onto_a_saved_one_is_not_saved_twice() {
    let (addr, _) = moved_to_https();
    let dir = tmp();
    write_hosts_toml(
        dir.path(),
        &format!(
            "[[hosts]]\nname = \"box\"\nurl = \"https://{addr}\"\nactive_login = \"me\"\n\n\
             [[hosts.logins]]\nuser = \"me\"\ntoken = \"b\"\n"
        ),
    );
    let out = cmd(dir.path())
        .args(["auth", "login", "--host", &format!("http://{addr}"), "--with-token"])
        .write_stdin("t\n")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("box"), "{stderr}");
    let saved = std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap();
    assert_eq!(saved.matches("[[hosts]]").count(), 1, "{saved}");
}

/// A saved `http://` host on `localhost:{port}` (the test CA's) logged in to again, which finds
/// it moved to https; with `env` set for git, `HOME` at `dir`. The login's stderr.
fn relogin_after_the_move(dir: &Path, port: u16, env: &[(&str, std::path::PathBuf)]) -> String {
    let ca = tls_fixture("ca.pem").to_str().unwrap().to_owned();
    write_hosts_toml(
        dir,
        &format!(
            "[[hosts]]\nname = \"localhost:{port}\"\nurl = \"http://localhost:{port}\"\n\
             ca_file = \"{ca}\"\nactive_login = \"me\"\n\n[[hosts.logins]]\nuser = \"me\"\n\
             token = \"old\"\n"
        ),
    );
    let mut c = cmd(dir);
    c.env("HOME", dir).env("GIT_CONFIG_NOSYSTEM", "1").env_remove("GIT_CONFIG_GLOBAL");
    for (k, v) in env {
        c.env(k, v);
    }
    let out = c
        .args(["auth", "login", "--host", &format!("http://localhost:{port}"), "--with-token"])
        .write_stdin("new\n")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "{stderr}");
    stderr
}

/// `git config --file file args…`, its stdout.
fn git_file(file: &Path, args: &[&str]) -> String {
    let out = gea_testenv::git()
        .args(["config", "--file"])
        .arg(file)
        .args(args)
        .output()
        .expect("git runs");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Bug this prevents: gea's helper for a moved host set in git's XDG file
/// (`~/.config/git/config`), read as global but not written by `--global`, marked as moved
/// though it stayed at the old address.
#[test]
fn a_helper_in_gits_xdg_file_is_moved_in_that_file() {
    let (port, _) = moved_to_tls("me");
    let dir = tmp();
    let xdg = dir.path().join("xdg");
    std::fs::create_dir_all(xdg.join("git")).unwrap();
    let file = xdg.join("git/config");
    // `--global` writes `~/.gitconfig` once it exists, though it reads both.
    git_file(&dir.path().join(".gitconfig"), &["user.name", "me"]);
    let old = format!("credential.http://localhost:{port}.helper");
    git_file(&file, &["--add", &old, "!/usr/local/bin/gea auth git-credential"]);
    let stderr = relogin_after_the_move(dir.path(), port, &[("XDG_CONFIG_HOME", xdg.clone())]);
    let new = format!("credential.https://localhost:{port}.helper");
    assert!(git_file(&file, &["--get-all", &new]).contains("auth git-credential"), "{stderr}");
    assert_eq!(git_file(&file, &["--get-all", &old]), "", "{stderr}");

    // Bug this prevents: `XDG_CONFIG_HOME` with a trailing slash, for which git names the file
    // `…/xdg//git/config`, taken for another file than the one gea knows, and left behind.
    git_file(&file, &["--remove-section", &format!("credential.https://localhost:{port}")]);
    git_file(&file, &["--add", &old, "!/usr/local/bin/gea auth git-credential"]);
    let slashed = std::path::PathBuf::from(format!("{}/", xdg.display()));
    let stderr = relogin_after_the_move(dir.path(), port, &[("XDG_CONFIG_HOME", slashed)]);
    assert!(git_file(&file, &["--get-all", &new]).contains("auth git-credential"), "{stderr}");
    assert_eq!(git_file(&file, &["--get-all", &old]), "", "{stderr}");
}

/// Bug this prevents: a moved host's `credential.<old>` section renamed after a
/// `credential.<new>` section already in the file, so its `helper = ""` reset, now later,
/// turned off the helpers set there. Only gea's own entries move then.
#[test]
fn a_moved_helper_does_not_turn_off_one_already_set_for_the_new_address() {
    let (port, _) = moved_to_tls("me");
    let dir = tmp();
    let file = dir.path().join("gitconfig");
    let (old, new) = (
        format!("credential.http://localhost:{port}.helper"),
        format!("credential.https://localhost:{port}.helper"),
    );
    git_file(&file, &["--add", &new, "store"]);
    git_file(&file, &["--add", &old, ""]);
    git_file(&file, &["--add", &old, "!/usr/local/bin/gea auth git-credential"]);
    let stderr = relogin_after_the_move(dir.path(), port, &[("GIT_CONFIG_GLOBAL", file.clone())]);
    let helpers: Vec<String> =
        git_file(&file, &["--get-all", &new]).lines().map(str::to_owned).collect();
    assert_eq!(helpers.first().map(String::as_str), Some("store"), "{helpers:?}\n{stderr}");
    assert!(helpers.iter().any(|h| h.contains("auth git-credential")), "{helpers:?}\n{stderr}");
    assert!(!helpers.iter().skip(1).any(String::is_empty), "a reset after store: {helpers:?}");
}

/// Bug this prevents: a `credential.<new>/` section (the address with a trailing slash, which git
/// matches as the same) not found, so the old section was renamed after it, its `helper = ""`
/// turning off the helpers set there; and gea's helper added again where it was already.
#[test]
fn a_section_for_the_new_address_is_found_however_spelled_and_not_doubled() {
    let (port, _) = moved_to_tls("me");
    let dir = tmp();
    let file = dir.path().join("gitconfig");
    let gea = "!/usr/local/bin/gea auth git-credential";
    let (old, slashed, new) = (
        format!("credential.http://localhost:{port}.helper"),
        format!("credential.https://localhost:{port}/.helper"),
        format!("credential.https://localhost:{port}.helper"),
    );
    git_file(&file, &["--add", &slashed, "store"]);
    git_file(&file, &["--add", &slashed, gea]);
    git_file(&file, &["--add", &old, ""]);
    git_file(&file, &["--add", &old, gea]);
    let stderr = relogin_after_the_move(dir.path(), port, &[("GIT_CONFIG_GLOBAL", file.clone())]);
    let there: Vec<String> =
        git_file(&file, &["--get-all", &slashed]).lines().map(str::to_owned).collect();
    assert_eq!(there, ["store", gea], "{stderr}");
    // Nothing renamed after it, with its reset.
    assert_eq!(git_file(&file, &["--get-all", &new]), "", "{stderr}");
    assert_eq!(git_file(&file, &["--get-all", &old]).matches("gea").count(), 0, "{stderr}");
}

/// The tests here that run git, run with git's repository variables set, as `git rebase --exec`
/// and a hook set them. Bug this prevents: they changed the repository the variables name.
#[test]
fn the_callers_repository_is_left_alone() {
    gea_testenv::assert_tests_leave_the_callers_repository_alone(&[
        "a_helper_gea_does_not_rewrite_is_said_when_its_host_moves",
        "a_helper_in_gits_xdg_file_is_moved_in_that_file",
        "a_host_moved_to_https_by_name_takes_its_git_entries_along",
        "a_moved_helper_does_not_turn_off_one_already_set_for_the_new_address",
        "a_saved_host_that_moved_to_https_says_its_client_key_was_cleared",
        "a_saved_host_that_moved_to_https_takes_its_git_entries_along",
        "a_section_for_the_new_address_is_found_however_spelled_and_not_doubled",
        "setting_ca_file_says_git_trusts_it_alone",
    ]);
}
