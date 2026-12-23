//! `gea auth login` — the command every authentication error tells the user to run.

use std::io::Write;
use std::path::{Path, PathBuf};

use clap::Args as ClapArgs;
use gitea_core::config::{Grant, HeaderSpec, HostEntry, HostKey, InstanceKey};
use gitea_core::error::render::command_with;
use gitea_core::error::{ErrorKind, Proof, Result, TokenSource, WarningFix};
use gitea_core::http::Connection;
use gitea_core::types::Scope;

use super::common::{self, Setup};
use super::{web_login, web_password};
use gitea_model::AccessToken;
use secrecy::SecretString;

use super::mint::{self, Chosen, MintScopes, PasswordAsk, Then, TokenName};
use super::ssh_login::{self, AgentChoice};
use crate::args::Refusal;
use crate::cmd::support;
use crate::cmd::support::Emit;
use crate::global::GlobalOpts;
use crate::output::Term;
use crate::output::table::defang_line;

/// Scopes worth suggesting interactively.
///
/// Not a validated list and not a default — Gitea cannot be asked to mint a token over the API
/// without a password, so all `gea` can do is tell the user what to tick in the web UI. The
/// point of printing them is that Gitea's vocabulary is **not** GitHub's: someone following a
/// GitHub guide goes looking for `repo` and `read:org`, finds neither, and concludes the
/// instance is broken.
const SUGGESTED_SCOPES: &[&str] =
    &["read:user", "write:repository", "write:issue", "read:organization", "read:notification"];

#[derive(Debug, ClapArgs)]
#[command(after_long_help = LONG_HELP)]
pub struct Args {
    /// Read the token from stdin
    #[arg(long)]
    pub with_token: bool,

    /// The token itself. Prefer --with-token: an argument is visible in `ps` and shell history
    #[arg(long, value_name = "TOKEN", conflicts_with = "with_token")]
    pub token: Option<String>,

    /// Store the token in hosts.toml (mode 0600) instead of the OS keyring
    #[arg(long)]
    pub insecure_storage: bool,

    /// Token scopes: recorded for a pasted token, so a 403 can say what it has; minted with
    /// --create-token (default: write on everything but admin). Repeatable, or comma-separated
    #[arg(
        long,
        visible_alias = "scope",
        value_name = "SCOPES",
        value_delimiter = ',',
        action = clap::ArgAction::Append
    )]
    pub scopes: Vec<Scope>,

    // Long-only on purpose, and not a doc comment because this is a note to the next person
    // editing this file rather than to a user reading --help. Every other `-w` in gea means
    // "show me this in a browser *instead of* acting"; here the browser is how the acting
    // happens, so `gea auth login -w` would read as "open the login page" and do something else.
    /// Log in through your browser instead of pasting a token
    #[arg(long, conflicts_with_all = ["with_token", "token"])]
    pub web: bool,

    /// Sign in with a password, for the web-only routes (`gea web`)
    ///
    /// Yields a session rather than a token. Gitea's web routes accept no token at all, so
    /// this is the only way to reach the features it never gave an API.
    #[arg(long, conflicts_with_all = ["with_token", "token", "web"])]
    pub with_password: bool,

    /// With --with-password: create an API token from the password and store it, instead of a
    /// web session
    #[arg(long, requires = "with_password")]
    pub create_token: bool,

    /// Name for the token --create-token makes (default: gea-<hostname>-<timestamp>)
    #[arg(long, value_name = "NAME", requires = "create_token")]
    pub token_name: Option<TokenName>,

    /// Sign API requests with this SSH private key (ed25519) instead of a token
    #[arg(
        long,
        value_name = "FILE",
        conflicts_with_all = ["with_token", "token", "web", "with_password", "ssh_agent_key"]
    )]
    pub ssh_key: Option<PathBuf>,

    /// Sign API requests with a key held by ssh-agent (ed25519 or RSA); FINGERPRINT
    /// (SHA256:…, as `ssh-add -l` prints it) picks one when the agent holds several
    #[arg(
        long,
        value_name = "FINGERPRINT",
        num_args = 0..=1,
        default_missing_value = "",
        conflicts_with_all = ["with_token", "token", "web", "with_password"]
    )]
    pub ssh_agent_key: Option<AgentChoice>,

    /// Print the authorization URL instead of opening a browser, and paste the reply back
    #[arg(long, requires = "web")]
    pub no_browser: bool,

    /// OAuth client id, if this instance registers its own application
    #[arg(long, value_name = "ID", requires = "web")]
    pub client_id: Option<String>,

    /// Seconds to wait for the browser to come back
    #[arg(long, value_name = "SECONDS", requires = "web", default_value_t = 120)]
    pub timeout: u64,

    /// PEM CA certificate(s) to trust for this instance beside the system's, kept for later
    /// commands (git trusts it alone, so for git it must hold every CA needed)
    #[arg(long, value_name = "FILE")]
    pub ca_file: Option<PathBuf>,

    /// PEM client certificate for an instance that requires one, kept for later commands
    #[arg(long, value_name = "FILE")]
    pub client_cert: Option<PathBuf>,

    /// Unencrypted PEM key for --client-cert (default: the key inside --client-cert)
    #[arg(long, value_name = "FILE", requires = "client_cert")]
    pub client_key: Option<PathBuf>,

    /// "Name: value" to send with every request to this instance; a value of $NAME is read from
    /// the environment each time (repeatable)
    #[arg(long = "header", value_name = "NAME: VALUE", value_parser = header_spec)]
    pub headers: Vec<HeaderSpec>,
}

