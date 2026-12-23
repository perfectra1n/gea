//! Signed API requests (`gea auth login --ssh-key` / `--ssh-agent-key`) against a real Gitea.
//!
//! The server is the only possible oracle: a signature a mock accepts proves nothing about
//! whether Gitea's verifier (`services/auth/httpsign.go`) does. Each test registers a fresh key on
//! a fresh account, logs in with it into a configuration directory of its own, and then lets the
//! server say who the signed requests belong to.

use std::path::{Path, PathBuf};
use std::process::Command;

use gea_itest::{Instance, Run, cover, instance_or_skip};

/// A scratch directory of this test's own: keys, configuration, an agent socket.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let d =
            std::env::temp_dir().join(format!("gea-itest-httpsig-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).expect("a scratch directory");
        Self(d)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// An unencrypted key of `kind` at `<dir>/<name>`, made by ssh-keygen; returns the private
/// key's path.
fn keygen(dir: &Scratch, name: &str, kind: &[&str]) -> PathBuf {
    let path = dir.path().join(name);
    let out = Command::new("ssh-keygen")
        .args(["-q", "-N", "", "-C", "gea-itest-httpsig"])
        .args(kind)
        .arg("-f")
        .arg(&path)
        .output()
        .expect("ssh-keygen is needed to make a key the server will parse");
    assert!(out.status.success(), "ssh-keygen: {}", String::from_utf8_lossy(&out.stderr));
    path
}

fn public(key: &Path) -> String {
    std::fs::read_to_string(key.with_extension("pub"))
        .expect("the .pub beside the key")
        .trim()
        .to_owned()
}

/// `SHA256:…` of a public key, as ssh-keygen prints it.
fn fingerprint(key: &Path) -> String {
    let out = Command::new("ssh-keygen")
        .arg("-lf")
        .arg(key.with_extension("pub"))
        .output()
        .expect("ssh-keygen -l");
    String::from_utf8_lossy(&out.stdout).split_whitespace().nth(1).unwrap_or_default().to_owned()
}

/// A fresh account, with `keys` registered on it by the admin. Returns its name.
fn account(inst: &Instance, tag: &str, keys: &[&Path]) -> String {
    let name = format!("sig{tag}{}", std::process::id());
    let (code, body) = inst.api(
        "POST",
        "admin/users",
        Some(&format!(
            r#"{{"username":"{name}","email":"{name}@example.invalid","password":"gea-itest-sig-4","must_change_password":false}}"#
        )),
    );
    assert!((200..300).contains(&code) || code == 422, "could not create {name}: {code}: {body}");
    for (i, key) in keys.iter().enumerate() {
        let body =
            serde_json::json!({ "key": public(key), "title": format!("sig{i}") }).to_string();
        let (code, reply) = inst.api("POST", &format!("admin/users/{name}/keys"), Some(&body));
        assert!((200..300).contains(&code), "could not add a key to {name}: {code}: {reply}");
    }
    name
}

/// `gea` with this test's own configuration and no token anywhere.
fn gea(inst: &Instance, dir: &Scratch, extra: &[(&str, &str)], args: &[&str]) -> Run {
    let cfg = dir.path().join("config").to_string_lossy().into_owned();
    let mut env: Vec<(&str, &str)> = vec![
        ("GEA_CONFIG_DIR", &cfg),
        ("GEA_CREDENTIAL_STORE", "file"),
        ("GEA_PROMPT_DISABLED", "1"),
        ("GEA_TOKEN", ""),
    ];
    env.extend_from_slice(extra);
    inst.gea_env(Path::new("."), &env, args)
}

#[test]
fn an_ssh_key_signs_reads_and_writes() {
    let inst = instance_or_skip!();
    cover!(
        porcelain: ["auth login", "auth status", "repo create", "repo view"],
        hits: ["userGetCurrent", "createCurrentUserRepo"],
    );
    let dir = Scratch::new("key");
    let key = keygen(&dir, "id_ed25519", &["-t", "ed25519"]);
    let name = account(inst, "k", &[&key]);
    let key_arg = key.to_string_lossy().into_owned();

    // A key the account does not have: the login fails, and says how to add it.
    let stranger = keygen(&dir, "id_stranger", &["-t", "ed25519"]);
    let stranger_arg = stranger.to_string_lossy().into_owned();
    let refused = gea(
        inst,
        &dir,
        &[],
        &["auth", "login", "--host", &inst.base_url, "--ssh-key", &stranger_arg],
    );
    assert_eq!(refused.code, Some(4), "{}", refused.stderr);
    // The hint may wrap; its two parts are what matter.
    refused.assert_says("gea user key add");
    refused.assert_says("id_stranger.pub");

    let login =
        gea(inst, &dir, &[], &["auth", "login", "--host", &inst.base_url, "--ssh-key", &key_arg]);
    login.assert_ok("gea auth login --ssh-key");
    login.assert_says(&format!("as {name}"));
    login.assert_says(&fingerprint(&key));

    let status =
        gea(inst, &dir, &[], &["auth", "status", "--json", "login,credential_kind,ssh_key"]);
    status.assert_ok("gea auth status --json");
    let row = &status.json()[0];
    assert_eq!(row["login"].as_str(), Some(name.as_str()), "{row}");
    assert_eq!(row["credential_kind"], "ssh-signature", "{row}");
    assert!(row["ssh_key"].as_str().is_some_and(|k| k.starts_with(&fingerprint(&key))), "{row}");

    // A write with a body, so the request carries a Digest too.
    let repo = format!("sig-test-{}", std::process::id());
    gea(inst, &dir, &[], &["repo", "create", &repo, "--private"])
        .assert_ok("gea repo create, signed");
    // A renamed repository answers its old name with a redirect. A server that chose what the
    // key signs could use the signature on another instance with the key, so it is not
    // followed signed: the error gives the new name, which works.
    let renamed = format!("{repo}-renamed");
    let (code, body) = inst.api(
        "PATCH",
        &format!("repos/{name}/{repo}"),
        Some(&format!(r#"{{"name":"{renamed}"}}"#)),
    );
    assert!((200..300).contains(&code), "could not rename {repo}: {code}: {body}");
    let old = format!("{name}/{repo}");
    let moved = gea(inst, &dir, &[], &["repo", "view", &old, "--json", "name"]);
    assert_eq!(moved.code, Some(1), "a redirect is not signed again: {}", moved.stderr);
    moved.assert_says(&format!("the repository is now called {name}/{renamed}"));
    let new = format!("{name}/{renamed}");
    let view = gea(inst, &dir, &[], &["repo", "view", &new, "--json", "name"]);
    view.assert_ok("gea repo view <new name>, signed");
    assert_eq!(view.json()["name"].as_str(), Some(renamed.as_str()), "{}", view.stdout);

    let me = gea(inst, &dir, &[], &["api", "/user"]);
    me.assert_ok("gea api /user, signed");
    assert_eq!(me.json()["login"].as_str(), Some(name.as_str()));

    // Take the key off the account: the same signature is now worth nothing.
    let (_, keys) = inst.api("GET", &format!("users/{name}/keys"), None);
    let keys: serde_json::Value = serde_json::from_str(&keys).expect("keys are JSON");
    for k in keys.as_array().into_iter().flatten() {
        let id = k["id"].as_i64().unwrap_or_default();
        inst.api("DELETE", &format!("admin/users/{name}/keys/{id}"), None);
    }
    let after = gea(inst, &dir, &[], &["api", "/user"]);
    assert_eq!(after.code, Some(4), "a removed key must not authenticate: {}", after.stderr);

    inst.api("DELETE", &format!("admin/users/{name}?purge=true"), None);
}

/// ssh-agent signs, RSA included: the path the key file cannot take.
#[test]
fn an_ssh_agent_key_signs_requests() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["auth login"], hits: ["userGetCurrent"]);
    let have = |tool: &str| gea_testenv::command(tool).arg("-h").output().is_ok();
    if !have("ssh-agent") || !have("ssh-add") {
        eprintln!("skipping: ssh-agent and ssh-add are needed");
        return;
    }
    let dir = Scratch::new("agent");
    let ed = keygen(&dir, "id_ed25519", &["-t", "ed25519"]);
    let rsa = keygen(&dir, "id_rsa", &["-t", "rsa", "-b", "3072"]);
    let name = account(inst, "a", &[&ed, &rsa]);

    let sock = dir.path().join("agent.sock");
    let sock_text = sock.to_string_lossy().into_owned();
    let agent = Command::new("ssh-agent").arg("-a").arg(&sock).output().expect("ssh-agent");
    assert!(agent.status.success(), "ssh-agent: {}", String::from_utf8_lossy(&agent.stderr));
    let pid = String::from_utf8_lossy(&agent.stdout)
        .split(';')
        .find_map(|p| p.trim().strip_prefix("SSH_AGENT_PID=").map(str::to_owned))
        .unwrap_or_default();
    for key in [&ed, &rsa] {
        let out =
            Command::new("ssh-add").arg(key).env("SSH_AUTH_SOCK", &sock).output().expect("ssh-add");
        assert!(out.status.success(), "ssh-add: {}", String::from_utf8_lossy(&out.stderr));
    }
    let with_agent = [("SSH_AUTH_SOCK", sock_text.as_str())];

    // Two keys and no fingerprint: refused, naming both.
    let ambiguous = gea(
        inst,
        &dir,
        &with_agent,
        &["auth", "login", "--host", &inst.base_url, "--ssh-agent-key"],
    );
    assert_eq!(ambiguous.code, Some(4), "{}", ambiguous.stderr);
    ambiguous.assert_says(&fingerprint(&rsa));

    let rsa_fp = fingerprint(&rsa);
    gea(
        inst,
        &dir,
        &with_agent,
        &["auth", "login", "--host", &inst.base_url, "--ssh-agent-key", &rsa_fp],
    )
    .assert_ok("gea auth login --ssh-agent-key <rsa>");
    let me = gea(inst, &dir, &with_agent, &["api", "/user"]);
    me.assert_ok("gea api /user, signed by the agent with RSA-SHA512");
    assert_eq!(me.json()["login"].as_str(), Some(name.as_str()));

    let _ = Command::new("ssh-agent").arg("-k").env("SSH_AGENT_PID", &pid).output();
    // With the agent gone, a request that needs the login is refused by the server, after a
    // warning that says why nothing was signed; one that needs no credential still runs.
    let gone = gea(inst, &dir, &with_agent, &["api", "/user"]);
    assert_eq!(gone.code, Some(4), "{}", gone.stderr);
    gone.assert_says("ssh-agent");
    gea(inst, &dir, &with_agent, &["api", "/version"]).assert_ok("gea api /version, unsigned");
    inst.api("DELETE", &format!("admin/users/{name}?purge=true"), None);
}
