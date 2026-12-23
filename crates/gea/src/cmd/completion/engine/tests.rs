//! The engine against the test seam's instance: what a TAB offers, what it asks the instance,
//! and what each shell's script is handed.

use std::ffi::OsString;
use std::sync::Arc;

use gitea_core::http::transport::{Canned, FakeTransport};

use super::*;
use crate::cmd::support::testing as t;
use crate::runtime::testing as seam;

fn words(w: &[&str]) -> Vec<OsString> {
    w.iter().map(OsString::from).collect()
}

/// Complete the last word of `line` for `shell`, against `fake`, in a checkout of `o/r` on the
/// seam's instance. Returns the candidates' values and helps.
fn tab_with(
    shell: Shell,
    line: &[&str],
    fake: &Arc<FakeTransport>,
    git: fn() -> gitea_core::context::git::FakeGit,
) -> Vec<(String, String)> {
    seam::install(seam::Seam { transport: fake.clone(), git });
    let found = complete(shell, words(line), line.len() - 1, None);
    seam::clear();
    crate::session::begin(&crate::global::GlobalOpts::default());
    found
        .iter()
        .map(|c| {
            let help = c.get_help().map(ToString::to_string).unwrap_or_default();
            (c.get_value().to_string_lossy().into_owned(), help)
        })
        .collect()
}

fn tab(line: &[&str], fake: &Arc<FakeTransport>) -> Vec<String> {
    tab_with(Shell::Fish, line, fake, t::checkout).into_iter().map(|(v, _)| v).collect()
}

/// A transport that answers nothing: proof a completion sent nothing it should not have.
fn silent() -> Arc<FakeTransport> {
    Arc::new(t::transport())
}

const ISSUES: &str =
    r#"[{"number":7,"title":"Fix the widget"},{"number":12,"title":"Crash on start"}]"#;

#[test]
fn completing_top_level_lists_groups_but_not_the_hidden_tea_aliases() {
    let found = tab(&["gea", ""], &silent());
    for group in ["pr", "issue", "doctor", "raw", "api"] {
        assert!(found.iter().any(|f| f == group), "{group} missing: {found:?}");
    }
    for (hidden, _) in crate::cmd::alias::BUILTIN {
        assert!(!found.iter().any(|f| f == hidden), "{hidden} offered: {found:?}");
    }
}

#[test]
fn raw_group_completes_its_operations_lazily() {
    let found = tab(&["gea", "raw", "repo", "create-pull"], &silent());
    assert!(found.contains(&"create-pull-request".to_owned()), "{found:?}");
    assert!(found.iter().all(|f| f.starts_with("create-pull")), "{found:?}");
}

#[test]
fn raw_leaf_flags_complete() {
    let found = tab(&["gea", "raw", "repo", "create-pull-request", "--he"], &silent());
    assert!(found.contains(&"--head".to_owned()), "{found:?}");
    let found = tab(&["gea", "raw", "repo", "create-pull-request", "--js"], &silent());
    assert!(found.contains(&"--json".to_owned()), "the globals reach raw leaves too: {found:?}");
}

#[test]
fn issue_numbers_complete_with_titles() {
    let fake = Arc::new(t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/o/r/issues",
        Canned::json(200, ISSUES),
    ));
    let found = tab_with(Shell::Fish, &["gea", "issue", "view", ""], &fake, t::checkout);
    assert!(found.contains(&("7".to_owned(), "Fix the widget".to_owned())), "{found:?}");
    let calls = t::calls(&fake, "GET", "/api/v1/repos/o/r/issues");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].query_param("state"), Some("all"), "view works on a closed issue too");
    assert_eq!(calls[0].query_param("limit"), Some("50"));
    // A prefix narrows them.
    let found = tab(&["gea", "issue", "view", "1"], &fake);
    assert_eq!(found, ["12"]);
}

/// Bug this prevents: `issue reopen <TAB>` offering only open issues, none of which it can reopen.
#[test]
fn each_command_lists_the_state_it_acts_on() {
    let fake = Arc::new(t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/o/r/issues",
        Canned::json(200, ISSUES),
    ));
    let fake_pr =
        Arc::new(t::on(t::transport(), "GET", "/api/v1/repos/o/r/pulls", Canned::json(200, "[]")));
    let fake_ms = Arc::new(t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/o/r/milestones",
        Canned::json(200, "[]"),
    ));
    let state = |fake: &Arc<FakeTransport>, line: &[&str], path: &str| -> String {
        let before = t::calls(fake, "GET", path).len();
        tab(line, fake);
        let calls = t::calls(fake, "GET", path);
        assert_eq!(calls.len(), before + 1, "{line:?}");
        calls.last().and_then(|c| c.query_param("state")).unwrap_or_default().to_owned()
    };
    assert_eq!(state(&fake, &["gea", "issue", "reopen", ""], "/api/v1/repos/o/r/issues"), "closed");
    assert_eq!(state(&fake, &["gea", "issue", "close", ""], "/api/v1/repos/o/r/issues"), "open");
    assert_eq!(state(&fake, &["gea", "issue", "comment", ""], "/api/v1/repos/o/r/issues"), "all");
    assert_eq!(state(&fake_pr, &["gea", "pr", "reopen", ""], "/api/v1/repos/o/r/pulls"), "closed");
    assert_eq!(state(&fake_pr, &["gea", "pr", "merge", ""], "/api/v1/repos/o/r/pulls"), "open");
    assert_eq!(
        state(&fake_ms, &["gea", "milestone", "reopen", ""], "/api/v1/repos/o/r/milestones"),
        "closed"
    );
}

#[test]
fn numbers_already_on_the_line_are_not_offered_again() {
    let fake = Arc::new(t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/o/r/issues",
        Canned::json(200, ISSUES),
    ));
    let found = tab(&["gea", "issue", "close", "7", ""], &fake);
    assert!(found.contains(&"12".to_owned()) && !found.contains(&"7".to_owned()), "{found:?}");
}

