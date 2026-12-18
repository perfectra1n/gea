//! The process environment as gea reads it: its own names first, then the names other Gitea
//! tools use for the same thing.
//!
//! Three rules, applied to every variable gea reads, so they cannot hold for one setting and
//! not another:
//!
//! - **`GEA_X` falls back to `GITEA_CLI_X`**, the prefix the official Gitea CLI (`gt`) uses.
//!   A CI job written for `gt` (`GITEA_CLI_HOST`, `GITEA_CLI_ERROR_FORMAT`, …) keeps working.
//! - **`GITEA_HOST` falls back to `GITEA_INSTANCE_URL`**, `gt`'s name for the instance.
//! - **Inside Gitea Actions (`GITEA_ACTIONS=true`) it then falls back to `GITEA_SERVER_URL`**,
//!   which the runner sets to the instance the job runs on. With the job's `GITEA_TOKEN` that is
//!   a complete configuration, so `gea` works in a workflow step with no setup at all. Outside
//!   Actions the variable is ignored: it is too generic a name to trust on a developer machine.
//!
//! The `GEA_`/`GITEA_` names always win, so nothing anyone has already set changes meaning.

use gitea_core::config::{Env, SystemEnv};

/// The real environment, with the fallbacks above. What every part of gea reads.
pub static PROCESS: CompatEnv<SystemEnv> = CompatEnv(SystemEnv);

/// An [`Env`] with gea's fallbacks applied on top of `E`.
#[derive(Debug, Clone, Default)]
pub struct CompatEnv<E>(pub E);

impl<E: Env> Env for CompatEnv<E> {
    fn get(&self, key: &str) -> Option<String> {
        lookup(key, |k| self.0.get(k))
    }
}

/// Read `key` through `raw`, applying the fallbacks. Shared with the terminal-detection
/// environment, which has its own trait for its own reasons (see `output::tty`).
pub fn lookup(key: &str, raw: impl Fn(&str) -> Option<String>) -> Option<String> {
    if let Some(v) = raw(key) {
        return Some(v);
    }
    if let Some(rest) = key.strip_prefix("GEA_") {
        return raw(&format!("GITEA_CLI_{rest}"));
    }
    if key == "GITEA_HOST" {
        return raw("GITEA_INSTANCE_URL").or_else(|| {
            (raw("GITEA_ACTIONS").as_deref() == Some("true"))
                .then(|| raw("GITEA_SERVER_URL"))
                .flatten()
        });
    }
    None
}

/// One variable from the real environment, fallbacks applied. Empty counts as unset.
pub fn var(key: &str) -> Option<String> {
    PROCESS.get(key)
}

/// Whether a variable is set at all, even to the empty string, fallbacks applied.
///
/// For switches where presence is the signal (`GEA_PROMPT_DISABLED=`): somebody who exported it
/// empty still meant to set it, and for a switch whose failure mode is a hung command, erring
/// towards "set" is the safe direction.
pub fn present(key: &str) -> bool {
    lookup(key, |k| std::env::var_os(k).map(|v| v.to_string_lossy().into_owned())).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitea_core::config::MapEnv;

    fn get(env: MapEnv, key: &str) -> Option<String> {
        CompatEnv(env).get(key)
    }

    #[test]
    fn gea_names_fall_back_to_the_gitea_cli_prefix() {
        let env = MapEnv::new().with("GITEA_CLI_ERROR_FORMAT", "json");
        assert_eq!(get(env, "GEA_ERROR_FORMAT").as_deref(), Some("json"));
        let env = MapEnv::new().with("GITEA_CLI_HOST", "b").with("GEA_HOST", "a");
        assert_eq!(get(env, "GEA_HOST").as_deref(), Some("a"), "gea's own name wins");
    }

    #[test]
    fn the_instance_url_and_the_actions_server_url_name_the_host() {
        let env = MapEnv::new().with("GITEA_INSTANCE_URL", "https://i.example");
        assert_eq!(get(env, "GITEA_HOST").as_deref(), Some("https://i.example"));

        let actions = MapEnv::new()
            .with("GITEA_ACTIONS", "true")
            .with("GITEA_SERVER_URL", "https://ci.example");
        assert_eq!(get(actions, "GITEA_HOST").as_deref(), Some("https://ci.example"));

        // Outside Actions the name is too generic to trust.
        let laptop = MapEnv::new().with("GITEA_SERVER_URL", "https://ci.example");
        assert_eq!(get(laptop, "GITEA_HOST"), None);

        let both = MapEnv::new()
            .with("GITEA_ACTIONS", "true")
            .with("GITEA_SERVER_URL", "https://ci.example")
            .with("GITEA_HOST", "https://mine.example");
        assert_eq!(get(both, "GITEA_HOST").as_deref(), Some("https://mine.example"));
    }
}