/// `--header`'s value parser: [`HeaderSpec`]'s refusal, reported as gea's usage error.
fn header_spec(s: &str) -> std::result::Result<HeaderSpec, Refusal> {
    s.parse().map_err(|e: gitea_core::Error| Refusal::new(e.to_string()))
}

const LONG_HELP: &str = "\
Verify and store a token for a Gitea server.

The token is checked with GET /user and saved under the account it belongs to.
If the keyring is unavailable, gea reports the fallback to hosts.toml with
0600 permissions.

With --web, gea opens your browser, you click Authorize, and the session is
stored without a token ever crossing the clipboard. OAuth sessions are renewed
automatically and lapse after about 30 days; a token created in the web UI does
not expire, which is what CI should use.

  gea auth login --host codeberg.org
  gea auth login --host codeberg.org --web
  gea auth login --host git.example.org --web --no-browser
  gea auth login --host git.example.org --with-token < token.txt
  echo $TOKEN | gea auth login --host git.example.org --with-token

--with-password --create-token signs in with your password (and --otp code) and
mints an API token instead of storing a web session. It is verified and stored
like a pasted one; --scope picks its scopes (default: write on every area but
admin) and --token-name its name.

  printf '%s' \"$PASS\" | gea auth login --host git.example.org --with-password \\
      --create-token --login bot --scope write:repository --scope read:user

--ssh-key or --ssh-agent-key logs in without a token: every API request is
signed with an SSH key already on your account (ed25519 from a file; ed25519 or
RSA through ssh-agent). It carries the account's full rights, so --scope does
not apply, and there is no token for `gea auth token` or git over HTTPS.
Use a key that is only on this instance: a server you log in to this way can
use a signature on any other instance that has the key.

  gea auth login --host git.example.org --ssh-key ~/.ssh/id_ed25519
  gea auth login --host git.example.org --ssh-agent-key SHA256:…