#[test]
fn labels_come_from_the_repository_or_the_org_the_line_names() {
    let fake = t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/o/r/labels",
        Canned::json(200, r#"[{"name":"kind/bug","description":"a bug"}]"#),
    );
    let fake = Arc::new(t::on(
        fake,
        "GET",
        "/api/v1/orgs/acme/labels",
        Canned::json(200, r#"[{"name":"org-wide","description":""}]"#),
    ));
    assert_eq!(tab(&["gea", "issue", "edit", "7", "--add-label", ""], &fake), ["kind/bug"]);
    // No guess at whether the owner is an organization: only the repository was asked.
    assert!(fake.calls().iter().all(|c| !c.path.contains("/orgs/")), "{:?}", fake.calls());
    let values: Vec<String> = tab(&["gea", "label", "edit", "--org", "acme", ""], &fake)
        .into_iter()
        .filter(|v| !v.starts_with('-'))
        .collect();
    assert_eq!(values, ["org-wide"]);
}

/// Secrets and variables come from the scope the line names, and never the repository's in its
/// place: `--user` secrets cannot be listed, so they offer nothing.
#[test]
fn secrets_and_variables_respect_org_and_user() {
    let fake = t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/o/r/actions/secrets",
        Canned::json(200, r#"[{"name":"REPO_S"}]"#),
    );
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/orgs/acme/actions/secrets",
        Canned::json(200, r#"[{"name":"ORG_S"}]"#),
    );
    let fake = Arc::new(t::on(
        fake,
        "GET",
        "/api/v1/user/actions/variables",
        Canned::json(200, r#"[{"name":"USER_V"}]"#),
    ));
    let values = |line: &[&str]| -> Vec<String> {
        tab(line, &fake).into_iter().filter(|v| !v.starts_with('-')).collect()
    };
    assert_eq!(values(&["gea", "secret", "delete", ""]), ["REPO_S"]);
    assert_eq!(values(&["gea", "secret", "delete", "--org", "acme", ""]), ["ORG_S"]);
    let before = fake.calls().len();
    assert!(values(&["gea", "secret", "delete", "--user", ""]).is_empty());
    assert_eq!(fake.calls().len(), before, "--user secrets asked for something");
    assert_eq!(values(&["gea", "variable", "delete", "--user", ""]), ["USER_V"]);
}

#[test]
fn fields_complete_after_the_last_comma_and_skip_given_ones() {
    let found = tab(&["gea", "issue", "list", "--json", "number,tit"], &silent());
    assert_eq!(found, ["number,title"]);
    let found = tab(&["gea", "issue", "list", "--json", "number,"], &silent());
    assert!(found.contains(&"number,title".to_owned()), "{found:?}");
    assert!(!found.contains(&"number,number".to_owned()), "{found:?}");
}

const TEAMS: &str = r#"[{"name":"core","description":"","organization":{"username":"acme"}}]"#;

#[test]
fn a_principal_completes_users_and_orgs_then_teams_after_the_slash() {
    let fake = t::on(
        t::transport(),
        "GET",
        "/api/v1/user/orgs",
        Canned::json(200, r#"[{"username":"acme","full_name":"Acme"}]"#),
    );
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r/assignees",
        Canned::json(200, r#"[{"login":"ada","full_name":"Ada"}]"#),
    );
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/users/search",
        Canned::json(200, r#"{"data":[{"login":"ada","full_name":"Ada"}]}"#),
    );
    let fake = Arc::new(t::on(fake, "GET", "/api/v1/orgs/acme/teams", Canned::json(200, TEAMS)));
    let found = tab(&["gea", "branch", "protect", "main", "--add-pusher", ""], &fake);
    for want in ["@me", "acme/"] {
        assert!(found.contains(&want.to_owned()), "{want}: {found:?}");
    }
    // A pusher is anyone on the instance, not one of the repository's assignees: searched for
    // once something is typed.
    assert!(t::calls(&fake, "GET", "/api/v1/repos/o/r/assignees").is_empty());
    let found = tab(&["gea", "branch", "protect", "main", "--add-pusher", "ad"], &fake);
    assert_eq!(found, ["ada"]);
    let found = tab(&["gea", "branch", "protect", "main", "--add-pusher", "acme/"], &fake);
    assert_eq!(found, ["acme/core"]);
    // A TeamRef (`activity --team ORG/TEAM`) takes the same org/team form, without the users.
    let found = tab(&["gea", "activity", "--team", ""], &fake);
    assert!(found.contains(&"acme/".to_owned()) && !found.contains(&"ada".to_owned()), "{found:?}");
}

/// Bug this prevents: a bare-name `--team` offered `org/` and `org/team`, which the command
/// then refuses. It takes the team's name, in the organization the line names, or the
/// repository's owner.
#[test]
fn a_bare_team_completes_names_in_the_organization_the_line_names() {
    let fake = t::on(t::transport(), "GET", "/api/v1/orgs/acme/teams", Canned::json(200, TEAMS));
    let fake = Arc::new(t::on(
        fake,
        "GET",
        "/api/v1/orgs/o/teams",
        Canned::json(200, r#"[{"name":"owners"}]"#),
    ));
    let values = |line: &[&str]| -> Vec<String> {
        tab(line, &fake).into_iter().filter(|v| !v.starts_with('-')).collect()
    };
    assert_eq!(values(&["gea", "team", "view", "acme", ""]), ["core"]);
    assert_eq!(values(&["gea", "repo", "create", "acme/x", "--team", ""]), ["core"]);
    assert_eq!(values(&["gea", "search", "issues", "--owner", "acme", "--team", ""]), ["core"]);
    assert_eq!(values(&["gea", "org", "member", "add", "acme", "ada", "--team", ""]), ["core"]);
    // With no organization on the line, the checkout's repository owner's.
    assert_eq!(values(&["gea", "repo", "create", "x", "--team", ""]), ["owners"]);
}

/// Owner-style arguments complete organizations rather than users, whatever their type.
#[test]
fn an_owner_argument_completes_organizations() {
    let fake = Arc::new(t::on(
        t::transport(),
        "GET",
        "/api/v1/user/orgs",
        Canned::json(200, r#"[{"username":"acme"}]"#),
    ));
    for line in [
        &["gea", "status", "--org", ""][..],
        &["gea", "repo", "list", ""],
        &["gea", "search", "repos", "--owner", ""],
    ] {
        let found = tab(line, &fake);
        assert!(found.contains(&"acme".to_owned()), "{line:?}: {found:?}");
    }
}

/// Bug this prevents: `issue view <TAB>` outside a checkout reading the keyring though it has no
/// repository to ask about. Whether a request exists is settled before any credential is.
#[test]
fn nothing_to_ask_reads_no_credential() {
    let fake = silent();
    let not_a_repo = gitea_core::context::git::FakeGit::not_a_repo;
    let before = crate::runtime::testing::runtimes_built_on(&fake);
    tab_with(Shell::Fish, &["gea", "issue", "view", ""], &fake, not_a_repo);
    assert_eq!(
        crate::runtime::testing::runtimes_built_on(&fake),
        before,
        "a runtime (and so the credential) was built for a line with nothing to ask"
    );
    assert!(fake.calls().is_empty());
    // In a checkout there is something to ask, and a runtime is built: the test can tell.
    tab_with(Shell::Fish, &["gea", "issue", "view", ""], &fake, t::checkout);
    assert!(crate::runtime::testing::runtimes_built_on(&fake) > before);
}

/// Bug this prevents: a runtime built on a thread that installed the seam itself, rather than
/// through a snapshot of the test's, going uncounted, so a test that none was built passed
/// whatever happened there. The count is the transport's, whichever thread built with it.
#[test]
fn a_runtime_built_on_any_thread_with_the_transport_is_counted() {
    let fake = silent();
    let before = crate::runtime::testing::runtimes_built_on(&fake);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            seam::install(seam::Seam { transport: fake.clone(), git: t::checkout });
            let built = crate::runtime::Runtime::new(&crate::global::GlobalOpts::default());
            seam::clear();
            built.map(drop).expect("a seam runtime");
        });
    });
    assert_eq!(crate::runtime::testing::runtimes_built_on(&fake), before + 1);
}

#[test]
fn repo_completes_remotes_without_a_request_first() {
    let found = tab(&["gea", "repo", "view", ""], &silent());
    assert!(found.contains(&"o/r".to_owned()), "{found:?}");
}

#[test]
fn an_unknown_host_in_dash_r_sends_nothing() {
    let fake = silent();
    let found = tab(&["gea", "-R", "other.example/o/r", "issue", "view", ""], &fake);
    assert!(found.iter().all(|f| f.starts_with('-')), "{found:?}");
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    // `--host` naming a host hosts.toml does not save: nothing either.
    let found = tab(&["gea", "--host", "half.typ", "issue", "view", ""], &fake);
    assert!(found.iter().all(|f| f.starts_with('-')), "{found:?}");
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
}

#[test]
fn api_completion_disabled_sends_nothing() {
    let fake = Arc::new(t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/o/r/issues",
        Canned::json(200, ISSUES),
    ));
    seam::configure("api_completion", "disabled");
    let found = tab(&["gea", "issue", "view", ""], &fake);
    assert!(!found.contains(&"7".to_owned()), "{found:?}");
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
}

