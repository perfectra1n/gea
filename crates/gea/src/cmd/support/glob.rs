//! Shell-style globs: `*`, `**`, `?`, `[a-z]`, `[!a-z]` (`[^a-z]` too, except in a status
//! context), `{a,b}` and `\` escapes.
//!
//! Hand-written instead of the `globset` crate, which brought the whole `regex` engine into the
//! release binary (about 400 KiB) for patterns this short. It is the one glob matcher in gea;
//! each use names its [`Dialect`], which decides whether `/` is special and what `[^…]` means:
//!
//! * `pr diff --path/--exclude` matches **paths**, as git does: `*`, `?` and a class stop at
//!   `/`, `**` crosses it (`src/**/mod.rs` matches `src/mod.rs` too), and `[^a]` negates —
//!   [`Dialect::PATH`];
//! * `release download -p` and `issue attachment download -p` match one **name**, which has no
//!   separator to be special about, with a path's classes (`[^a]` negates) — [`Dialect::NAME`];
//! * a branch protection's required status checks match **contexts** the way Gitea does (gobwas
//!   glob): no separators, so `ci/*` matches `ci/a/b`, and only `!` negates a class, `^` being
//!   one of its characters — [`Dialect::CONTEXT`].
//!
//! Matching is memoised over (pattern position, text position), so it is linear in the product
//! of the two lengths, never exponential, whatever the pattern (`*a*a*a*b`).

/// How a glob is read: whether `/` is special, and whether `[^…]` negates a class. Only the three
/// dialects gea has a use for can be named, so no caller can pair a separator with the wrong
/// class rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Dialect {
    /// `*`, `?` and classes never match `/`, and `**` does.
    slash: bool,
    /// `[^a]` is `[!a]`, as git and a shell read it; otherwise `^` is a member, as gobwas reads it.
    caret_negates: bool,
}

impl Dialect {
    /// A path, as git reads a pathspec glob.
    pub const PATH: Self = Self { slash: true, caret_negates: true };
    /// One name (an asset, an attachment): no separator, a path's classes.
    pub const NAME: Self = Self { slash: false, caret_negates: true };
    /// A status context, as Gitea's gobwas glob reads a required check.
    pub const CONTEXT: Self = Self { slash: false, caret_negates: false };
}

/// The characters that make a pattern a glob rather than a name.
const META: &[char] = &['*', '?', '[', '{'];

/// Whether `pattern` has a wildcard, a class or braces in it: a glob, where a pattern without
/// any is a name.
pub fn is_glob(pattern: &str) -> bool {
    pattern.contains(META)
}

/// One piece of a compiled pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Literal(char),
    /// `?`.
    One,
    /// `*`.
    Star,
    /// `**`, alone or between separators.
    Globstar,
    /// `**/`: nothing, or any run of whole directories (in a context, `**` then `/`).
    Dirs,
    /// `[...]`: inclusive ranges, negated with `!`, or with `^` in a path only.
    Class {
        negated: bool,
        /// It began with `^`, which negates it in a path; Gitea's gobwas glob negates only with
        /// `!`, so in a context the `^` is one of its characters instead.
        caret: bool,
        ranges: Vec<(char, char)>,
    },
}

/// The most alternatives `{a,b}` may expand to, so a pattern cannot ask for millions.
const MAX_ALTERNATIVES: usize = 256;

/// A compiled glob: one token sequence per brace alternative.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Glob {
    alternatives: Vec<Vec<Token>>,
}

impl Glob {
    /// Compile `pattern`, or say what is wrong with it: an unclosed `[` or `{`, a trailing `\`,
    /// or too many brace alternatives.
    pub fn new(pattern: &str) -> Result<Self, String> {
        let alternatives =
            expand(pattern)?.iter().map(|one| tokens(one)).collect::<Result<Vec<_>, _>>()?;
        Ok(Self { alternatives })
    }

    /// Whether the whole of `text` matches.
    pub fn matches(&self, text: &str, dialect: Dialect) -> bool {
        let text: Vec<char> = text.chars().collect();
        self.alternatives.iter().any(|tokens| Matcher::new(tokens, &text, dialect).run())
    }
}

/// `{a,b}` expanded into every combination, nested braces included; `\{` stays literal. For a
/// caller that treats each alternative by its own shape (whether it has a `/`, say).
pub fn expand(pattern: &str) -> Result<Vec<String>, String> {
    let chars: Vec<char> = pattern.chars().collect();
    let Some((open, close)) = outer_braces(&chars)? else { return Ok(vec![pattern.to_owned()]) };
    let prefix: String = chars[..open].iter().collect();
    let suffix: String = chars[close + 1..].iter().collect();
    let mut out = Vec::new();
    for choice in split_top_level(&chars[open + 1..close]) {
        for rest in expand(&format!("{prefix}{choice}{suffix}"))? {
            out.push(rest);
            if out.len() > MAX_ALTERNATIVES {
                return Err(format!(
                    "{pattern:?} expands to more than {MAX_ALTERNATIVES} patterns"
                ));
            }
        }
    }
    Ok(out)
}