An instance behind a private CA, one that asks for a client certificate, or one
behind an access proxy that wants headers: the settings are kept for the host
and used by every later command (change them with `gea config set --host`).

  gea auth login --host git.internal --ca-file ca.pem --with-token < token.txt
  gea auth login --host git.internal --client-cert me.pem --client-key me.key
  gea auth login --host git.example.org --header 'CF-Access-Client-Id: $CF_ID' \\
      --header 'CF-Access-Client-Secret: $CF_SECRET'";

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    // Everything decidable locally is decided before the network is touched, so a missing token
    // or an unusable host is a usage error rather than a confusing 401.
    let mut setup = Setup::load()?;
    // Before anything is asked: a login hosts.toml cannot record is no login.
    setup.hosts.may_save()?;
    let term = Term::detect();
    let interactive = support::interact::may_prompt_for(&setup.config, globals.host.as_deref());

    let host_input = host_input(globals, interactive)?;

    // Registering the host now gives us its canonical URL for the token-creation hint, and the
    // name it is saved under: a host already saved under another spelling keeps its name. Nothing
    // reaches disk until the token verifies: `Hosts` is only ever saved on the success path.
    let saved = setup.hosts.keys().len();
    // The address of the saved entry the input names, which `add_host` moves to https when the
    // input names it over https.
    let named_at = setup.hosts.naming(&host_input)?.map(|h| h.url.clone());
    let (mut key, mut url, mut settings_url) = {
        let entry = setup.hosts.add_host(&host_input)?;
        (entry.name.clone(), entry.url.clone(), entry.token_settings_url())
    };
    // The connection flags apply to the verifying request too, so they are on the entry before
    // any client is built; like everything else here, they reach disk only on success.
    let mut cleared = apply_settings(&mut setup, &key, args)?;
    let mut connection = crate::runtime::connection(globals, &setup.config, setup.hosts.get(&key))?;
    // An http:// address, new or saved: asked first, with no credential, whether the instance
    // moves to https, so the credential never crosses plain http and the https address is saved.
    // A saved host's address before it moved to https, for git's helper entries: named so
    // here, or found moved below.
    let mut moved_from: Option<String> = named_at
        .filter(|was| is_http(was))
        .filter(|_| url.get(..8).is_some_and(|s| s.eq_ignore_ascii_case("https://")));
    if is_http(&url) {
        let moved = crate::runtime::block_on_value(gitea_core::http::https_address(
            &url,
            &crate::runtime::user_agent(),
            &connection,
        ))?;
        if let Some(https) = moved {
            let new = setup.hosts.keys().len() > saved;
            let (moved_key, more) = move_to_https(&mut setup, &key, &https, new, args)?;
            // name on purpose: both are addresses the user or the instance's own redirect gave
            support::warn(&format!(
                "note: {} moves to {}; logging in there",
                gitea_core::http::redact::url(&url),
                gitea_core::http::redact::url(&https)
            ));
            key = moved_key;
            for k in more {
                if !cleared.contains(&k) {
                    cleared.push(k);
                }
            }
            let entry = setup
                .hosts
                .get(&key)
                .ok_or_else(|| support::usage(format!("{key} is not saved")))?;
            if !new {
                moved_from = Some(url.clone());
            }
            (url, settings_url) = (entry.url.clone(), entry.token_settings_url());
            connection = crate::runtime::connection(globals, &setup.config, setup.hosts.get(&key))?;
        }
    }
    let target = Target { key: key.clone(), url, settings_url, interactive, connection };
    let outcome = login_with(globals, args, setup, term, target);
    if outcome.is_ok() {
        // Said once the settings are saved, as `config set` says it.
        crate::cmd::config::say_cleared(&key, InstanceKey::ClientCert, &cleared);
        // git's helper entries for the old address follow it, where `setup-git` wrote them.
        if let Some(from) = &moved_from
            && let Ok(saved) = Setup::load()
            && let Some(entry) = saved.hosts.get(&key)
        {
            super::setup_git::move_helpers(crate::runtime::work_dir_git().as_ref(), entry, from);
        }
        // A new instance on an address another one gea answers git for is told from it by the
        // path alone, which git sends only when asked to: asked now, not at the next push.
        if let Ok(saved) = Setup::load() {
            super::setup_git::send_missing_paths(
                crate::runtime::work_dir_git().as_ref(),
                &saved.hosts,
            );
        }
    }
    if outcome.is_ok() && globals.insecure_skip_tls_verify && args.ca_file.is_none() {
        // Never persisted by the flag: a one-off relaxation must not become a permanent one.
        support::note(
            &term,
            &format!(
                "note: certificate checks were skipped for this login only; to keep skipping \
                 them for this host: {} (better: --ca-file with the instance's CA)",
                gitea_core::error::render::command(
                    "config set insecure true",
                    Some(key.as_str()),
                    None
                )
            ),
        );
    }
    outcome
}

/// The host a login is for, as `run` settled it.
pub(super) struct Target {
    pub(super) key: HostKey,
    pub(super) url: String,
    /// Where a token is created, for the paste prompt's hint.
    pub(super) settings_url: String,
    pub(super) interactive: bool,
    pub(super) connection: Connection,
}