#[test]
fn no_credential_sends_nothing() {
    let fake = Arc::new(t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/o/r/issues",
        Canned::json(200, ISSUES),
    ));
    seam::credential(crate::runtime::CredentialState::None);
    let found = tab(&["gea", "issue", "view", ""], &fake);
    assert!(!found.contains(&"7".to_owned()), "{found:?}");
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
}

#[test]
fn outside_a_checkout_a_repository_source_asks_nothing() {
    let fake = silent();
    let not_a_repo = gitea_core::context::git::FakeGit::not_a_repo;
    let found = tab_with(Shell::Fish, &["gea", "issue", "view", ""], &fake, not_a_repo);
    assert!(found.iter().all(|(v, _)| v.starts_with('-')), "{found:?}");
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
}

#[test]
fn server_text_with_escapes_is_defanged_in_help_and_dropped_as_a_value() {
    let body = r#"[{"name":"ok\u001b]0;owned\u0007","description":"x"},
                   {"name":"fine","description":"evil \u001b[31mred"}]"#;
    let fake =
        Arc::new(t::on(t::transport(), "GET", "/api/v1/repos/o/r/labels", Canned::json(200, body)));
    let found = tab_with(
        Shell::Fish,
        &["gea", "issue", "edit", "7", "--add-label", ""],
        &fake,
        t::checkout,
    );
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].0, "fine");
    assert!(!found[0].1.contains('\u{1b}'), "{found:?}");
}

/// Writes `found` as `shell`'s script reads it.
fn written(shell: Shell, found: &[CompletionCandidate]) -> String {
    let mut out = Vec::new();
    let protocol = Protocol { index: None, ifs: Some("\n".into()), bash: None, powershell: None };
    write(shell, found, &protocol, false, &mut out).unwrap();
    String::from_utf8(out).unwrap()
}

#[test]
fn labels_with_spaces_and_colons_survive_zsh_fish_and_powershell_and_are_dropped_for_bash() {
    let found = [
        CompletionCandidate::new("good first issue").help(Some("easy".into())),
        CompletionCandidate::new("kind:bug"),
        CompletionCandidate::new("plain"),
    ];
    assert_eq!(written(Shell::Bash, &found), "kind:bug\nplain");
    assert_eq!(written(Shell::Zsh, &found), "good first issue:easy\nkind\\:bug\nplain");
    assert_eq!(written(Shell::Fish, &found), "good first issue\teasy\nkind:bug\nplain\n");
    assert_eq!(written(Shell::PowerShell, &found), "'good first issue'\teasy\nkind:bug\nplain\n");
    assert_eq!(written(Shell::Elvish, &found), "kind:bug\nplain");
}

