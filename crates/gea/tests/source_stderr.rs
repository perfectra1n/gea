//! **Security.** Nothing writes to standard error past `gea::output::stderr`, which masks a
//! password typed on the command line however a message spells it (`output::hide_typed`).
//!
//! The scan reads gea's sources and those of the two library crates it runs (`gitea-core`,
//! `gea-raw`) as code: comments and the text of string literals are left out, so a URL in a
//! string does not hide the code after it and a word in a message is not taken for a call.
//! Reaching standard error is: naming `io::stderr`, `io::Stderr` or a `use` of either (renamed
//! or not), `eprint!`/`eprintln!`, `anstream::stderr`, and handing a child process gea's own
//! stderr with `Stdio::inherit`. Asking about it is not: `.is_terminal()`, `.as_fd()`, its width
//! and anstream's choice of colours, each judged where it is written, never for a whole line.
//! A `use` is read whole, across lines and `pub` or not, with the names it gives `std::io`. An
//! indicatif progress bar draws on the terminal itself, so its draw targets and labels count too.
//!
//! The places allowed are listed with why: the raw handle inside `output::stderr`, and git's
//! progress for `clone` and `fetch`, which is git's own text (see `context/git/cli.rs`).

use std::path::{Path, PathBuf};

/// `(file, function)`: the body of the function may name the raw handle.
const ALLOWED_FUNCTIONS: &[(&str, &str, &str)] = &[
    (
        "gea/src/cmd/support/transfer.rs",
        "pub fn for_transfer(",
        "the one progress bar, labelled through `bar_label`, which masks what was typed",
    ),
    ("gea/src/output/mod.rs", "fn raw_stderr()", "the one raw handle, which `stderr` wraps"),
    (
        "gitea-core/src/context/git/cli.rs",
        "fn exec(&self, argv: &[OsString], io: GitIo)",
        "git's own progress for clone and fetch, which it masks itself",
    ),
];

/// What may follow `io::stderr()` and still only ask about it.
const ASKS_AFTER: &[&str] = &[".is_terminal()", ".as_fd()"];

/// What may come before `io::stderr()` (or `std::io::stderr()`) and still only ask about it.
const ASKS_BEFORE: &[&str] = &["terminal_size_of(", "AutoStream::choice(&"];

