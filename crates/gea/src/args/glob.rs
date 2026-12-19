//! A path pattern, as `--path` and `--exclude` take it.

use std::fmt;
use std::str::FromStr;

use globset::{GlobBuilder, GlobMatcher};

use super::Refusal;

/// The characters that make a pattern a glob rather than a name.
const GLOB_META: &[char] = &['*', '?', '[', '{'];

/// A file path pattern, in one of three shapes, told apart by how it is written:
///
/// * a **name** (`src/main.rs`, `docs`) matches that path, and everything under it when it is a
///   directory, as a git pathspec does;
/// * a **directory** (`docs/`, with the trailing slash) matches only what is under it;
/// * a **glob** (anything with `* ? [ {`) matches the whole path, `*` stopping at `/` and `**`
///   crossing it (`src/**/mod.rs`); a glob with no `/` in it matches the file name at any
///   depth, as `.gitignore` reads one, so `*.rs` is every Rust file.
#[derive(Debug, Clone)]
pub struct PathGlob {
    raw: String,
    shape: Shape,
}

#[derive(Debug, Clone)]
enum Shape {
    Name(String),
    Dir(String),
    Glob { matcher: GlobMatcher, file_name_only: bool },
}

impl PathGlob {
    /// Whether `path` (repository-relative, `/`-separated) matches.
    pub fn matches(&self, path: &str) -> bool {
        match &self.shape {
            Shape::Name(name) => {
                path == name
                    || path.strip_prefix(name.as_str()).is_some_and(|rest| rest.starts_with('/'))
            }
            Shape::Dir(dir) => path.starts_with(dir.as_str()),
            Shape::Glob { matcher, file_name_only } => {
                let subject =
                    if *file_name_only { path.rsplit('/').next().unwrap_or(path) } else { path };
                matcher.is_match(subject)
            }
        }
    }
}

impl FromStr for PathGlob {
    type Err = Refusal;

    fn from_str(raw: &str) -> Result<Self, Refusal> {
        // A leading `./` or `/` names the repository root, which every path is relative to.
        let pattern = raw.trim_start_matches("./").trim_start_matches('/');
        if pattern.is_empty() {
            return Err(Refusal::new(
                "the path pattern is empty; pass a file, a directory/ or a glob such as '*.rs'",
            ));
        }
        let shape = if pattern.contains(GLOB_META) {
            let glob = GlobBuilder::new(pattern)
                .literal_separator(true)
                .build()
                .map_err(|e| Refusal::new(format!("{raw:?} is not a glob: {}", e.kind())))?;
            Shape::Glob { matcher: glob.compile_matcher(), file_name_only: !pattern.contains('/') }
        } else if pattern.ends_with('/') {
            Shape::Dir(pattern.to_owned())
        } else {
            Shape::Name(pattern.to_owned())
        };
        Ok(Self { raw: raw.to_owned(), shape })
    }
}

impl fmt::Display for PathGlob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.raw)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn glob(s: &str) -> PathGlob {
        s.parse().unwrap_or_else(|e| panic!("{s}: {e:?}"))
    }

    #[test]
    fn a_name_matches_the_file_and_what_is_under_it() {
        assert!(glob("a.rs").matches("a.rs"));
        assert!(!glob("a.rs").matches("src/a.rs"), "a name is a path from the root");
        assert!(glob("docs").matches("docs/x.md"));
        assert!(!glob("doc").matches("docs/x.md"), "a prefix of a name is not the name");
        assert!(glob("./src/main.rs").matches("src/main.rs"));
    }

    #[test]
    fn a_trailing_slash_is_a_directory() {
        assert!(glob("docs/").matches("docs/a/b.md"));
        assert!(!glob("docs/").matches("docs"));
    }

    #[test]
    fn a_glob_without_a_slash_matches_the_file_name_and_with_one_the_path() {
        assert!(glob("*.rs").matches("a.rs"));
        assert!(glob("*.rs").matches("src/deep/a.rs"));
        assert!(!glob("src/*.rs").matches("src/deep/a.rs"), "* stops at /");
        assert!(glob("src/**/mod.rs").matches("src/a/b/mod.rs"));
        assert!(glob("{a,b}.txt").matches("dir/b.txt"));
    }

    #[test]
    fn empty_and_broken_patterns_are_refused() {
        assert!("".parse::<PathGlob>().is_err());
        assert!("/".parse::<PathGlob>().is_err());
        assert!("[a".parse::<PathGlob>().is_err());
    }
}
