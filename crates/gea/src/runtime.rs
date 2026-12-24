//! Everything a command needs, assembled once.
//!
//! [`Runtime`] is the seam between the global flags and the runtime crate: it resolves the
//! host, finds a credential, builds a [`Client`], and works out where output is going.
//!
//! # The host comes from repository resolution, not from `active`
//!
//! One [`Client`] speaks to one host, and it is built here — so the host has to be *final* here.
//! It therefore comes from [`resolve_repo`], the same call that decides the repository, because
//! the checkout's remotes are part of that decision and `hosts.toml`'s `active` is only its last
//! resort. See the [`gitea_core::context`] module docs for the full precedence.
//!
//! Resolving the host independently of the repository is what this arrangement exists to
//! prevent, and it is not a hypothetical: asking [`Hosts::resolve_host`] directly took the slug
//! from the checkout's remote and the host from `active`, so `gea pr list` in a clone of
//! `code.example/them/proj` sent `GET /repos/them/proj/pulls` to whichever host `gea auth
//! switch` had last selected. The 404 was the *good* case; had that instance held a repository
//! of the same name, the command would have answered confidently about the wrong repository on
//! the wrong server, with `--debug` naming the host it chose and nothing naming the one it was
//! asked about.
//!
//! So resolution is no longer deferred in full. [`Runtime::repo`] keeps its cell — commands that
//! need the repository still ask for it, and the cell is pre-filled here when resolution
//! succeeded, so the `git` subprocesses are spent once rather than twice. The one path that
//! still skips them entirely is an explicit `--host`/`$GEA_HOST`/`$GITEA_HOST`, which outranks
//! anything resolution could find and is how CI names its host.
//!
//! # Warnings are warnings
//!
//! [`Hosts::take_warnings`] and `Credentials::take_warnings` carry problems that are real but
//! survivable: a keyring with no D-Bus session behind it, a `hosts.toml` entry this build does
//! not understand, a mistyped `GEA_CREDENTIAL_STORE`. Those go to stderr through
//! [`crate::exit::warn`] and the command continues. A missing keyring is the *normal* state
//! over SSH, in containers, and in CI — exactly where a CLI runs — so making it fatal would
//! break the tool in its most common environment.

use std::cell::OnceCell;
use std::path::Path;
use std::time::Duration;

use gitea_core::config::StoredSigner;
use gitea_core::config::secrets::{CredStore, EnvStore, Grant, Slot, Token};
use gitea_core::config::{ColorPref, Config, Env, HostEntry, HostKey, Hosts};
use gitea_core::context::git::TrustedRoots;
use gitea_core::context::remote_url::RemoteTarget;
use gitea_core::context::{GitCli, GitCtx, RepoContext, RepoSource, ResolveOptions, resolve_repo};
use gitea_core::dry_run::DryRunGit;
use gitea_core::error::{Error, ErrorKind, Result, TokenSource, render};
use gitea_core::http::{
    Auth, Client, ClientBuilder, Connection, ConnectionSpec, ConnectionWarning,
    Credentials as HttpCredentials, InsecureSource, RetryPolicy, TlsPolicy, WaitNotice,
};
use gitea_core::oauth::StoredOauth;
use gitea_core::types::HttpTimeout;
use gitea_core::web::{WebClient, WebCredential};

use crate::cmd::support;
use crate::exit;
use crate::global::GlobalOpts;
use crate::oauth_refresh;
use crate::output::Term;

/// The process environment, as a `'static` so [`Credentials`](gitea_core::config::Credentials) and [`resolve_repo`] can both
/// borrow it for the life of the program — with gea's compatibility fallbacks applied, see
/// [`crate::env`].
///
/// [`gitea_core::config::Env`] is a trait rather than direct `std::env::var` calls because
/// `std::env::set_var` is `unsafe` in Rust 2024, which makes environment-dependent tests in
/// that crate impossible to write hermetically. The binary is the one place that legitimately
/// wants the real thing.
static SYS_ENV: &crate::env::CompatEnv<gitea_core::config::SystemEnv> = &crate::env::PROCESS;

/// Assembled state for one invocation.
pub struct Runtime {
    config: Config,
    hosts: Hosts,
    host: HostKey,
    /// Why [`locate`] chose `host`.
    source: HostSource,
    login: Option<String>,
    /// `host`, when the user typed it with `--host`: the host their own environment token and
    /// web session follow (see `EnvStore::typed_host`).
    typed_host: Option<HostKey>,
    /// The web session, once read, when it came from the environment (`GEA_WEB_SESSION`), and
    /// whatever it was renewed to: such a session is never written to a store, so one command
    /// uses it and the machine that ran it keeps nothing.
    env_session: Option<WebCredential>,
    /// What the credential the client sends is, and where it came from; never its value.
    credential: CredentialState,
    client: Client,
    term: Term,
    /// `git` in `--cwd` or the current directory, behind [`DryRunGit`] during a dry run.
    git: Box<dyn GitCtx>,
    debug: bool,
    /// How every client this invocation builds reaches the instance — the API client above and
    /// each [`Runtime::web_client`] — so one set of host settings and flags governs both.
    connection: Connection,
    /// The instance roots git applies the connection's TLS settings to, shared by every `GitCli`
    /// this runtime hands out; empty when there are none. See [`Runtime::learn_instance_root`].
    trusted: TrustedRoots,
    /// Pre-filled by [`Runtime::new`] when resolution succeeded — it had to resolve the
    /// repository to know which host to build the client for — and resolved on first use
    /// otherwise. Still a cell rather than a plain field because resolution legitimately fails
    /// on a command that needs no repository, and that must not fail the command.
    repo: OnceCell<RepoContext>,
    /// When the host is only a guess, the checkout's remote being on several saved instances, as
    /// [`locate`] found choosing it ([`Runtime::refuse_a_guessed_host`]).
    tied: Option<Tied>,
    /// What [`Runtime::inspect`] would have warned about, building it and since (the client's
    /// warnings as it carries on), kept for [`Runtime::take_warnings`] instead of printed.
    /// Always empty for [`Runtime::new`], which prints them.
    warnings: Kept,
}

/// Warnings a runtime that only looks keeps instead of printing, shared with its client, which
/// adds to them as it carries on.
#[derive(Debug, Clone, Default)]
pub struct Kept(std::sync::Arc<std::sync::Mutex<Vec<Warned>>>);

/// One kept warning, as a report needs it: what it is about, its headline and its first remedy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Warned {
    pub about: About,
    pub headline: String,
    pub remedy: Option<render::Remedy>,
}

/// What a kept warning is about, and so who reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum About {
    /// `hosts.toml` or the connection settings: what `gea doctor`'s local checks read themselves.
    Local,
    /// Finding or using the credential (a keyring that would not answer).
    Credential,
    /// The client, as it carried on (an `http://` instance that redirects to `https://`).
    Client,
}

impl Kept {
    /// Keep `warning`, about `about`.
    pub fn keep(&self, about: About, warning: &Error) {
        let warned = Warned {
            about,
            headline: render::error_headline(warning),
            remedy: render::first_remedy(warning),
        };
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(warned);
    }

    /// A client's warning sink that keeps what it is given, about `about`.
    pub fn sink(&self, about: About) -> impl Fn(&Error) + Send + Sync + 'static {
        let kept = self.clone();
        move |warning: &Error| kept.keep(about, warning)
    }

    /// Everything kept so far, handed over once.
    pub fn take(&self) -> Vec<Warned> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
    }
}

/// Why [`locate`] chose the host it did: what `gea doctor` reports, and what shell completion
/// checks before it asks an instance anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostSource {
    /// `--host`.
    Flag,
    /// `$GEA_HOST` or `$GITEA_HOST`, named as the variable that answered (which may be `gt`'s
    /// spelling of it).
    Env(String),
    /// Chosen with the repository: `-R`, `$GEA_REPO`, or the checkout's remote.
    Repo(RepoSource),
    /// `active` in `hosts.toml`.
    Active,
    /// The one host `hosts.toml` saves.
    OnlyHost,
    /// The environment's last resort, `$GITEA_INSTANCE_URL` or, in Gitea Actions,
    /// `$GITEA_SERVER_URL`.
    Fallback(&'static str),
}

impl HostSource {
    /// `from --host`, `from the checkout's remote "origin"`: the clause a report adds after the
    /// host's name.
    pub fn describe(&self) -> String {
        match self {
            Self::Flag => "from --host".to_owned(),
            Self::Env(var) => format!("from ${var}"),
            Self::Repo(RepoSource::Remote { remote, .. }) => {
                format!("from the checkout's remote {remote:?}")
            }
            Self::Repo(RepoSource::GitConfig { remote, .. }) => {
                format!("from the repository set for remote {remote:?} (gea repo set-default)")
            }
            Self::Repo(source @ (RepoSource::Flag | RepoSource::Env { .. } | RepoSource::Url)) => {
                format!("with the repository from {source}")
            }
            Self::Active => "the active host in hosts.toml".to_owned(),
            Self::OnlyHost => "the only host in hosts.toml".to_owned(),
            Self::Fallback(var) => format!("from ${var}"),
        }
    }
}

/// The host a command talks to, why, and the repository resolution that chose it, when it did.
#[derive(Debug, Clone)]
pub struct Selection {
    pub host: HostKey,
    pub source: HostSource,
    pub repo: Option<RepoContext>,
    /// When the host is only a guess because the checkout's remote may be on either of several
    /// saved instances: what resolution found, kept so a refusal need not resolve again.
    pub tied: Option<Tied>,
}

/// A checkout whose remote may be on either of several saved instances, as resolution found it
/// ([`ErrorKind::RemoteOnSeveralHosts`]).
#[derive(Debug, Clone)]
pub struct Tied {
    pub remote: String,
    pub endpoint: String,
    /// The instances as the refusal shows them (masked where a saved name holds credentials).
    pub hosts: Vec<String>,
    /// The instances' saved keys, to compare with: never their shown names, which two may share.
    pub keys: Vec<HostKey>,
}

impl Tied {
    /// What `e` says, when it is that refusal, with the saved keys of the instances the remote
    /// it names may be on, found from that remote's URLs in `git`'s checkout.
    fn of(e: &Error, hosts: &Hosts, git: &dyn GitCtx) -> Option<Self> {
        use gitea_core::context::remote_url::{Resolution, resolve};
        let ErrorKind::RemoteOnSeveralHosts { remote, endpoint, hosts: shown } = e.kind() else {
            return None;
        };
        let targets = hosts.remote_targets();
        let keys = git
            .remotes()
            .unwrap_or_default()
            .iter()
            .filter(|r| &r.name == remote)
            .flat_map(|r| r.urls().map(str::to_owned).collect::<Vec<_>>())
            .find_map(|url| match resolve(&url, &targets) {
                Resolution::Ambiguous { hosts: on, .. } => {
                    Some(on.into_iter().cloned().collect::<Vec<_>>())
                }
                _ => None,
            })
            .unwrap_or_default();
        Some(Self {
            remote: remote.clone(),
            endpoint: endpoint.clone(),
            hosts: shown.clone(),
            keys,
        })
    }

    /// The refusal again, for a command about to send something to the guessed host.
    fn refusal(&self) -> Error {
        Error::new(ErrorKind::RemoteOnSeveralHosts {
            remote: self.remote.clone(),
            endpoint: self.endpoint.clone(),
            hosts: self.hosts.clone(),
        })
    }
}

/// The credential a runtime's client sends, described: its kind and where it was found, never
/// its value.
#[derive(Debug)]
pub enum CredentialState {
    /// Nothing was found for the host and login: requests go out anonymous.
    None,
    /// A personal access token.
    Token { source: TokenSource },
    /// An OAuth session. `refreshable` is whether the next command that runs would renew it.
    Oauth { source: TokenSource, expires_at: jiff::Timestamp, refreshable: bool },
    /// Requests signed with an SSH key, described as `SHA256:… (where)`.
    Signed { source: TokenSource, key: String },
    /// A credential was found and cannot be used (an SSH key that will not load): requests go
    /// out anonymous. `reason` is why, and `fix` the first remedy gea gives for it.
    Unusable { source: TokenSource, reason: String, fix: Option<render::Remedy> },
}

impl CredentialState {
    /// Where the credential came from, when there is one.
    pub fn source(&self) -> Option<&TokenSource> {
        match self {
            Self::None => None,
            Self::Token { source }
            | Self::Oauth { source, .. }
            | Self::Signed { source, .. }
            | Self::Unusable { source, .. } => Some(source),
        }
    }
}

/// What a runtime is built from before any credential is read: what a [`Runtime::inspect_if`]
/// gate decides on.
pub struct Staged {
    pub config: Config,
    pub hosts: Hosts,
    pub selection: Selection,
    /// What loading `hosts.toml` warned about.
    warnings: Vec<Error>,
    /// git where the selection was worked out.
    resolver: GitCli,
}

/// What a runtime that only looks ([`Runtime::inspect`]) may spend on the instance.
#[derive(Debug, Clone, Copy)]
pub struct Inspect {
    /// The longest a connection may stall, whatever `http_timeout` says.
    pub request_timeout: Duration,
    pub retry: RetryPolicy,
}

/// How [`Runtime::build`] behaves.
#[derive(Debug, Clone, Copy)]
enum Mode {
    /// A command: renews an expiring OAuth session, records which credential store answered,
    /// prints its warnings, may ask for a key passphrase.
    Command,
    /// [`Runtime::inspect`].
    Inspect(Inspect),
}

