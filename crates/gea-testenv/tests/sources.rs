//! A scan for tests that start git or gea without [`gea_testenv::command`], and a check that the
//! helper knows every variable git does.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Programs that start others, or are git or gea, and so get no variables they should not have.
/// Matched by the name a path ends in, so `/bin/sh` and `/usr/bin/git` are them too.
const PROGRAMS: [&str; 6] = ["git", "gea", "sh", "bash", "env", "xargs"];

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Whether `source` names clap's `Command` as `Command`, and not the standard library's: there a
/// bare `Command::new("gea")` builds a command line's definition and starts nothing.
fn clap_is_command(source: &str) -> bool {
    let imports = |line: &str, from: &str| {
        let line = line.trim_start();
        line.starts_with(&format!("use {from}")) && line.contains("Command")
    };
    source.lines().any(|line| imports(line, "clap::"))
        && !source.lines().any(|line| imports(line, "std::process::"))
}

/// Whether `line` starts one of [`PROGRAMS`], or something it does not name on the spot, which may
/// be gea. A program named there that starts nothing else (`curl`, `head`) needs no helper. With
/// `clap`, a bare `Command` is clap's ([`clap_is_command`]).
fn starts_past_the_helper(line: &str, clap: bool) -> bool {
    let line = line.trim_start();
    if line.starts_with("//") {
        return false;
    }
    // A string literal naming a program that is none of them.
    let named_elsewhere = |rest: &str| {
        let Some(literal) = rest.strip_prefix('"').and_then(|r| r.split('"').next()) else {
            return false;
        };
        let program = literal.rsplit(['/', '\\']).next().unwrap_or(literal);
        let program = program.strip_suffix(".exe").unwrap_or(program);
        !PROGRAMS.contains(&program)
    };
    // A definition of clap's starts nothing; an `ExecCommand` runs in the container.
    let line = line.replace("clap::Command::new(", "").replace("ExecCommand", "");
    let mut pieces = line.split("Command::new(");
    let mut before = pieces.next().unwrap_or("");
    let mut starts = false;
    for rest in pieces {
        let bare = !before.ends_with(':') && !before.ends_with("Std");
        starts |= !(clap && bare) && !named_elsewhere(rest);
        before = rest;
    }
    starts || line.contains("Command::cargo_bin(") || line.contains("cargo_bin_cmd!(")
}

/// Whether `line` is an attribute that keeps what follows to test builds.
fn is_test_cfg(line: &str) -> bool {
    let line: String = line.chars().filter(|c| !c.is_whitespace()).collect();
    ["#[cfg(test)]", "#[cfg(all(test", "#[cfg(any(test"].iter().any(|cfg| line.starts_with(cfg))
}

/// Whether `line` may stand between an attribute and the item it is on: another attribute, a
/// comment, or nothing.
fn between_attribute_and_item(line: &str) -> bool {
    let line = line.trim_start();
    line.is_empty() || line.starts_with("#[") || line.starts_with("//")
}

/// The name of the module `line` declares, and whether it is declared here (`{`) rather than in a
/// file of its own (`;`), whatever its visibility.
fn module_declared(line: &str) -> Option<(&str, bool)> {
    let mut rest = line.trim_start();
    if let Some(after) = rest.strip_prefix("pub") {
        rest = after.trim_start();
        if rest.starts_with('(') {
            rest = rest.split_once(')')?.1.trim_start();
        }
    }
    let rest = rest.strip_prefix("mod ")?.trim();
    if let Some(name) = rest.strip_suffix(';') {
        Some((name.trim(), false))
    } else {
        rest.strip_suffix('{').map(|name| (name.trim(), true))
    }
}

/// The `#[path = "…"]` among the attribute lines before a module, if any.
fn path_attribute(attributes: &[&str]) -> Option<String> {
    attributes.iter().find_map(|line| {
        let rest = line.trim_start().strip_prefix("#[path")?.trim_start().strip_prefix('=')?;
        Some(rest.trim().strip_suffix(']')?.trim().trim_matches('"').to_owned())
    })
}

/// The files of the modules `file` declares with `mod x;`: with whether each is declared behind a
/// test-only attribute.
fn declared_files(file: &Path, source: &str) -> Vec<(PathBuf, bool)> {
    let dir = file.parent().unwrap_or(Path::new(""));
    let stem = file.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    // `lib.rs`, `main.rs` and `mod.rs` keep their modules beside them; `a.rs` keeps them in `a/`.
    let children =
        if ["lib", "main", "mod"].contains(&stem) { dir.to_owned() } else { dir.join(stem) };
    let mut attributes: Vec<&str> = Vec::new();
    let mut out = Vec::new();
    for line in source.lines() {
        if between_attribute_and_item(line) {
            attributes.push(line);
            continue;
        }
        if let Some((name, false)) = module_declared(line) {
            let test_only = attributes.iter().any(|a| is_test_cfg(a));
            let found = match path_attribute(&attributes) {
                Some(path) => vec![dir.join(path)],
                None => {
                    vec![children.join(format!("{name}.rs")), children.join(name).join("mod.rs")]
                }
            };
            out.extend(found.into_iter().map(|path| (path, test_only)));
        }
        attributes.clear();
    }
    out
}