/// The login proper, by method, once the host and its connection are settled.
fn login_with(
    globals: &GlobalOpts,
    args: &Args,
    setup: Setup,
    term: Term,
    target: Target,
) -> Result<()> {
    if args.create_token {
        return mint_and_store(globals, args, setup, &target);
    }
    if let Some(key) = ssh_login::KeyChoice::from_args(args) {
        return ssh_login::run(globals, args, setup, &target, key);
    }
    let Target { key, url, settings_url, interactive, connection } = target;

    if args.with_password {
        if !args.scopes.is_empty() {
            support::note(
                &term,
                "note: --scopes is ignored for --with-password; a web session is not scoped",
            );
        }
        return web_password::run(
            setup,
            web_password::Ctx {
                key,
                url,
                interactive,
                otp: globals.otp.as_deref(),
                login: globals.login.as_deref(),
                connection,
                globals,
            },
        );
    }

    if args.web {
        if !args.scopes.is_empty() {
            // Recording them would make a later `InsufficientScope` print `token has: ...` for a
            // restriction Gitea never applied, which is worse than saying nothing.
            support::note(
                &term,
                "note: --scopes is ignored for --web; Gitea does not enforce scopes on an \
                 OAuth token",
            );
        }
        return web_login::run(
            setup,
            web_login::Ctx {
                globals,
                key,
                url,
                term,
                interactive,
                client_id: args.client_id.clone(),
                no_browser: args.no_browser,
                timeout: std::time::Duration::from_secs(args.timeout),
                insecure_storage: args.insecure_storage,
                connection,
            },
        );
    }

    let token = read_token(args, &settings_url, interactive, &term)?;
    let target = Target { key, url, settings_url, interactive, connection };
    let verified = Verified { token: &token, scopes: args.scopes.clone(), created: None };
    store_token(globals, args, setup, &target, verified)
}

/// `--with-password --create-token`: mint a token with the password, then store it as a pasted
/// one would be — verified with `GET /user`, filed under the server's login, scopes recorded.
fn mint_and_store(globals: &GlobalOpts, args: &Args, setup: Setup, target: &Target) -> Result<()> {
    let key = &target.key;
    let user = web_password::ask_user(globals.login.as_deref(), target.interactive, "")?;
    let scopes = MintScopes::or_default(&args.scopes);
    // Said even without a terminal: a script should see what its token can do when that is not
    // exactly what it named.
    let shown = gitea_core::types::scope::join(scopes.as_slice());
    match scopes.how() {
        Chosen::Defaulted => {
            support::warn(&format!("note: no --scope given; the token gets {shown}"));
        }
        Chosen::WithReadUser => support::warn(&format!(
            "note: read:user added, which gea needs to check whose token it is; the token gets \
             {shown}"
        )),
        Chosen::AsNamed => {}
    }
    let name =
        args.token_name.clone().unwrap_or_else(|| TokenName::generated(jiff::Timestamp::now()));
    // raw on purpose: the account is the one the user is signing in as; the command defangs it
    let missing = format!(
        "no password to create a token with: pipe one in (printf '%s' \"$PASS\" | {}), or run \
         this on a terminal",
        command_with("auth login --with-password --create-token", &[], Some(key.as_str()), None)
            .flag_value("--login", &user)
    );
    let ask = PasswordAsk { user: &user, may_prompt: target.interactive, missing: &missing };
    let password = mint::password(&ask, Then::Write)?;
    // `user` is the name signed in with, which may be an email address; the token is minted,
    // and named in what follows, under the account's own login.
    let signed_in_as = user;
    let (token, user) =
        mint_once_or_with_a_code(globals, target, &signed_in_as, &password, &name, &scopes)?;

    let verified = Verified {
        token: &token.sha1,
        scopes: scopes.as_slice().to_vec(),
        created: Some(Minted { name: &name, signed_in_as: &signed_in_as, account: &user }),
    };
    // What the token's failure leaves is said where it fails: saved nowhere, or saved but not
    // made the active login ([`store_token`]).
    store_token(globals, args, setup, target, verified)
}

/// [`mint::mint`], asking once for a two-factor code when the account needs one and `--otp`
/// gave none. With the token, the account's login: Gitea signs in by login or email, but mints
/// only at `/users/{login}/tokens`, so the login is asked of `GET /user` first.
fn mint_once_or_with_a_code(
    globals: &GlobalOpts,
    target: &Target,
    user: &str,
    password: &SecretString,
    name: &TokenName,
    scopes: &MintScopes,
) -> Result<(AccessToken, String)> {
    let attempt = |otp: Option<&str>| {
        crate::runtime::block_on_value(async {
            let client = mint::basic_client(&target.url, &target.connection, user, password, otp)?;
            let login = mint::login_of(&client).await?;
            let token = mint::mint(&client, &login, name, scopes.as_slice()).await?;
            Ok::<_, gitea_core::Error>((token, login))
        })
    };
    let minted = match attempt(globals.otp.as_deref()) {
        Err(e)
            if globals.otp.is_none() && matches!(e.kind(), ErrorKind::TwoFactorRequired { .. }) =>
        {
            if !target.interactive {
                return Err(support::usage(
                    "this account needs a two-factor code: pass it with --otp <CODE>",
                ));
            }
            let code = support::interact::ask(
                support::interact::Needed::Flag("--otp"),
                "Two-factor code:",
                None,
            )?;
            attempt(Some(code.trim()))
        }
        other => other,
    };
    minted.map_err(|e| {
        if mint::name_in_use(&e) {
            support::usage(format!(
                "the account {user} signs in to already has a token named {name}; choose another \
                 with --token-name"
            ))
        } else {
            e
        }
    })
}

