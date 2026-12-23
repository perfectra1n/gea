//! The process environment as gea reads it: its own names first, then the names other Gitea
//! tools use for the same thing.
//!
//! - **A few `GEA_` names fall back to the official Gitea CLI's (`gt`) spelling**, listed in
//!   [`GT_ALIASES`]: only those whose meaning is the same in both tools, so a CI job written for
//!   `gt` (`GITEA_CLI_HOST`, `GITEA_CLI_ERROR_FORMAT`, …) keeps working. The `GEA_` name wins,
//!   so nothing anyone has already set changes meaning. Every other `GEA_` variable has no
//!   alias: `gt`'s `GITEA_CLI_CONFIG_DIR`, `_DATA_DIR` and `_DOWNLOAD_URL` name its own files
//!   and downloads, and reading them would point gea at another tool's layout.
//!
//! `GITEA_INSTANCE_URL` and, inside Gitea Actions, `GITEA_SERVER_URL` also name an instance, but
//! they are **not** aliases here: `GITEA_HOST` outranks the checkout and `hosts.toml`, and these
//! two must not. They are a last resort, read by [`fallback_host`] only when nothing else names
//! a host.

use gitea_core::config::{Env, EnvValue, Presence, SystemEnv};

/// A `GEA_` variable and the `gt` variable that means the same thing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GtAlias {
    pub gea: &'static str,
    pub gt: &'static str,
}

/// The `GEA_` names that also answer to `gt`'s spelling. An allowlist, each entry checked
/// against what `gt` means by its name: the instance, the repository, the account, the editor,
/// the pager, and how errors are printed. Nothing that names a file or a directory.
pub const GT_ALIASES: &[GtAlias] = &[
    GtAlias { gea: "GEA_HOST", gt: "GITEA_CLI_HOST" },
    GtAlias { gea: "GEA_REPO", gt: "GITEA_CLI_REPO" },
    GtAlias { gea: "GEA_USER", gt: "GITEA_CLI_USER" },
    GtAlias { gea: "GEA_EDITOR", gt: "GITEA_CLI_EDITOR" },
    GtAlias { gea: "GEA_PAGER", gt: "GITEA_CLI_PAGER" },
    GtAlias { gea: "GEA_ERROR_FORMAT", gt: "GITEA_CLI_ERROR_FORMAT" },
];

/// `gt`'s name for `key`, if it has one that means the same.
pub fn gt_alias(key: &str) -> Option<&'static str> {
    GT_ALIASES.iter().find(|a| a.gea == key).map(|a| a.gt)
}

/// The real environment, with the fallbacks above. What every part of gea reads.
pub static PROCESS: CompatEnv<SystemEnv> = CompatEnv(SystemEnv);

/// An [`Env`] with gea's fallbacks applied on top of `E`.
#[derive(Debug, Clone, Default)]
pub struct CompatEnv<E>(pub E);

impl<E: Env> Env for CompatEnv<E> {
    /// `key` itself when it is set at all, even to nothing; only an unset `GEA_X` consults its
    /// [`gt_alias`]. Someone who exported `GEA_PAGER=` meant gea's own name.
    fn presence(&self, key: &str) -> Presence {
        match self.0.presence(key) {
            Presence::Unset => gt_alias(key).map_or(Presence::Unset, |gt| self.0.presence(gt)),
            set => set,
        }
    }

    fn get(&self, key: &str) -> Option<String> {
        self.lookup(key).map(|v| v.value)
    }

    fn lookup(&self, key: &str) -> Option<EnvValue> {
        lookup(key, |k| {
            #[cfg(test)]
            if let Some(v) = testing::value(k) {
                return Some(v);
            }
            self.0.get(k)
        })
    }

    /// The same fall-through as [`CompatEnv::get`]: an empty (or unset) name gives way to its
    /// [`gt_alias`], when it has one.
    fn get_os(&self, key: &str) -> Option<std::ffi::OsString> {
        self.0.get_os(key).or_else(|| gt_alias(key).and_then(|gt| self.0.get_os(gt)))
    }
}

