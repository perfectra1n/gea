//! `gea auth status` — who you are on each host, and whether the token still works.
//!
//! Two properties are load-bearing and both are pinned by tests:
//!
//! * **No token, ever, in any form.** This is the output people paste into bug reports and
//!   screenshots. There is deliberately no `--show-token`; `gea auth token` is the scripting
//!   exit, and it warns when it is about to write a secret into scrollback.
//! * **`--json` exits 0 even when a host fails.** That is `gh`'s behaviour and scripts depend on
//!   it: a machine-readable report of a *failure* is a successful report. Without `--json` the
//!   command reports the failure through the taxonomy, so a shell `if` still works.

use std::io::Write;

use clap::Args as ClapArgs;
use gitea_core::config::secrets::CredentialStore;
use gitea_core::config::{HostEntry, HostKey};
use gitea_core::error::{Error, ErrorKind, Result, TokenSource, render};
use gitea_core::http::Client;
use serde_json::{Value, json};

use super::common::{self, Setup};
use crate::cmd::support::{Emit, FieldTable, Prepared};
use crate::global::GlobalOpts;
use crate::output::table::defang_line;
use crate::output::{Term, project::FieldKind, project::FieldSpec};

/// `--json` selectable fields.
///
/// Hand-written because this command reports *gea's* state rather than an API resource, so there
/// is no generated table in `gitea_client::fields` to borrow. Names are snake_case for the same
/// reason every other `--json` name is (see `docs/output.md`).
pub(crate) const FIELDS: &[FieldSpec] = &[
    FieldSpec { name: "host", kind: FieldKind::Str, doc: "host key as gea stores it" },
    FieldSpec { name: "url", kind: FieldKind::Str, doc: "instance base URL" },
    FieldSpec { name: "login", kind: FieldKind::Str, doc: "account name on that host" },
    FieldSpec { name: "active", kind: FieldKind::Bool, doc: "the login gea uses by default" },
    FieldSpec { name: "active_host", kind: FieldKind::Bool, doc: "the host gea uses by default" },
    FieldSpec {
        name: "credential_store",
        kind: FieldKind::Enum(CredentialStore::VALUES),
        doc: "where the token is kept",
    },
    FieldSpec {
        name: "token_source",
        kind: FieldKind::Str,
        doc: "the exact keyring entry, file or variable; never the token",
    },
    FieldSpec {
        name: "authenticated",
        kind: FieldKind::Bool,
        doc: "whether GET /user succeeded just now",
    },
    FieldSpec { name: "scopes", kind: FieldKind::Array(&FieldKind::Str), doc: "recorded at login" },
    FieldSpec {
        name: "credential_kind",
        kind: FieldKind::Enum(&["pat", "oauth2", "ssh-signature"]),
        doc: "a personal access token, an OAuth session, or requests signed with an SSH key",
    },
    FieldSpec {
        name: "ssh_key",
        kind: FieldKind::Str,
        doc: "for a login that signs with an SSH key: its fingerprint and where it is; else null",
    },
    FieldSpec {
        name: "expires_at",
        kind: FieldKind::Str,
        doc: "when an OAuth access token lapses; null for a token",
    },
    FieldSpec {
        name: "web_session",
        kind: FieldKind::Str,
        doc: "the web session for gea web: where it is kept and when it lapses",
    },
    FieldSpec { name: "is_admin", kind: FieldKind::Bool, doc: "site administrator" },
    FieldSpec { name: "error", kind: FieldKind::Str, doc: "why authentication failed, or null" },
];

#[derive(Debug, ClapArgs)]
#[command(after_long_help = LONG_HELP)]
pub struct Args {}

const LONG_HELP: &str = "\
Show saved accounts and check their tokens.

Returns a nonzero exit code if any host fails authentication. With --json, returns
0 and includes authentication failures in the report.

Shows token locations, never token values. Use `gea auth token` to print a token.";

/// How many hosts `status` checks at once.
///
/// Bounded rather than "all of them" for a reason the single-host loops do not have: each check is
/// a *different* server, so a wide fan-out is a wide fan-out of TLS handshakes from one CLI
/// process. Eight covers every realistic `hosts.toml` in one wave without behaving like a scanner.
const HOSTS_AT_ONCE: usize = 8;