/// A token about to be checked and stored.
struct Verified<'a> {
    token: &'a str,
    /// Recorded with the login, so a 403 can say what the token has.
    scopes: Vec<Scope>,
    /// When `--create-token` made it: its name, and the name signed in with to make it, from
    /// `--login` or the prompt (a login in another case, or an email address).
    created: Option<Minted<'a>>,
}

/// A token `--create-token` made.
#[derive(Clone, Copy)]
struct Minted<'a> {
    name: &'a TokenName,
    signed_in_as: &'a str,
    /// The account's login, which the token was minted under.
    account: &'a str,
}

impl Minted<'_> {
    /// The hint for a failure that leaves this token on the server, saved nowhere.
    fn saved_nowhere(&self, key: &HostKey) -> String {
        // raw on purpose: the token name and account are the user's; the command defangs them
        format!(
            "a token named {} now exists on {}'s account, saved nowhere: remove it with: {}, or \
             log in again once this is fixed",
            self.name,
            self.account,
            command_with("user token delete", &[self.name.as_str()], Some(key.as_str()), None)
                .flag_value("--username", self.account)
        )
    }
}

/// The hint for a login whose credential is saved but whose host and login were not made the
/// active ones: the save that would have, refused.
pub(super) fn saved_not_active(key: &HostKey, login: &str) -> String {
    // raw on purpose: the login is the server's, the command defangs it
    format!(
        "the credential is saved, but {key} and {login} were not made the active host and \
         login: {}",
        command_with("auth switch", &[], Some(key.as_str()), None).flag_value("--login", login)
    )
}

/// Whether `url` is an `http://` address, the scheme in any case (`HTTP://`, as hosts.toml may
/// save it by hand).
fn is_http(url: &str) -> bool {
    url.get(..7).is_some_and(|s| s.eq_ignore_ascii_case("http://"))
}

/// Move the login's host `key` to `https`, the address its http one moves to, and say which
/// settings that cleared ([`apply_settings`]).
///
/// A new host is saved at the https address instead, with the login's settings. A saved one keeps
/// its name, logins and settings (already applied to it), at the https address; one that
/// another saved entry is already at is refused, as the two would be one instance under two
/// names.
fn move_to_https(
    setup: &mut Setup,
    key: &HostKey,
    https: &str,
    new: bool,
    args: &Args,
) -> Result<(HostKey, Vec<InstanceKey>)> {
    if new {
        // An address another entry is saved at is that entry, not a second one.
        if let Some(other) = setup.hosts.saved_at(https, key) {
            let other = other.name.clone();
            // raw on purpose: the names hosts.toml saves, which the user gave
            return Err(support::usage(format!(
                "{key} moves to {}, where the saved host {other} is: log in to {other} \
                 instead (`gea auth login --host {other}`)",
                gitea_core::http::redact::url(https)
            )));
        }
        setup.hosts.remove_host(key);
        let moved = setup.hosts.add_host(https)?.name.clone();
        let cleared = apply_settings(setup, &moved, args)?;
        return Ok((moved, cleared));
    }
    setup.hosts.refuse_a_move_onto_another(key, https)?;
    if let Some(entry) = setup.hosts.get_mut(key) {
        entry.url = https.to_owned();
    }
    Ok((key.clone(), Vec::new()))
}