impl Runtime {
    /// Build the runtime, printing any non-fatal warnings to stderr as it goes.
    ///
    /// Refused where its host is only a guess ([`Runtime::refuse_a_guessed_host`]): in a checkout
    /// whose remote may be on either of two saved instances, with nothing naming one, no command
    /// may send anything, whatever it is about (a repository, an organization, a team, a user),
    /// until `--host` or a pin says which. Deciding command by command which ones name an owner
    /// let one after another through. The few commands that decide request by request what may
    /// go to such a host, or that name nobody, build theirs with [`Runtime::deciding_for_itself`].
    pub fn new(globals: &GlobalOpts) -> Result<Self> {
        #[cfg(test)]
        if let Some(seam) = testing::installed() {
            let rt = testing::runtime(seam, globals)?;
            refuse_a_tie(rt.tied.as_ref(), &rt.source)?;
            return Ok(rt);
        }
        // Decided before anything is read or written for the host: no credential, no OAuth
        // renewal, no `hosts.toml` save for one only guessed.
        let staged = Self::stage(globals)?;
        refuse_a_tie(staged.selection.tied.as_ref(), &staged.selection.source)?;
        Self::build(globals, staged, Mode::Command)
    }

    /// [`Runtime::new`] without its refusal of a guessed host: for `api`, `raw` and `web`, which
    /// refuse every request there but the few that name nobody's data; for `nodeinfo`, which is
    /// one of those; and for `repo set-default`, the way out, which pins only a host it is given.
    pub fn deciding_for_itself(globals: &GlobalOpts) -> Result<Self> {
        #[cfg(test)]
        if let Some(seam) = testing::installed() {
            return testing::runtime(seam, globals);
        }
        Self::build(globals, Self::stage(globals)?, Mode::Command)
    }

    /// A runtime that only looks, for `gea doctor` and shell completion: the host, login and
    /// repository a command here would use, with a client to read with.
    ///
    /// It writes nothing, structurally: an OAuth session is used as stored and never renewed (a
    /// renewal writes the new token back), `hosts.toml` is not saved, nothing is asked, and every
    /// client and git context it hands out withholds what would write, `--dry-run` or not (see
    /// [`crate::session::begin_inspect`]). Its warnings are kept for [`Runtime::take_warnings`]
    /// rather than printed. Requests use `how`'s retry policy and stall timeout.
    pub fn inspect(globals: &GlobalOpts, how: Inspect) -> Result<Self> {
        crate::session::begin_inspect();
        #[cfg(test)]
        if let Some(seam) = testing::installed() {
            let rt = testing::runtime(seam, globals)?;
            refuse_a_tie(rt.tied.as_ref(), &rt.source)?;
            return Ok(rt);
        }
        // A host only guessed is asked nothing, as by any command: doctor reports why instead,
        // and completion offers nothing.
        let staged = Self::stage(globals)?;
        refuse_a_tie(staged.selection.tied.as_ref(), &staged.selection.source)?;
        Self::build(globals, staged, Mode::Inspect(how))
    }

    /// [`Runtime::inspect`], if `gate` lets it go on once the configuration and the selection
    /// are known, and before any credential is read: `Ok(None)` when it does not. For shell
    /// completion, which decides from `config.toml` and `hosts.toml` alone whether it will ask
    /// the instance anything, and must not touch the keyring on a TAB that will not.
    pub fn inspect_if(
        globals: &GlobalOpts,
        how: Inspect,
        gate: impl FnOnce(&Staged) -> bool,
    ) -> Result<Option<Self>> {
        crate::session::begin_inspect();
        #[cfg(test)]
        if let Some(seam) = testing::installed() {
            let staged = testing::staged()?;
            if !gate(&staged) {
                return Ok(None);
            }
            let rt = testing::runtime(seam, globals)?;
            refuse_a_tie(rt.tied.as_ref(), &rt.source)?;
            return Ok(Some(rt));
        }
        let staged = Self::stage(globals)?;
        if !gate(&staged) {
            return Ok(None);
        }
        refuse_a_tie(staged.selection.tied.as_ref(), &staged.selection.source)?;
        Self::build(globals, staged, Mode::Inspect(how)).map(Some)
    }

    /// The configuration, `hosts.toml` and the selection: everything a runtime is built from
    /// that reads no credential.
    fn stage(globals: &GlobalOpts) -> Result<Staged> {
        let env: &'static dyn Env = SYS_ENV;
        let config = Config::load(env)?;
        let mut hosts = Hosts::load_at(&config.hosts_path())?;
        // `None` is `--cwd`, or the current directory; see `session::checkout_path`. Resolution
        // only reads, so the plain context is enough here; the one commands get is built below,
        // once the TLS policy's trusted roots are known.
        let resolver = checkout_git(crate::session::checkout_path(None).as_ref());
        let located = locate(globals, &mut hosts, &plain(resolver.clone()), env);
        // Taken after resolution, which adds its own (an environment token held back from a
        // `--host` it is not for), and said even when resolution fails: they are often why.
        let warnings: Vec<Error> = hosts.take_warnings().into_iter().map(Error::new).collect();
        let selection = match located {
            Ok(selection) => selection,
            Err(e) => {
                if !crate::session::inspecting() {
                    for w in &warnings {
                        exit::warn(w, exit::color());
                    }
                }
                return Err(e);
            }
        };
        Ok(Staged { config, hosts, selection, warnings, resolver })
    }

    fn build(globals: &GlobalOpts, staged: Staged, mode: Mode) -> Result<Self> {
        let env: &'static dyn Env = SYS_ENV;
        let Staged { config, mut hosts, selection, mut warnings, resolver } = staged;
        let host = selection.host.clone();
        // Before any request, the OAuth refresh's included: it reaches the instance too.
        let conn = match mode {
            Mode::Command => connection(globals, &config, hosts.get(&host))?,
            Mode::Inspect(how) => {
                let (conn, said) = resolve_connection(
                    globals,
                    &config,
                    hosts.get(&host),
                    Some(how.request_timeout),
                    env,
                )?;
                warnings.extend(said.into_iter().map(|w| Error::new(ErrorKind::from(w))));
                if let TlsPolicy::AcceptInvalidCerts(source) = conn.tls() {
                    let kind = ErrorKind::TlsVerificationDisabled { source: source.clone() };
                    warnings.push(Error::new(kind));
                }
                conn
            }
        };
        // Everything so far (`hosts.toml`'s warnings, the connection's) `gea doctor`'s own local
        // checks report; what follows is the credential's.
        let local = warnings.len();

        // An explicitly named login that does not exist is a usage error. An *absent* default
        // is not: `gea api version` needs no credential, and a 401 from the server carries a
        // far better message than anything we could say here.
        let choice = globals.login_for(env, &hosts, &host);
        if let Some(note) = &choice.note {
            say_the_login_note(note, &mode, env, &mut warnings);
        }
        let login = match choice.login.as_deref() {
            Some(u) => Some(hosts.resolve_login(&host, Some(u))?),
            None => hosts.resolve_login(&host, None).ok(),
        };

        // The host typed on the command line, with `--host` or in `-R host/owner/name`, which the
        // user's own environment token follows.
        let typed = typed_host(globals, &selection.source).then(|| host.clone());
        let mut creds = gitea_core::config::Credentials::new(env)
            .with_preference(config.credential_store(Some(host.as_str())))
            .record_store(crate::session::withholding_log().is_none())
            .typed_host(typed.clone());
        let token = match &login {
            Some(l) => creds.token(&mut hosts, &host, l)?,
            // With no login recorded there is nothing in the keyring or in `hosts.toml` to
            // find, and probing the keyring anyway would emit a "no keyring" warning on a
            // command that needs no credential. An environment token is not login-scoped, so
            // ask only for that.
            None => {
                let store = EnvStore::new(env).typed_host(typed.clone());
                let token = store.get(&host, "", Slot::Api, &hosts)?;
                warnings.extend(store.take_warnings().into_iter().map(Error::new));
                token
            }
        };
        warnings.extend(creds.take_warnings().into_iter().map(Error::new));

        // The credential search caches which store answered, so that the next invocation does
        // not pay for a D-Bus round trip that will not work. Failing to record that is not
        // worth failing the command over. A runtime that only looks, and a dry run, write nothing.
        if matches!(mode, Mode::Command)
            && let Err(e) = save_bookkeeping(&mut hosts)
        {
            warnings.push(e);
        }

        let Authenticated { auth, credential } = match token {
            Some(t) => {
                let ctx = AuthCtx {
                    hosts: &mut hosts,
                    host: &host,
                    login: login.as_deref(),
                    conn: &conn,
                };
                authenticate(t, ctx, &mut creds, mode, env, &mut warnings)
            }
            None => Authenticated { auth: Auth::None, credential: CredentialState::None },
        };
        let token_source = match &credential {
            CredentialState::Unusable { .. } | CredentialState::None => None,
            other => other.source().cloned(),
        };
        let mut http_creds = HttpCredentials::new(auth);
        if let Some(user) = &globals.sudo {
            http_creds = http_creds.with_sudo(user);
        }
        if let Some(code) = &globals.otp {
            http_creds = http_creds.with_otp(code);
        }

        let entry = hosts.get(&host).ok_or_else(|| Error::new(ErrorKind::NoHostConfigured))?;
        let kept = Kept::default();
        let mut builder = client_builder(&entry.url, http_creds, &conn);
        builder = match mode {
            Mode::Command => {
                let color = exit::color();
                builder
                    .retry(retry_policy(globals))
                    // A wait nobody announced reads as a hang, and the user reaches for Ctrl-C in
                    // the middle of a retry that was about to succeed.
                    .on_wait(|n: &WaitNotice| support::warn(&wait_line(n)))
                    // A warning the client gives as it carries on, such as an `http://` instance
                    // that redirects to `https://`, with the fix it names.
                    .on_warning(move |w: &Error| exit::warn(w, color))
            }
            // Nothing is printed: a completion's stderr lands on the user's prompt. What the
            // client warns about as it carries on is kept with the rest.
            Mode::Inspect(how) => builder.retry(how.retry).on_warning(kept.sink(About::Client)),
        };
        if let Some(source) = token_source.clone() {
            // So a 401 can say *which* token was rejected — the keyring entry, `hosts.toml`,
            // or `$GITEA_TOKEN` — which is the whole difference between an actionable auth
            // error and a baffling one.
            builder = builder.token_source(source);
        }
        if let Some(l) = &login {
            builder = builder.login(l.clone());
        }
        let client = builder.build()?;
        // Only now is the instance known, and git's TLS settings are scoped to its root; the
        // ROOT_URL root joins the same shared set once a repository from the API reveals it.
        let mut trusted = TrustedRoots::for_instance(client.web_base(), conn.git().clone());
        // Said when git is about to reach the network, once a process, and never during a
        // completion, whose stderr lands on the user's prompt.
        if matches!(mode, Mode::Command) {
            let name = host.to_string();
            trusted = trusted.on_refusal(move |why| {
                static SAID: std::sync::Once = std::sync::Once::new();
                SAID.call_once(|| support::warn(&unpassable_note(&name, why)));
            });
        }
        let git = guarded(resolver.with_trusted_roots(trusted.clone()), None);

        let term = term_for(globals, &config, &host);
        spell_hosts(&hosts);
        crate::session::ran_against(&host);
        crate::session::adopt_host_prompt(config.prompt(Some(host.as_str())));
        let Selection { source, repo: resolved, tied, .. } = selection;
        let rt = Self {
            config,
            hosts,
            host,
            source,
            login,
            typed_host: typed,
            env_session: None,
            credential,
            client,
            term,
            git,
            debug: globals.debug,
            connection: conn,
            trusted,
            repo: seeded(resolved),
            tied,
            warnings: kept,
        };

        match mode {
            Mode::Command => {
                let color = exit::color();
                for warning in &warnings {
                    exit::warn(warning, color);
                }
            }
            Mode::Inspect(_) => {
                for (i, warning) in warnings.iter().enumerate() {
                    rt.warnings
                        .keep(if i < local { About::Local } else { About::Credential }, warning);
                }
            }
        }
        if rt.debug && matches!(mode, Mode::Command) {
            // raw on purpose: a --debug trace of this host's own configuration
            rt.trace(&format!(
                "host {} (login {}), credential {}",
                rt.host,
                rt.login.as_deref().unwrap_or("<none>"),
                describe_source(token_source.as_ref()),
            ));
            // Printed here rather than in `Runtime::repo`, which returns early on a pre-filled
            // cell and would otherwise leave the transcript saying which host was chosen but
            // not which repository it was chosen *for* — the pairing that makes a wrong host
            // obvious at a glance.
            if let Some(ctx) = rt.repo.get() {
                rt.trace(&format!("repo {} via {}", ctx.slug, ctx.source));
            }
            // Names only: the values are secrets as often as not.
            let names: Vec<&str> = rt.connection.header_names().map(|n| n.as_str()).collect();
            if !names.is_empty() {
                rt.trace(&format!("headers sent to {}: {}", rt.host, names.join(", ")));
            }
        }
        Ok(rt)
    }

    /// Why this runtime's host was chosen.
    pub fn host_source(&self) -> &HostSource {
        &self.source
    }

    /// Where this runtime's host entry came from: `hosts.toml`, or the environment for this run.
    pub fn host_origin(&self) -> Option<gitea_core::config::Origin> {
        self.hosts.get(&self.host).map(|e| e.origin)
    }

    /// The credential this runtime's client sends, described; never its value.
    pub fn credential(&self) -> &CredentialState {
        &self.credential
    }

