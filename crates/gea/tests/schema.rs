//! `gea schema` against what every command really lists.
//!
//! Bare `--json` is answered before any request, with no host and no token, so every porcelain
//! leaf can be asked for its fields in a sandbox. This runs all of them and holds `gea schema`'s
//! table to the answers: a command that lists fields must have a row, and the row must list the
//! same names in the same order. A row for a command that lists none is a failure too.

use std::process::Command;

/// Every porcelain leaf, as the inventory counts them.
fn leaves() -> Vec<String> {
    gea::cli::leaf_paths(&gea::cli::command())
        .into_iter()
        .filter(|l| !matches!(l.split(' ').next(), Some("api" | "web" | "raw" | "help")))
        .collect()
}

/// A value clap accepts for an argument with these value names: `1` for most, since most are
/// numbers or free text, and a value of the right shape for the ones parsed into a type.
fn placeholder(names: Option<&[clap::builder::Str]>) -> &'static str {
    match names.and_then(<[_]>::first).map(clap::builder::Str::as_str) {
        Some("DURATION") => "1h",
        Some("KEY-ID") => "0123456789ABCDEF",
        Some("SHA") => "abcdef1",
        Some("CLONE-URL") => "https://example.com/o/r.git",
        _ => "1",
    }
}

/// A placeholder for each argument `leaf` requires, and for one member of each required group,
/// so that clap accepts the line and the command itself answers `--json`.
fn required_args(leaf: &str) -> Vec<String> {
    let mut cmd = gea::cli::command();
    for word in leaf.split(' ') {
        cmd = cmd.find_subcommand(word).unwrap_or_else(|| panic!("{leaf}")).clone();
    }
    let mut required: Vec<&clap::Arg> =
        cmd.get_arguments().filter(|a| a.is_required_set()).collect();
    for group in cmd.get_groups().filter(|g| g.is_required_set()) {
        if let Some(first) = group.get_args().next()
            && let Some(arg) = cmd.get_arguments().find(|a| a.get_id() == first)
        {
            required.push(arg);
        }
    }
    let mut out = Vec::new();
    for arg in required {
        let value = arg.get_possible_values().first().map_or_else(
            || placeholder(arg.get_value_names()).to_owned(),
            |v| v.get_name().to_owned(),
        );
        let takes_value = arg.get_num_args().is_none_or(|n| n.takes_values());
        match arg.get_long() {
            Some(long) if takes_value => out.extend([format!("--{long}"), value]),
            Some(long) => out.push(format!("--{long}")),
            None => out.push(value),
        }
    }
    out
}

/// What `gea <leaf> --json` lists, or `None` when it lists nothing (an error, or no table).
fn listed(leaf: &str, dir: &std::path::Path) -> Option<Vec<String>> {
    let mut c = Command::new(env!("CARGO_BIN_EXE_gea"));
    c.current_dir(dir).env("GEA_CONFIG_DIR", dir).env("GEA_CREDENTIAL_STORE", "env");
    for var in ["GEA_HOST", "GITEA_HOST", "GITEA_INSTANCE_URL", "GEA_TOKEN", "GITEA_TOKEN"] {
        c.env_remove(var);
    }
    c.args(leaf.split(' ')).args(required_args(leaf)).arg("--json");
    let out = c.output().expect("gea runs");
    let names: Vec<String> =
        String::from_utf8_lossy(&out.stdout).lines().map(str::to_owned).collect();
    (out.status.success() && !names.is_empty()).then_some(names)
}

fn schema_names(leaf: &str) -> Option<Vec<String>> {
    gea::cmd::schema::SCHEMA
        .iter()
        .find(|(l, _)| *l == leaf)
        .map(|(_, fields)| fields.specs().iter().map(|s| s.name.to_owned()).collect())
}

#[test]
fn gea_schema_agrees_with_every_commands_bare_json() {
    let dir = tempfile::tempdir().expect("a sandbox");
    let mut problems = Vec::new();
    for leaf in leaves() {
        match (listed(&leaf, dir.path()), schema_names(&leaf)) {
            (Some(got), Some(want)) if got != want => {
                problems.push(format!("{leaf}: lists {got:?} but gea schema says {want:?}"));
            }
            (Some(_), None) => problems.push(format!("{leaf}: lists --json fields but has no row")),
            (None, Some(_)) => {
                problems.push(format!("{leaf}: has a row but lists no --json fields"))
            }
            _ => {}
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// A row for a flag variant (`pr list --local`, whose rows are not the leaf's usual documents)
/// must agree with that command line's bare `--json`, as a leaf's row agrees with the leaf's.
#[test]
fn schema_lists_pr_list_local() {
    let dir = tempfile::tempdir().expect("a sandbox");
    let leaves = leaves();
    for (row, fields) in gea::cmd::schema::SCHEMA {
        if leaves.iter().any(|l| l == row) {
            continue;
        }
        let (leaf, flags) = row.split_once(" --").expect("a leaf and its flag");
        assert!(leaves.iter().any(|l| l == leaf), "{row}: {leaf} is not a command");
        let mut c = Command::new(env!("CARGO_BIN_EXE_gea"));
        c.current_dir(dir.path()).env("GEA_CONFIG_DIR", dir.path());
        c.args(leaf.split(' ')).arg(format!("--{flags}")).arg("--json");
        let out = c.output().expect("gea runs");
        let got: Vec<String> =
            String::from_utf8_lossy(&out.stdout).lines().map(str::to_owned).collect();
        let want: Vec<String> = fields.specs().iter().map(|s| s.name.to_owned()).collect();
        assert_eq!(got, want, "{row}");
    }
}