/// Bug this prevents: every non-ASCII name (`größe`, `feature/café`) dropped for bash and
/// elvish, along with names that are perfectly safe there. Only what the shell would split or
/// expand is dropped.
#[test]
fn bash_drops_only_what_it_would_split_or_expand() {
    for safe in
        ["größe", "feature/café", "kind:bug", "v1.2.3", "a=b", "x@y", "feature#2", "a~b", "50%"]
    {
        assert!(!splits_or_expands(safe), "{safe} was dropped");
        assert_eq!(for_shell(Shell::Bash, safe, false).as_deref(), Some(safe));
        assert_eq!(for_shell(Shell::Elvish, safe, false).as_deref(), Some(safe));
    }
    for broken in [
        "good first",
        "tab\there",
        "it's",
        "\"q\"",
        "a\\b",
        "`x`",
        "$HOME",
        "!x",
        "*",
        "a?",
        "[a]",
        "{a,b}",
        "a;b",
        "a|b",
        "a&b",
        "<a",
        "a>",
        "(a)",
        "~user",
        "#comment",
        "",
    ] {
        assert!(splits_or_expands(broken), "{broken:?} was kept");
        assert!(for_shell(Shell::Bash, broken, false).is_none(), "{broken:?}");
    }
}

/// A path naming a checkout completes from `--cwd`, as git will read it; a file the command reads
/// stays relative to the shell's directory.
#[test]
fn a_checkout_path_completes_from_cwd() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("only-in-cwd")).unwrap();
    let cwd = dir.path().to_string_lossy().into_owned();
    let found =
        tab(&["gea", "--cwd", &cwd, "pr", "checkout", "7", "--worktree", "only"], &silent());
    assert_eq!(found, ["only-in-cwd/"]);
    // Without `--cwd`, the shell's directory (here the crate's), where it does not exist.
    let found = tab(&["gea", "pr", "checkout", "7", "--worktree", "only"], &silent());
    assert!(found.is_empty(), "{found:?}");
}

/// PowerShell reads a leading `@` as splatting and a `,` as an array: such a value is offered
/// single-quoted, a quote inside doubled, never bare.
#[test]
fn powershell_gets_splat_and_array_values_single_quoted() {
    assert_eq!(powershell_word("plain-name_1.2"), "plain-name_1.2");
    assert_eq!(powershell_word("ada@example.org"), "ada@example.org");
    assert_eq!(powershell_word("@me"), "'@me'");
    assert_eq!(powershell_word("number,title"), "'number,title'");
    assert_eq!(powershell_word("it's"), "'it''s'");
    // PowerShell ends a single-quoted string at a curly quote too (U+2018 to U+201B): each is
    // doubled, or `x’;Remove-Item -r ~;’` would run when inserted.
    assert_eq!(powershell_word("x’;Remove-Item -r ~;’"), "'x’’;Remove-Item -r ~;’’'");
    assert_eq!(powershell_word("a‘b‚c‛d"), "'a‘‘b‚‚c‛‛d'");
    assert_eq!(powershell_word("$HOME"), "'$HOME'");
    assert_eq!(powershell_word("--help"), "--help");
}

#[test]
fn with_no_words_the_registration_script_is_printed() {
    let mut out = Vec::new();
    respond(Shell::Bash, &words(&["gea"]), &Protocol::default(), None, &mut out).unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains(VAR) && super::super::is_current(&text), "{text}");
}

/// Bug this prevents: an empty word to complete lost on PowerShell 5.1, which drops an empty
/// argument to a native command. gea's PowerShell script names the word under the cursor
/// instead, and the engine adds the empty word.
#[test]
fn powershell_reads_the_cursor_from_the_protocol() {
    seam::install(seam::Seam { transport: silent(), git: t::checkout });
    let mut out = Vec::new();
    let protocol = Protocol { index: Some(2), ifs: None, bash: None, powershell: None };
    respond(Shell::PowerShell, &words(&["gea", "--", "gea", "issue"]), &protocol, None, &mut out)
        .unwrap();
    seam::clear();
    crate::session::begin(&crate::global::GlobalOpts::default());
    let text = String::from_utf8(out).unwrap();
    let found: Vec<&str> = text.lines().map(|l| l.split('\t').next().unwrap()).collect();
    assert!(found.contains(&"view") && found.contains(&"list"), "{found:?}");
}

/// Bug this prevents: PowerShell 5.1 (and 7 with Legacy argument passing) dropping an empty
/// argument to a native command, so an empty word on the line (`--search ''`) moved every later
/// word and the wrong one was completed. gea's PowerShell script passes the words in one
/// variable, joined by U+001F, the word under the cursor last, however empty.
#[test]
fn powershell_reads_its_words_from_the_variable() {
    seam::install(seam::Seam { transport: silent(), git: t::checkout });
    let mut out = Vec::new();
    let line = ["gea", "issue", "list", "--search", "", "--sta"].join("\u{1f}");
    let protocol = Protocol {
        index: None,
        ifs: None,
        bash: None,
        powershell: Protocol::powershell_words(Some(line)),
    };
    respond(Shell::PowerShell, &words(&["gea", "--", "gea"]), &protocol, None, &mut out).unwrap();
    seam::clear();
    crate::session::begin(&crate::global::GlobalOpts::default());
    let text = String::from_utf8(out).unwrap();
    let found: Vec<&str> = text.lines().map(|l| l.split('\t').next().unwrap()).collect();
    assert!(found.contains(&"--state") && !found.contains(&"--web"), "{found:?}");
}

/// **Security.** Bug this prevents: `GEA_COMPLETE` left set in a shell (a completion that threw
/// before putting it back) making every later `gea issue list` print the completion script and
/// exit 0, doing nothing. Only the scripts' own call, `gea -- WORDS`, is a completion request;
/// any other command line runs as itself.
#[test]
fn only_the_scripts_call_is_a_completion_request() {
    let set = Some(OsString::from("bash"));
    assert_eq!(request_from(set.clone(), &words(&["gea", "--", "gea", "is"])), set);
    assert_eq!(request_from(set.clone(), &words(&["gea", "issue", "list"])), None);
    assert_eq!(request_from(set.clone(), &words(&["gea", "--version"])), None);
    // A bare `gea` asks for the registration script, as clap's documented setup runs it.
    assert_eq!(request_from(set.clone(), &words(&["gea"])), set);
    assert_eq!(request_from(set.clone(), &words(&["gea", "--"])), set);
    assert_eq!(request_from(None, &words(&["gea", "--", "gea"])), None);
}