    /// The token scopes `auth login` recorded for this runtime's login (Gitea does not report
    /// them), as `auth status` shows them; empty when none were recorded.
    pub fn recorded_scopes(&self) -> Vec<String> {
        let login = self
            .login
            .as_deref()
            .and_then(|l| self.hosts.get(&self.host)?.logins.iter().find(|saved| saved.user == l));
        login.map(|l| l.scopes.iter().map(ToString::to_string).collect()).unwrap_or_default()
    }

    /// The warnings a runtime that only looks kept instead of printing, building it and since,
    /// handed over once: call it after the requests whose warnings should be among them.
    pub fn take_warnings(&self) -> Vec<Warned> {
        self.warnings.take()
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    /// How every client of this invocation reaches the instance. A command that builds a second
    /// client — with a different credential, say — passes this to [`client_builder`].
    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn host(&self) -> &HostKey {
        &self.host
    }

    /// [`Runtime::remote_target`] of every saved host, for telling a remote on one of them from
    /// one on a host gea does not know.
    pub fn remote_targets(&self) -> Vec<RemoteTarget<'_>> {
        self.hosts.remote_targets()
    }

    /// What a remote URL must match to be on this runtime's host: its key, and its `ssh_host`
    /// when `hosts.toml` has one. A host reached only through the environment has no alias.
    pub fn remote_target(&self) -> RemoteTarget<'_> {
        self.hosts
            .remote_target(&self.host)
            .unwrap_or(RemoteTarget { key: &self.host, ssh_host: None })
    }

    pub fn term(&self) -> &Term {
        &self.term
    }

    /// Git in `dir` rather than the current directory — a fresh clone, a new worktree — under
    /// the same TLS policy and the same dry run as [`Runtime::git`]. The one place such a context
    /// is made, so a git call in a new directory can forget neither
    /// `--insecure-skip-tls-verify` nor `--dry-run`.
    ///
    /// A relative `dir` is relative to `--cwd`, where git runs, not to the shell; see
    /// [`crate::session::checkout_path`].
    pub fn git_in(&self, dir: impl AsRef<Path>) -> Box<dyn GitCtx> {
        let dir = crate::session::checkout_path(Some(dir.as_ref()));
        let cli = checkout_git(dir.as_ref()).with_trusted_roots(self.trusted.clone());
        guarded(cli, dir)
    }

    /// A git context of its own for the work directory (`--cwd`, or the current directory),
    /// under the same TLS policy and dry run as [`Runtime::git`], for something that must own one
    /// rather than borrow the runtime's. Making one runs nothing.
    pub fn git_here(&self) -> Box<dyn GitCtx> {
        let dir = crate::session::checkout_path(None);
        guarded(checkout_git(dir.as_ref()).with_trusted_roots(self.trusted.clone()), dir)
    }

    /// Learn the instance's `ROOT_URL` root from a repository the API returned, so that git
    /// reaches repositories by the address the instance names them with — another port, scheme
    /// or path prefix than the configured one — under the same TLS settings (certificate checks,
    /// CA, client certificate). A no-op when there are none. Call it with the first repository a
    /// command gets from the API, before running git.
    ///
    /// Only on the configured instance's host name: with certificate checks off, the repository
    /// came over a connection nobody verified, so a clone URL naming another host is not taken
    /// as the instance. See [`TrustedRoots`].
    ///
    /// A clone URL on another host with checks off is said at once, naming both hosts and the
    /// fix ([`elsewhere_note`]), rather than left for the git command that may fail on it.
    pub fn learn_instance_root(&self, repo: &gitea_model::Repository) {
        use gitea_core::context::git::Learned;
        if let Learned::OtherHost { clone_host, instance_host } =
            self.trusted.learn_from_clone_url(&repo.clone_url, &repo.full_name)
        {
            // Once a process: every repository on the instance has the same answer.
            static SAID: std::sync::Once = std::sync::Once::new();
            let note = elsewhere_note(&clone_host, &instance_host, self.host.as_str());
            SAID.call_once(|| support::warn(&note));
        }
    }

    pub fn git(&self) -> &dyn GitCtx {
        self.git.as_ref()
    }

    /// The resolved repository, worked out on first use.
    ///
    /// Re-attempted after a failure rather than cached as one: the cost is a handful of `git`
    /// subprocesses, and a command that fails resolution is about to exit anyway.
    pub fn repo(&self, globals: &GlobalOpts) -> Result<&RepoContext> {
        if let Some(ctx) = self.repo.get() {
            return Ok(ctx);
        }
        let ctx = resolve_repo(&resolve_options(globals), &self.hosts, self.git.as_ref(), SYS_ENV)?;
        if self.debug {
            self.trace(&format!("repo {} via {}", ctx.slug, ctx.source));
        }
        Ok(self.repo.get_or_init(|| ctx))
    }

    /// Refuses a request on this runtime's host when that host is only a guess: nothing named it
    /// (`--host`, the environment), and the checkout's remote may be on either of two saved
    /// instances ([`ErrorKind::RemoteOnSeveralHosts`]), of which this is only the active one. The
    /// commands that take a path (`api`, `raw`, `web`) ask it of every request but the few that
    /// name nobody's data (`crate::api::names_nobody`).
    pub fn refuse_a_guessed_host(&self, _globals: &GlobalOpts) -> Result<()> {
        if matches!(self.source, HostSource::Flag | HostSource::Env(_)) {
            return Ok(());
        }
        // A target on the command line naming this very host settled it for the run.
        let named = crate::session::named_hosts()
            .iter()
            .any(|h| self.host.same_host(h, gitea_core::config::HostPart::Site));
        if named {
            return Ok(());
        }
        // As choosing the host found it: no resolution again.
        self.tied.as_ref().map_or(Ok(()), |tied| Err(tied.refusal()))
    }

    /// This runtime's host, for a repository given with `named` as its host (or none): refused,
    /// for a repository named without one, where the host is only a guess
    /// ([`Runtime::refuse_a_guessed_host`]). A named host is checked against this one where
    /// the repository is completed.
    pub fn certain_host(&self, globals: &GlobalOpts, named: Option<&str>) -> Result<&HostKey> {
        if named.is_none() {
            self.refuse_a_guessed_host(globals)?;
        }
        Ok(&self.host)
    }

    /// The saved host `named` is, as `hosts.toml` has it: refused when `named` is written with
    /// `https://` and the host is saved over plain http.
    pub fn saved_host(&self, named: &str) -> Result<HostKey> {
        let key = self.hosts.lookup(named)?;
        self.hosts.over_https_only(named, &key)?;
        Ok(key)
    }

    /// Whether this runtime's host was named for the command (`--host`, the environment),
    /// rather than found.
    pub fn host_named(&self) -> bool {
        matches!(self.source, HostSource::Flag | HostSource::Env(_))
    }

    /// One `--debug` line. Deliberately never prints headers or request bodies: the
    /// `Authorization`, `Sudo`, and `X-GITEA-OTP` headers are assembled inside the client,
    /// and a trace that cannot see them cannot leak them. URLs go through
    /// [`gitea_core::http::redact::url`] so a `?token=` a user pasted into an endpoint is
    /// masked too.
    pub fn trace(&self, message: &str) {
        if self.debug {
            support::warn(&format!("debug: {message}"));
        }
    }

    pub fn is_debug(&self) -> bool {
        self.debug
    }

    /// A client for the undocumented web routes, sharing the resolved host but none of
    /// [`Client`]'s state: [`WebClient`] speaks cookies, not `Authorization`, and follows no
    /// redirects, because a redirect to `/user/login` is the signal that the session lapsed
    /// rather than something to be followed transparently.
    pub fn web_client(&self) -> Result<WebClient> {
        let entry =
            self.hosts.get(&self.host).ok_or_else(|| Error::new(ErrorKind::NoHostConfigured))?;
        web_client(&entry.url, &self.connection)
    }

    /// The login `gea web` stores and looks up its session under. Web credentials are
    /// login-scoped the same as API tokens, so a stray `$GITEA_TOKEN`-only environment (which
    /// leaves `login` unset) has nothing to key a web session on and must be told so, not guessed
    /// at.
    pub fn login(&self) -> Option<&str> {
        self.login.as_deref()
    }

    /// The stored web credential for the active host and login, if any.
    ///
    /// `Ok(None)` — as opposed to an error — covers both "never logged in with `--with-password`"
    /// and "no login resolved at all"; the caller turns that into
    /// [`ErrorKind::WebSessionMissing`], which is one place to get that message right rather than
    /// two.
    pub fn load_web_credential(&mut self) -> Result<Option<WebCredential>> {
        if let Some(cred) = &self.env_session {
            return Ok(Some(cred.clone()));
        }
        let Some(login) = self.login.clone() else {
            return Ok(None);
        };
        let mut creds = gitea_core::config::Credentials::new(SYS_ENV)
            .with_preference(self.config.credential_store(Some(self.host.as_str())))
            .record_store(crate::session::withholding_log().is_none())
            .typed_host(self.typed_host.clone());
        let token = creds.secret(&mut self.hosts, &self.host, &login, Slot::Web)?;
        for kind in creds.take_warnings() {
            exit::warn(&Error::new(kind), exit::color());
        }
        // `secret` looks but does not write; `hosts.toml` only changes here, once, regardless of
        // whether a credential was found, and never in a dry run.
        save_bookkeeping(&mut self.hosts)?;
        let Some(token) = token else { return Ok(None) };
        let cred = WebCredential::parse(token.expose());
        if matches!(token.source(), TokenSource::Env { .. }) {
            self.env_session.clone_from(&cred);
        }
        Ok(cred)
    }

    /// Persist a web credential — freshly minted or just renewed — for the active host and
    /// login.
    ///
    /// Called before the credential is used for anything, mirroring [`crate::oauth_refresh`]'s
    /// rule for the same reason: a session sent but never written down is a session a crash
    /// between the two would throw away, forcing a second `/user/login` round trip the first one
    /// already paid for.
    ///
    /// One renewed from the environment's session is kept for this command alone: it was given
    /// to this run, and the disk or keyring of the machine that ran it is not where it belongs.
    pub fn store_web_credential(&mut self, cred: &WebCredential) -> Result<()> {
        if let Some(kept) = &mut self.env_session {
            *kept = cred.clone();
            return Ok(());
        }
        let login = self.login.clone().ok_or_else(|| {
            Error::new(ErrorKind::WebSessionMissing { host: self.host.to_string() })
        })?;
        let mut creds = gitea_core::config::Credentials::new(SYS_ENV)
            .with_preference(self.config.credential_store(Some(self.host.as_str())))
            .record_store(crate::session::withholding_log().is_none());
        let doc = cred.to_json()?;
        // `store_in` persists on its own; a second `save_if_dirty` here would be a needless
        // write, not a wrong one, but the convention (see `Credentials::secret` above) is that
        // the method that changes `hosts.toml`'s bookkeeping is the one that flushes it.
        creds.store_in(
            &mut self.hosts,
            &self.host,
            &login,
            Slot::Web,
            &doc,
            Grant::default(),
            gitea_core::config::Storing::Renewal,
        )?;
        for kind in creds.take_warnings() {
            exit::warn(&Error::new(kind), exit::color());
        }
        Ok(())
    }
}

/// Whether the user typed the host on the command line: with `--host`, or in `-R
/// host/owner/name`, which selected it. Either pairs it with the user's own environment token
/// (see `EnvStore::typed_host`).
fn typed_host(globals: &GlobalOpts, source: &HostSource) -> bool {
    match source {
        HostSource::Flag => true,
        HostSource::Repo(RepoSource::Flag) => {
            globals.repo.as_ref().is_some_and(|r| r.host.is_some())
        }
        _ => globals.host.is_some(),
    }
}

/// Save what reading a credential noted in `hosts.toml` (which store answered), unless writes are
/// withheld: a dry run writes nothing to the configuration, and neither does a command that only
/// looks. A credential renewed during one (an OAuth refresh, a web session signed in again) is
/// not bookkeeping and is still stored, since the old one may already be spent.
pub fn save_bookkeeping(hosts: &mut Hosts) -> Result<()> {
    if crate::session::withholding_log().is_some() {
        return Ok(());
    }
    hosts.save_if_dirty()
}

/// What [`authenticate`] needs to know about where the credential is for.
struct AuthCtx<'a> {
    hosts: &'a mut Hosts,
    host: &'a HostKey,
    login: Option<&'a str>,
    conn: &'a Connection,
}

/// What the client sends, and what it is.
struct Authenticated {
    auth: Auth,
    credential: CredentialState,
}