/// The lines of `source`, numbered from 1, that only a test build has: all of a file of tests
/// (`whole`), and what follows the test-only module that ends another.
fn test_lines(path: &Path, source: &str, whole: bool) -> Vec<(usize, String)> {
    let tests_only = whole
        || path.components().any(|part| {
            let part = part.as_os_str().to_string_lossy();
            part == "tests" || part.ends_with("tests.rs") || part.ends_with("_tests")
        })
        || path.components().any(|part| part.as_os_str() == "gea-itest");
    let mut inside = tests_only;
    // Held across the attributes that follow a test-only one, up to the item they all belong to.
    let mut attribute = false;
    let mut out = Vec::new();
    for (n, line) in source.lines().enumerate() {
        inside |= attribute && module_declared(line).is_some_and(|(_, here)| here);
        attribute = is_test_cfg(line) || (attribute && between_attribute_and_item(line));
        if inside {
            out.push((n + 1, line.to_owned()));
        }
    }
    out
}

/// Of `files`, those only a test build compiles: declared behind a test-only attribute, or
/// declared by one of them.
fn test_only_files(files: &[PathBuf]) -> BTreeSet<PathBuf> {
    let declared: Vec<(PathBuf, Vec<(PathBuf, bool)>)> = files
        .iter()
        .map(|file| {
            let source = std::fs::read_to_string(file).expect("a readable source");
            (file.clone(), declared_files(file, &source))
        })
        .collect();
    let mut found = BTreeSet::new();
    loop {
        let before = found.len();
        for (file, children) in &declared {
            let all = found.contains(file);
            for (child, test_only) in children {
                if (all || *test_only) && child.exists() {
                    found.insert(child.clone());
                }
            }
        }
        if found.len() == before {
            return found;
        }
    }
}

#[test]
fn every_test_starts_git_and_gea_through_the_helper() {
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    let crates = here.join("..").canonicalize().expect("the crates");
    let mut files = Vec::new();
    for entry in std::fs::read_dir(&crates).expect("the crates").flatten() {
        if entry.file_name() != "gea-testenv" {
            rust_files(&entry.path().join("tests"), &mut files);
            rust_files(&entry.path().join("src"), &mut files);
        }
    }
    let whole = test_only_files(&files);
    assert!(
        whole.iter().any(|f| f.ends_with("gea/src/cmd/support/testing.rs")),
        "the scan no longer follows `#[cfg(test)] pub mod testing;`: {whole:?}"
    );

    let (mut found, mut with_tests) = (Vec::new(), 0);
    for file in files {
        // Its `Command` is the text of one, for a message.
        if file.ends_with("gitea-core/src/error/render.rs") {
            continue;
        }
        let source = std::fs::read_to_string(&file).expect("a readable source");
        let inside = file.strip_prefix(&crates).expect("inside");
        let lines = test_lines(inside, &source, whole.contains(&file));
        let clap = clap_is_command(&source);
        with_tests += usize::from(!lines.is_empty());
        for (n, line) in lines {
            if starts_past_the_helper(&line, clap) {
                found.push(format!("{}:{n}: {}", file.display(), line.trim()));
            }
        }
    }
    assert!(with_tests > 150, "the scan found only {with_tests} files with tests");
    assert!(found.is_empty(), "start it with `gea_testenv::command`:\n{}", found.join("\n"));
}