/// The first top-level `{`, and its matching `}`, skipping escapes and classes.
fn outer_braces(chars: &[char]) -> Result<Option<(usize, usize)>, String> {
    let mut i = 0;
    let mut open = None;
    let mut depth = 0usize;
    while i < chars.len() {
        match chars[i] {
            '\\' => i += 1,
            '[' => i = class_end(chars, i).unwrap_or(i),
            '{' => {
                if depth == 0 {
                    open = Some(i);
                }
                depth += 1;
            }
            '}' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    return Ok(open.map(|o| (o, i)));
                }
            }
            _ => {}
        }
        i += 1;
    }
    if depth > 0 {
        let raw: String = chars.iter().collect();
        return Err(format!("{raw:?} has a '{{' with no '}}'"));
    }
    Ok(None)
}

/// The text between braces, split at its top-level commas: not one escaped, inside nested
/// braces, or inside a `[...]` class, which is copied whole.
fn split_top_level(inner: &[char]) -> Vec<String> {
    let mut parts = vec![String::new()];
    let mut depth = 0usize;
    let mut i = 0;
    while i < inner.len() {
        let c = inner[i];
        let mut end = i;
        match c {
            '\\' => end = (i + 1).min(inner.len() - 1),
            '[' => end = class_end(inner, i).unwrap_or(i),
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(String::new());
                i += 1;
                continue;
            }
            _ => {}
        }
        if let Some(part) = parts.last_mut() {
            part.extend(&inner[i..=end]);
        }
        i = end + 1;
    }
    parts
}

/// Where the class opened at `start` closes. A `]` right after `[` or `[!` is a member.
fn class_end(chars: &[char], start: usize) -> Option<usize> {
    let mut i = start + 1;
    if matches!(chars.get(i), Some('!' | '^')) {
        i += 1;
    }
    if chars.get(i) == Some(&']') {
        i += 1;
    }
    while i < chars.len() {
        match chars[i] {
            '\\' => i += 1,
            ']' => return Some(i),
            _ => {}
        }
        i += 1;
    }
    None
}

/// One brace-free pattern as tokens.
fn tokens(pattern: &str) -> Result<Vec<Token>, String> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '\\' => {
                let next = chars.get(i + 1).ok_or_else(|| format!("{pattern:?} ends in '\\'"))?;
                out.push(Token::Literal(*next));
                i += 2;
            }
            '?' => {
                out.push(Token::One);
                i += 1;
            }
            '*' if chars.get(i + 1) == Some(&'*') => {
                let at_start = i == 0 || chars[i - 1] == '/';
                i += 2;
                while chars.get(i) == Some(&'*') {
                    i += 1;
                }
                // `**` only as a whole path component: before a `/` it is any run of
                // directories, at the end anything below; inside a component (`a**`, `**x`) it is
                // a plain `*`, as `.gitignore` reads it.
                if at_start && chars.get(i) == Some(&'/') {
                    out.push(Token::Dirs);
                    i += 1;
                } else if at_start && i == chars.len() {
                    out.push(Token::Globstar);
                } else {
                    out.push(Token::Star);
                }
            }
            '*' => {
                out.push(Token::Star);
                i += 1;
            }
            '[' => {
                let end = class_end(&chars, i)
                    .ok_or_else(|| format!("{pattern:?} has a '[' with no ']'"))?;
                out.push(class(&chars[i + 1..end]));
                i = end + 1;
            }
            c => {
                out.push(Token::Literal(c));
                i += 1;
            }
        }
    }
    Ok(out)
}

/// The members between `[` and `]`.
fn class(body: &[char]) -> Token {
    let (negated, caret, body) = match body.first() {
        Some('!') => (true, false, &body[1..]),
        Some('^') => (true, true, &body[1..]),
        _ => (false, false, body),
    };
    // Each member with whether it was escaped: only an unescaped `-` makes a range, so `[a\-z]`
    // is the three characters `a`, `-` and `z`.
    let mut members = Vec::new();
    let mut chars = body.iter().copied();
    while let Some(c) = chars.next() {
        members.push(if c == '\\' { (chars.next().unwrap_or('\\'), true) } else { (c, false) });
    }
    let mut ranges = Vec::new();
    let mut i = 0;
    while let Some(&(lo, _)) = members.get(i) {
        match (members.get(i + 1), members.get(i + 2)) {
            (Some(('-', false)), Some(&(hi, _))) => {
                ranges.push((lo, hi));
                i += 3;
            }
            _ => {
                ranges.push((lo, lo));
                i += 1;
            }
        }
    }
    Token::Class { negated, caret, ranges }
}

