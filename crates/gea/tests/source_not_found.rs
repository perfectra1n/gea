//! A source scan for "did the server answer not found" decided by matching the 404 `ErrorKind`s
//! by hand.
//!
//! `gitea_core::Error::not_found` is the one place that reads a 404: it names the case
//! (`NotFound::{Object, Unprobed, Repository, Route}`), and `is_not_found` / `answered_not_found`
//! are its two common readings. A command that matches `ResourceNotFound { .. }`,
//! `RepoNotFound { .. }` or `RouteNotFound { .. }` itself picks its own subset of the shapes, and
//! the copies drift apart: that is how five slightly different predicates came to exist.
//!
//! The rule, for the `gea` crate's shipping code (test modules are exempt, since they assert on
//! the kind a command returned): no pattern on those three variants. Building one (`Error::new(
//! ErrorKind::ResourceNotFound { kind, id, .. })` with its fields) is not a pattern and is fine.
//! A match that means it anyway is marked with an `// allow(not-found-match): <why>` comment on
//! the line before.

use std::path::{Path, PathBuf};

const ALLOW: &str = "// allow(not-found-match):";
const VARIANTS: [&str; 3] = ["ResourceNotFound", "RepoNotFound", "RouteNotFound"];

/// The source before its inline test module (`#[cfg(test)] mod NAME {`): what ships. A
/// declaration of a test module in its own file (`#[cfg(test)] mod tests;`) is not the end of
/// what ships, so the scan goes on past it; the file it names is skipped as a test file.
fn shipping(src: &str) -> &str {
    let mut at = 0;
    for line in src.split_inclusive('\n') {
        if line.trim() == "#[cfg(test)]" && opens_a_block(&src[at + line.len()..]) {
            return &src[..at];
        }
        at += line.len();
    }
    src
}

/// Whether `rest` starts (after whitespace) with `mod NAME {`, an inline module, rather than
/// `mod NAME;`, a declaration.
fn opens_a_block(rest: &str) -> bool {
    let Some(after) = rest.trim_start().strip_prefix("mod ") else { return false };
    let after = after.trim_start();
    let name_len = after.find(|c: char| !(c.is_alphanumeric() || c == '_')).unwrap_or(after.len());
    name_len > 0 && after[name_len..].trim_start().starts_with('{')
}

/// The 1-based lines of `src` holding a pattern on one of [`VARIANTS`]: the variant's name, then
/// braces whose contents end in `..` (a constructor names every field it sets, a pattern ends
/// in `..`).
fn hand_matches(src: &str) -> Vec<usize> {
    let code = shipping(src);
    let lines: Vec<&str> = code.lines().collect();
    let mut found = Vec::new();
    for variant in VARIANTS {
        for (at, _) in code.match_indices(variant) {
            let rest = code[at + variant.len()..].trim_start();
            let Some(inner) = rest.strip_prefix('{') else { continue };
            let Some(close) = inner.find('}') else { continue };
            if !inner[..close].trim_end().ends_with("..") {
                continue;
            }
            let line = code[..at].matches('\n').count();
            let allowed =
                line.checked_sub(1).is_some_and(|p| lines[p].trim_start().starts_with(ALLOW));
            if !allowed {
                found.push(line + 1);
            }
        }
    }
    found.sort_unstable();
    found
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if path.is_dir() {
            if name != "generated" && name != "tests" && name != "snapshots" {
                rust_files(&path, out);
            }
        } else if path.extension().is_some_and(|e| e == "rs") && name != "tests.rs" {
            out.push(path);
        }
    }
}

/// Bug this prevents: a command deciding "the server answered not found" with its own match on
/// the 404 kinds, which drifts from every other command's. It goes through `Error::not_found`.
#[test]
fn no_command_matches_the_not_found_kinds_by_hand() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&src, &mut files);
    assert!(files.len() > 100, "the scan found only {} files under {}", files.len(), src.display());
    let mut bad = Vec::new();
    for file in &files {
        let text = std::fs::read_to_string(file).expect("readable source");
        for line in hand_matches(&text) {
            bad.push(format!("{}:{line}", file.display()));
        }
    }
    assert!(
        bad.is_empty(),
        "these lines match a 404 ErrorKind by hand; read it with `err.not_found()` (`NotFound::…`), \
         `err.is_not_found()` or `err.answered_not_found()` instead (or mark a meant one \
         `{ALLOW} <why>`):\n{}",
        bad.join("\n")
    );
}

/// Bug this prevents: a file that declares a test module in its own file near the top
/// (`#[cfg(test)] mod tests;`) cut there, so every line after it went unscanned. Only an inline
/// test module ends what ships.
#[test]
fn a_test_module_declaration_does_not_end_the_scan() {
    let fixture = [
        "#[cfg(test)]",                                                                 // 1
        "mod x;",                                                                       // 2
        "fn f(e: &Error) -> bool {",                                                    // 3
        "    matches!(e.kind(), ErrorKind::ResourceNotFound { .. })", // 4: a match
        "}",                                                          // 5
        "#[cfg(test)]",                                               // 6
        "mod tests {",                                                // 7
        "    fn t(e: &Error) { matches!(e.kind(), ErrorKind::RouteNotFound { .. }); }", // 8
        "}",                                                          // 9
    ]
    .join("\n");
    assert_eq!(hand_matches(&fixture), [4]);
}

/// The scan fires on the shapes it exists for and on nothing else.
#[test]
fn the_scan_tells_a_hand_match_from_a_construction() {
    let fixture = [
        "fn f(e: &Error) -> bool {",                                  // 1
        "    matches!(e.kind(), ErrorKind::ResourceNotFound { .. })", // 2: a match
        "}",                                                          // 3
        "fn g(e: &Error) -> bool {",                                  // 4
        "    matches!(e.kind(), ErrorKind::RepoNotFound { probed: false, .. })", // 5: a match
        "}",                                                          // 6
        "fn h() -> Error {",                                          // 7
        "    Error::new(ErrorKind::ResourceNotFound { kind, id, slug: None, org: None, server_message: None })", // 8
        "}",                                                            // 9
        "fn i(e: &Error) -> bool {",                                    // 10
        "    // allow(not-found-match): the one place that classifies", // 11
        "    matches!(e.kind(), ErrorKind::RouteNotFound { .. })",      // 12
        "}",                                                            // 13
        "#[cfg(test)]",                                                 // 14
        "mod tests {",                                                  // 15
        "    fn t(e: &Error) { assert!(matches!(e.kind(), ErrorKind::RouteNotFound { .. })) }", // 16
        "}", // 17
    ]
    .join("\n");
    assert_eq!(hand_matches(&fixture), [2, 5]);
}