/// `--ca-file`, `--client-cert`, `--client-key` and `--header` onto `key`'s entry, validated the
/// way `gea config set` validates them. A login without them keeps what the host has; a new
/// `--client-cert` drops a stored `client_key`, which belonged to the old certificate; with
/// `--client-key` the two are checked and set as a pair. Returns the settings dropped, to be
/// said.
fn apply_settings(setup: &mut Setup, key: &HostKey, args: &Args) -> Result<Vec<InstanceKey>> {
    let cwd = std::env::current_dir()?;
    let text = |flag: &str, p: &Path| {
        p.to_str().map(str::to_owned).ok_or_else(|| {
            support::usage(format!("{flag} {}: the path is not valid UTF-8", p.display()))
        })
    };
    let mut cleared = Vec::new();
    if let Some(ca) = &args.ca_file {
        setup.hosts.instance_set(key, InstanceKey::CaFile, &text("--ca-file", ca)?, &cwd)?;
    }
    if let Some(cert) = &args.client_cert {
        let cert = text("--client-cert", cert)?;
        match &args.client_key {
            // Checked and set as a pair, whatever key was stored: a certificate renewed in
            // place with its new key is one step.
            Some(k) => {
                let k = text("--client-key", k)?;
                setup.hosts.instance_set_identity(key, &cert, &k, &cwd)?;
            }
            // A new certificate clears a stored key, which belonged to the old one; the
            // certificate alone may lack the key, and the pair is checked when the key is set.
            None => {
                cleared = setup.hosts.instance_set(key, InstanceKey::ClientCert, &cert, &cwd)?
            }
        }
    }
    for header in &args.headers {
        if let Some(entry) = setup.hosts.get_mut(key) {
            entry.settings.headers.set(header.clone());
        }
    }
    Ok(cleared)
}

/// `--host`, or the question when one may be asked.
fn host_input(globals: &GlobalOpts, interactive: bool) -> Result<String> {
    match globals.host.clone() {
        Some(h) => Ok(h),
        None if interactive => ask_host(),
        None => Err(support::usage(
            "no host to log in to: pass --host <HOST> (a bare hostname, host:port, or a full \
             URL for a subpath install)",
        )),
    }
}

/// Verify the token against the server, then file it under the account it authenticates as.
fn store_token(
    globals: &GlobalOpts,
    args: &Args,
    mut setup: Setup,
    target: &Target,
    verified: Verified<'_>,
) -> Result<()> {
    let Verified { token, scopes, created } = verified;
    let key = &target.key;
    crate::runtime::block_on(async move {
        // A token gea made is on the server from here on: until it is saved, a failure says so.
        // "Saved nowhere" is so whether the store failed to write the secret or wrote it and
        // could not save `hosts.toml`: then it takes the keyring's copy back out, since nothing
        // would find it without the login recorded.
        let nowhere = |e: gitea_core::Error| match created {
            Some(minted) => e.with_hint(minted.saved_nowhere(key)),
            None => e,
        };
        let entry = HostEntry::from_input(&target.url).map_err(nowhere)?;
        let client = common::client_for(&entry, token, TokenSource::Flag, &target.connection)
            .map_err(nowhere)?;
        // The one call that makes this command trustworthy.
        let me = common::whoami(&client).await.map_err(nowhere)?;

        // Compared as the saved logins are looked up, exactly: `--login Alice` for alice is
        // filed under `alice`, which a later `--login Alice` would not find, so it is said. A
        // minted token is the account `--login` signed in as (by another case, or by email),
        // so for one it is only how the login is saved.
        let asked = match created {
            Some(minted) => Some(minted.signed_in_as),
            None => globals.login.as_deref(),
        };
        if let Some(asked) = asked
            && asked != me.login
        {
            // Not fatal: the token is valid and we know whose it is. Silence would be worse —
            // the user would later wonder why `--login` names an account that is not there.
            common::warn(&gitea_core::Error::new(match created {
                Some(_) => saved_as(asked, &me.login, key),
                None => login_ignored(asked, &me.login, key, Proof::Token),
            }));
        }

        let mut creds = setup.credentials(Some(key)).insecure_storage(args.insecure_storage);
        let shown = gitea_core::types::scope::join(&scopes);
        let source = creds
            .store(
                &mut setup.hosts,
                key,
                &me.login,
                &token.into(),
                Grant::pat(scopes),
                gitea_core::config::Storing::Login,
            )
            .map_err(nowhere)?;

        // Saved: a failure from here on leaves the credential where it is, not the active one.
        let not_active = |e: gitea_core::Error| e.with_hint(saved_not_active(key, &me.login));
        setup.hosts.set_active(key).map_err(not_active)?;
        setup.hosts.select_login(key, &me.login).map_err(not_active)?;
        setup.hosts.save_if_dirty().map_err(not_active)?;

        // Printed after the store attempt, so a keyring that could not be reached is reported
        // together with the fallback that was used instead of it.
        for kind in creds.take_warnings() {
            common::warn(&gitea_core::Error::new(kind));
        }

        let mut out = Emit::plain(globals);
        out.line(&format!("Logged in to {key} as {}", defang_line(&me.login)))?;
        if let Some(minted) = created {
            // raw on purpose: the token's name is one gea chose or the user typed
            out.line(&format!("Created token {} (scopes {shown})", minted.name))?;
        }
        // raw on purpose: where gea stored the credential, a store gea chose
        out.line(&format!("Token stored in {}", common::stored_in(&source)))
    })
}