/// Turn a stored credential into what the client sends.
///
/// A personal access token parses as neither document and nothing below runs but two byte
/// comparisons, on the overwhelmingly common path. An OAuth session about to lapse is renewed
/// first under [`Mode::Command`], and used as stored under [`Mode::Inspect`].
fn authenticate(
    token: Token,
    ctx: AuthCtx<'_>,
    creds: &mut gitea_core::config::Credentials<'static>,
    mode: Mode,
    env: &'static dyn Env,
    warnings: &mut Vec<Error>,
) -> Authenticated {
    let source = token.source().clone();
    if let Some(stored) = StoredOauth::parse(token.expose()) {
        let refreshable = stored.can_refresh();
        let url = ctx.hosts.get(ctx.host).map(|e| e.url.clone());
        let fresh = match (mode, ctx.login, &url) {
            // Renewing writes the new session to a store, and nothing from the environment is
            // written anywhere: an OAuth session in `GEA_TOKEN` is used as it is.
            (Mode::Command, Some(l), Some(url))
                if refreshable
                    && !matches!(source, TokenSource::Env { .. })
                    && stored.is_expiring(oauth_refresh::SKEW, jiff::Timestamp::now()) =>
            {
                match oauth_refresh::refresh_blocking(
                    &stored, ctx.hosts, ctx.host, l, creds, url, ctx.conn,
                ) {
                    Ok(fresh) => Some(fresh),
                    // Not fatal. The command proceeds with whatever life the old token has
                    // left, and if it has none the server's own 401 arrives with full request
                    // context — a better message than anything that could be produced here,
                    // where no request has been made yet. Failing outright would also break
                    // commands that need no credential at all.
                    Err(e) => {
                        warnings.push(e);
                        None
                    }
                }
            }
            _ => None,
        };
        let session = fresh.unwrap_or(stored);
        let credential =
            CredentialState::Oauth { source, expires_at: session.expires_at, refreshable };
        return Authenticated { auth: Auth::Bearer(session.access_token.clone()), credential };
    }
    match StoredSigner::parse(token.expose()) {
        // A login that signs its requests: build the signer now, so a missing agent or an
        // unreadable key is reported before any request. Not fatal, like a failed refresh above:
        // a command that needs no credential (an anonymous read, `nodeinfo`) still runs, and one
        // that does gets the server's 401 after the warning that says why nothing was signed.
        // An encrypted key asks for its passphrase only where a prompt is allowed, which a
        // runtime that only looks never is.
        Some(stored) => {
            let key = format!("{} ({})", stored.key_id, stored.describe());
            match stored.signer(ctx.host.as_str(), env, || {
                crate::cmd::auth::common::key_passphrase(support::may_prompt())
            }) {
                Ok(signer) => Authenticated {
                    auth: Auth::Signed(signer),
                    credential: CredentialState::Signed { source, key },
                },
                Err(e) => {
                    let credential = CredentialState::Unusable {
                        source,
                        reason: render::error_headline(&e),
                        fix: render::first_remedy(&e),
                    };
                    warnings.push(e);
                    Authenticated { auth: Auth::None, credential }
                }
            }
        }
        None => Authenticated {
            auth: Auth::token(token.expose()),
            credential: CredentialState::Token { source },
        },
    }
}

/// Where a command would go, worked out without a credential: the instance's API base and the
/// repository, from `config.toml`, `hosts.toml` and the checkout.
///
/// Reads only — no keyring, no token refresh, nothing written — which is what `gea raw
/// --dry-run` promises. Each half is `None` when it cannot be worked out; a dry run then shows a
/// relative path, or `bind` names the missing parameter.
#[derive(Debug, Default)]
pub struct Located {
    pub api_base: Option<String>,
    pub repo: Option<gitea_core::types::RepoSlug>,
}

impl Located {
    /// `want_repo` is whether the repository is worth resolving (it costs `git` subprocesses).
    pub fn find(globals: &GlobalOpts, want_repo: bool) -> Self {
        let env: &dyn Env = SYS_ENV;
        let flagged = globals.repo.as_ref().map(|r| r.slug.clone());
        let hosts = Config::load(env).ok().and_then(|c| Hosts::load_at(&c.hosts_path()).ok());
        let Some(mut hosts) = hosts else { return Self { api_base: None, repo: flagged } };
        let git = plain(checkout_git(crate::session::checkout_path(None).as_ref()));
        // The same resolution `Runtime::new` runs, so this names the instance the real command
        // would contact.
        let Ok(Selection { host, repo: resolved, .. }) = locate(globals, &mut hosts, &git, env)
        else {
            return Self { api_base: None, repo: flagged };
        };
        let resolved = match resolved {
            Some(ctx) => Some(ctx),
            None if want_repo && flagged.is_none() => {
                resolve_repo(&resolve_options(globals), &hosts, &git, env).ok()
            }
            None => None,
        };
        Self {
            api_base: hosts.get(&host).map(HostEntry::api_base),
            repo: flagged.or(resolved.map(|c| c.slug)),
        }
    }
}

/// A client for the host a command here would use that sends no credential, one attempt per
/// request with a stall timeout of at most `timeout`, withholding writes as every client does
/// while only looking: for `gea doctor` to ask the instance who it is when no credential could be
/// read. Returns the host's name with it.
pub fn anonymous_client(globals: &GlobalOpts, timeout: Duration) -> Result<(String, Client)> {
    #[cfg(test)]
    if let Some(seam) = testing::installed() {
        let client =
            client_builder(testing::BASE, HttpCredentials::new(Auth::None), &Connection::default())
                .transport(seam.transport)
                .retry(RetryPolicy::none())
                .probe_404(false)
                .build()?;
        return Ok(("forge.test".to_owned(), client));
    }
    let staged = Runtime::stage(globals)?;
    let entry = staged
        .hosts
        .get(&staged.selection.host)
        .ok_or_else(|| Error::new(ErrorKind::NoHostConfigured))?;
    let (conn, _) =
        resolve_connection(globals, &staged.config, Some(entry), Some(timeout), SYS_ENV)?;
    let client = client_builder(&entry.url, HttpCredentials::new(Auth::None), &conn)
        .retry(RetryPolicy::none())
        .build()?;
    Ok((entry.name.to_string(), client))
}

/// Git in `--cwd` or the current directory, for a command that runs without a [`Runtime`] (`auth
/// setup-git --local`, `gea doctor`): for reading, and behind [`DryRunGit`] like every other
/// context while writes are withheld. Under a test seam, the seam's fake.
pub fn work_dir_git() -> Box<dyn GitCtx> {
    let dir = crate::session::checkout_path(None);
    guarded(checkout_git(dir.as_ref()), dir)
}

/// How long one git process may run while completing, before completion goes on without it.
pub const COMPLETION_GIT_LIMIT: std::time::Duration = std::time::Duration::from_millis(500);

/// [`work_dir_git`] for completion, on every TAB: each git process is stopped after
/// [`COMPLETION_GIT_LIMIT`] (a checkout on a stalled network mount, a slow hook), so a
/// completion never waits on git longer than that per call.
pub fn completion_git() -> Box<dyn GitCtx> {
    let dir = crate::session::checkout_path(None);
    guarded(checkout_git(dir.as_ref()).with_time_limit(COMPLETION_GIT_LIMIT), dir)
}

/// The terminal a command without a [`Runtime`] draws for: detected, then `--color` or the stored
/// preference for `host` on top, as a runtime's.
pub fn term_without_runtime(
    globals: &GlobalOpts,
    config: Option<&Config>,
    host: Option<&HostKey>,
) -> Term {
    #[cfg(test)]
    if let Some(term) = testing::drawn_for() {
        return term;
    }
    match (config, host) {
        (Some(c), Some(h)) => term_for(globals, c, h),
        (Some(c), None) => {
            apply_color(Term::detect(), globals.color.unwrap_or_else(|| c.color(None)))
        }
        (None, _) => apply_color(Term::detect(), globals.color.unwrap_or(ColorPref::Auto)),
    }
}

/// `git` in `dir` — or in `--cwd`, or the current directory, when `dir` is `None`. Plain, for
/// reading: [`guarded`] is what makes one fit to hand to a command.
///
/// Every git gea runs is made here, so every one asks gea's own gate before it may prompt: when
/// prompting is refused outright (`--no-input`, `GEA_PROMPT_DISABLED`, a dry run,
/// `prompt = "disabled"`, a command that only looks), git cannot prompt either. gea's own streams
/// not being a terminal is no refusal for git, which asks on `/dev/tty` or through an askpass
/// program. See [`GitCli::prompting_when`].
fn checkout_git(dir: Option<&crate::session::ResolvedPath>) -> GitCli {
    let cli = match dir {
        Some(dir) => GitCli::in_dir(dir.as_path()),
        None => GitCli::default(),
    };
    let cli = cli.prompting_when(git_may_prompt);
    // Answering a TAB, no git may hold the prompt up: see `session::begin_completion`.
    if crate::session::completing() { cli.with_time_limit(COMPLETION_GIT_LIMIT) } else { cli }
}

/// Whether a git process may ask the person at the keyboard: unless prompting is refused outright
/// ([`Asking::Git`](crate::cmd::support::interact::Asking::Git)).
fn git_may_prompt() -> bool {
    crate::cmd::support::interact::refusal(crate::cmd::support::interact::Asking::Git, false)
        .is_none()
}

/// A git context as commands get it: behind [`DryRunGit`] during a dry run (or in a runtime that
/// only looks), so every write it would make is withheld — `repo clone` would otherwise clone, and `pr checkout` would check
/// out, with `--dry-run` on the line. `shown_dir` is what the report names as `git -C`.
fn guarded(cli: GitCli, shown_dir: Option<crate::session::ResolvedPath>) -> Box<dyn GitCtx> {
    match crate::session::withholding_log() {
        Some(log) => {
            let shown = shown_dir.or_else(|| crate::session::checkout_path(None));
            let shown = shown.map(crate::session::ResolvedPath::into_path_buf);
            Box::new(DryRunGit::new(plain(cli), log, shown))
        }
        None => Box::new(plain(cli)),
    }
}

/// `cli`, to run: every git gea runs for a command comes through here. In this crate's unit
/// tests it is the installed seam's fake whatever `cli` is, and one that fails the test where
/// none is installed, since the real git would act on the checkout the tests are run from (and
/// could push it).
#[cfg(not(test))]
fn plain(cli: GitCli) -> GitCli {
    cli
}

#[cfg(test)]
fn plain(_: GitCli) -> testing::TestGit {
    testing::TestGit::new()
}

/// `gea/0.1.0 (gitea-api 1.27.3)`, so an instance's logs can attribute the traffic.
pub fn user_agent() -> String {
    format!("gea/{} (gitea-api {})", env!("CARGO_PKG_VERSION"), crate::spec_version())
}

/// `--no-retry` and `--max-retries` on top of the runtime's defaults.
///
/// `RetryPolicy::max` counts total *attempts*, while `--max-retries` counts the extra ones —
/// the classic off-by-one — so the conversion is explicit here rather than at the flag.
fn retry_policy(globals: &GlobalOpts) -> RetryPolicy {
    if globals.no_retry {
        return RetryPolicy::none();
    }
    match globals.max_retries {
        Some(n) => RetryPolicy { max: n.saturating_add(1), ..RetryPolicy::default() },
        None => RetryPolicy::default(),
    }
}

/// `note`, the environment user's being no login on the host: said by a command, and kept, as
/// its other warnings are, by a runtime that only looks (doctor, a TAB), which prints nothing.
fn say_the_login_note(note: &str, mode: &Mode, env: &dyn Env, warnings: &mut Vec<Error>) {
    match mode {
        Mode::Command => support::warn(note),
        Mode::Inspect(_) => {
            let var = gitea_core::config::env_user(env).map(|v| v.name);
            warnings.push(Error::new(ErrorKind::Warning {
                problem: note.trim_start_matches("note: ").to_owned(),
                fix: gitea_core::error::WarningFix::Unset(var.into_iter().collect()),
            }));
        }
    }
}

/// Refuses a host only guessed ([`Runtime::new`]): `tied`, the checkout's remote on several saved
/// instances, with nothing naming one, `--host` or the environment (`source`), or a target on
/// the command line ([`crate::session::named_hosts`]). A target naming one of them settles the
/// guess: the command itself then checks the host it names against the one in use.
fn refuse_a_tie(tied: Option<&Tied>, source: &HostSource) -> Result<()> {
    let Some(tied) = tied else { return Ok(()) };
    if matches!(source, HostSource::Flag | HostSource::Env(_)) {
        return Ok(());
    }
    let named = crate::session::named_hosts()
        .iter()
        .any(|h| tied.keys.iter().any(|k| k.same_host(h, gitea_core::config::HostPart::Site)));
    if named { Ok(()) } else { Err(tied.refusal()) }
}

/// The host a command talks to, and the repository resolution that chose it — worked out
/// from the flags, the environment, the checkout and `hosts.toml`, **without touching a
/// credential**.
///
/// The one implementation of host resolution. [`Runtime::new`] calls it before reading a token,
/// and [`Located::find`] calls it for a `gea raw --dry-run` that must read nothing more, so the
/// preview names exactly the instance the real run would contact. The order:
///
/// 1. `--host`, `$GEA_HOST`, `$GITEA_HOST` (adopted from the environment when `hosts.toml` does
///    not know it but a token is set — the CI pattern; never persisted);
/// 2. the repository: the host in `-R host/owner/name`, else the checkout's remote;
/// 3. `hosts.toml`: `active`, or the only host;
/// 4. a last resort, [`resolve_host`]'s environment fallback.
///
/// Returned as one [`Selection`] deliberately. They are one decision, and handing a caller the
/// host without the context it came from is exactly how the two drifted apart: the client ended
/// up on `hosts.toml`'s `active` while the repository came from the checkout's remote.
pub fn locate(
    globals: &GlobalOpts,
    hosts: &mut Hosts,
    git: &dyn GitCtx,
    env: &dyn Env,
) -> Result<Selection> {
    // An explicit `--host`/`$GEA_HOST`/`$GITEA_HOST` outranks anything resolution could find,
    // so there is nothing to learn from `git` — and no reason to spend three subprocesses on a
    // CI invocation that already named its host. [`resolve_host`] adopts it, once, when the
    // environment's token is for it; nothing else here names a host to adopt.
    if let Some(source) = named_explicitly(globals, env) {
        let host = resolve_host(globals.host.as_deref(), hosts, env)?;
        return Ok(Selection { host, source, repo: None, tied: None });
    }
    match resolve_repo(&resolve_options(globals), hosts, git, env) {
        Ok(ctx) => Ok(Selection {
            host: ctx.host.clone(),
            source: HostSource::Repo(ctx.source.clone()),
            repo: Some(ctx),
            tied: None,
        }),
        // No repository here: not a work tree, a remote on a host `hosts.toml` does not know, or
        // two equally plausible remotes. None of those is fatal — `gea api user` and `gea repo
        // list` need no repository at all — so `hosts.toml` still answers the host question.
        //
        // The error is dropped rather than reported because a command that *does* need the
        // repository asks [`Runtime::repo`], which re-runs resolution and renders the full
        // "here is what I tried" list. Raising it here would replace that report with a
        // host complaint on commands that never asked.
        //
        // A checkout that names its instance over https while `hosts.toml` saves it over plain
        // http is the exception: falling back to the saved host would reach that very instance
        // in the clear, so the refusal stands.
        Err(e) if Hosts::is_plain_http_refusal(&e) => Err(e),
        Err(e) => {
            let tied = Tied::of(&e, hosts, git);
            let (host, source) = saved_host(hosts, env)?;
            Ok(Selection { host, source, repo: None, tied })
        }
    }
}

