//! The process environment as gea reads it: its own names first, then the names other Gitea
//! tools use for the same thing.
//!
//! Three rules, applied to every variable gea reads, so they cannot hold for one setting and
//! not another:
//!
//! - **`GEA_X` falls back to `GITEA_CLI_X`**, the prefix the official Gitea CLI (`gt`) uses.
//!   A CI job written for `gt` (`GITEA_CLI_HOST`, `GITEA_CLI_ERROR_FORMAT`, …) keeps working.
//!   The `GEA_` name wins, so nothing anyone has already set changes meaning.
//!
//! `GITEA_INSTANCE_URL` and, inside Gitea Actions, `GITEA_SERVER_URL` also name an instance, but
//! they are **not** aliases here: `GITEA_HOST` outranks the checkout and `hosts.toml`, and these
//! two must not. They are a last resort, read by [`fallback_host`] only when nothing else names
//! a host.

use gitea_core::config::{Env, EnvValue, Presence, SystemEnv};

/// The real environment, with the fallbacks above. What every part of gea reads.
pub static PROCESS: CompatEnv<SystemEnv> = CompatEnv(SystemEnv);

/// An [`Env`] with gea's fallbacks applied on top of `E`.
#[derive(Debug, Clone, Default)]
pub struct CompatEnv<E>(pub E);

impl<E: Env> Env for CompatEnv<E> {
    /// `key` itself when it is set at all, even to nothing; only an unset `GEA_X` consults
    /// `GITEA_CLI_X`. Someone who exported `GEA_PAGER=` meant gea's own name.
    fn presence(&self, key: &str) -> Presence {
        match self.0.presence(key) {
            Presence::Unset => key
                .strip_prefix("GEA_")
                .map_or(Presence::Unset, |rest| self.0.presence(&format!("GITEA_CLI_{rest}"))),
            set => set,
        }
    }

    fn get(&self, key: &str) -> Option<String> {
        self.lookup(key).map(|v| v.value)
    }

    fn lookup(&self, key: &str) -> Option<EnvValue> {
        lookup(key, |k| self.0.get(k))
    }

    /// The same fall-through as [`CompatEnv::get`]: an empty (or unset) `GEA_X` gives way to
    /// `GITEA_CLI_X`, so a path variable is not the one exception to the rule.
    fn get_os(&self, key: &str) -> Option<std::ffi::OsString> {
        self.0.get_os(key).or_else(|| {
            key.strip_prefix("GEA_").and_then(|rest| self.0.get_os(&format!("GITEA_CLI_{rest}")))
        })
    }
}

/// Read `key` through `raw`, applying the fallbacks, and say which name answered. Shared with
/// the terminal-detection environment, which has its own trait for its own reasons (see
/// `output::tty`).
pub fn lookup(key: &str, raw: impl Fn(&str) -> Option<String>) -> Option<EnvValue> {
    let found = |name: String| raw(&name).map(|value| EnvValue { name, value });
    found(key.to_owned())
        .or_else(|| key.strip_prefix("GEA_").and_then(|rest| found(format!("GITEA_CLI_{rest}"))))
}

/// The instance to use when the flags, `GEA_HOST`/`GITEA_HOST`, the checkout's remote and
/// `hosts.toml` all named none: `GITEA_INSTANCE_URL` (`gt`'s name), then — only inside Gitea
/// Actions (`GITEA_ACTIONS=true`) — `GITEA_SERVER_URL`, which the runner sets to the instance
/// the job runs on. With the job's `GITEA_TOKEN` that is a complete configuration, so `gea` works
/// in a workflow step with no setup. Outside Actions `GITEA_SERVER_URL` is ignored: it is too
/// generic a name to trust on a developer machine.
pub fn fallback_host(env: &dyn Env) -> Option<String> {
    env.get("GITEA_INSTANCE_URL").or_else(|| {
        (env.get("GITEA_ACTIONS").as_deref() == Some("true"))
            .then(|| env.get("GITEA_SERVER_URL"))
            .flatten()
    })
}

/// One value from the real environment, fallbacks applied. **An empty variable counts as
/// unset**, so an empty `GEA_X` falls through to `GITEA_CLI_X`.
pub fn var(key: &str) -> Option<String> {
    PROCESS.get(key)
}

/// An on/off switch from the real environment, fallbacks applied: on when the variable is set
/// to anything but `0`, **including the empty string**.
///
/// The one rule for every switch gea reads (`GEA_PROMPT_DISABLED`, `GEA_NO_COMPAT_NOTES`,
/// `GEA_CONTAINER`). Empty counts as on because someone who exported a switch meant to set it,
/// and each switch's failure mode — a hung prompt, an upgrade that clobbers an image — makes "on"
/// the safe reading; `0` is the one way to say off.
pub fn switch(key: &str) -> bool {
    switch_in(&PROCESS, key)
}