#[test]
fn the_scan_knows_the_ways_to_start_a_program() {
    for bad in [
        r#"Command::new("git")"#,
        r#"Command::new("/usr/bin/git")"#,
        r#"Command::new("/bin/sh").arg("-c")"#,
        r#"Command::new("gea")"#,
        r#"Command::new("target/debug/gea.exe")"#,
        r#"std::process::Command::new("sh").args(["-c", &line])"#,
        "let mut gea = Command::new(&exe)",
        r#"Command::new(env!("CARGO_BIN_EXE_gea"))"#,
        "StdCommand::new(gea_bin())",
        r#"Command::cargo_bin("gea")"#,
        r#"assert_cmd::cargo::cargo_bin_cmd!("gea")"#,
    ] {
        assert!(starts_past_the_helper(bad, false), "{bad}");
    }
    for good in [
        r#"Command::new("curl")"#,
        r#"Command::new("/usr/bin/curl")"#,
        r#"Command::new("gitk")"#,
        r#"clap::Command::new("t")"#,
        r#"clap::Command::new("gea")"#,
        r#"gea_testenv::command(&exe)"#,
        r#"// Command::new("git")"#,
        ".exec(ExecCommand::new(cmd))",
    ] {
        assert!(!starts_past_the_helper(good, false), "{good}");
    }
    // Where `Command` is clap's, a bare one is a definition; a path to the standard library's
    // is still a process.
    assert!(!starts_past_the_helper(r#"Command::new("gea").subcommand(x)"#, true));
    assert!(starts_past_the_helper(r#"std::process::Command::new("gea")"#, true));
    assert!(starts_past_the_helper(r#"StdCommand::new("git")"#, true));
    assert!(clap_is_command("use clap::{Arg, Command};\n"));
    assert!(!clap_is_command("use clap::Command;\nuse std::process::Command as P;\n"));
    assert!(!clap_is_command("use std::process::Command;\n"));
}

#[test]
fn the_scan_finds_every_shape_of_test_module() {
    let of = |path: &str, source: &str| test_lines(Path::new(path), source, false).len();
    let body = "    fn t() {}\n}\n";
    for (shape, head) in [
        ("plain", "#[cfg(test)]\nmod tests {\n"),
        ("public", "#[cfg(test)]\npub mod tests {\n"),
        ("crate-public", "#[cfg(test)]\npub(crate) mod tests {\n"),
        ("indented", "    #[cfg(test)]\n    mod tests {\n"),
        ("more attributes", "#[cfg(test)]\n#[allow(dead_code)]\n// a note\nmod tests {\n"),
        ("any", "#[cfg(any(test, feature = \"x\"))]\nmod tests {\n"),
        ("all", "#[cfg(all(test, unix))]\nmod tests {\n"),
    ] {
        let source = format!("fn run() {{}}\n{head}{body}");
        // From the module's own line to the end.
        assert_eq!(of("gea/src/a.rs", &source), 3, "{shape}: {source}");
    }
    assert_eq!(of("gea/src/a.rs", "fn run() {}\n#[cfg(unix)]\nmod tests {\n}\n"), 0);
    assert_eq!(of("gea/src/a.rs", "#[cfg(test)]\nfn helper() {}\nmod tests {\n}\n"), 0);
    assert_eq!(of("gea/tests/a.rs", "fn run() {}\n"), 1);
    assert_eq!(test_lines(Path::new("gea/src/b.rs"), "fn x() {}\n", true).len(), 1);

    // A module in a file of its own, behind the attribute, is all test code, and so is what it
    // declares in turn; one declared without it is not.
    let dir = tempfile::tempdir().expect("a scratch directory");
    let src = dir.path().join("src");
    std::fs::create_dir_all(src.join("cmd/helpers")).expect("directories");
    let write = |path: &str, text: &str| std::fs::write(src.join(path), text).expect("a source");
    write("lib.rs", "pub mod cmd;\n#[cfg(test)]\n#[allow(unused)]\npub(crate) mod testing;\n");
    write("cmd.rs", "#[cfg(any(test, doc))]\nmod helpers;\nmod shipped;\n");
    write("cmd/helpers/mod.rs", "mod deeper;\n");
    write("cmd/helpers/deeper.rs", "");
    write("cmd/shipped.rs", "");
    write("testing.rs", "#[path = \"elsewhere.rs\"]\nmod moved;\n");
    write("elsewhere.rs", "");
    let mut files = Vec::new();
    rust_files(&src, &mut files);
    let found: Vec<String> = test_only_files(&files)
        .iter()
        .map(|f| f.strip_prefix(&src).expect("inside").display().to_string())
        .collect();
    assert_eq!(
        found,
        ["cmd/helpers/deeper.rs", "cmd/helpers/mod.rs", "elsewhere.rs", "testing.rs"],
        "{found:?}"
    );
}

/// A variable a newer git adds is reported here rather than let through.
#[test]
fn every_variable_git_calls_local_is_taken_away() {
    let out =
        gea_testenv::git().args(["rev-parse", "--local-env-vars"]).output().expect("git runs");
    assert!(out.status.success());
    let all = String::from_utf8(out.stdout).expect("names");
    let missing: Vec<&str> =
        all.lines().filter(|var| !gea_testenv::REPOSITORY_VARS.contains(var)).collect();
    assert!(missing.is_empty(), "add {missing:?} to REPOSITORY_VARS");
}
