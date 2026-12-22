//! `gea auth login --ssh-key FILE | --ssh-agent-key [FINGERPRINT]`: a login that signs its API
//! requests with an SSH key instead of sending a token. See `gitea_core::http::sign`.
//!
//! The signer is built locally first, so an unreadable key, an unsupported key type, or no agent
//! is reported before any request. Then `GET /user`, signed, decides whose account the key
//! belongs to; only then is the login stored: a small document naming the key file or the agent
//! and the key's fingerprint, in the login's API slot where a token would go.

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use gitea_core::config::{Grant, HostEntry, HostKey, SignerKey, StoredSigner};
use gitea_core::error::render::{command, command_with};
use gitea_core::error::{Error, ErrorKind, Proof, Result, SignFailure};
use gitea_core::http::sign::key::LoadError;
use gitea_core::http::sign::{AgentSigner, FileSigner, KeyId, SshSigner};
use gitea_core::http::{Auth, Credentials as HttpCredentials};

use super::common::{self, Setup};
use super::login::{Args, Target, login_ignored};
use crate::args::Refusal;
use crate::cmd::support;
use crate::cmd::support::Emit;
use crate::global::GlobalOpts;
use crate::output::table::defang_line;

/// `--ssh-agent-key`'s value: nothing (the agent's only usable key), or a fingerprint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentChoice {
    Only,
    Fingerprint(KeyId),
}

impl FromStr for AgentChoice {
    type Err = Refusal;

    fn from_str(s: &str) -> std::result::Result<Self, Refusal> {
        if s.trim().is_empty() {
            return Ok(Self::Only);
        }
        KeyId::parse(s).map(Self::Fingerprint).map_err(|e| Refusal::new(e.to_string()))
    }
}

/// Which key the login signs with.
pub(super) enum KeyChoice {
    File(PathBuf),
    Agent(AgentChoice),
}

impl KeyChoice {
    pub(super) fn from_args(args: &Args) -> Option<Self> {
        match (&args.ssh_key, &args.ssh_agent_key) {
            (Some(path), _) => Some(Self::File(path.clone())),
            (None, Some(choice)) => Some(Self::Agent(choice.clone())),
            (None, None) => None,
        }
    }
}