fn switch_in(env: &dyn Env, key: &str) -> bool {
    match env.presence(key) {
        Presence::Unset => false,
        Presence::Empty => true,
        Presence::Value(v) => v != "0",
        // Set, to something that is certainly not `0`.
        Presence::NotUnicode(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitea_core::config::MapEnv;

    fn get(env: MapEnv, key: &str) -> Option<String> {
        CompatEnv(env).get(key)
    }

    /// Bug this prevents: a 401 blaming `$GEA_TOKEN` for a token the user exported as
    /// `GITEA_CLI_TOKEN`. The lookup names the variable that answered.
    #[test]
    fn a_lookup_names_the_variable_that_answered() {
        let env = CompatEnv(MapEnv::new().with("GITEA_CLI_TOKEN", "t"));
        let found = env.lookup("GEA_TOKEN").expect("found");
        assert_eq!(found.name, "GITEA_CLI_TOKEN");
        assert_eq!(found.value, "t");
        assert_eq!(env.lookup("GITEA_HOST"), None);
    }

    #[test]
    fn a_switch_is_on_when_set_to_anything_but_zero_even_empty() {
        let on = |env: MapEnv| switch_in(&CompatEnv(env), "GEA_X");
        assert!(on(MapEnv::new().with("GEA_X", "")));
        assert!(on(MapEnv::new().with("GEA_X", "1")));
        assert!(!on(MapEnv::new().with("GEA_X", "0")));
        assert!(!on(MapEnv::new()));
        assert!(on(MapEnv::new().with("GITEA_CLI_X", "yes")), "the gt spelling counts");
        assert!(on(MapEnv::new().with("GEA_X", "").with("GITEA_CLI_X", "0")), "gea's name wins");
    }

    /// Bug this prevents: `GEA_CONFIG_DIR=` with `GITEA_CLI_CONFIG_DIR` set ignoring the
    /// latter, because the path accessor stopped at the empty `GEA_` name where `get` did not.
    #[test]
    fn a_path_lookup_falls_through_an_empty_name_like_get() {
        let env =
            CompatEnv(MapEnv::new().with("GEA_CONFIG_DIR", "").with("GITEA_CLI_CONFIG_DIR", "/b"));
        assert_eq!(env.get_os("GEA_CONFIG_DIR"), Some("/b".into()));
        assert_eq!(env.get("GEA_CONFIG_DIR").as_deref(), Some("/b"));
        let env = CompatEnv(
            MapEnv::new().with("GEA_CONFIG_DIR", "/a").with("GITEA_CLI_CONFIG_DIR", "/b"),
        );
        assert_eq!(env.get_os("GEA_CONFIG_DIR"), Some("/a".into()), "gea's own name wins");
        assert_eq!(CompatEnv(MapEnv::new().with("GEA_X", "")).get_os("GEA_X"), None);
    }

    #[test]
    fn presence_keeps_set_but_empty_and_falls_back_only_when_unset() {
        let env = CompatEnv(MapEnv::new().with("GEA_PAGER", "").with("GITEA_CLI_PAGER", "less"));
        assert_eq!(env.presence("GEA_PAGER"), Presence::Empty);
        assert_eq!(env.get("GEA_PAGER").as_deref(), Some("less"), "get still skips the empty");
        let env = CompatEnv(MapEnv::new().with("GITEA_CLI_PAGER", ""));
        assert_eq!(env.presence("GEA_PAGER"), Presence::Empty);
        assert_eq!(CompatEnv(MapEnv::new()).presence("GEA_PAGER"), Presence::Unset);
    }

    #[test]
    fn gea_names_fall_back_to_the_gitea_cli_prefix() {
        let env = MapEnv::new().with("GITEA_CLI_ERROR_FORMAT", "json");
        assert_eq!(get(env, "GEA_ERROR_FORMAT").as_deref(), Some("json"));
        let env = MapEnv::new().with("GITEA_CLI_HOST", "b").with("GEA_HOST", "a");
        assert_eq!(get(env, "GEA_HOST").as_deref(), Some("a"), "gea's own name wins");
    }

    #[test]
    fn the_instance_url_and_the_actions_server_url_are_a_fallback_not_an_alias() {
        let env = MapEnv::new().with("GITEA_INSTANCE_URL", "https://i.example");
        assert_eq!(fallback_host(&env).as_deref(), Some("https://i.example"));
        // Not an alias of GITEA_HOST, which outranks the checkout and hosts.toml.
        assert_eq!(CompatEnv(env).get("GITEA_HOST"), None);

        let actions = MapEnv::new()
            .with("GITEA_ACTIONS", "true")
            .with("GITEA_SERVER_URL", "https://ci.example");
        assert_eq!(fallback_host(&actions).as_deref(), Some("https://ci.example"));

        // Outside Actions the name is too generic to trust.
        let laptop = MapEnv::new().with("GITEA_SERVER_URL", "https://ci.example");
        assert_eq!(fallback_host(&laptop), None);
    }
}