/// The host without a checkout: `flag`, `$GEA_HOST`/`$GITEA_HOST`, then `hosts.toml`, then the
/// environment's last resort — `$GITEA_INSTANCE_URL`, or inside Gitea Actions
/// `$GITEA_SERVER_URL` (see [`crate::env::fallback_host`]).
///
/// The fallback is taken only when it is usable: a host `hosts.toml` already knows, or one that
/// can be adopted because a token is in the environment. Otherwise the answer stays "no host is
/// set up", which says what to do, rather than a host nothing can authenticate to. Commands that
/// read no checkout (`auth token`, `auth setup-git`, …) call this directly.
pub fn resolve_host(flag: Option<&str>, hosts: &mut Hosts, env: &dyn Env) -> Result<HostKey> {
    // As [`locate`] does first: a host named but not saved is adopted when the environment's
    // token is for it, and otherwise is "not configured", with the reason left as a warning.
    hosts.adopt_env_host(flag, env)?;
    match hosts.resolve_host(flag, env) {
        Err(e) if matches!(e.kind(), ErrorKind::NoHostConfigured) => {
            fallback_host(hosts, env)?.map(|(host, _)| host).ok_or(e)
        }
        other => other,
    }
}

/// The host when nothing named one: `hosts.toml`'s `active`, its only host, or the environment's
/// last resort — [`resolve_host`] with no flag, saying which of the three answered.
fn saved_host(hosts: &mut Hosts, env: &dyn Env) -> Result<(HostKey, HostSource)> {
    match hosts.resolve_host(None, env) {
        Ok(host) => {
            let source = match hosts.active() {
                Ok(Some(active)) if *active == host => HostSource::Active,
                _ => HostSource::OnlyHost,
            };
            Ok((host, source))
        }
        Err(e) if matches!(e.kind(), ErrorKind::NoHostConfigured) => {
            match fallback_host(hosts, env)? {
                Some((host, var)) => Ok((host, HostSource::Fallback(var))),
                None => Err(e),
            }
        }
        Err(e) => Err(e),
    }
}

/// The environment's last-resort instance, when it is usable: saved, or adoptable, with the
/// variable that named it. A refusal (an instance saved twice, a URL that is not a host) is
/// passed on, not taken for "no host".
fn fallback_host(hosts: &mut Hosts, env: &dyn Env) -> Result<Option<(HostKey, &'static str)>> {
    let Some((var, url)) = crate::env::fallback_host_from(env) else { return Ok(None) };
    if let Some(saved) = hosts.find_url(&url)? {
        return Ok(Some((saved.name.clone(), var)));
    }
    Ok(hosts.adopt_env_host(Some(&url), env)?.map(|host| (host, var)))
}

/// Where the user named a host outright, if they did, in either of the three places that count.
fn named_explicitly(globals: &GlobalOpts, env: &dyn Env) -> Option<HostSource> {
    if globals.host.is_some() {
        return Some(HostSource::Flag);
    }
    ["GEA_HOST", "GITEA_HOST"]
        .iter()
        .find_map(|key| env.lookup(key))
        .map(|found| HostSource::Env(found.name))
}

/// The resolution inputs, in one place, so the host the client talks to and [`Runtime::repo`] cannot ask
/// subtly different questions and get different answers.
pub fn resolve_options(globals: &GlobalOpts) -> ResolveOptions<'_> {
    ResolveOptions {
        repo: globals.repo.as_ref(),
        host: globals.host.as_deref(),
        login: globals.login.as_deref(),
    }
}

/// A cell already holding `ctx`, so the `git` subprocesses resolution just spent are not spent
/// again by the first command that asks for the repository.
fn seeded(ctx: Option<RepoContext>) -> OnceCell<RepoContext> {
    let cell = OnceCell::new();
    if let Some(ctx) = ctx {
        // Cannot fail on a cell created one line ago. The result is dropped rather than
        // unwrapped because the panic ratchet counts `expect` in shipping code, and rightly.
        let _ = cell.set(ctx);
    }
    cell
}

fn wait_line(n: &WaitNotice) -> String {
    let why = match n.reason {
        gitea_core::http::retry::RetryReason::RateLimited => "rate limited".to_owned(),
        gitea_core::http::retry::RetryReason::ServerError(s) => format!("HTTP {s}"),
        gitea_core::http::retry::RetryReason::Transport => "connection failed".to_owned(),
    };
    format!(
        "{} is {why}; waiting {:.1}s before attempt {} of {}",
        n.host,
        n.after.as_secs_f64(),
        n.attempt + 1,
        n.of
    )
}

fn describe_source(source: Option<&TokenSource>) -> String {
    match source {
        None => "none".to_owned(),
        Some(TokenSource::Keyring { entry }) => format!("keyring entry {entry}"),
        Some(TokenSource::File { path }) => format!("{}", path.display()),
        Some(TokenSource::Env { var }) => format!("${var}"),
        Some(TokenSource::Flag) => "--token".to_owned(),
    }
}

/// Have every hint this run prints name a host whose saved name would read back with another
/// scheme (a plain-http instance from `GEA_HOST`, or saved as `http://`) by its address, so a
/// pasted `--host` reconnects as this run did. See
/// [`render::spell_host_as`](gitea_core::error::render::spell_host_as).
fn spell_hosts(hosts: &Hosts) {
    for entry in hosts.hosts() {
        if let Some(address) = entry.host_flag() {
            gitea_core::error::render::spell_host_as(entry.name.as_str(), &address);
        }
    }
}

/// Terminal detection, then the `--color` flag or the stored preference on top.
fn term_for(globals: &GlobalOpts, config: &Config, host: &HostKey) -> Term {
    let pref = globals.color.unwrap_or_else(|| config.color(Some(host.as_str())));
    apply_color(Term::detect(), pref)
}

/// `pref` on top of a detected terminal.
fn apply_color(mut term: Term, pref: ColorPref) -> Term {
    match pref {
        ColorPref::Always => term.color = true,
        ColorPref::Never => term.color = false,
        // `Term::detect` already applied `NO_COLOR`, `CLICOLOR_FORCE`, and TTY-ness.
        ColorPref::Auto => {}
    }
    term
}

/// Run one async command body.
///
/// A **current-thread** runtime, deliberately: a CLI issues a handful of requests and never
/// needs work-stealing, and the multi-thread flavour spends milliseconds spawning worker
/// threads that then sit idle — measurable against a 25 ms startup budget.
pub fn block_on<F: std::future::Future<Output = Result<()>>>(f: F) -> Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| gitea_core::error::local_failure("could not start the async runtime", e))?;
    let out = rt.block_on(f);
    // Do not let a lingering connection pool keep the process alive after the command is done.
    rt.shutdown_timeout(Duration::from_millis(50));
    out
}

/// Run one async body that yields a value rather than a `Result<()>`.
///
/// For a step that is part of a longer, mostly synchronous command — `auth login --web` has to
/// find the OAuth endpoints before it can build a URL, then block on a socket, then talk to the
/// server again. Splitting those into separate runtimes is correct and cheap: they run in
/// sequence, never nested, and a current-thread runtime costs microseconds to build.
pub fn block_on_value<T, F: std::future::Future<Output = T>>(f: F) -> T {
    match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => {
            let out = rt.block_on(f);
            rt.shutdown_timeout(Duration::from_millis(50));
            out
        }
        // Only reachable if the OS refuses a thread or an epoll fd, at which point nothing else
        // in this process is going to work either. The caller gets the future's fallback rather
        // than a panic, because the panic budget is a budget.
        Err(_) => futures::executor::block_on(f),
    }
}

/// Colour policy for diagnostics, re-exported so command modules do not each reach for it.
pub fn diagnostic_color() -> render::Color {
    exit::color()
}

/// How to reach `entry`'s instance: its settings in `hosts.toml` (`ca_file`, `client_cert`,
/// `client_key`, `headers`, `insecure`), `http_timeout` from `config.toml`, and
/// `--insecure-skip-tls-verify`, which outranks `insecure`. `None` is a host with no entry
/// (`nodeinfo` against an unconfigured URL), which gets only the flag.
///
/// The one constructor. Every client gea builds for a Gitea instance takes its connection from
/// here — the API and web clients and the git subprocesses, through [`Runtime::new`] and
/// [`Runtime::git_in`], or directly for the commands that run before a runtime can exist (`auth
/// login`, `auth status`, `nodeinfo` against an unconfigured host) — so a setting is never
/// accepted and then silently ignored by one of them. Built per host: `auth status` checks every
/// configured host in one process, and one host's certificate and headers must not reach another.
///
/// Turning certificate checks off warns on stderr, once per process for each place that did it
/// (the flag, or a host's setting), however many clients ask. A header whose `$NAME` is unset is
/// dropped with a warning.
///
/// The one exception is `gea upgrade`, which talks to GitHub rather than to an instance and
/// always verifies; it says so when given the flag.
pub fn connection(
    globals: &GlobalOpts,
    config: &Config,
    entry: Option<&HostEntry>,
) -> Result<Connection> {
    let (conn, warnings) = connection_unsaid(globals, config, entry)?;
    for w in warnings {
        exit::warn(&Error::new(ErrorKind::from(w)), exit::color());
    }
    if let TlsPolicy::AcceptInvalidCerts(source) = conn.tls() {
        warn_insecure_once(source);
    }
    Ok(conn)
}

/// [`connection`], handing back what it would warn about instead of saying it: for the git
/// credential helper, whose stderr lands in the middle of git's output and so says each thing on
/// one line. Certificate checks being off is not among the warnings: [`Connection::tls`] says so.
pub fn connection_unsaid(
    globals: &GlobalOpts,
    config: &Config,
    entry: Option<&HostEntry>,
) -> Result<(Connection, Vec<ConnectionWarning>)> {
    resolve_connection(globals, config, entry, None, SYS_ENV)
}

/// [`connection_unsaid`] with header variables read from `env`: for `gea doctor`, which reads the
/// environment it is handed so a test can hand it one.
pub fn connection_for(
    globals: &GlobalOpts,
    config: &Config,
    entry: Option<&HostEntry>,
    env: &dyn Env,
) -> Result<(Connection, Vec<ConnectionWarning>)> {
    resolve_connection(globals, config, entry, None, env)
}

/// [`connection_unsaid`], its stall timeout no longer than `cap` when one is given: what a
/// runtime that only looks may wait, whatever `http_timeout` allows.
fn resolve_connection(
    globals: &GlobalOpts,
    config: &Config,
    entry: Option<&HostEntry>,
    cap: Option<Duration>,
    env: &dyn Env,
) -> Result<(Connection, Vec<ConnectionWarning>)> {
    let host = entry.map(|e| &e.name);
    let configured = config.http_timeout(host.map(HostKey::as_str));
    let timeout = match (configured.get(), cap) {
        (Some(set), Some(cap)) => HttpTimeout::after(set.min(cap)),
        (None, Some(cap)) => HttpTimeout::after(cap),
        (_, None) => configured,
    };
    let spec = ConnectionSpec {
        host,
        flag_insecure: globals.insecure_skip_tls_verify,
        settings: entry.map(|e| &e.settings),
        timeout,
    };
    Connection::resolve(spec, env)
}

/// The certificate-checks-off warning, once per process per [`InsecureSource`].
fn warn_insecure_once(source: &InsecureSource) {
    if first_sight(source) {
        let kind = ErrorKind::TlsVerificationDisabled { source: source.clone() };
        exit::warn(&Error::new(kind), exit::color());
    }
}

/// Whether this process has not yet warned about `source`, recording that it now has.
fn first_sight(source: &InsecureSource) -> bool {
    static WARNED: std::sync::Mutex<std::collections::BTreeSet<InsecureSource>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    WARNED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(source.clone())
}

/// An API client builder with gea's user agent and `conn`, and during a dry run (or in a runtime
/// that only looks) the session's log, so that no client a command makes can send a write under
/// `--dry-run`. The one place a
/// [`Client`] for a command starts.
pub fn client_builder(
    url: &str,
    creds: impl Into<HttpCredentials>,
    conn: &Connection,
) -> ClientBuilder {
    let builder = upkeep_client_builder(url, creds, conn);
    match crate::session::withholding_log() {
        Some(log) => builder.dry_run(log),
        None => builder,
    }
}