/// `source` with comments removed and the text of every string and character literal blanked,
/// newlines kept, so a line of the result is the code of that line.
fn code_of(source: &str) -> String {
    let b = source.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    let blank = |out: &mut Vec<u8>, c: u8| out.push(if c == b'\n' { b'\n' } else { b' ' });
    while i < b.len() {
        let rest = &b[i..];
        if rest.starts_with(b"//") {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
        } else if rest.starts_with(b"/*") {
            let mut depth = 0;
            while i < b.len() {
                if b[i..].starts_with(b"/*") {
                    depth += 1;
                    i += 2;
                } else if b[i..].starts_with(b"*/") {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    blank(&mut out, b[i]);
                    i += 1;
                }
            }
        } else if let Some((open, hashes)) = raw_opening(rest) {
            out.extend_from_slice(&rest[..open]);
            i += open;
            let close: Vec<u8> =
                std::iter::once(b'"').chain(std::iter::repeat_n(b'#', hashes)).collect();
            while i < b.len() && !b[i..].starts_with(&close) {
                blank(&mut out, b[i]);
                i += 1;
            }
            out.extend_from_slice(&close);
            i += close.len();
        } else if b[i] == b'"' || rest.starts_with(b"b\"") {
            let open = if b[i] == b'"' { 1 } else { 2 };
            out.extend_from_slice(&rest[..open]);
            i += open;
            while i < b.len() && b[i] != b'"' {
                let width = if b[i] == b'\\' { 2 } else { 1 };
                for k in 0..width.min(b.len() - i) {
                    blank(&mut out, b[i + k]);
                }
                i += width;
            }
            out.push(b'"');
            i += 1;
        } else if b[i] == b'\''
            && let Some(len) = char_literal(rest)
        {
            out.push(b'\'');
            out.extend(std::iter::repeat_n(b' ', len - 2));
            out.push(b'\'');
            i += len;
        } else {
            // An identifier whole, so `br"…"` is told from a name ending in `br`.
            let word = rest.iter().take_while(|c| c.is_ascii_alphanumeric() || **c == b'_').count();
            let take = word.max(1);
            out.extend_from_slice(&rest[..take]);
            i += take;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A raw string's opening at the start of `rest` (`r"`, `r#"`, `br##"`): its length and the
/// number of `#`.
fn raw_opening(rest: &[u8]) -> Option<(usize, usize)> {
    let prefix = if rest.starts_with(b"br") {
        2
    } else if rest.starts_with(b"r") {
        1
    } else {
        0
    };
    if prefix == 0 {
        return None;
    }
    let hashes = rest[prefix..].iter().take_while(|&&c| c == b'#').count();
    (rest.get(prefix + hashes) == Some(&b'"')).then_some((prefix + hashes + 1, hashes))
}

/// The length of a character literal at the start of `rest`, or `None` for a lifetime.
fn char_literal(rest: &[u8]) -> Option<usize> {
    if rest.get(1) == Some(&b'\\') {
        let end = rest[2..].iter().position(|&c| c == b'\'')?;
        return Some(end + 3);
    }
    let text = std::str::from_utf8(&rest[1..rest.len().min(6)])
        .unwrap_or_else(|e| std::str::from_utf8(&rest[1..1 + e.valid_up_to()]).unwrap_or_default());
    let c = text.chars().next()?;
    (text[c.len_utf8()..].starts_with('\'')).then_some(c.len_utf8() + 2)
}

/// Each way a line of code reaches standard error, with where it starts. `aliases` are the
/// names `std::io` goes by in the file (`use std::io as sio`).
fn reaches(code: &str, aliases: &[String]) -> Vec<(usize, String)> {
    let mut found = Vec::new();
    for (at, _) in code.match_indices("io::stderr") {
        let after = &code[at + "io::stderr".len()..];
        let call = after.starts_with("()");
        let asks_after = call && ASKS_AFTER.iter().any(|a| after[2..].starts_with(a));
        let before = code[..at].trim_end_matches("std::");
        let asks_before = call && ASKS_BEFORE.iter().any(|b| before.ends_with(b));
        if !(asks_after || asks_before) {
            found.push((at, "io::stderr".to_owned()));
        }
    }
    let fixed = ["io::Stderr", "eprint", "anstream::stderr", "Stdio::inherit"];
    for pattern in fixed.iter().chain(INDICATIF) {
        found.extend(code.match_indices(pattern).map(|(at, _)| (at, (*pattern).to_owned())));
    }
    for alias in aliases {
        for pattern in [format!("{alias}::stderr"), format!("{alias}::Stderr")] {
            // `sio::stderr` is no alias's when it is `xsio::stderr`.
            let whole =
                |at: &usize| !code[..*at].ends_with(|c: char| c.is_alphanumeric() || c == '_');
            let at = code.match_indices(&pattern).map(|(at, _)| at).filter(whole);
            found.extend(at.map(|at| (at, pattern.clone())));
        }
    }
    found.sort_unstable();
    found.dedup_by_key(|(at, _)| *at);
    found
}

/// indicatif's ways to draw on the terminal, and to label what it draws.
const INDICATIF: &[&str] = &[
    "indicatif::ProgressBar::",
    "ProgressDrawTarget",
    "MultiProgress",
    ".set_message(",
    ".set_prefix(",
    ".with_message(",
    ".with_prefix(",
    ".println(",
];

/// Each `use` item in `code` (a file read by [`code_of`]), whitespace made single spaces, with
/// the line it starts on: across lines, `pub` or not.
fn use_items(code: &str) -> Vec<(usize, String)> {
    let mut items = Vec::new();
    for (at, _) in code.match_indices("use ") {
        let lead = &code[..at];
        let token_start =
            lead.is_empty() || lead.ends_with(|c: char| c.is_whitespace() || c == ')');
        let statement = lead.trim_end().rsplit(['\n', ';', '{', '}']).next().unwrap_or_default();
        let visibility = statement.trim();
        let starts = visibility.is_empty()
            || visibility == "pub"
            || (visibility.starts_with("pub(") && visibility.ends_with(')'));
        if !token_start || !starts {
            continue;
        }
        let Some(end) = code[at..].find(';') else { continue };
        let item = code[at..at + end].split_whitespace().collect::<Vec<_>>().join(" ");
        items.push((lead.matches('\n').count(), item));
    }
    items
}

/// What a `use` item does with `std::io`: whether it imports its stderr (by name, in a group,
/// or with `*`), and the names it gives `std::io` itself.
fn reads_use(item: &str) -> (bool, Vec<String>) {
    let squeezed: String = item.chars().filter(|c| !c.is_whitespace()).collect();
    let of_io = squeezed.contains("io::") || squeezed.contains("ioas") || squeezed.ends_with("io");
    let imports = of_io
        && (squeezed.contains("stderr")
            || squeezed.contains("Stderr")
            || squeezed.contains("io::*"));
    let mut aliases = Vec::new();
    let words: Vec<&str> =
        item.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == ':')).collect();
    for window in words.windows(3) {
        let named_io =
            window[0] == "io" || window[0].ends_with("::io") || (window[0] == "self" && of_io);
        if named_io && window[1] == "as" && !window[2].is_empty() {
            aliases.push(window[2].to_owned());
        }
    }
    (imports, aliases)
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("a source directory").flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Every place in `rel`'s `source` that reaches standard error past `output::stderr`.
fn offenders_in(rel: &str, source: &str) -> Vec<String> {
    // Whole files that are test modules.
    if rel.ends_with("/tests.rs") || rel.contains("_tests/") || rel.contains("/tests/") {
        return Vec::new();
    }
    let code = code_of(source);
    let lines: Vec<&str> = code.lines().collect();
    let mut offenders = Vec::new();
    let mut aliases = Vec::new();
    let mut importing = Vec::new();
    for (line, item) in use_items(&code) {
        let (imports, named) = reads_use(&item);
        if imports {
            importing.push(line);
        }
        aliases.extend(named);
    }
    let mut allowed_until: Option<usize> = None;
    for (n, line) in lines.iter().enumerate() {
        // A test module may print what it likes, and it comes last.
        let next = lines.get(n + 1).map_or("", |l| l.trim());
        if line.trim() == "#[cfg(test)]" && next.starts_with("mod ") && next.ends_with('{') {
            break;
        }
        if allowed_until.is_none()
            && let Some(_) = ALLOWED_FUNCTIONS
                .iter()
                .find(|(file, function, _)| rel == *file && line.contains(function))
        {
            let indent = line.len() - line.trim_start().len();
            let end = lines[n + 1..]
                .iter()
                .position(|l| l.len() - l.trim_start().len() == indent && l.trim() == "}")
                .map_or(lines.len(), |k| n + 1 + k);
            allowed_until = Some(end);
        }
        if allowed_until.is_some_and(|end| n <= end) {
            continue;
        }
        allowed_until = None;
        if importing.contains(&n) {
            offenders.push(format!("{rel}:{}: a use of std::io's stderr: {}", n + 1, line.trim()));
        }
        for (_, how) in reaches(line, &aliases) {
            offenders.push(format!("{rel}:{}: {how}: {}", n + 1, line.trim()));
        }
    }
    offenders
}

#[test]
fn nothing_writes_to_stderr_past_the_masking_writer() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("the crates directory");
    let mut offenders = Vec::new();
    let mut every_allowance_used = vec![false; ALLOWED_FUNCTIONS.len()];
    for krate in ["gea", "gitea-core", "gea-raw"] {
        let mut files = Vec::new();
        rust_files(&crates.join(krate).join("src"), &mut files);
        for path in files {
            let rel = path.strip_prefix(crates).expect("under crates").to_string_lossy();
            let rel = rel.replace('\\', "/");
            let source = std::fs::read_to_string(&path).expect("a source file");
            for (i, (file, function, _)) in ALLOWED_FUNCTIONS.iter().enumerate() {
                if rel == *file && source.contains(function) {
                    every_allowance_used[i] = true;
                }
            }
            offenders.extend(offenders_in(&rel, &source));
        }
    }
    assert!(
        offenders.is_empty(),
        "write to stderr through gea::output::stderr:\n{}",
        offenders.join("\n")
    );
    let stale: Vec<_> = ALLOWED_FUNCTIONS
        .iter()
        .zip(every_allowance_used)
        .filter(|(_, used)| !used)
        .map(|((file, function, _), _)| format!("{file}: {function}"))
        .collect();
    assert!(stale.is_empty(), "an allowance names nothing: {stale:?}");
}

/// Bug this prevents: the scan passing a write it should have caught, because a URL in a string
/// was read as a comment, a whole line was let off for one question it asks, or the handle came
/// in under another name.
#[test]
fn the_scan_reads_code_as_code() {
    let caught = |source: &str| !offenders_in("gea/src/x.rs", source).is_empty();
    assert!(caught("let u = \"https://h\"; let _ = writeln!(std::io::stderr(), \"x\");\n"));
    assert!(caught(
        "if std::io::stderr().is_terminal() { std::io::stderr().write_all(b\"x\"); }\n"
    ));
    assert!(caught("use std::io::{stderr as err, Write};\n"));
    assert!(caught("use std::io::stderr;\n"));
    assert!(caught("fn f(e: std::io::Stderr) {}\n"));
    assert!(caught("cmd.stderr(Stdio::inherit());\n"));
    assert!(caught("eprintln!(\"x\");\n"));
    assert!(caught("let s = r#\"a \" b\"#; let _ = anstream::stderr();\n"));
    assert!(caught("let c = '\"'; let _ = std::io::stderr();\n"));
    assert!(!caught("let tty = std::io::stderr().is_terminal();\n"));
    assert!(!caught("let w = terminal_size::terminal_size_of(std::io::stderr());\n"));
    assert!(!caught("// std::io::stderr() in a comment\nlet s = \"io::stderr()\";\n"));
    assert!(!caught("fn f<'a>(x: &'a str) -> &'a str { x }\n"));
    assert!(!caught("#[cfg(test)]\nmod tests {\n    fn t() { eprintln!(\"x\"); }\n}\n"));
}

/// Bug this prevents: the handle imported in a way a line at a time does not see: a `use` over
/// several lines, a `pub use`, a group, or `std::io` under another name.
#[test]
fn the_scan_reads_every_use_of_std_io() {
    let caught = |source: &str| !offenders_in("gea/src/x.rs", source).is_empty();
    assert!(caught("use std::io::{\n    self,\n    stderr,\n};\n"));
    assert!(caught("pub use std::io::stderr;\n"));
    assert!(caught("pub(crate) use std::{fs, io::{Stderr, Write}};\n"));
    assert!(caught("use std::io as sio;\nfn f() { let _ = sio::stderr(); }\n"));
    assert!(caught("use std::io::{self as sio, Write};\nfn f(e: sio::Stderr) {}\n"));
    assert!(caught("use std::io::*;\n"));
    assert!(!caught("use std::io::{self, Write};\nfn f() { let _ = crate::output::stderr(); }\n"));
    assert!(!caught("use crate::output::stderr;\n"));
}

/// Bug this prevents: a progress bar, which draws to the terminal itself, labelled past the
/// masking: indicatif's draw targets and labels are only for the one bar that masks its label.
#[test]
fn the_scan_knows_indicatif_draws_on_the_terminal() {
    let caught = |source: &str| !offenders_in("gea/src/x.rs", source).is_empty();
    assert!(caught("let b = indicatif::ProgressBar::new(1);\n"));
    assert!(caught("b.set_message(name);\n"));
    assert!(caught("let t = ProgressDrawTarget::stderr();\n"));
    assert!(caught("let m = indicatif::MultiProgress::new();\n"));
}