/// The interactive host question.
///
/// `codeberg.org` is offered as the default because it is the largest public Gitea and the
/// answer for anyone trying `gea` out; a self-hosted user types over it.
fn ask_host() -> Result<String> {
    support::interact::ask_with_help(
        support::interact::Needed::Flag("--host"),
        "Gitea instance:",
        Some("codeberg.org"),
        Some("a hostname, host:port, or a URL for a subpath install"),
    )
}

/// `--token`, then `--with-token` from stdin, then a masked prompt, then a usage error.
fn read_token(args: &Args, settings_url: &str, interactive: bool, term: &Term) -> Result<String> {
    if let Some(t) = &args.token {
        let t = t.trim();
        if t.is_empty() {
            return Err(support::usage("--token was empty"));
        }
        support::note(
            term,
            "note: --token puts the secret in your shell history and in `ps` output; \
             --with-token reads it from stdin instead",
        );
        return Ok(t.to_owned());
    }

    if args.with_token {
        return read_stdin_token();
    }

    if !interactive {
        return Err(support::usage(format!(
            "no token available: pipe one in with `--with-token` (or pass `--token`), because \
             gea cannot prompt for one ({})",
            support::interact::why_not_asked(None)
        )));
    }

    // The hint is the whole reason this path is not just a bare prompt: Gitea's scope names are
    // not GitHub's, and a user hunting for `repo` will not find it.
    let mut err = std::io::stderr().lock();
    let _ = writeln!(err, "Create a token at {settings_url}");
    let _ = writeln!(
        err,
        "Select the required scopes (read:<area> or write:<area>). They cannot be changed later. Common scopes: {}",
        SUGGESTED_SCOPES.join(", ")
    );
    drop(err);

    let t = support::interact::secret_with_help(
        support::interact::Needed::Flag("--token"),
        "Paste your token:",
        Some("input is masked"),
    )?;
    let t = t.trim().to_owned();
    if t.is_empty() {
        return Err(support::usage("no token was entered"));
    }
    Ok(t)
}

/// The whole of stdin, reduced to the first non-empty line.
///
/// `gh auth login --with-token` accepts a file with a trailing newline, and so must this: the
/// natural way to produce one is `gea ... --with-token < token.txt`, and a token carrying a
/// `\n` fails authentication with a 401 that says nothing about whitespace.
fn read_stdin_token() -> Result<String> {
    let buf = support::read_stdin("--with-token", &mut crate::output::tty::stdin())?;
    match buf.lines().map(str::trim).find(|l| !l.is_empty()) {
        Some(t) => Ok(t.to_owned()),
        None => Err(support::usage("--with-token: stdin was empty")),
    }
}

/// The note for a login `--login asked` named that is saved as `actual`, the account's own
/// login: the same account, by another case or by email, which later commands name as saved.
fn saved_as(asked: &str, actual: &str, host: &HostKey) -> ErrorKind {
    ErrorKind::Warning {
        problem: format!(
            "the login is saved as {actual}, the account's login, not {asked}: later commands \
             name it --login {actual}"
        ),
        fix: WarningFix::SavedAs { host: host.to_string() },
    }
}