/// Read `key` through `raw`, applying the fallbacks, and say which name answered. Shared with
/// the terminal-detection environment, which has its own trait for its own reasons (see
/// `output::tty`).
pub fn lookup(key: &str, raw: impl Fn(&str) -> Option<String>) -> Option<EnvValue> {
    let found = |name: String| raw(&name).map(|value| EnvValue { name, value });
    found(key.to_owned()).or_else(|| gt_alias(key).and_then(|gt| found(gt.to_owned())))
}

/// The instance to use when the flags, `GEA_HOST`/`GITEA_HOST`, the checkout's remote and
/// `hosts.toml` all named none: `GITEA_INSTANCE_URL` (`gt`'s name), then — only inside Gitea
/// Actions (`GITEA_ACTIONS=true`) — `GITEA_SERVER_URL`, which the runner sets to the instance
/// the job runs on. With the job's `GITEA_TOKEN` that is a complete configuration, so `gea` works
/// in a workflow step with no setup. Outside Actions `GITEA_SERVER_URL` is ignored: it is too
/// generic a name to trust on a developer machine.
pub fn fallback_host(env: &dyn Env) -> Option<String> {
    fallback_host_from(env).map(|(_, url)| url)
}

/// [`fallback_host`], with the variable that named it: what `gea doctor` reports as the host's
/// source.
pub fn fallback_host_from(env: &dyn Env) -> Option<(&'static str, String)> {
    gitea_core::config::secrets::env_fallback_instance(env)
}

/// What the variables that name an instance or a repository hold, each of which may be an
/// address with credentials in it: what [`crate::output::hide_typed`] looks for besides the
/// command line.
pub fn addresses(env: &dyn Env) -> impl Iterator<Item = String> {
    let named = [
        "GEA_HOST",
        "GITEA_HOST",
        "GITEA_CLI_HOST",
        "GEA_REPO",
        "GITEA_REPO",
        "GITEA_CLI_REPO",
        "GITEA_INSTANCE_URL",
        "GITEA_SERVER_URL",
        // The proxies every request goes through, each an address that a message about the
        // connection quotes. (gea reads no download address from the environment: `gt`'s
        // `GITEA_CLI_DOWNLOAD_URL` is ignored, and `gea upgrade` takes none.)
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
        "NO_PROXY",
        "no_proxy",
    ];
    named.into_iter().filter_map(|name| env.get(name))
}