pub(super) fn run(
    globals: &GlobalOpts,
    args: &Args,
    mut setup: Setup,
    target: &Target,
    choice: KeyChoice,
) -> Result<()> {
    let host = target.key.as_str();
    let fail = |key: &str, failure: SignFailure| {
        Error::new(ErrorKind::SshSigning { host: host.to_owned(), key: key.to_owned(), failure })
    };
    // Built first and locally: nothing is sent with a key that cannot sign.
    let (signer, stored, add_key): (Arc<dyn SshSigner>, SignerKey, String) = match choice {
        KeyChoice::File(path) => {
            let path = absolute(&path)?;
            let shown = path.display().to_string();
            let signer = FileSigner::load(&path, || common::key_passphrase(target.interactive))
                .map_err(|e| match e {
                    LoadError::Key(f) => fail(&shown, f),
                    LoadError::Other(e) => e,
                })?;
            let add = command_with("user key add", &[&format!("{shown}.pub")], Some(host), None)
                .to_string();
            (Arc::new(signer), SignerKey::File { path }, add)
        }
        KeyChoice::Agent(choice) => {
            let want = match &choice {
                AgentChoice::Only => None,
                AgentChoice::Fingerprint(id) => Some(id),
            };
            let signer = AgentSigner::connect(common::env(), want, host)
                .map_err(|f| fail("ssh-agent", f))?;
            let add = format!("ssh-add -L | {}", command("user key add -", Some(host), None));
            (Arc::new(signer), SignerKey::Agent, add)
        }
    };
    if !args.scopes.is_empty() {
        support::warn(
            "note: --scopes is ignored: a signed request carries the account's full rights",
        );
    }

    let key_id = signer.key_id().clone();
    crate::runtime::block_on(async move {
        let entry = HostEntry::from_input(&target.url)?;
        let client = crate::runtime::client_builder(
            &entry.url,
            HttpCredentials::new(Auth::Signed(signer)),
            &target.connection,
        )
        .build()?;
        let me = common::whoami(&client).await.map_err(|e| match e.kind() {
            ErrorKind::TokenRejected { .. } | ErrorKind::NotAuthenticated { .. } => {
                e.with_hint(format!(
                    "the server did not accept the signature; add the public key to your \
                     account: {add_key}"
                ))
            }
            _ => e,
        })?;
        if let Some(asked) = globals.login.as_deref()
            && asked != me.login
        {
            // As for a token: the key is filed under the account it signs for, said aloud.
            common::warn(&gitea_core::Error::new(login_ignored(
                asked,
                &me.login,
                &target.key,
                Proof::SshKey,
            )));
        }

        let doc = StoredSigner { key: stored, key_id: key_id.clone() }.to_json()?;
        let mut creds =
            setup.credentials(Some(&target.key)).insecure_storage(args.insecure_storage);
        let grant = Grant { scopes: Vec::new(), kind: Some(common::SIGNED_KIND) };
        // This run's login before the store saves it: a save takes a login it does not know
        // for one another gea may have logged out meanwhile.
        setup.hosts.logged_in(&target.key, &me.login);
        let source = creds.store(&mut setup.hosts, &target.key, &me.login, &doc.into(), grant)?;
        if let Some(login) =
            setup.hosts.get_mut(&target.key).and_then(|entry| entry.login_mut(&me.login))
        {
            login.ssh_key = Some(key_id.to_string());
        }
        setup.hosts.set_active(&target.key)?;
        setup.hosts.select_login(&target.key, &me.login)?;
        setup.hosts.save_if_dirty()?;
        for kind in creds.take_warnings() {
            common::warn(&gitea_core::Error::new(kind));
        }

        let mut out = Emit::plain(globals);
        out.line(&format!(
            "Logged in to {} as {} (signing with {key_id})",
            target.key,
            defang_line(&me.login)
        ))?;
        // raw on purpose: where gea stored the credential, a store gea chose
        out.line(&format!("Recorded in {}", common::stored_in(&source)))?;
        let shared = also_signs_for(&setup, &target.key, &key_id);
        support::warn(&if shared.is_empty() {
            format!(
                "note: use a key that is only on {}: a server you log in to with a key can use \
                 its signatures on any other instance that has the key",
                target.key
            )
        } else {
            format!(
                "warning: this key also signs for {}: each of these servers can use a signature \
                 it is sent on the others, as you; use a key of its own for each instance",
                shared.join(", ")
            )
        });
        Ok(())
    })
}

/// The other hosts with a login that signs with the key `id`, by the fingerprint saved with each
/// at its login. No credential is read for it (a keyring would ask); a login saved without one
/// (by a gea before this) is passed over, as this is for a warning.
fn also_signs_for(setup: &Setup, key: &HostKey, id: &KeyId) -> Vec<String> {
    let id = id.to_string();
    setup
        .hosts
        .hosts()
        .iter()
        .filter(|entry| &entry.name != key)
        .filter(|entry| entry.logins.iter().any(|l| l.ssh_key.as_deref() == Some(id.as_str())))
        .map(|entry| entry.name.to_string())
        .collect()
}

/// A path the user named, against the shell's directory (not `--cwd`), stored absolute.
fn absolute(path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        return Ok(path.to_owned());
    }
    Ok(std::env::current_dir()?.join(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_agent_choice_is_the_only_key_and_a_value_must_be_a_fingerprint() {
        assert_eq!("".parse::<AgentChoice>().unwrap(), AgentChoice::Only);
        assert!(matches!(
            "SHA256:abc".parse::<AgentChoice>().unwrap(),
            AgentChoice::Fingerprint(_)
        ));
        assert!("id_rsa".parse::<AgentChoice>().is_err());
    }
}