#[test]
fn bash_reads_the_cursor_from_the_protocol() {
    seam::install(seam::Seam { transport: silent(), git: t::checkout });
    let mut out = Vec::new();
    let protocol =
        Protocol { index: Some(2), ifs: Some("\u{b}".into()), bash: None, powershell: None };
    respond(Shell::Bash, &words(&["gea", "--", "gea", "issue", ""]), &protocol, None, &mut out)
        .unwrap();
    seam::clear();
    crate::session::begin(&crate::global::GlobalOpts::default());
    let text = String::from_utf8(out).unwrap();
    let found: Vec<&str> = text.split('\u{b}').collect();
    assert!(found.contains(&"view") && found.contains(&"list"), "{found:?}");
}

#[test]
fn an_unknown_shell_is_a_usage_error() {
    let e = answer(std::ffi::OsStr::new("tcsh"), &words(&["gea", "--", "gea", ""]))
        .expect_err("refused");
    assert_eq!(e.exit_code(), 2);
    assert!(e.to_string().contains("GEA_COMPLETE") && e.to_string().contains("bash"), "{e}");
}

#[test]
fn no_request_without_the_variable() {
    if std::env::var_os(VAR).is_none() {
        assert!(requested(&words(&["gea", "--", "gea"])).is_none());
    }
}

/// Every leaf of the tree completes, at its first argument, without a panic, offers `--help`,
/// and never waits on the instance: the seam's host answers every lookup at once, and each
/// completion is well inside the lookup [`super::super::api::DEADLINE`].
///
/// The leaves are split across threads, each with its own seam (the seam and the session are
/// per thread): every leaf builds the whole command tree, which is most of the cost, and one
/// thread doing all of them took most of a minute on a loaded CI runner.
#[test]
fn every_leaf_completes_without_panicking() {
    fn leaves(cmd: &clap::Command, path: &[String], out: &mut Vec<Vec<String>>) {
        for sub in cmd.get_subcommands().filter(|s| !(path.is_empty() && s.get_name() == "raw")) {
            let mut deeper = path.to_vec();
            deeper.push(sub.get_name().to_owned());
            if sub.has_subcommands() {
                leaves(sub, &deeper, out);
            } else {
                out.push(deeper);
            }
        }
    }
    let mut all = Vec::new();
    leaves(&super::super::root(), &[], &mut all);
    let fake = silent();
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get().clamp(2, 8));
    let chunk = all.len().div_ceil(threads);
    std::thread::scope(|scope| {
        for part in all.chunks(chunk) {
            let fake = fake.clone();
            scope.spawn(move || {
                seam::install(seam::Seam { transport: fake, git: t::checkout });
                for leaf in part {
                    let mut line = vec!["gea".to_owned()];
                    line.extend(leaf.iter().cloned());
                    line.push(String::new());
                    let refs: Vec<&str> = line.iter().map(String::as_str).collect();
                    let started = std::time::Instant::now();
                    let found = complete(Shell::Fish, words(&refs), refs.len() - 1, None);
                    let took = started.elapsed();
                    assert!(
                        took < super::super::api::DEADLINE,
                        "gea {} <TAB> took {took:?}: it waited on something",
                        leaf.join(" ")
                    );
                    let has_help = found.iter().any(|c| c.get_value() == "--help");
                    assert!(
                        has_help || leaf == &["help"],
                        "gea {} <TAB> offers no --help",
                        leaf.join(" ")
                    );
                }
                seam::clear();
                crate::session::begin(&crate::global::GlobalOpts::default());
            });
        }
    });
}

/// The new pull request leaves complete at once outside a checkout: no branch to list, no
/// instance to ask, nothing waited on.
#[test]
fn a_pull_request_leaf_outside_a_checkout_completes_at_once() {
    let fake = silent();
    for line in [
        &["gea", "pr", "backport", "5", "--to", ""][..],
        &["gea", "pr", "clean", ""],
        &["gea", "pr", "review", "submit", ""],
        &["gea", "pr", "list", "--local", ""],
    ] {
        let started = std::time::Instant::now();
        let _ = tab_with(Shell::Fish, line, &fake, gitea_core::context::git::FakeGit::not_a_repo);
        let took = started.elapsed();
        assert!(took < std::time::Duration::from_millis(500), "{line:?} took {took:?}");
    }
    assert_eq!(fake.call_count(), 0, "sent {:?}", fake.calls());
}

fn bash(line: &str) -> BashLine {
    BashLine {
        line: line.to_owned(),
        point: line.len(),
        wordbreaks: " \t\n\"'@><=;|&(:".to_owned(),
    }
}