/// [`client_builder`] without the dry run, for credential upkeep only: renewing an expiring
/// OAuth token (`crate::oauth_refresh`) is something any read-only command does, and a dry run's
/// own reads need the token it renews. Nothing that changes what a command acts on may use it.
pub fn upkeep_client_builder(
    url: &str,
    creds: impl Into<HttpCredentials>,
    conn: &Connection,
) -> ClientBuilder {
    // Every client of gea's starts here, so its 404s are named by the specification's routes.
    gitea_client::register_routes();
    let roots = known_roots();
    Client::builder(url, creds)
        .user_agent(user_agent())
        .connection(conn.clone())
        .below(roots.iter().map(String::as_str))
}

/// The web roots of every instance saved in `hosts.toml`: those on a client's address below its
/// root are not its own, and its credentials never reach them
/// ([`Instance`](gitea_core::http::Instance)). Read here, where every client starts, so no
/// client can be built without them; one that does not load (said wherever it is loaded for its
/// hosts) leaves none.
///
/// A unit test reads none: the `hosts.toml` there is the configuration of whoever runs the
/// tests, seam or no seam.
fn known_roots() -> Vec<String> {
    if cfg!(test) {
        return Vec::new();
    }
    Hosts::load(SYS_ENV)
        .map(|hosts| hosts.hosts().iter().map(|h| h.url.clone()).collect())
        .unwrap_or_default()
}

/// A web-route client with gea's user agent and `conn`. The one place a [`WebClient`] starts.
pub fn web_client(url: &str, conn: &Connection) -> Result<WebClient> {
    let roots = known_roots();
    Ok(WebClient::with_connection(url, &user_agent(), conn)?
        .with_below(roots.iter().map(String::as_str)))
}

/// A test seam: whole porcelain commands, run in-process against a fake transport.
///
/// Every command builds its own [`Runtime`] from [`GlobalOpts`], so a test cannot hand it one.
/// Instead the test installs a seam on its own thread and [`Runtime::new`] builds from that: an
/// in-memory `https://forge.test` with a token, a [`FakeTransport`](gitea_core::http::FakeTransport)
/// underneath the session's dry run, and a fake `git`. Compiled only into tests, so the shipping
/// binary has no way to be pointed anywhere else.
#[cfg(test)]
pub mod testing {
    use std::cell::RefCell;
    use std::path::Path;
    use std::sync::Arc;

    use gitea_core::config::{Config, Hosts};
    use gitea_core::context::git::FakeGit;
    use gitea_core::http::{Auth, Credentials, RetryPolicy, Transport};

    use super::*;

    /// The host a seam's runtime speaks to.
    pub const BASE: &str = "https://forge.test";

    #[derive(Clone)]
    pub struct Seam {
        pub transport: Arc<dyn Transport>,
        /// Called for each runtime, because a command may build more than one.
        pub git: fn() -> FakeGit,
    }