/// The warning for `--login asked` given a credential that authenticates as `actual`: it is
/// filed under `actual`, and one filed under `asked` is a token `asked` created. When the two
/// differ only in case they are one account, and the warning says only how it is saved.
pub(crate) fn login_ignored(asked: &str, actual: &str, host: &HostKey, proof: Proof) -> ErrorKind {
    if asked.eq_ignore_ascii_case(actual) {
        return saved_as(asked, actual, host);
    }
    let what = proof.noun();
    ErrorKind::Warning {
        problem: format!(
            "--login {asked} was ignored: this {what} belongs to {actual}, and a login is always \
             filed under the account it actually authenticates as"
        ),
        fix: WarningFix::LogInAs { asked: asked.to_owned(), host: host.to_string(), with: proof },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: `--login Alice` for alice's credential told it was ignored, and sent
    /// to make a token alice created, which is the one it already has.
    #[test]
    fn a_login_that_differs_only_in_case_is_told_how_it_is_saved() {
        let host = HostKey::parse("git.example.org").unwrap();
        let ErrorKind::Warning { problem, fix } =
            login_ignored("Alice", "alice", &host, Proof::Token)
        else {
            panic!("a warning")
        };
        assert!(problem.contains("--login alice") && !problem.contains("ignored"), "{problem}");
        assert_eq!(fix, WarningFix::SavedAs { host: "git.example.org".into() });
        let other = login_ignored("bob", "alice", &host, Proof::Token);
        assert!(matches!(other, ErrorKind::Warning { fix: WarningFix::LogInAs { .. }, .. }));
    }

    /// Bug this prevents: a trailing newline surviving into the `Authorization` header, so
    /// `gea auth login --with-token < token.txt` fails with a 401 that blames the token rather
    /// than the whitespace.
    #[test]
    fn a_token_from_stdin_loses_its_trailing_newline() {
        // `read_stdin_token` reads the real stdin, so the trimming rule is exercised through the
        // same expression it uses.
        let pick =
            |raw: &str| raw.lines().map(str::trim).find(|l| !l.is_empty()).map(str::to_owned);
        assert_eq!(pick("tok\n").as_deref(), Some("tok"));
        assert_eq!(pick("\n  tok  \nignored\n").as_deref(), Some("tok"));
        assert_eq!(pick("   \n"), None);
    }

    /// Bug this prevents: a non-interactive login hanging on a prompt nobody can answer, or
    /// failing with a message that does not name the flag to use instead.
    #[test]
    fn a_non_interactive_login_with_no_token_names_with_token() {
        let args = Args {
            with_token: false,
            token: None,
            insecure_storage: false,
            scopes: Vec::new(),
            web: false,
            with_password: false,
            create_token: false,
            token_name: None,
            ssh_key: None,
            ssh_agent_key: None,
            no_browser: false,
            client_id: None,
            timeout: 120,
            ca_file: None,
            client_cert: None,
            client_key: None,
            headers: Vec::new(),
        };
        let e = read_token(&args, "https://h/user/settings/applications", false, &Term::piped())
            .unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("--with-token"), "{e}");
    }

    /// Bug this prevents: a saved host moved onto an address another entry is saved at, but
    /// spelled another way (`https://git.lan:443` for `https://git.lan`), as the two addresses
    /// were compared as text.
    #[test]
    fn a_move_onto_another_spelling_of_a_saved_address_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.toml");
        std::fs::write(
            &path,
            "[[hosts]]\nname = \"git.lan\"\nurl = \"http://git.lan\"\n\n\
             [[hosts]]\nname = \"box\"\nurl = \"https://GIT.lan:443/\"\n",
        )
        .unwrap();
        let mut setup = Setup {
            config: gitea_core::config::Config::empty_at(dir.path()),
            hosts: gitea_core::config::Hosts::load_at(&path).unwrap(),
        };
        let args = Args {
            with_token: true,
            token: None,
            insecure_storage: false,
            scopes: Vec::new(),
            web: false,
            with_password: false,
            create_token: false,
            token_name: None,
            ssh_key: None,
            ssh_agent_key: None,
            no_browser: false,
            client_id: None,
            timeout: 120,
            ca_file: None,
            client_cert: None,
            client_key: None,
            headers: Vec::new(),
        };
        let key = HostKey::parse("git.lan").unwrap();
        let e = move_to_https(&mut setup, &key, "https://git.lan", false, &args)
            .expect_err("box is already there");
        assert!(e.to_string().contains("box"), "{e}");
    }

    /// Gitea's scopes are not GitHub's, and the suggested set must be spelled in Gitea's
    /// vocabulary or the hint sends people looking for scopes that do not exist.
    #[test]
    fn suggested_scopes_are_gitea_scopes() {
        for s in SUGGESTED_SCOPES {
            let scope = Scope::from(*s);
            assert!(scope.parts().is_some(), "{s} is not read:<area> / write:<area>");
        }
        assert!(!SUGGESTED_SCOPES.contains(&"repo"), "that is GitHub's name");
        assert!(!SUGGESTED_SCOPES.contains(&"read:org"), "Gitea spells it read:organization");
    }
}