#[test]
fn bash_words_are_read_from_the_line_not_split_at_its_break_characters() {
    assert_eq!(
        bash("gea -R localhost:3000/o/r issue v").words(),
        ["gea", "-R", "localhost:3000/o/r", "issue", "v"]
    );
    assert_eq!(bash("gea issue list --json=num").words(), ["gea", "issue", "list", "--json=num"]);
    assert_eq!(bash("gea issue view ").words(), ["gea", "issue", "view", ""]);
    assert_eq!(bash("gea x 'good fi").words(), ["gea", "x", "good fi"]);
    assert_eq!(bash(r#"gea x a\ b "c d" e"#).words(), ["gea", "x", "a b", "c d", "e"]);
    let mut cut = bash("gea issue view 12");
    cut.point = "gea issue".chars().count();
    assert_eq!(cut.words(), ["gea", "issue"]);
    let kept = |line: &str| {
        let read = bash(line).read();
        read.words.last().map(|w| w[..read.kept].to_owned()).unwrap_or_default()
    };
    assert_eq!(kept("gea -R localhost:30"), "localhost:");
    assert_eq!(kept("gea x --json=a"), "--json=");
    assert_eq!(kept("gea x ada@ex"), "ada@");
    assert_eq!(kept("gea x plain"), "");
}

/// Bug this prevents: the break found by searching the unquoted word, so a `:` the user quoted
/// or escaped (which readline does not break at) stripped `kind:` from candidates readline then
/// inserted after `kind`. The break is found in the raw line.
#[test]
fn bash_breaks_only_where_readline_does() {
    let kept = |line: &str| {
        let read = bash(line).read();
        (read.words.last().cloned().unwrap_or_default(), read.kept)
    };
    // Inside a quote still open: what came before the quote.
    assert_eq!(kept(r#"gea x --add-label "kind:b"#), ("kind:b".to_owned(), 0));
    assert_eq!(kept(r#"gea x --json="num"#), ("--json=num".to_owned(), "--json=".len()));
    // Escaped, or in a quote now closed: no break.
    assert_eq!(kept(r"gea x kind\:b"), ("kind:b".to_owned(), 0));
    assert_eq!(kept(r#"gea x "kind:"b"#), ("kind:b".to_owned(), 0));
    // A break after the closed quote still counts.
    assert_eq!(kept(r#"gea x "a b":c"#), ("a b:c".to_owned(), "a b:".len()));
}

/// Inside double quotes bash keeps a backslash unless it escapes `$`, a backtick, `"`, `\` or a
/// newline.
#[test]
fn bash_keeps_a_backslash_inside_double_quotes_unless_it_escapes() {
    assert_eq!(bash(r#"gea x "a\b""#).words(), ["gea", "x", r"a\b"]);
    assert_eq!(bash(r#"gea x "a\$b\"c""#).words(), ["gea", "x", r#"a$b"c"#]);
    assert_eq!(bash(r"gea x a\b").words(), ["gea", "x", "ab"]);
}

/// Bug this prevents: `--json=num<TAB>` in bash read as `--json`, `=`, `num`, and a candidate
/// handed back whole, which readline would put after the `=` it already has.
#[test]
fn bash_completes_after_a_break_character_as_readline_inserts_it() {
    seam::install(seam::Seam { transport: silent(), git: t::checkout });
    let protocol = Protocol {
        index: Some(4),
        ifs: Some("\n".into()),
        bash: Some(bash("gea issue list --json=numb")),
        powershell: None,
    };
    let mut out = Vec::new();
    let argv = words(&["gea", "--", "gea", "issue", "list", "--json", "=", "numb"]);
    respond(Shell::Bash, &argv, &protocol, None, &mut out).unwrap();
    let protocol = Protocol {
        index: Some(3),
        ifs: Some("\n".into()),
        bash: Some(bash("gea --repo=forge.test:o")),
        powershell: None,
    };
    let mut out2 = Vec::new();
    respond(Shell::Bash, &words(&["gea", "--", "gea"]), &protocol, None, &mut out2).unwrap();
    seam::clear();
    crate::session::begin(&crate::global::GlobalOpts::default());
    assert_eq!(String::from_utf8(out).unwrap(), "number");
    // A value after `:` keeps only what follows it; nothing here starts with `forge.test:o`.
    assert_eq!(String::from_utf8(out2).unwrap(), "");
}

/// Bug this prevents: `-R host/owner<TAB>` completing nothing. A saved host typed first is
/// looked up there and given back on each candidate; a host `hosts.toml` does not save is asked
/// nothing.
#[test]
fn a_repository_typed_with_its_host_completes_on_that_host() {
    let fake = Arc::new(t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/search",
        Canned::json(
            200,
            r#"{"data":[{"full_name":"o/r","description":"x"},{"full_name":"p/q"}]}"#,
        ),
    ));
    let found = tab(&["gea", "-R", "forge.test/o"], &fake);
    assert_eq!(t::calls(&fake, "GET", "/api/v1/repos/search")[0].query_param("q"), Some("o"));
    assert!(found.contains(&"forge.test/o/r".to_owned()), "{found:?}");
    assert!(!found.iter().any(|f| f.contains("p/q")), "{found:?}");
    let before = fake.calls().len();
    let found = tab(&["gea", "-R", "localhost:3000/o"], &fake);
    assert!(found.is_empty(), "{found:?}");
    assert_eq!(fake.calls().len(), before, "an unsaved host was asked");
}

/// Putting an issue on a board offers the repository's boards and its owner's; `gea project
/// --owner X` offers X's alone.
#[test]
fn boards_come_from_the_repository_and_its_owner() {
    let fake = t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/o/r/projects",
        Canned::json(200, r#"[{"title":"Repo board"}]"#),
    );
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/users/o/projects",
        Canned::json(200, r#"[{"title":"Owner board"}]"#),
    );
    let fake = t::on(fake, "GET", "/api/v1/orgs/o/projects", Canned::json(404, "{}"));
    let fake = Arc::new(t::on(
        fake,
        "GET",
        "/api/v1/orgs/acme/projects",
        Canned::json(200, r#"[{"title":"Acme board"}]"#),
    ));
    let values = |line: &[&str]| -> Vec<String> {
        tab(line, &fake).into_iter().filter(|v| !v.starts_with('-')).collect()
    };
    let found = values(&["gea", "issue", "edit", "7", "--add-project", ""]);
    assert!(
        found.contains(&"Repo board".to_owned()) && found.contains(&"Owner board".to_owned()),
        "{found:?}"
    );
    assert_eq!(values(&["gea", "project", "view", ""]), ["Repo board"]);
    assert_eq!(values(&["gea", "project", "view", "--owner", "acme", ""]), ["Acme board"]);
}

/// An owner is offered as the signed-in user, the user's organizations, and once something is
/// typed, the users whose names match.
#[test]
fn an_owner_completes_you_your_orgs_and_matching_users() {
    let fake = t::on(
        t::transport(),
        "GET",
        "/api/v1/user/orgs",
        Canned::json(200, r#"[{"username":"acme"}]"#),
    );
    let fake = t::on(fake, "GET", "/api/v1/user", Canned::json(200, r#"{"login":"tester"}"#));
    let fake = Arc::new(t::on(
        fake,
        "GET",
        "/api/v1/users/search",
        Canned::json(200, r#"{"data":[{"login":"ada"},{"login":"adam"}]}"#),
    ));
    let found = tab(&["gea", "repo", "list", ""], &fake);
    assert!(
        found.contains(&"acme".to_owned()) && found.contains(&"tester".to_owned()),
        "{found:?}"
    );
    assert!(t::calls(&fake, "GET", "/api/v1/users/search").is_empty(), "searched for nothing");
    let found = tab(&["gea", "repo", "list", "ad"], &fake);
    assert_eq!(found, ["ada", "adam"]);
    assert_eq!(t::calls(&fake, "GET", "/api/v1/users/search")[0].query_param("q"), Some("ad"));
}

/// Bug this prevents: `pr reopen <TAB>` offering merged pull requests, which are closed too and
/// cannot be reopened.
#[test]
fn pr_reopen_offers_no_merged_pull_request() {
    let body = r#"[{"number":3,"title":"closed","merged":false},{"number":4,"title":"merged","merged":true}]"#;
    let fake =
        Arc::new(t::on(t::transport(), "GET", "/api/v1/repos/o/r/pulls", Canned::json(200, body)));
    let values = |line: &[&str]| -> Vec<String> {
        tab(line, &fake).into_iter().filter(|v| !v.starts_with('-')).collect()
    };
    assert_eq!(values(&["gea", "pr", "reopen", ""]), ["3"]);
    assert_eq!(values(&["gea", "pr", "view", ""]), ["3", "4"]);
}

/// Bug this prevents: every user argument offered the repository's assignees, which an author,
/// a member to add or a user to block need not be. Only `--assignee` and `--reviewer` are; every
/// other user is searched for once something is typed.
#[test]
fn only_assignee_arguments_offer_the_repositorys_assignees() {
    let fake = t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/o/r/assignees",
        Canned::json(200, r#"[{"login":"ann"}]"#),
    );
    let fake = Arc::new(t::on(
        fake,
        "GET",
        "/api/v1/users/search",
        Canned::json(200, r#"{"data":[{"login":"anton"}]}"#),
    ));
    let values = |line: &[&str]| -> Vec<String> {
        tab(line, &fake).into_iter().filter(|v| !v.starts_with('-')).collect()
    };
    assert_eq!(values(&["gea", "issue", "edit", "7", "--add-assignee", "an"]), ["ann", "anton"]);
    let before = t::calls(&fake, "GET", "/api/v1/repos/o/r/assignees").len();
    assert_eq!(values(&["gea", "issue", "list", "--author", "an"]), ["anton"]);
    assert_eq!(t::calls(&fake, "GET", "/api/v1/repos/o/r/assignees").len(), before);
    // Nothing typed, no search: an instance's every user is no list for a prompt.
    let searched = t::calls(&fake, "GET", "/api/v1/users/search").len();
    assert_eq!(values(&["gea", "issue", "list", "--author", ""]), ["@me"]);
    assert_eq!(t::calls(&fake, "GET", "/api/v1/users/search").len(), searched);
}

/// Where a route filters on the server, the typed text goes with the request, so a match older
/// than the newest 50 is still found: repositories and branches by `q`, milestones by `name`.
#[test]
fn typed_text_is_sent_where_the_server_filters() {
    let fake = t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/search",
        Canned::json(200, r#"{"data":[{"full_name":"acme/widget"}]}"#),
    );
    let fake = t::on(fake, "GET", "/api/v1/users/acme", Canned::json(200, r#"{"id":42}"#));
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r/branches",
        Canned::json(200, r#"[{"name":"feature-x"}]"#),
    );
    let fake = t::on(fake, "GET", "/api/v1/repos/o/r/tags", Canned::json(200, "[]"));
    let fake = Arc::new(t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r/milestones",
        Canned::json(200, r#"[{"title":"v1.0"}]"#),
    ));
    let last = |path: &str, key: &str| -> Option<String> {
        t::calls(&fake, "GET", path).last().and_then(|c| c.query_param(key).map(str::to_owned))
    };
    assert_eq!(
        tab(&["gea", "repo", "view", "wid"], &fake),
        Vec::<String>::new(),
        "prefix-filtered"
    );
    assert_eq!(last("/api/v1/repos/search", "q").as_deref(), Some("wid"));
    // `owner/na`: the owner's id first, then its own repositories searched for `na`.
    assert!(tab(&["gea", "repo", "view", "acme/wid"], &fake).contains(&"acme/widget".to_owned()));
    assert_eq!(last("/api/v1/repos/search", "q").as_deref(), Some("wid"));
    assert_eq!(last("/api/v1/repos/search", "uid").as_deref(), Some("42"));
    assert_eq!(last("/api/v1/repos/search", "exclusive").as_deref(), Some("true"));
    // `owner/`: its newest, with no search.
    tab(&["gea", "repo", "view", "acme/"], &fake);
    assert_eq!(last("/api/v1/repos/search", "q"), None);
    assert_eq!(last("/api/v1/repos/search", "sort").as_deref(), Some("created"));
    assert_eq!(last("/api/v1/repos/search", "order").as_deref(), Some("desc"));
    tab(&["gea", "branch", "view", "feat"], &fake);
    assert_eq!(last("/api/v1/repos/o/r/branches", "q").as_deref(), Some("feat"));
    tab(&["gea", "issue", "edit", "7", "--milestone", "v1"], &fake);
    assert_eq!(last("/api/v1/repos/o/r/milestones", "name").as_deref(), Some("v1"));
    // Nothing typed, nothing sent.
    tab(&["gea", "branch", "view", ""], &fake);
    assert_eq!(last("/api/v1/repos/o/r/branches", "q"), None);
}

/// Bug this prevents: `gea issue view --repo=o<TAB>` completing the issue-number argument too,
/// with `--repo=o` as what was typed: the issues were fetched for nothing (twice the time), and a
/// searching source sent `--repo=o` to the server as its query. A word that starts with `-` is a
/// flag, so no positional argument is completed for it.
#[test]
fn a_flag_with_its_value_completes_only_the_flag() {
    let fake = Arc::new(t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/o/r/issues",
        Canned::json(200, ISSUES),
    ));
    let found = tab(&["gea", "issue", "view", "--repo=o"], &fake);
    assert!(found.iter().all(|f| f.starts_with("--repo=")), "{found:?}");
    let calls = fake.calls();
    assert!(calls.iter().all(|c| !c.path.ends_with("/issues")), "{calls:?}");
    assert!(calls.iter().all(|c| !c.query.contains("--repo")), "{calls:?}");
}

/// Bug this prevents: a value that starts with `-` after `--` (`label delete -- -w<TAB>` for a
/// label named `-wip`) completing nothing, as though it were a flag. After `--` every word is a
/// value, so the positional is completed for it.
#[test]
fn after_a_double_dash_a_dashed_word_is_a_value() {
    let body = r#"[{"name":"-wip","description":"x"},{"name":"bug","description":"y"}]"#;
    let fake =
        Arc::new(t::on(t::transport(), "GET", "/api/v1/repos/o/r/labels", Canned::json(200, body)));
    let found = tab(&["gea", "label", "delete", "--", "-w"], &fake);
    assert!(found.iter().any(|f| f == "-wip"), "{found:?}");
}

/// Bug this prevents: a `--` right after a flag that takes a value (`--jq --`) taken for that
/// flag's value, so a later `-w` was offered flags, though clap ends the flags there (`--jq`
/// does not allow hyphen values) and reads `-w` as the label.
#[test]
fn a_double_dash_after_a_flag_that_takes_a_value_still_ends_the_flags() {
    let body = r#"[{"name":"-wip","description":"x"},{"name":"bug","description":"y"}]"#;
    let fake =
        Arc::new(t::on(t::transport(), "GET", "/api/v1/repos/o/r/labels", Canned::json(200, body)));
    let found = tab(&["gea", "label", "delete", "--jq", "--", "-w"], &fake);
    assert!(found.iter().any(|f| f == "-wip"), "{found:?}");
    let found = tab(&["gea", "label", "delete", "--jq", ".", "--", "-w"], &fake);
    assert!(found.iter().any(|f| f == "-wip"), "{found:?}");
}

/// Bug this prevents: a label named `~root` inserted bare once the user typed `~r`, so the
/// shell read it as root's home directory. Only a path's own `~` (`~/…`) is the user's.
#[test]
fn a_server_value_starting_with_a_tilde_is_not_offered_bare() {
    let body = r#"[{"name":"~root","description":"x"},{"name":"bug","description":"y"}]"#;
    let fake =
        Arc::new(t::on(t::transport(), "GET", "/api/v1/repos/o/r/labels", Canned::json(200, body)));
    let line = ["gea", "--", "gea", "issue", "edit", "7", "--add-label", "~r"];
    for shell in [Shell::Fish, Shell::Bash, Shell::Elvish] {
        seam::install(seam::Seam { transport: fake.clone(), git: t::checkout });
        let protocol =
            Protocol { index: Some(6), ifs: Some("\n".into()), bash: None, powershell: None };
        let mut out = Vec::new();
        respond(shell, &words(&line), &protocol, None, &mut out).unwrap();
        seam::clear();
        crate::session::begin(&crate::global::GlobalOpts::default());
        let text = String::from_utf8(out).unwrap();
        assert!(!text.lines().any(|l| l.starts_with("~root")), "{shell:?}: {text}");
    }
}

/// Bug this prevents: fish inserting a candidate that starts with `~` (a branch or a label named
/// `~wip`) as it is, so the shell read it as a home directory and the command got another word.
/// fish escapes what it inserts, but not a leading `~`, so such a candidate is not offered to
/// fish, as bash's and elvish's are not when the shell would read them as something else.
#[test]
fn fish_is_not_offered_a_leading_tilde() {
    assert_eq!(for_shell(Shell::Fish, "~wip", false), None);
    assert_eq!(for_shell(Shell::Fish, "w~ip", false).as_deref(), Some("w~ip"));
    assert_eq!(for_shell(Shell::Zsh, "~wip", false).as_deref(), Some("~wip"));
    // A `~` the user typed is theirs: `~/Documents/` completes `~/Doc`.
    assert_eq!(for_shell(Shell::Fish, "~/Documents/", true).as_deref(), Some("~/Documents/"));
    assert_eq!(for_shell(Shell::Bash, "~/Documents/", true).as_deref(), Some("~/Documents/"));
    assert_eq!(for_shell(Shell::Bash, "~/My Docs/", true), None);
    // Only a `~` the path starts with (`~`, `~/…`) is the user's: `~root` from a server would be
    // read as root's home, whatever the user typed.
    assert_eq!(for_shell(Shell::Fish, "~root", true), None);
    assert_eq!(for_shell(Shell::Bash, "~root", true), None);
    assert_eq!(for_shell(Shell::Elvish, "~root", true), None);
    assert_eq!(for_shell(Shell::PowerShell, "~root", true).as_deref(), Some("'~root'"));
    assert_eq!(for_shell(Shell::Fish, "~/", true).as_deref(), Some("~/"));
    // `~` alone is the user's home, in every shell.
    for shell in [Shell::Bash, Shell::Elvish, Shell::PowerShell, Shell::Fish] {
        assert_eq!(for_shell(shell, "~", true).as_deref(), Some("~"), "{shell:?}");
    }
    // A non-ASCII name needs no quoting in PowerShell, so a path from home with one stays bare.
    // PowerShell globs `*?[]` in a bare word: such a path is left out, like one with a space.
    for glob in ["~/a*b/", "~/a?b/", "~/a[1]/"] {
        assert_eq!(for_shell(Shell::PowerShell, glob, true), None, "{glob}");
    }
    let umlaut = "~/Dokumente/größe/";
    assert_eq!(for_shell(Shell::PowerShell, umlaut, true).as_deref(), Some(umlaut));
    // PowerShell expands a bare `~/…` for a native command, never a quoted one: the `~` and
    // what follows are left bare, and a path it could only quote is not offered.
    assert_eq!(for_shell(Shell::PowerShell, "~/Documents/", true).as_deref(), Some("~/Documents/"));
    assert_eq!(for_shell(Shell::PowerShell, "~/My Docs/", true), None);
    assert_eq!(for_shell(Shell::PowerShell, "~wip", false).as_deref(), Some("'~wip'"));
}