/// How an OAuth session's remaining life reads in the human output.
///
/// `status` reports; it does not renew. An expired session showing as expired is the correct
/// answer to "is my login working?", and a diagnostic that silently mutates the thing it is
/// describing is a worse tool than one that does not.
fn session_line(expires_at: &str) -> String {
    let Ok(at) = expires_at.parse::<jiff::Timestamp>() else {
        return format!("access token expires {expires_at}");
    };
    let secs = at.duration_since(jiff::Timestamp::now()).as_secs();
    if secs <= 0 {
        return "expired; run `gea auth login --web` to renew it".to_owned();
    }
    // Gitea issues hour-long access tokens by default, but the lifetime is an instance
    // setting, and "expires in 38018984 minutes" is not a sentence anybody should read.
    let left = match secs {
        s if s < 60 * 60 => format!("{} minutes", s / 60),
        s if s < 60 * 60 * 48 => format!("{} hours", s / 3600),
        s => format!("{} days", s / 86_400),
    };
    format!("renews automatically; access token expires in {left}")
}

/// One (host, login) pair, checked.
struct Row {
    host: HostKey,
    url: String,
    login: String,
    active: bool,
    active_host: bool,
    store: CredentialStore,
    source: Option<TokenSource>,
    scopes: Vec<String>,
    kind: Option<&'static str>,
    expires_at: Option<String>,
    /// `SHA256:… (path or ssh-agent)`, for a login that signs its requests.
    ssh_key: Option<String>,
    /// The web session filed beside the API token, if any: where it lives, and the date its
    /// remember token lapses.
    ///
    /// A login may hold a token, a session, both, or neither — they authenticate different
    /// transports and neither substitutes for the other (see `gitea_core::web`). Reporting
    /// only the token would leave someone whose `gea web` commands started failing with
    /// nothing to look at, which is the question `auth status` exists to answer.
    ///
    /// Read from the store and never checked over the network: a session is verified by being
    /// used, and asking a status question should not mint one as a side effect.
    web: Option<(TokenSource, String)>,
    /// The variable (`GEA_USER`, …) that selects this login for every command, when one does.
    selected_by: Option<String>,
    /// `Ok(is_admin)` on success; the classified failure otherwise.
    outcome: std::result::Result<bool, Error>,
}

impl Row {
    fn to_json(&self) -> Value {
        json!({
            "host": self.host.to_string(),
            "url": gitea_core::http::redact::url(&self.url),
            "login": self.login,
            "active": self.active,
            "active_host": self.active_host,
            "credential_store": self.store.as_str(),
            "token_source": self.source.as_ref().map(common::source_label),
            "authenticated": self.outcome.is_ok(),
            "scopes": self.scopes,
            "credential_kind": self.kind,
            "ssh_key": self.ssh_key,
            "expires_at": self.expires_at,
            "web_session": self.web.as_ref().map(|(src, until)| json!({
                "source": common::source_label(src),
                "expires_at": until,
            })),
            "is_admin": self.outcome.as_ref().ok().copied().unwrap_or(false),
            "error": self.outcome.as_ref().err().map(render::error_headline),
        })
    }
}