/// One value from the real environment, fallbacks applied. **An empty variable counts as
/// unset**, so an empty `GEA_HOST` falls through to `GITEA_CLI_HOST`.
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
    /// **Security.** Bug this prevents: a password in a proxy's address, which a message about
    /// the connection quotes, not looked for on stderr.
    #[test]
    fn the_addresses_a_password_may_be_in_include_the_proxies() {
        let mut env = MapEnv::new();
        for name in [
            "HTTPS_PROXY",
            "https_proxy",
            "HTTP_PROXY",
            "http_proxy",
            "ALL_PROXY",
            "all_proxy",
            "NO_PROXY",
            "no_proxy",
        ] {
            env = env.with(name, &format!("http://u:pw-{name}@proxy.example"));
        }
        let found: Vec<String> = addresses(&env).collect();
        assert_eq!(found.len(), 8, "{found:?}");
    }

    use super::*;
    use gitea_core::config::MapEnv;

    fn get(env: MapEnv, key: &str) -> Option<String> {
        CompatEnv(env).get(key)
    }

    /// Bug this prevents: an error blaming `$GEA_HOST` for a host the user exported as
    /// `GITEA_CLI_HOST`. The lookup names the variable that answered.
    #[test]
    fn a_lookup_names_the_variable_that_answered() {
        let env = CompatEnv(MapEnv::new().with("GITEA_CLI_HOST", "h"));
        let found = env.lookup("GEA_HOST").expect("found");
        assert_eq!(found.name, "GITEA_CLI_HOST");
        assert_eq!(found.value, "h");
        assert_eq!(env.lookup("GITEA_HOST"), None);
    }

    /// Bug this prevents: a blanket `GEA_X` → `GITEA_CLI_X` rule pointing gea at `gt`'s own
    /// configuration (`GITEA_CLI_CONFIG_DIR` is where `gt` keeps its `config.yml`), its data
    /// directory, or its download URL. Only the names that mean the same in both tools alias.
    #[test]
    fn only_names_that_mean_the_same_in_gt_alias() {
        let gt_only = MapEnv::new()
            .with("GITEA_CLI_CONFIG_DIR", "/gt")
            .with("GITEA_CLI_DATA_DIR", "/gt-data")
            .with("GITEA_CLI_DOWNLOAD_URL", "https://gt.example")
            .with("GITEA_CLI_TOKEN", "t")
            .with("GITEA_CLI_PROMPT_DISABLED", "1");
        let env = CompatEnv(gt_only);
        for name in ["GEA_CONFIG_DIR", "GEA_DATA_DIR", "GEA_DOWNLOAD_URL", "GEA_TOKEN"] {
            assert_eq!(env.get(name), None, "{name}");
            assert_eq!(env.get_os(name), None, "{name}");
            assert!(env.presence(name).is_unset(), "{name}");
        }
        assert!(!switch_in(&env, "GEA_PROMPT_DISABLED"), "a switch has no alias either");
        for never in ["GEA_CONFIG_DIR", "GEA_DATA_DIR", "GEA_DOWNLOAD_URL"] {
            assert_eq!(gt_alias(never), None, "{never} must never alias gt's name");
        }
        let names: Vec<&str> = GT_ALIASES.iter().map(|a| a.gea).collect();
        assert_eq!(
            names,
            ["GEA_HOST", "GEA_REPO", "GEA_USER", "GEA_EDITOR", "GEA_PAGER", "GEA_ERROR_FORMAT"]
        );
        for alias in GT_ALIASES {
            assert_eq!(alias.gt, alias.gea.replacen("GEA_", "GITEA_CLI_", 1), "{alias:?}");
        }
    }

    #[test]
    fn a_switch_is_on_when_set_to_anything_but_zero_even_empty() {
        let on = |env: MapEnv| switch_in(&CompatEnv(env), "GEA_X");
        assert!(on(MapEnv::new().with("GEA_X", "")));
        assert!(on(MapEnv::new().with("GEA_X", "1")));
        assert!(!on(MapEnv::new().with("GEA_X", "0")));
        assert!(!on(MapEnv::new()));
    }

    /// The text and the `OsString` accessors fall through the same way: an empty aliased name
    /// gives way to `gt`'s, and gea's own wins when both are set.
    #[test]
    fn an_aliased_lookup_falls_through_an_empty_name_on_every_accessor() {
        let env = CompatEnv(MapEnv::new().with("GEA_EDITOR", "").with("GITEA_CLI_EDITOR", "hx"));
        assert_eq!(env.get_os("GEA_EDITOR"), Some("hx".into()));
        assert_eq!(env.get("GEA_EDITOR").as_deref(), Some("hx"));
        let env = CompatEnv(MapEnv::new().with("GEA_EDITOR", "vi").with("GITEA_CLI_EDITOR", "hx"));
        assert_eq!(env.get_os("GEA_EDITOR"), Some("vi".into()), "gea's own name wins");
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

/// Variables a test sets for its own thread, read before the process's, so one test's
/// `GEA_REPO` is no other's.
#[cfg(test)]
pub mod testing {
    use std::cell::RefCell;

    thread_local! {
        static SET: RefCell<Vec<(String, String)>> = const { RefCell::new(Vec::new()) };
    }

    /// Has `vars` read as set on this thread, until [`clear`].
    pub fn set(vars: &[(&str, &str)]) {
        SET.with(|s| {
            *s.borrow_mut() =
                vars.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        });
    }

    pub fn clear() {
        SET.with(|s| s.borrow_mut().clear());
    }

    pub(super) fn value(key: &str) -> Option<String> {
        SET.with(|s| s.borrow().iter().find(|(k, _)| k == key).map(|(_, v)| v.clone()))
    }
}