/// The memoised walk of one token sequence over one text.
struct Matcher<'a> {
    tokens: &'a [Token],
    text: &'a [char],
    dialect: Dialect,
    /// `failed[t * (text.len() + 1) + i]`: token `t` at text position `i` is known not to match.
    failed: Vec<bool>,
}

impl<'a> Matcher<'a> {
    fn new(tokens: &'a [Token], text: &'a [char], dialect: Dialect) -> Self {
        Self { tokens, text, dialect, failed: vec![false; (tokens.len() + 1) * (text.len() + 1)] }
    }

    fn run(&mut self) -> bool {
        self.at(0, 0)
    }

    /// Whether `c` may be taken by a wildcard that stops at the separator.
    fn crossable(&self, c: char) -> bool {
        !self.dialect.slash || c != '/'
    }

    fn at(&mut self, t: usize, i: usize) -> bool {
        let slot = t * (self.text.len() + 1) + i;
        if self.failed.get(slot).copied().unwrap_or(false) {
            return false;
        }
        let ok = self.step(t, i);
        if !ok && let Some(failed) = self.failed.get_mut(slot) {
            *failed = true;
        }
        ok
    }

    fn step(&mut self, t: usize, i: usize) -> bool {
        let Some(token) = self.tokens.get(t) else { return i == self.text.len() };
        let here = self.text.get(i).copied();
        match token {
            Token::Literal(c) => here == Some(*c) && self.at(t + 1, i + 1),
            Token::One => here.is_some_and(|c| self.crossable(c)) && self.at(t + 1, i + 1),
            Token::Class { negated, caret, ranges } => {
                let Some(c) = here else { return false };
                let mut inside = ranges.iter().any(|(lo, hi)| (*lo..=*hi).contains(&c));
                let mut negated = *negated;
                if *caret && !self.dialect.caret_negates {
                    // gobwas: `^` is a member, not a negation.
                    (inside, negated) = (inside || c == '^', false);
                }
                inside != negated && self.crossable(c) && self.at(t + 1, i + 1)
            }
            Token::Star => {
                // Zero characters, or one more and stay on the star.
                self.at(t + 1, i) || (here.is_some_and(|c| self.crossable(c)) && self.at(t, i + 1))
            }
            Token::Globstar => self.at(t + 1, i) || (here.is_some() && self.at(t, i + 1)),
            Token::Dirs => {
                // Through the end of a later `/`, or (between directories) nothing. A context has
                // no directories: there `**/` is gobwas's `**` then a literal `/`, as Gitea reads
                // it, so `**/build` does not match `build`.
                let text = self.text;
                (self.dialect.slash && self.at(t + 1, i))
                    || (i..text.len()).filter(|j| text[*j] == '/').any(|j| self.at(t + 1, j + 1))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: `a**` crossing `/` in a path, as `**` does only as a whole path
    /// component (`src/**`, `**/mod.rs`, `a/**/b`); elsewhere it is a plain `*`, as in
    /// `.gitignore`.
    #[test]
    fn a_double_star_inside_a_component_is_a_single_star_in_a_path() {
        let g = Glob::new("src/a**/x.rs").unwrap();
        assert!(g.matches("src/ab/x.rs", Dialect::PATH));
        assert!(!g.matches("src/a/b/x.rs", Dialect::PATH), "does not cross /");
        let g = Glob::new("**x.rs").unwrap();
        assert!(g.matches("ax.rs", Dialect::PATH) && !g.matches("d/ax.rs", Dialect::PATH));
        assert!(Glob::new("src/**").unwrap().matches("src/a/b", Dialect::PATH));
        assert!(Glob::new("**/mod.rs").unwrap().matches("a/b/mod.rs", Dialect::PATH));
        assert!(Glob::new("a/**/b").unwrap().matches("a/x/y/b", Dialect::PATH));
        // In a context every wildcard crosses `/` anyway.
        assert!(Glob::new("ci/a**").unwrap().matches("ci/ab/c", Dialect::CONTEXT));
    }

    /// Bug this prevents: `[^x]` negated in a required status context, though Gitea's gobwas
    /// glob negates a class only with `!`; there `^` is one of the class's characters. In a path
    /// (`pr diff --path`) both negate, as a shell's do.
    #[test]
    fn a_caret_negates_a_class_in_a_path_but_not_in_a_context() {
        let g = Glob::new("ci/[^x]").unwrap();
        assert!(g.matches("ci/x", Dialect::CONTEXT), "x is in the class");
        assert!(g.matches("ci/^", Dialect::CONTEXT), "so is ^");
        assert!(!g.matches("ci/y", Dialect::CONTEXT));
        assert!(g.matches("ci/y", Dialect::PATH), "negated in a path");
        assert!(!g.matches("ci/x", Dialect::PATH));
        // A name negates as a path does: the rule is the dialect's, not the separator's.
        assert!(g.matches("ci/y", Dialect::NAME) && !g.matches("ci/x", Dialect::NAME));
        let bang = Glob::new("ci/[!x]").unwrap();
        assert!(bang.matches("ci/y", Dialect::CONTEXT) && !bang.matches("ci/x", Dialect::CONTEXT));
    }

    /// Bug this prevents: a `,` inside a class split the alternatives, so `{a[,]b,c}` became
    /// `a[`, `]b` and `c`. A class is one piece, its commas included.
    #[test]
    fn a_comma_in_a_class_does_not_split_braces() {
        let glob = Glob::new("{a[,]b,c}").unwrap();
        assert!(glob.matches("a,b", Dialect::CONTEXT));
        assert!(glob.matches("c", Dialect::CONTEXT));
        assert!(!glob.matches("a[", Dialect::CONTEXT) && !glob.matches("]b", Dialect::CONTEXT));
    }

    fn path(pattern: &str, text: &str) -> bool {
        Glob::new(pattern).expect(pattern).matches(text, Dialect::PATH)
    }

    fn context(pattern: &str, text: &str) -> bool {
        Glob::new(pattern).expect(pattern).matches(text, Dialect::CONTEXT)
    }

    #[test]
    fn a_star_stops_at_a_slash_in_a_path_and_not_in_a_context() {
        assert!(path("*.rs", "main.rs"));
        assert!(!path("*.rs", "src/main.rs"));
        assert!(path("src/*.rs", "src/main.rs"));
        assert!(context("ci/*", "ci/a/b"), "Gitea's required checks cross '/'");
        assert!(!path("ci/*", "ci/a/b"));
    }

    #[test]
    fn a_globstar_crosses_directories_including_none() {
        assert!(path("src/**/mod.rs", "src/mod.rs"));
        assert!(path("src/**/mod.rs", "src/a/b/mod.rs"));
        assert!(path("**/mod.rs", "mod.rs"));
        assert!(path("docs/**", "docs/a/b.md"));
        assert!(!path("src/**/mod.rs", "lib/mod.rs"));
    }

    /// Gitea matches required-check contexts with gobwas, which has no directories: `**/build`
    /// is `**` then `/build`, so a bare `build` does not satisfy it.
    #[test]
    fn a_leading_globstar_slash_in_a_context_needs_the_slash() {
        assert!(!context("**/build", "build"));
        assert!(context("**/build", "ci/build"));
        assert!(context("**/build", "/build"));
        assert!(!context("ci/**/x", "ci/x"));
        assert!(context("ci/**/x", "ci/a/b/x"));
        assert!(path("**/build", "build"), "a path's `**/` may be no directory at all");
    }

    /// An escaped `-` in a class is the character, not a range.
    #[test]
    fn an_escaped_hyphen_in_a_class_is_a_member() {
        for hit in ["v0.txt", "v-.txt", "v9.txt"] {
            assert!(path("v[0\\-9].txt", hit), "{hit}");
        }
        assert!(!path("v[0\\-9].txt", "v5.txt"));
        assert!(path("v[0-9].txt", "v5.txt"), "an unescaped `-` is still a range");
        assert!(path("v[a-].txt", "v-.txt"), "a trailing `-` is a member");
    }

    #[test]
    fn question_marks_classes_braces_and_escapes() {
        assert!(path("a?c", "abc"));
        assert!(!path("a?c", "a/c"));
        assert!(path("[a-c]x", "bx"));
        assert!(!path("[!a-c]x", "bx"));
        assert!(path("[]]", "]"));
        assert!(path("*.{rs,toml}", "Cargo.toml"));
        assert!(path("{src,lib}/{a,b}.rs", "lib/b.rs"));
        assert!(!path("*.{rs,toml}", "x.md"));
        assert!(path(r"\*", "*"));
        assert!(!path(r"\*", "x"));
    }

    #[test]
    fn malformed_patterns_are_refused() {
        assert!(Glob::new("[abc").is_err());
        assert!(Glob::new("{a,b").is_err());
        assert!(Glob::new("a\\").is_err());
        assert!(Glob::new(&"{a,b}".repeat(9)).is_err(), "2^9 alternatives");
    }

    /// Memoised: a pattern that backtracks exponentially without it answers at once.
    #[test]
    fn pathological_patterns_stay_fast() {
        let text = "a".repeat(60);
        assert!(!context(&"*a".repeat(20).replace("**", "*"), &format!("{text}b")));
        assert!(!path("*a*a*a*a*a*a*a*a*a*b", &text));
    }
}