pub fn run(globals: &GlobalOpts, _args: &Args) -> Result<()> {
    // Field discovery first: asking what `--json` can select must not need a configured host.
    let Prepared::Ready(emit) = Emit::prepare(globals, FieldTable::Local(FIELDS))? else {
        return Ok(());
    };

    let mut setup = Setup::load()?;

    let selected: Vec<HostKey> = match globals.host.as_deref() {
        Some(_) => vec![common::resolve_host(globals, &mut setup)?],
        None => {
            // The instance the environment names, with a token for it (a job's
            // `GITEA_SERVER_URL` and `GITEA_TOKEN`), is reported beside the saved ones, as every
            // other command would use it.
            let env = common::env();
            if let Some((_, named)) = gitea_core::config::secrets::env_instance(env) {
                let _ = setup.hosts.adopt_env_host(Some(&named), env);
                for kind in setup.hosts.take_warnings() {
                    common::warn(&gitea_core::Error::new(kind));
                }
            }
            setup.hosts.keys()
        }
    };
    let mut emit = emit.bind(&Term::detect());
    // Said here, where a user who cannot push looks: an instance gea answers git for, whose path
    // git does not send, though another one shares its address.
    let git = crate::runtime::work_dir_git();
    // Only about the instances reported, and those sharing an address with one.
    let about_selected = |url: &str| {
        selected.iter().any(|k| k.same_host(url, gitea_core::config::HostPart::Authority))
    };
    for super::setup_git::MissingPath { url, .. } in
        super::setup_git::paths_missing(git.as_ref(), &setup.hosts)
    {
        if !about_selected(&url) {
            continue;
        }
        let url = gitea_core::http::redact::url(&url);
        crate::cmd::support::warn(&format!(
            "warning: git asks gea about {url} without the repository's path, so gea cannot tell \
             it from another instance on that address and answers nothing; run `gea auth \
             setup-git --host {url}`"
        ));
    }

    if selected.is_empty() {
        // `[]` and exit 0 under a machine flag, for the same reason an empty list is not an error
        // anywhere else in gea. Without one, the taxonomy's own remedy ("run gea auth login")
        // is exactly the message this situation wants, so do not paraphrase it.
        if emit.machine() {
            return emit.json(&Value::Array(Vec::new()));
        }
        return Err(Error::new(ErrorKind::NoHostConfigured));
    }

    // Phase 1, serial and deliberately so. `Credentials::token` takes `&mut setup.hosts` because
    // it records which store actually answered, and `take_warnings` drains onto stderr — both are
    // order-sensitive, and neither touches the network, so there is nothing here to overlap.
    let mut pending: Vec<Pending> = Vec::new();
    let mut passed_over: Vec<String> = Vec::new();
    for key in &selected {
        // `GEA_USER` naming no login on the host: gathered, and said once for every such host.
        if globals.login_for(common::env(), &setup.hosts, key).note.is_some() {
            passed_over.push(key.to_string());
        }
        pending.extend(plan_host(&mut setup, key, globals));
    }
    if let Some((user, var)) =
        gitea_core::config::env_user(common::env()).map(|v| (v.value, v.name))
        && !passed_over.is_empty()
    {
        crate::cmd::support::warn(&format!(
            "note: {var} names {}, which is no login on {}; using each host's own login",
            defang_line(&user),
            passed_over.join(", ")
        ));
    }

    // Phase 2, concurrent. This is the only part that talks to a server, and it is the one loop in
    // gea where every iteration targets a *different* host: `common::client_for` builds with the
    // default `RetryPolicy`, so one decommissioned instance still in `hosts.toml` used to burn its
    // whole connect-timeout × retry budget before the next host was even tried — which is why a
    // stale entry made `gea auth status` look hung rather than slow.
    //
    // `rows` is filled by reference rather than returned: `runtime::block_on` is typed
    // `Future<Output = Result<()>>` and borrows nothing, so a plain `&mut` out-parameter is the
    // whole adaptation needed.
    let mut rows: Vec<Row> = Vec::new();
    crate::runtime::block_on(async {
        rows = check_all(pending).await;
        Ok(())
    })?;

    // Records which credential store answered, so the next invocation does not repeat a D-Bus
    // round trip that will not work. Failing the command over it would be absurd.
    if let Err(e) = crate::runtime::save_bookkeeping(&mut setup.hosts) {
        common::warn(&e);
    }

    show(&mut emit, &rows)?;
    if emit.machine() {
        // Exit 0 even when a host failed: the user asked for a report and got a correct one.
        return Ok(());
    }

    // Report the first real failure through the taxonomy rather than inventing an exit code, so
    // the "what to do" block the renderer attaches to a `TokenRejected` survives. Note this is
    // exit 4 (authentication required), not `gh`'s 1 — see `docs/output.md`'s table, which gea
    // scripts are written against.
    match rows.into_iter().find_map(|r| r.outcome.err()) {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// The report: every row as a JSON array under machine output, otherwise the human view, drawn
/// for where it goes ([`Emit::term`]): the terminal, or a pipe for `--output`'s file.
fn show(emit: &mut Emit, rows: &[Row]) -> Result<()> {
    if emit.machine() {
        return emit.json(&Value::Array(rows.iter().map(Row::to_json).collect()));
    }
    let drawn = *emit.term();
    emit.render_text(|out| write_human(rows, &drawn, out))
}

/// A [`Row`] with its `GET /user` still outstanding.
///
/// Exists only to carry phase 1's result across into phase 2. `Row` cannot do that job itself: its
/// `outcome` is precisely the thing phase 2 produces, and the credential work that fills the other
/// fields interleaves borrowed data (`setup.hosts`) with owned data in a way that will not survive
/// being held across an `.await` in a concurrent stream. Everything here is therefore owned.
struct Pending {
    host: HostKey,
    url: String,
    login: String,
    active: bool,
    active_host: bool,
    store: CredentialStore,
    source: Option<TokenSource>,
    scopes: Vec<String>,
    /// Which kind of credential is filed, read from the credential store rather than from
    /// `hosts.toml`'s advisory `kind` — the store is the source of truth.
    kind: Option<&'static str>,
    /// When an OAuth access token lapses, RFC 3339. `None` for a personal access token.
    expires_at: Option<String>,
    /// `SHA256:… (path or ssh-agent)`, for a login that signs its requests.
    ssh_key: Option<String>,
    /// The web session filed beside the API token, if any: where it lives, and the date its
    /// remember token lapses.
    ///
    /// A login may hold a token, a session, both, or neither — they authenticate different
    /// transports and neither substitutes for the other (see `gitea_core::web`). Reporting
    /// only the token would leave someone whose `gea web` commands started failing with
    /// nothing to look at, which is the question `auth status` exists to answer.
    ///
    /// Read from the store and never checked over the network: a session is verified by being
    /// used, and asking a status question should not mint one as a side effect.
    web: Option<(TokenSource, String)>,
    /// The variable (`GEA_USER`, …) that selects this login for every command, when one does.
    selected_by: Option<String>,
    /// The client to ask `GET /user` with, or the failure that already settled this row — no
    /// token, an unusable URL. An `Err` here becomes the row's `outcome` untouched, so phase 2
    /// never has to re-derive a diagnosis phase 1 already made.
    check: std::result::Result<Client, Error>,
}

/// Every pending row's `GET /user`, concurrently, answering in the order they were planned.
///
/// `buffered`, never `buffer_unordered`, and the exit code is the reason rather than tidiness:
/// `run` takes the *first* failing row's error as the process's error, and `write_human` groups
/// stanzas by host. Under `buffer_unordered` the row that answered first would become the row that
/// decides both — so a script's exit code would depend on which of two broken hosts was slower,
/// and the human report would interleave hosts. `buffered` yields in input order, which is
/// `hosts.toml` order, which is what both of those behaviours were already promising.
async fn check_all(pending: Vec<Pending>) -> Vec<Row> {
    use futures::StreamExt;

    futures::stream::iter(pending)
        .map(|p| async move {
            let Pending {
                host,
                url,
                login,
                active,
                active_host,
                store,
                source,
                scopes,
                kind,
                expires_at,
                ssh_key,
                web,
                selected_by,
                check,
            } = p;
            let outcome = match check {
                Ok(client) => super::probe::account(&client).await.map(|p| p.is_admin),
                Err(e) => Err(e),
            };
            Row {
                host,
                url,
                login,
                active,
                active_host,
                store,
                source,
                scopes,
                kind,
                expires_at,
                ssh_key,
                web,
                selected_by,
                outcome,
            }
        })
        .buffered(HOSTS_AT_ONCE)
        .collect()
        .await
}

/// The host's connection error once more, for each of its logins' rows. `Error` is not `Clone`;
/// the one error building a connection raises is rebuilt in full, anything else as its headline.
fn again(e: &Error) -> Error {
    match e.kind() {
        ErrorKind::ConnectionSetting { host, key, path, reason } => {
            Error::new(ErrorKind::ConnectionSetting {
                host: host.clone(),
                key: *key,
                path: path.clone(),
                reason: reason.clone(),
            })
        }
        other => crate::cmd::support::usage(render::headline(other)),
    }
}

/// Every login on one host, resolved down to "which client would check this row".
///
/// Synchronous on purpose — see the phase-1 comment in [`run`]. The network call this used to make
/// inline is now the `check` field, handed to [`check_all`].
///
/// Each host gets its own connection, built from its own settings: one host's CA, client
/// certificate and headers must never reach another.
fn plan_host(setup: &mut Setup, key: &HostKey, globals: &GlobalOpts) -> Vec<Pending> {
    let only = globals.login.as_deref();
    // The login the environment selects for every command (`GEA_USER`), said on its row.
    let choice = globals.login_for(common::env(), &setup.hosts, key);
    let env_pick = choice.by.filter(|b| b != "--login").zip(choice.login);
    let Some(entry) = setup.hosts.get(key) else { return Vec::new() };
    // An error here — a CA file that went missing — fails this host's rows, not the others'.
    let conn = crate::runtime::connection(globals, &setup.config, Some(entry));
    let url = entry.url.clone();
    let active_login = entry.active_login.clone();
    // An `active` naming an instance saved twice marks no host: that refusal is said by every
    // command that uses the active host, and this one still reports each host.
    let active_host = matches!(setup.hosts.active(), Ok(Some(a)) if a == key);
    // An instance known only from the environment has no login: one row, for the environment's
    // token, as every other command would send it.
    let env_only = only.is_none() && common::known_only_from_env(&setup.hosts, key);
    let logins: Vec<(String, Vec<String>)> = if env_only {
        vec![(String::new(), Vec::new())]
    } else {
        entry
            .logins
            .iter()
            .filter(|l| only.is_none_or(|u| u == l.user))
            .map(|l| (l.user.clone(), l.scopes.iter().map(ToString::to_string).collect()))
            .collect()
    };

    let mut rows = Vec::new();
    for (login, scopes) in logins {
        let typed = common::typed_host(globals, key);
        let (store, token) = if env_only {
            let env = gitea_core::config::secrets::EnvStore::new(common::env()).typed_host(typed);
            let token = gitea_core::config::secrets::CredStore::get(
                &env,
                key,
                "",
                gitea_core::config::Slot::Api,
                &setup.hosts,
            );
            for kind in env.take_warnings() {
                common::warn(&gitea_core::Error::new(kind));
            }
            (CredentialStore::Env, token)
        } else {
            let mut creds = setup.credentials(Some(key)).typed_host(typed);
            let store = creds.effective_store(&setup.hosts, key);
            let token = creds.token(&mut setup.hosts, key, &login);
            for kind in creds.take_warnings() {
                common::warn(&gitea_core::Error::new(kind));
            }
            (store, token)
        };

        // Deliberately read after the API token, and deliberately not network-checked; see the
        // field's comment on `Pending`.
        let mut web_creds =
            setup.credentials(Some(key)).typed_host(common::typed_host(globals, key));
        let web = web_creds
            .secret(&mut setup.hosts, key, &login, gitea_core::config::Slot::Web)
            .ok()
            .flatten()
            .and_then(|t| {
                let source = t.source().clone();
                gitea_core::web::WebCredential::parse(t.expose())
                    .map(|c| (source, c.remember_expires_at.strftime("%Y-%m-%d").to_string()))
            });
        for kind in web_creds.take_warnings() {
            common::warn(&gitea_core::Error::new(kind));
        }

        let (source, kind, expires_at, ssh_key, check) = match token {
            Err(e) => (None, None, None, None, Err(e)),
            Ok(None) => (
                None,
                None,
                None,
                None,
                Err(Error::new(ErrorKind::NotAuthenticated { host: key.to_string() })),
            ),
            Ok(Some(t)) => {
                let source = t.source().clone();
                // The credential is read here and never outlives this expression: what crosses
                // into phase 2 is a built `Client` with the header already in it, so `Pending`
                // carries no secret a `Debug` or a panic message could reach. That holds for an
                // OAuth session too, which is why only the expiry — not the document — is kept.
                let credential = common::Credential::new(t);
                let session = credential.session();
                let kind = Some(credential.kind());
                let expires_at = session.map(|s| s.expires_at.to_string());
                let ssh_key = match &credential {
                    common::Credential::Signed(s) => {
                        Some(format!("{} ({})", s.key_id, s.describe()))
                    }
                    common::Credential::Pat(_) | common::Credential::Oauth(_) => None,
                };
                let check = match &conn {
                    Ok(conn) => HostEntry::from_input(&url).and_then(|e| {
                        common::client_for_kind(&e, &credential, source.clone(), conn)
                    }),
                    Err(e) => Err(again(e)),
                };
                (Some(source), kind, expires_at, ssh_key, check)
            }
        };

        rows.push(Pending {
            host: key.clone(),
            url: url.clone(),
            login: login.clone(),
            active: active_login.as_deref() == Some(login.as_str()),
            active_host,
            store,
            source,
            scopes,
            kind,
            expires_at,
            ssh_key,
            web,
            selected_by: env_pick.as_ref().filter(|(_, l)| *l == login).map(|(by, _)| by.clone()),
            check,
        });
    }

    if rows.is_empty() {
        rows.push(Pending {
            host: key.clone(),
            url,
            login: only.unwrap_or_default().to_owned(),
            active: false,
            active_host,
            store: setup.hosts.cached_store(key).unwrap_or_default(),
            source: None,
            scopes: Vec::new(),
            kind: None,
            expires_at: None,
            ssh_key: None,
            web: None,
            selected_by: None,
            check: Err(Error::new(ErrorKind::NotAuthenticated { host: key.to_string() })),
        });
    }
    rows
}

/// The human block, one stanza per host. Shaped like `gh auth status` so the layout transfers.
fn write_human(rows: &[Row], term: &Term, out: &mut dyn Write) -> std::io::Result<()> {
    use crate::output::color::paint;
    let ok_mark = paint(term, anstyle::AnsiColor::Green.on_default(), "✓");
    let bad_mark = paint(term, anstyle::AnsiColor::Red.on_default(), "X");

    let mut current: Option<&HostKey> = None;
    for row in rows {
        if current != Some(&row.host) {
            if current.is_some() {
                writeln!(out)?;
            }
            writeln!(out, "{} ({})", row.host, gitea_core::http::redact::url(&row.url))?;
            current = Some(&row.host);
        }
        match &row.outcome {
            Ok(is_admin) => {
                writeln!(
                    out,
                    "  {ok_mark} Logged in to {} account {}{}",
                    row.host,
                    defang_line(&row.login),
                    if *is_admin { " (site administrator)" } else { "" }
                )?;
            }
            Err(e) => {
                writeln!(
                    out,
                    "  {bad_mark} Failed to log in to {} account {}",
                    row.host,
                    defang_line(&row.login)
                )?;
                writeln!(out, "  - Reason: {}", render::error_headline(e))?;
            }
        }
        writeln!(out, "  - Active account: {}", row.active && row.active_host)?;
        if let Some(var) = &row.selected_by {
            writeln!(out, "  - Selected by {var}: commands on {} use this login", row.host)?;
        }
        writeln!(out, "  - Credential store: {}", common::store_label(row.store))?;
        match &row.source {
            Some(s) => writeln!(out, "  - Token kept in: {}", common::source_label(s))?,
            None => writeln!(out, "  - Token kept in: nowhere gea can find one")?,
        }
        match &row.web {
            Some((src, until)) => writeln!(
                out,
                "  - Web session: {} (for gea web; lapses {until})",
                common::source_label(src)
            )?,
            // Said explicitly rather than omitted: "no line about it" and "no session" render
            // identically, and only one of them is a fact the reader can act on.
            None => writeln!(
                out,
                "  - Web session: none (run `gea auth login --with-password` for gea web)"
            )?,
        }
        if let Some(key) = &row.ssh_key {
            writeln!(out, "  - Credential: ssh key {key}; requests are signed, no token is sent")?;
            continue;
        }
        // Never the token. `gea auth token` is the way to get the value, and this line says so
        // rather than leaving a reader to look for a flag that does not exist.
        writeln!(out, "  - Token: hidden; use `gea auth token` to print it")?;
        if let Some(at) = &row.expires_at {
            writeln!(out, "  - OAuth session: {}", session_line(at))?;
        }
        if row.kind == Some("oauth2") {
            // Not "unknown": Gitea does not implement OAuth2 scopes at all, so an OAuth token
            // can do whatever the user can. Offering `--scopes` here would be advice for a
            // restriction that does not exist, which is worse than saying nothing.
            writeln!(out, "  - Token scopes: not applicable (Gitea does not scope OAuth tokens)")?;
        } else if row.scopes.is_empty() {
            writeln!(
                out,
                "  - Token scopes: unknown (Gitea does not report them; record them with \
                 `gea auth login --scopes`)"
            )?;
        } else {
            writeln!(out, "  - Token scopes: {}", row.scopes.join(", "))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A signing login reports its key, never a token line, and its kind.
    #[test]
    fn status_names_the_key_id() {
        let mut r = row(true);
        r.kind = Some(common::SIGNED_KIND);
        r.ssh_key = Some("SHA256:abc (ssh-agent)".to_owned());
        let json = r.to_json().to_string();
        assert!(json.contains("\"ssh_key\":\"SHA256:abc (ssh-agent)\""), "{json}");
        assert!(json.contains("\"credential_kind\":\"ssh-signature\""), "{json}");
        let mut out = Vec::new();
        write_human(&[r], &Term::piped(), &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("ssh key SHA256:abc"), "{text}");
        assert!(!text.contains("Token: hidden"), "{text}");
    }

    fn row(ok: bool) -> Row {
        Row {
            host: HostKey::parse("git.example.org").unwrap(),
            url: "https://git.example.org".to_owned(),
            login: "perf3ct".to_owned(),
            active: true,
            active_host: true,
            store: CredentialStore::Keyring,
            source: Some(TokenSource::Keyring { entry: "gea:perf3ct@git.example.org".to_owned() }),
            scopes: vec!["read:repository".to_owned(), "write:issue".to_owned()],
            kind: Some("pat"),
            expires_at: None,
            ssh_key: None,
            web: None,
            selected_by: None,
            outcome: if ok {
                Ok(false)
            } else {
                Err(Error::new(ErrorKind::TokenRejected {
                    host: "git.example.org".to_owned(),
                    login: Some("perf3ct".to_owned()),
                    settings_url: "https://git.example.org/user/settings/applications".to_owned(),
                }))
            },
        }
    }

    /// The bug this prevents: `auth status` reading an OAuth credential — a document holding
    /// *both* tokens — and letting any part of it reach a row, and from there the output that
    /// people paste into bug reports. The row keeps the expiry and nothing else.
    #[test]
    fn a_status_row_carries_an_expiry_but_never_the_credential() {
        let mut r = row(true);
        r.kind = Some("oauth2");
        r.expires_at = Some("2026-09-18T12:00:00Z".to_owned());
        let json = r.to_json().to_string();
        assert!(json.contains("\"credential_kind\":\"oauth2\""), "{json}");
        assert!(json.contains("2026-09-18T12:00:00Z"), "{json}");
        for forbidden in ["access_token", "refresh_token", "eyJ"] {
            assert!(!json.contains(forbidden), "{forbidden} reached a status row: {json}");
        }
    }

    /// A lapsed session must say so rather than report a negative countdown.
    #[test]
    fn an_expired_session_says_how_to_renew_it() {
        assert!(session_line("2000-01-01T00:00:00Z").contains("gea auth login --web"));
        assert!(session_line("not a timestamp").contains("not a timestamp"));
    }

    /// Bug this prevents: "expires in 38018984 minutes". Gitea's access tokens are hour-long
    /// by default, but the lifetime is an instance setting and the unit has to keep up.
    #[test]
    fn a_long_lived_session_is_not_reported_in_minutes() {
        let far = (jiff::Timestamp::now() + jiff::SignedDuration::from_hours(24 * 400)).to_string();
        let line = session_line(&far);
        assert!(line.contains("days"), "{line}");
        assert!(!line.contains("minutes"), "{line}");
    }

    /// Gitea does not implement OAuth2 scopes, so an OAuth row must not offer `--scopes` as a
    /// remedy for a restriction that will never be applied.
    #[test]
    fn an_oauth_row_does_not_suggest_recording_scopes() {
        let mut r = row(true);
        r.kind = Some("oauth2");
        r.scopes.clear();
        let out = rendered(&[r]);
        assert!(out.contains("not applicable"), "{out}");
        assert!(!out.contains("--scopes"), "{out}");
    }

    /// Bug this prevents: the report drawn for the terminal the command runs on into
    /// `--output`'s file, which then holds colour escape codes a program reading it trips on.
    #[test]
    fn a_report_saved_to_a_file_has_no_escape_codes() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("status.txt");
        let g = GlobalOpts { output: Some(path.clone()), ..GlobalOpts::default() };
        let Ok(Prepared::Ready(emit)) = Emit::prepare(&g, FieldTable::Local(FIELDS)) else {
            panic!("prepared")
        };
        let colour = Term { color: true, hyperlinks: true, ..Term::tty(100) };
        let mut emit = emit.bind(&colour);
        show(&mut emit, &[row(true), row(false)]).unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("Logged in to git.example.org"), "{saved}");
        assert!(!saved.contains('\x1b'), "{saved:?}");
    }

    fn rendered(rows: &[Row]) -> String {
        let mut buf = Vec::new();
        write_human(rows, &Term::tty(100), &mut buf).unwrap();
        String::from_utf8(buf).unwrap()
    }

    /// Bug this prevents: `--json` and the discovery table drifting apart, which shows up as
    /// `--json <name>` rejecting a field the payload actually has (or projecting away one it
    /// does not). It also pins the security property structurally: the emitted object's keys are
    /// exactly the declared ones, and none of them is a token value.
    #[test]
    fn the_json_row_emits_exactly_the_declared_fields() {
        let v = row(true).to_json();
        let keys: Vec<&str> =
            v.as_object().expect("an object").keys().map(String::as_str).collect();
        let declared: Vec<&str> = FIELDS.iter().map(|f| f.name).collect();
        assert_eq!(keys, declared);
        for forbidden in ["token", "password", "secret"] {
            assert!(!declared.contains(&forbidden), "{forbidden} must not be selectable");
        }
    }

    /// The whole reason `--show-token` does not exist: this output is what people paste into
    /// issues. `Row` carries no token at all, so the guarantee is structural; what the renderer
    /// still owes the reader is a line saying where the value can be had instead.
    #[test]
    fn status_says_where_a_token_is_and_never_what_it_is() {
        for ok in [true, false] {
            let out = rendered(&[row(ok)]);
            assert!(out.contains("Token: hidden"), "{out}");
            assert!(out.contains("gea auth token"), "{out}");
            assert!(out.contains("Token kept in: keyring entry"), "{out}");
            assert!(
                out.contains("Web session: none"),
                "a login with no web session must say so rather than omit the line: {out}"
            );
        }
    }

    /// Bug this prevents: reporting a failure as though nothing were wrong. The reason line has
    /// to come from the taxonomy so the server's own message survives.
    #[test]
    fn a_failing_host_says_why() {
        let out = rendered(&[row(false)]);
        assert!(out.contains("Failed to log in"), "{out}");
        assert!(out.contains("refused your token (HTTP 401)"), "{out}");
    }

    #[test]
    fn a_working_host_reports_the_store_and_the_scopes() {
        let out = rendered(&[row(true)]);
        assert!(out.contains("Logged in to git.example.org account perf3ct"), "{out}");
        assert!(out.contains("operating system keyring"), "{out}");
        assert!(out.contains("read:repository, write:issue"), "{out}");
    }

    /// Bug this prevents: an unknown scope list rendering as an empty field, which reads as "this
    /// token has no scopes" — a very different and alarming claim.
    #[test]
    fn unknown_scopes_say_unknown_rather_than_nothing() {
        let mut r = row(true);
        r.scopes.clear();
        let out = rendered(&[r]);
        assert!(out.contains("Token scopes: unknown"), "{out}");
    }
}
