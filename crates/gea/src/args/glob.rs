//! A path pattern, as `--path` and `--exclude` take it.

use std::fmt;
use std::str::FromStr;

use super::Refusal;
use crate::cmd::support::glob::{Glob, Separator};

/// The characters that make a pattern a glob rather than a name.
const GLOB_META: &[char] = &['*', '?', '[', '{'];

/// A file path pattern, in one of three shapes, told apart by how it is written:
///
/// * a **name** (`src/main.rs`, `docs`) matches that path, and everything under it when it is a
///   directory, as a git pathspec does;
/// * a **directory** (`docs/`, with the trailing slash) matches only what is under it;
/// * a **glob** (anything with `* ? [ {`) matches the whole path, `*` stopping at `/` and `**`
///   crossing it (`src/**/mod.rs`); a glob with no `/` in it matches the file name at any
///   depth, as `.gitignore` reads one, so `*.rs` is every Rust file. A glob that matches a
///   directory matches everything under it, as a name does (`packages/*` is every file in every
///   package); with a trailing slash (`packages/*/`) it matches only directories.
#[derive(Debug, Clone)]
pub struct PathGlob {
    raw: String,
    shape: Shape,
}

#[derive(Debug, Clone)]
enum Shape {
    Name(String),
    Dir(String),
    /// `literal` is the pattern as written, which also matches as a name: a path such as
    /// `app/[id]/page.tsx` contains glob characters and is still somebody's file.
    Glob {
        glob: Glob,
        literal: String,
        file_name_only: bool,
        /// Written with a trailing `/`: only a directory, never the path itself, matches.
        dir_only: bool,
    },
}

impl PathGlob {
    /// Whether `path` (repository-relative, `/`-separated) matches.
    pub fn matches(&self, path: &str) -> bool {
        match &self.shape {
            Shape::Name(name) => named(path, name),
            Shape::Dir(dir) => path.starts_with(dir.as_str()),
            Shape::Glob { glob, literal, file_name_only, dir_only } => {
                if named(path, literal) {
                    return true;
                }
                // The directories above `path`, then `path` itself unless only a directory may
                // match: a glob matching any of them matches `path`.
                let dirs = path.match_indices('/').map(|(i, _)| &path[..i]);
                let own = (!*dir_only).then_some(path);
                dirs.chain(own).any(|candidate| {
                    let subject = if *file_name_only {
                        candidate.rsplit('/').next().unwrap_or(candidate)
                    } else {
                        candidate
                    };
                    (*file_name_only && subject == literal)
                        || glob.matches(subject, Separator::Slash)
                })
            }
        }
    }
}

/// `path` is `name`, or under the directory `name`.
fn named(path: &str, name: &str) -> bool {
    path == name || path.strip_prefix(name).is_some_and(|rest| rest.starts_with('/'))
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
            // As a name, `app/[id]/` is the directory `app/[id]`; as a glob, `packages/*/` is
            // `packages/*` matched against directories only.
            let bare = pattern.trim_end_matches('/');
            let glob = Glob::new(bare)
                .map_err(|why| Refusal::new(format!("{raw:?} is not a glob: {why}")))?;
            Shape::Glob {
                glob,
                literal: bare.to_owned(),
                file_name_only: !bare.contains('/'),
                dir_only: bare.len() < pattern.len(),
            }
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

    /// Bug this prevents: `packages/*/` matching nothing, since no path ends in `/`.
    #[test]
    fn a_glob_matching_a_directory_matches_what_is_under_it() {
        assert!(glob("packages/*/").matches("packages/a/src/x.rs"));
        assert!(!glob("packages/*/").matches("packages/README.md"), "a file is no directory");
        assert!(glob("packages/*").matches("packages/a/src/x.rs"));
        assert!(glob("packages/*").matches("packages/README.md"));
        assert!(glob("build*/").matches("src/build-out/x.o"), "a name glob at any depth");
        assert!(!glob("build*/").matches("src/build.rs"));
        assert!(!glob("src/*.rs").matches("lib/src/a.rs"), "a path glob is from the root");
    }

    #[test]
    fn empty_and_broken_patterns_are_refused() {
        assert!("".parse::<PathGlob>().is_err());
        assert!("/".parse::<PathGlob>().is_err());
        assert!("[a".parse::<PathGlob>().is_err());
    }

    /// A path with glob characters in its name (Next.js routes) still matches itself, and
    /// everything under it, as well as what the glob reads.
    #[test]
    fn a_glob_also_matches_literally() {
        let route: PathGlob = "app/[id]/page.tsx".parse().unwrap();
        assert!(route.matches("app/[id]/page.tsx"));
        assert!(route.matches("app/i/page.tsx"), "the class still reads as one");
        assert!(!route.matches("app/x/page.tsx"));
        let dir: PathGlob = "app/[id]".parse().unwrap();
        assert!(dir.matches("app/[id]/page.tsx"));
        let dir: PathGlob = "app/[id]/".parse().unwrap();
        assert!(dir.matches("app/[id]/page.tsx"), "the directory form, trailing slash and all");
        let file: PathGlob = "[slug].tsx".parse().unwrap();
        assert!(file.matches("pages/blog/[slug].tsx"), "a file name at any depth");
        assert!(file.matches("pages/s.tsx"), "and still the glob");
    }
}