    thread_local! {
        static SEAM: RefCell<Option<Seam>> = const { RefCell::new(None) };
        static TERM: RefCell<Option<Term>> = const { RefCell::new(None) };
        static SETTINGS: RefCell<Vec<(&'static str, String)>> = const { RefCell::new(Vec::new()) };
        static CREDENTIAL: RefCell<Option<CredentialState>> = const { RefCell::new(None) };
        static WARNINGS: RefCell<Vec<Error>> = const { RefCell::new(Vec::new()) };
        static RETRY: RefCell<Option<RetryPolicy>> = const { RefCell::new(None) };
        static TIED: RefCell<bool> = const { RefCell::new(false) };
    }

    /// The second instance [`tie`] saves on [`BASE`]'s hostname.
    pub const TIED_TO: &str = "https://forge.test:8443";

    /// Have every runtime on this thread, until [`clear`], save a second instance on
    /// [`BASE`]'s hostname ([`TIED_TO`]): a checkout whose SSH remote is `git@forge.test:…` is
    /// then on either.
    pub fn tie() {
        TIED.with(|t| *t.borrow_mut() = true);
    }

    /// How many seam runtimes have been built with `transport`, on any thread: for a test that a
    /// code path built none. Keyed by the test's own transport, so it is the test's count under
    /// `cargo test`, where every test shares one process and builds runtimes at the same time,
    /// whichever thread built one and however it came by the seam.
    pub fn runtimes_built_on<T: ?Sized>(transport: &Arc<T>) -> usize {
        let key = Arc::as_ptr(transport).cast::<()>() as usize;
        let built = BUILT.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        built.iter().find(|(k, _)| *k == key).map_or(0, |(_, n)| *n)
    }

    /// Runtimes built, by the address of the transport they were built with.
    static BUILT: std::sync::Mutex<Vec<(usize, usize)>> = std::sync::Mutex::new(Vec::new());

    /// Count a runtime built with `transport`.
    fn count_built(transport: &Arc<dyn Transport>) {
        let key = Arc::as_ptr(transport).cast::<()>() as usize;
        let mut built = BUILT.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        match built.iter_mut().find(|(k, _)| *k == key) {
            Some((_, n)) => *n += 1,
            None => built.push((key, 1)),
        }
    }

    /// Have the next runtime this thread builds keep `warning`, as a runtime that only looks
    /// keeps what it would have printed.
    pub fn warn(warning: Error) {
        WARNINGS.with(|w| w.borrow_mut().push(warning));
    }

    /// Have the next runtime this thread builds describe its credential as `state` (a seam's
    /// client sends a fixed token whatever it says): for a test of what a command makes of an
    /// OAuth session or a missing credential.
    pub fn credential(state: CredentialState) {
        CREDENTIAL.with(|c| *c.borrow_mut() = Some(state));
    }

    /// Have the next runtime this thread builds retry by `policy` (a seam's client retries
    /// nothing otherwise): for a test of what a command sends again.
    pub fn retry(policy: RetryPolicy) {
        RETRY.with(|r| *r.borrow_mut() = Some(policy));
    }

    /// Make every [`Runtime::new`] on this thread use `seam` until [`clear`].
    pub fn install(seam: Seam) {
        SEAM.with(|s| *s.borrow_mut() = Some(seam));
    }

    pub fn clear() {
        SEAM.with(|s| *s.borrow_mut() = None);
        TERM.with(|t| *t.borrow_mut() = None);
        SETTINGS.with(|c| c.borrow_mut().clear());
        CREDENTIAL.with(|c| *c.borrow_mut() = None);
        WARNINGS.with(|w| w.borrow_mut().clear());
        RETRY.with(|r| *r.borrow_mut() = None);
        TIED.with(|t| *t.borrow_mut() = false);
    }

    /// Draw for `term` rather than a pipe in every runtime this thread builds, until [`clear`]:
    /// for a test of what a command does on a terminal.
    pub fn draw_for(term: Term) {
        TERM.with(|t| *t.borrow_mut() = Some(term));
    }

    /// Set `key` to `value` in the configuration every runtime on this thread reads, until
    /// [`clear`]: an `editor`, a `prompt = "disabled"`.
    pub fn configure(key: &'static str, value: &str) {
        SETTINGS.with(|c| c.borrow_mut().push((key, value.to_owned())));
    }

    /// This thread's seam and its pending settings, to carry to a worker thread that builds a
    /// runtime of its own (completion's instance lookups): the seam is per thread.
    pub fn snapshot() -> Snapshot {
        Snapshot {
            seam: installed(),
            settings: SETTINGS.with(|c| c.borrow().clone()),
            credential: CREDENTIAL.with(|c| c.borrow().as_ref().map(copy_credential)),
        }
    }

    /// What [`snapshot`] took.
    pub struct Snapshot {
        seam: Option<Seam>,
        settings: Vec<(&'static str, String)>,
        credential: Option<CredentialState>,
    }

    impl Snapshot {
        /// Install on this thread what the snapshot's thread had.
        pub fn restore(self) {
            if let Some(seam) = self.seam {
                install(seam);
            }
            SETTINGS.with(|c| *c.borrow_mut() = self.settings);
            CREDENTIAL.with(|c| *c.borrow_mut() = self.credential);
        }
    }

    /// A copy of a test's credential description; an unusable one keeps its words.
    fn copy_credential(state: &CredentialState) -> CredentialState {
        match state {
            CredentialState::None => CredentialState::None,
            CredentialState::Token { source } => CredentialState::Token { source: source.clone() },
            CredentialState::Oauth { source, expires_at, refreshable } => CredentialState::Oauth {
                source: source.clone(),
                expires_at: *expires_at,
                refreshable: *refreshable,
            },
            CredentialState::Signed { source, key } => {
                CredentialState::Signed { source: source.clone(), key: key.clone() }
            }
            CredentialState::Unusable { source, reason, fix } => CredentialState::Unusable {
                source: source.clone(),
                reason: reason.clone(),
                fix: fix.clone(),
            },
        }
    }

    /// The terminal [`draw_for`] set, if any.
    pub(super) fn drawn_for() -> Option<Term> {
        TERM.with(|t| *t.borrow())
    }

    pub(super) fn installed() -> Option<Seam> {
        SEAM.with(|s| s.borrow().clone())
    }

    /// The configuration a seam stands for: the settings [`configure`] set in `config.toml`, and
    /// `hosts.toml` holding [`BASE`] as the active host, with the login `tester`. For the commands
    /// that read configuration without a [`Runtime`] (`auth`'s), so they too run hermetically under a seam.
    pub fn config() -> Result<(Config, Hosts)> {
        // Paths that are never written: nothing saves, and a test that tried would fail loudly
        // on a directory that does not exist rather than litter the real one.
        let nowhere = Path::new("/nonexistent/gea-test");
        let mut hosts = Hosts::empty_at(&nowhere.join("hosts.toml"));
        let host = hosts.add_host(BASE)?.name.clone();
        hosts.set_active(&host)?;
        // The login a seam runtime acts as, with no token on file: nothing here reads one.
        hosts.add_login(&host, "tester", None, Vec::new(), None)?;
        if TIED.with(|t| *t.borrow()) {
            let other = hosts.add_host(TIED_TO)?.name.clone();
            hosts.add_login(&other, "tester", None, Vec::new(), None)?;
        }
        let mut config = Config::empty_at(nowhere);
        for (key, value) in SETTINGS.with(|c| c.borrow().clone()) {
            config.set(None, key, &value)?;
        }
        Ok((config, hosts))
    }

    /// Whether a seam is installed on this thread.
    pub fn active() -> bool {
        installed().is_some()
    }

    /// The only git a unit test can run: the installed seam's fake, or none, when any use of it
    /// fails the test. See [`plain`](super::plain).
    pub struct TestGit(Option<FakeGit>);

    impl TestGit {
        pub(crate) fn new() -> Self {
            Self(installed().map(|seam| (seam.git)()))
        }

        #[track_caller]
        fn fake(&self) -> &FakeGit {
            self.0.as_ref().expect("a unit test ran git with no fake installed")
        }
    }

    impl GitCtx for TestGit {
        fn exec(
            &self,
            argv: &[std::ffi::OsString],
            io: gitea_core::context::git::GitIo,
        ) -> Result<gitea_core::context::git::GitOutput> {
            self.fake().exec(argv, io)
        }
        fn git_dir(&self) -> Result<Option<std::path::PathBuf>> {
            self.fake().git_dir()
        }
        fn remotes(&self) -> Result<Vec<gitea_core::context::git::Remote>> {
            self.fake().remotes()
        }
        fn config_get(&self, key: &str) -> Result<Option<String>> {
            self.fake().config_get(key)
        }
        fn config_get_regexp(&self, pattern: &str) -> Result<Vec<(String, String)>> {
            self.fake().config_get_regexp(pattern)
        }
        fn config_set_local(&self, key: &str, value: &str) -> Result<()> {
            self.fake().config_set_local(key, value)
        }
        fn config_unset_local(&self, key: &str) -> Result<()> {
            self.fake().config_unset_local(key)
        }
        fn current_branch(&self) -> Result<Option<String>> {
            self.fake().current_branch()
        }
        fn remote_head(&self, remote: &str) -> Result<Option<String>> {
            self.fake().remote_head(remote)
        }
    }

    /// What a seam runtime is built from, for a [`Runtime::inspect_if`] gate: [`config`], and
    /// the active host selected without a repository.
    pub(super) fn staged() -> Result<Staged> {
        let (config, hosts) = config()?;
        let host =
            hosts.active()?.cloned().ok_or_else(|| Error::new(ErrorKind::NoHostConfigured))?;
        let selection = Selection { host, source: HostSource::Active, repo: None, tied: None };
        Ok(Staged { config, hosts, selection, warnings: Vec::new(), resolver: GitCli::default() })
    }

    pub(super) fn runtime(seam: Seam, globals: &GlobalOpts) -> Result<Runtime> {
        count_built(&seam.transport);
        let (config, hosts) = config()?;
        let host =
            hosts.active()?.cloned().ok_or_else(|| Error::new(ErrorKind::NoHostConfigured))?;
        let kept = Kept::default();
        for warning in WARNINGS.with(|w| std::mem::take(&mut *w.borrow_mut())) {
            kept.keep(About::Credential, &warning);
        }
        let client =
            client_builder(BASE, Credentials::new(Auth::token("t")), &Connection::default())
                .on_warning(kept.sink(About::Client))
                .transport(seam.transport)
                .retry(RETRY.with(|r| r.borrow_mut().take()).unwrap_or_else(RetryPolicy::none))
                .probe_404(false)
                .build()?;
        let git = guarded(GitCli::default(), None);
        // As `locate` finds it for a real runtime: from resolving the repository, once.
        let tied = resolve_repo(&resolve_options(globals), &hosts, git.as_ref(), SYS_ENV)
            .err()
            .and_then(|e| Tied::of(&e, &hosts, git.as_ref()));
        crate::session::ran_against(&host);
        crate::session::adopt_host_prompt(config.prompt(Some(host.as_str())));
        let credential =
            CREDENTIAL.with(|c| c.borrow_mut().take()).unwrap_or_else(|| CredentialState::Token {
                source: TokenSource::Keyring { entry: "gea:tester@forge.test".to_owned() },
            });
        Ok(Runtime {
            config,
            hosts,
            host,
            source: HostSource::Active,
            login: Some("tester".to_owned()),
            typed_host: None,
            env_session: None,
            credential,
            warnings: kept,
            client,
            term: TERM.with(|t| *t.borrow()).unwrap_or_else(Term::piped),
            git,
            debug: false,
            connection: Connection::default(),
            trusted: TrustedRoots::default(),
            repo: OnceCell::new(),
            tied,
        })
    }
}

/// Said when the instance's own URL keeps its TLS settings from reaching git, in terms of why:
/// git then checks its certificate as usual.
fn unpassable_note(host: &str, why: &gitea_core::context::git::RootRefusal) -> String {
    use gitea_core::context::git::RootRefusal;
    let cause = match why {
        RootRefusal::PathHasEquals => {
            "its URL path holds '=', which git cannot read in a configuration key".to_owned()
        }
        RootRefusal::HostRejected { host } => format!(
            "its host {host:?} is not a plain host name or IP address (a '*' would be a wildcard \
             to git)"
        ),
        RootRefusal::NotHttp => "its URL is not an http(s) URL".to_owned(),
        RootRefusal::PathRejected => "its URL path holds characters git cannot be given".to_owned(),
    };
    format!(
        "note: {host}'s TLS settings (certificate checks, CA, client certificate) cannot be given \
         to git: {cause}. git checks its certificate as it would by default, and may fail on \
         it. Trust the instance's CA in the system trust store, or reach it at an address \
         without that."
    )
}

/// Said when the instance's clone URLs name another host than the one gea is configured for,
/// with certificate checks off: git keeps checking that host, and how to make the two agree.
fn elsewhere_note(clone_host: &str, instance_host: &str, host: &str) -> String {
    format!(
        "note: this instance's clone URLs are on {clone_host}, not {instance_host}, the host gea \
         is configured for. With certificate checks off, gea does not take an unverified answer's \
         word for another host, so git still checks {clone_host}'s certificate and may fail on \
         it. Trust the instance's CA so checks can stay on ({}), or set ROOT_URL in the \
         instance's app.ini to an address on {instance_host}.",
        render::command("config set ca_file /path/to/ca.pem", Some(host), None)
    )
}

#[cfg(test)]
mod tests {
    /// Bug this prevents: a unit test with no seam installed reading the `hosts.toml` of whoever
    /// runs the tests, to tell the clients it builds which instances are saved below theirs.
    #[test]
    fn no_unit_test_reads_the_saved_hosts_of_whoever_runs_it() {
        assert!(!testing::active());
        assert!(known_roots().is_empty());
    }

    /// Bug this prevents: a unit test of `repo create --source . --push` pushing the checkout
    /// the tests are run from to its real remote, because only [`Runtime::git`] was the seam's:
    /// `git_in` and `git_here` ran the real git. Every git a command reaches is the seam's.
    #[test]
    fn a_seams_git_is_the_only_git_a_command_can_reach() {
        use gitea_core::context::git::FakeGit;
        testing::install(testing::Seam {
            transport: std::sync::Arc::new(gitea_core::http::FakeTransport::new()),
            git: || FakeGit::repo().with_branch("only-in-the-fake"),
        });
        let rt = Runtime::new(&GlobalOpts::default()).unwrap();
        for git in [rt.git_in("."), rt.git_here(), work_dir_git()] {
            assert_eq!(git.current_branch().unwrap().as_deref(), Some("only-in-the-fake"));
        }
        testing::clear();
    }

    /// With no fake installed, any git a unit test reaches fails the test rather than running:
    /// a write, a read, and what a dry run passes on.
    #[test]
    fn git_with_no_fake_fails_the_test() {
        use gitea_core::context::GitCli;
        let runs = |act: fn(&dyn GitCtx)| {
            std::panic::catch_unwind(|| act(guarded(GitCli::in_dir("/nonexistent"), None).as_ref()))
        };
        for act in [
            (|git| drop(git.run(&["push"]))) as fn(&dyn GitCtx),
            |git| drop(git.remotes()),
            |git| drop(git.git_dir()),
        ] {
            assert!(runs(act).is_err());
        }
        crate::session::begin(&GlobalOpts { dry_run: true, ..GlobalOpts::default() });
        assert!(runs(|git| drop(git.remotes())).is_err());
        crate::session::begin(&GlobalOpts::default());
    }

    /// Bug this prevents: an instance whose settings could not reach git, silently.
    #[test]
    fn the_unpassable_note_names_the_host_the_reason_and_the_way_out() {
        use gitea_core::context::git::RootRefusal;
        let note = super::unpassable_note("git.example.org/a=b", &RootRefusal::PathHasEquals);
        assert!(note.contains("git.example.org/a=b's TLS settings"), "{note}");
        assert!(note.contains("holds '='"), "{note}");
        assert!(note.contains("system trust store"), "{note}");
        let wild = RootRefusal::HostRejected { host: "*.example.org".into() };
        let note = super::unpassable_note("w", &wild);
        assert!(note.contains("\"*.example.org\""), "{note}");
        assert!(!note.contains("'='"), "worded from the real reason: {note}");
    }

    /// The note names both hosts and both fixes, on the host the command ran against.
    #[test]
    fn the_other_host_note_names_both_hosts_and_the_fixes() {
        let note = super::elsewhere_note("git.internal", "git.example.org", "git.example.org");
        assert!(note.contains("on git.internal, not git.example.org"), "{note}");
        assert!(
            note.contains("gea config set ca_file /path/to/ca.pem --host git.example.org"),
            "{note}"
        );
        assert!(note.contains("ROOT_URL"), "{note}");
    }

    use super::*;

    /// Bug this prevents: a hint naming a plain-http instance adopted from the environment as
    /// `--host h:3000`, which a later run reads as https. Such a host is named by its address;
    /// an https one, and a saved local one, keep their names.
    #[test]
    fn a_plain_http_host_is_named_by_its_address_in_every_hint() {
        use gitea_core::config::MapEnv;
        use gitea_core::error::render::command;
        let mut hosts = Hosts::empty_at(Path::new("/nonexistent/hosts.toml"));
        hosts.add_host("https://secure.example").unwrap();
        hosts.add_host("http://localhost:3000").unwrap();
        let env =
            MapEnv::new().with("GEA_HOST", "http://plain.example:3000").with("GEA_TOKEN", "t");
        hosts.adopt_env_host(None, &env).unwrap();

        spell_hosts(&hosts);
        assert_eq!(
            command("repo view", Some("plain.example:3000"), None),
            "gea repo view --host http://plain.example:3000"
        );
        assert_eq!(
            command("repo view", Some("secure.example"), None),
            "gea repo view --host secure.example"
        );
        assert_eq!(
            command("repo view", Some("localhost:3000"), None),
            "gea repo view --host localhost:3000"
        );
    }

    /// Bug this prevents: the environment's last-resort instance URL being taken when nothing
    /// can authenticate to it, replacing "no host is set up" with a confusing 401 later.
    #[test]
    fn the_env_fallback_is_taken_only_when_it_is_usable() {
        use gitea_core::config::MapEnv;
        let empty = || Hosts::empty_at(Path::new("/nonexistent/hosts.toml"));
        let url = "https://ci.example";

        let no_token = MapEnv::new().with("GITEA_INSTANCE_URL", url);
        let e =
            resolve_host(None, &mut empty(), &no_token).expect_err("nothing to authenticate with");
        assert!(matches!(e.kind(), ErrorKind::NoHostConfigured), "{e:?}");

        let token = MapEnv::new().with("GITEA_INSTANCE_URL", url).with("GITEA_TOKEN", "t");
        assert_eq!(resolve_host(None, &mut empty(), &token).unwrap().as_str(), "ci.example");

        let mut known = empty();
        known.add_host(url).unwrap();
        // hosts.toml knows it but has no `active` and two hosts, so it names none itself.
        known.add_host("https://other.example").unwrap();
        assert_eq!(resolve_host(None, &mut known, &no_token).unwrap().as_str(), "ci.example");
    }

    /// Bug this prevents: the environment's last-resort instance URL naming an instance
    /// `hosts.toml` saves twice reported as "no host is set up", hiding the refusal that names
    /// both entries and how to remove either.
    #[test]
    fn the_env_fallback_passes_on_a_refusal() {
        use gitea_core::config::MapEnv;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.toml");
        std::fs::write(
            &path,
            "[[hosts]]\nname = \"ci.example\"\nurl = \"https://ci.example\"\n\
             [[hosts]]\nname = \"CI.Example\"\nurl = \"https://ci.example\"\n",
        )
        .unwrap();
        let mut hosts = Hosts::load_at(&path).unwrap();
        let env = MapEnv::new().with("GITEA_INSTANCE_URL", "https://ci.example");
        let e = resolve_host(None, &mut hosts, &env).expect_err("refused");
        assert!(e.to_string().contains("for the same instance"), "{e}");
    }

    /// Bug this prevents: API completions waiting on git with no time limit, because only the
    /// git contexts the sources build themselves had one; the runtime an API lookup builds
    /// resolves the repository through git of its own. While completing, every git is limited.
    #[test]
    fn every_git_made_while_completing_has_the_time_limit() {
        crate::session::begin(&GlobalOpts::default());
        assert_eq!(checkout_git(None).time_limit(), None);
        crate::session::begin_completion();
        assert_eq!(checkout_git(None).time_limit(), Some(COMPLETION_GIT_LIMIT));
        crate::session::begin(&GlobalOpts::default());
        assert_eq!(checkout_git(None).time_limit(), None);
    }

    /// Bug this prevents: a command handing `git_in` the relative directory git just cloned into
    /// under `--cwd`, and the context then running in the shell's directory instead.
    /// Bug this prevents: a relative `--cwd` (`--cwd ../other`) joined onto a path twice, so
    /// `git_in("proj")` ran in `../other/../other/proj`. `--cwd` is made absolute when parsed, and
    /// a checkout path is resolved once, into a type nothing resolves again.
    #[test]
    fn a_relative_cwd_is_resolved_once() {
        let globals = GlobalOpts { cwd: ".".parse().ok(), ..GlobalOpts::default() };
        // `--cwd` is made absolute, not canonical; compared like with like.
        let here = std::path::absolute(".").unwrap();
        assert_eq!(globals.cwd.as_ref().map(|c| c.path().to_path_buf()), Some(here.clone()));
        crate::session::begin(&globals);
        let dir = crate::session::checkout_path(Some(Path::new("proj")));
        assert_eq!(dir.as_ref().map(|d| d.as_path()), Some(here.join("proj").as_path()));
        assert_eq!(checkout_git(dir.as_ref()).dir(), Some(here.join("proj").as_path()));
        crate::session::begin(&GlobalOpts::default());
    }

    #[test]
    fn git_in_runs_a_relative_directory_under_cwd() {
        let base = std::env::temp_dir();
        let globals = GlobalOpts {
            cwd: base.to_string_lossy().parse().ok(),
            dry_run: true,
            ..GlobalOpts::default()
        };
        crate::session::begin(&globals);
        let dir = crate::session::checkout_path(Some(Path::new("clone")));
        let git = guarded(checkout_git(dir.as_ref()), dir);
        let e = git.run(&["push"]).expect_err("withheld");
        assert!(gitea_core::dry_run::withheld(&e));
        let log = crate::session::dry_run().map(|d| d.log().entries()).unwrap_or_default();
        let line = log.first().map(ToString::to_string).unwrap_or_default();
        assert!(line.contains(&base.join("clone").display().to_string()), "{line}");
        crate::session::begin(&GlobalOpts::default());
    }

    fn config() -> Config {
        Config::empty_at(Path::new("/nonexistent/gea-test"))
    }

    #[test]
    fn tls_verification_is_off_only_when_the_flag_or_the_setting_says() {
        let plain = HostEntry::from_input("git.example.org").unwrap();
        let conn = connection(&GlobalOpts::default(), &config(), Some(&plain)).unwrap();
        assert_eq!(conn.tls(), &TlsPolicy::Verify);
        let g = GlobalOpts { insecure_skip_tls_verify: true, ..GlobalOpts::default() };
        let conn = connection(&g, &config(), None).unwrap();
        assert_eq!(conn.tls(), &TlsPolicy::AcceptInvalidCerts(InsecureSource::Flag));

        let mut entry = HostEntry::from_input("git.example.org").unwrap();
        entry.settings.insecure = gitea_core::config::Insecure::SkipVerification;
        let conn = connection(&GlobalOpts::default(), &config(), Some(&entry)).unwrap();
        assert_eq!(
            conn.tls(),
            &TlsPolicy::AcceptInvalidCerts(InsecureSource::Setting { host: entry.name.clone() })
        );
    }

    /// Bug this prevents: a client built beside the seam, which then ignores the host's CA,
    /// client certificate, headers and stall timeout. Test modules may build their own (over a
    /// fake transport); shipping code goes through `client_builder`, `upkeep_client_builder` or
    /// `web_client`. `gea upgrade` is the one exception: it talks to GitHub, not an instance.
    #[test]
    fn no_client_is_built_outside_the_runtime_seam() {
        const OWNERS: &[&str] = &["runtime.rs", "cmd/support/testing.rs", "cmd/upgrade/mod.rs"];
        const BUILDERS: &[&str] = &[
            "Client::builder(",
            "WebClient::with_",
            "WebClient::new(",
            "ReqwestTransport::",
            "reqwest::Client::builder",
            "danger_accept_invalid_certs",
        ];
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut offenders = Vec::new();
        let mut stack = vec![src.clone()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                let rel = path.strip_prefix(&src).unwrap().to_string_lossy().replace('\\', "/");
                if !rel.ends_with(".rs") || OWNERS.contains(&rel.as_str()) {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                // Unit tests build clients over fake transports; only shipping code counts.
                let shipping = text.split("#[cfg(test)]\nmod tests").next().unwrap_or("");
                for (n, line) in shipping.lines().enumerate() {
                    let code = line.split("//").next().unwrap_or("");
                    if BUILDERS.iter().any(|b| code.contains(b)) {
                        offenders.push(format!("{rel}:{}: {}", n + 1, line.trim()));
                    }
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "build clients through runtime::client_builder:\n{}",
            offenders.join("\n")
        );
    }

    /// Bug this prevents: one connection built from the active host and reused, so host A's
    /// client certificate and headers reach host B (`auth status` checks every host in one
    /// process).
    #[test]
    fn each_host_gets_its_own_connection() {
        let mut a = HostEntry::from_input("a.example").unwrap();
        a.settings.headers.set("X-A: 1".parse().unwrap());
        let mut b = HostEntry::from_input("b.example").unwrap();
        b.settings.headers.set("X-B: 2".parse().unwrap());
        let names = |e: &HostEntry| -> Vec<String> {
            let conn = connection(&GlobalOpts::default(), &config(), Some(e)).unwrap();
            conn.header_names().map(ToString::to_string).collect()
        };
        assert_eq!(names(&a), ["x-a"]);
        assert_eq!(names(&b), ["x-b"]);
    }

    /// Bug this prevents: the warning repeated for every client a command builds, or a second
    /// source (a host's setting after the flag) swallowed because something already warned.
    #[test]
    fn the_tls_warning_names_the_host_setting_once() {
        let setting = InsecureSource::Setting { host: HostKey::parse("once.example").unwrap() };
        assert!(first_sight(&setting));
        assert!(!first_sight(&setting));
        let other = InsecureSource::Setting { host: HostKey::parse("twice.example").unwrap() };
        assert!(first_sight(&other));
        let rendered = render::headline(&ErrorKind::TlsVerificationDisabled { source: setting });
        assert!(rendered.contains("once.example"), "{rendered}");
    }

    #[test]
    fn max_retries_counts_retries_not_attempts() {
        // Bug this prevents: `--max-retries 3` sending three requests instead of four, or
        // `--no-retry` still retrying once.
        let g = GlobalOpts { max_retries: Some(3), ..GlobalOpts::default() };
        assert_eq!(retry_policy(&g).max, 4);
        let g = GlobalOpts { no_retry: true, max_retries: Some(3), ..GlobalOpts::default() };
        assert_eq!(retry_policy(&g).max, 1);
        assert_eq!(retry_policy(&GlobalOpts::default()).max, RetryPolicy::default().max);
    }

    #[test]
    fn a_wait_notice_names_the_host_the_reason_and_the_next_attempt() {
        let n = WaitNotice {
            host: "git.example.org".to_owned(),
            attempt: 1,
            of: 3,
            after: Duration::from_millis(2500),
            reason: gitea_core::http::retry::RetryReason::RateLimited,
        };
        let line = wait_line(&n);
        assert!(line.contains("git.example.org"), "{line}");
        assert!(line.contains("rate limited"), "{line}");
        assert!(line.contains("attempt 2 of 3"), "{line}");
    }

    /// Bug this prevents: what the client warns about while only looking (an `http://` instance
    /// answering from `https://`) dropped instead of reported. It is kept, about the client.
    #[test]
    fn a_kept_client_warning_reaches_take_warnings() {
        use gitea_core::http::Request;
        use gitea_core::http::transport::{Canned, FakeTransport};
        let kept = Kept::default();
        let t = FakeTransport::new().fallback(
            Canned::json(200, "{}")
                .with_redirect_to("https://git.example.org/api/v1/user".to_owned()),
        );
        let client = Client::builder("http://git.example.org", Auth::token("t"))
            .transport(std::sync::Arc::new(t))
            .on_warning(kept.sink(About::Client))
            .build()
            .unwrap();
        block_on_value(client.value(Request::get("/user"))).unwrap();
        let taken = kept.take();
        assert_eq!(taken.len(), 1, "{taken:?}");
        assert_eq!(taken[0].about, About::Client);
        assert!(taken[0].headline.contains("redirects to https://git.example.org"), "{taken:?}");
        assert!(taken[0].remedy.is_some());
        assert!(kept.take().is_empty(), "handed over once");
    }

    /// Bug this prevents: every refusal of a guessed host resolving the repository again, a
    /// handful of git runs each time, to learn what choosing the host had already found: that
    /// the checkout's remote is on several saved instances. `locate` keeps it; `--host`, or a
    /// pin that settles the checkout, leaves none.
    #[test]
    fn locate_keeps_a_remote_on_several_instances() {
        use gitea_core::config::MapEnv;
        use gitea_core::context::git::FakeGit;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.toml");
        std::fs::write(
            &path,
            "active = \"h.example:3000\"\n[[hosts]]\nname = \"h.example:3000\"\n\
             url = \"https://h.example:3000\"\n[[hosts]]\nname = \"h.example:4000\"\n\
             url = \"https://h.example:4000\"\n",
        )
        .unwrap();
        let tied = FakeGit::repo().with_remote("origin", "git@h.example:o/r.git");
        let none = GlobalOpts::default();
        let mut hosts = Hosts::load_at(&path).unwrap();
        let found = locate(&none, &mut hosts, &tied, &MapEnv::new()).unwrap();
        let on = found.tied.expect("a remote on several instances").hosts;
        assert_eq!(on, ["h.example:3000", "h.example:4000"]);
        let flag = GlobalOpts { host: Some("h.example:4000".into()), ..GlobalOpts::default() };
        assert!(locate(&flag, &mut hosts, &tied, &MapEnv::new()).unwrap().tied.is_none());
        let pinned = FakeGit::repo()
            .with_remote("origin", "git@h.example:o/r.git")
            .with_config("remote.origin.gea-resolved", "h.example:4000/o/r");
        assert!(locate(&none, &mut hosts, &pinned, &MapEnv::new()).unwrap().tied.is_none());
    }

    /// Bug this prevents: the instances a remote may be on kept as their names are shown (masked
    /// where a saved name holds credentials), then compared with saved names: two such names
    /// shown alike, or none found again, so a host the command line named settled nothing. The
    /// saved keys themselves are kept.
    #[test]
    fn a_tie_keeps_the_saved_keys_of_its_instances() {
        use gitea_core::config::MapEnv;
        use gitea_core::context::git::FakeGit;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.toml");
        std::fs::write(
            &path,
            "active = \"https://me:pw1@h.example:3000\"\n\
             [[hosts]]\nname = \"https://me:pw1@h.example:3000\"\n\
             url = \"https://me:pw1@h.example:3000\"\n\
             [[hosts]]\nname = \"https://me:pw2@h.example:4000\"\n\
             url = \"https://me:pw2@h.example:4000\"\n",
        )
        .unwrap();
        let mut hosts = Hosts::load_at(&path).unwrap();
        let tied = FakeGit::repo().with_remote("origin", "git@h.example:o/r.git");
        let found = locate(&GlobalOpts::default(), &mut hosts, &tied, &MapEnv::new()).unwrap();
        let keys = found.tied.expect("a remote on several instances").keys;
        let saved: Vec<HostKey> = hosts.keys();
        assert_eq!(keys.len(), 2);
        assert!(keys.iter().all(|k| saved.contains(k)), "{keys:?} {saved:?}");
    }

    /// `locate` says why it chose its host, for each of the places a host can come from.
    #[test]
    fn locate_names_its_source() {
        use gitea_core::config::MapEnv;
        use gitea_core::context::git::FakeGit;
        let dir = tempfile::tempdir().unwrap();
        let saved = |active: bool, extra: bool| {
            let mut text = String::new();
            if active {
                text.push_str("active = \"a.example\"\n");
            }
            text.push_str("[[hosts]]\nname = \"a.example\"\nurl = \"https://a.example\"\n");
            if extra {
                text.push_str("[[hosts]]\nname = \"b.example\"\nurl = \"https://b.example\"\n");
            }
            let path = dir.path().join("hosts.toml");
            std::fs::write(&path, text).unwrap();
            Hosts::load_at(&path).unwrap()
        };
        let source = |globals: &GlobalOpts, mut hosts: Hosts, git: FakeGit, env: MapEnv| {
            locate(globals, &mut hosts, &git, &env).map(|s| (s.host.to_string(), s.source))
        };
        let none = GlobalOpts::default();
        let flag = GlobalOpts { host: Some("a.example".into()), ..GlobalOpts::default() };
        let repo_flag = GlobalOpts { repo: "a.example/o/r".parse().ok(), ..GlobalOpts::default() };
        let checkout = || FakeGit::repo().with_remote("origin", "https://a.example/o/r.git");

        assert_eq!(
            source(&flag, saved(false, true), FakeGit::not_a_repo(), MapEnv::new()).unwrap(),
            ("a.example".to_owned(), HostSource::Flag)
        );
        let env = MapEnv::new().with("GEA_HOST", "a.example");
        assert_eq!(
            source(&none, saved(false, true), FakeGit::not_a_repo(), env).unwrap().1,
            HostSource::Env("GEA_HOST".to_owned())
        );
        let compat = crate::env::CompatEnv(MapEnv::new().with("GITEA_CLI_HOST", "a.example"));
        let mut hosts = saved(false, true);
        let found = locate(&none, &mut hosts, &FakeGit::not_a_repo(), &compat).unwrap();
        assert_eq!(found.source, HostSource::Env("GITEA_CLI_HOST".to_owned()));
        assert_eq!(found.source.describe(), "from $GITEA_CLI_HOST");
        let (_, remote) = source(&none, saved(false, true), checkout(), MapEnv::new()).unwrap();
        assert!(
            matches!(&remote, HostSource::Repo(RepoSource::Remote { remote, .. }) if remote == "origin"),
            "{remote:?}"
        );
        assert!(remote.describe().contains("\"origin\""), "{}", remote.describe());
        assert_eq!(
            source(&repo_flag, saved(false, true), FakeGit::not_a_repo(), MapEnv::new()).unwrap().1,
            HostSource::Repo(RepoSource::Flag)
        );
        assert_eq!(
            source(&none, saved(true, true), FakeGit::not_a_repo(), MapEnv::new()).unwrap().1,
            HostSource::Active
        );
        assert_eq!(
            source(&none, saved(false, false), FakeGit::not_a_repo(), MapEnv::new()).unwrap().1,
            HostSource::OnlyHost
        );
        let env =
            MapEnv::new().with("GITEA_INSTANCE_URL", "https://ci.example").with("GITEA_TOKEN", "t");
        let empty = Hosts::empty_at(Path::new("/nonexistent/hosts.toml"));
        assert_eq!(
            source(&none, empty, FakeGit::not_a_repo(), env).unwrap(),
            ("ci.example".to_owned(), HostSource::Fallback("GITEA_INSTANCE_URL"))
        );
    }

    /// Bug this prevents: `gea doctor` or a completion sending a write because a bug asked for
    /// one. A runtime that only looks withholds it, `--dry-run` or not.
    #[test]
    fn inspect_withholds_a_write_even_without_dry_run() {
        use gitea_core::http::{Method, Request};
        crate::session::begin(&GlobalOpts::default());
        let fake = std::sync::Arc::new(crate::cmd::support::testing::transport());
        testing::install(testing::Seam {
            transport: fake.clone(),
            git: gitea_core::context::git::FakeGit::repo,
        });
        let how = Inspect { request_timeout: Duration::from_secs(1), retry: RetryPolicy::none() };
        let rt = Runtime::inspect(&GlobalOpts::default(), how).unwrap();
        let sent =
            block_on_value(rt.client().empty(Request::new(Method::POST, "/repos/o/r/issues")));
        testing::clear();
        crate::session::begin(&GlobalOpts::default());
        let e = sent.expect_err("withheld");
        assert!(gitea_core::dry_run::withheld(&e), "{e:?}");
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    }

    /// Nothing may be asked while only looking, whatever the terminal.
    #[test]
    fn inspect_never_prompts() {
        use crate::cmd::support::interact::{Asking, Why, refusal};
        crate::session::begin(&GlobalOpts::default());
        crate::session::begin_inspect();
        assert_eq!(refusal(Asking::Question, false), Some(Why::Inspect));
        assert_eq!(refusal(Asking::Editor, false), Some(Why::Inspect));
        crate::session::begin(&GlobalOpts::default());
        assert!(!crate::session::inspecting());
    }

    /// The token itself must never appear in a source description; only where it came from.
    #[test]
    fn a_token_source_names_the_place_not_the_secret() {
        assert_eq!(
            describe_source(Some(&TokenSource::Env { var: "GITEA_TOKEN".to_owned() })),
            "$GITEA_TOKEN"
        );
        assert_eq!(describe_source(None), "none");
    }
}
