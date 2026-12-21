//! `pr review --in-editor`: write inline comments on the diff itself.
//!
//! The editor opens the pull request's diff under a short help header. A comment is written on
//! the lines below the diff line it is about, each starting with `# ` (a `#` alone is a blank
//! line inside the comment). Comments already on the pull request are shown the same way with
//! `###`, and are never sent again. This is gt's diff review, and the shape `git add -p`'s
//! hunk editor taught everyone.
//!
//! Everything here is pure: [`annotate`] builds the buffer, [`parse`] reads it back. The anchor
//! of a comment is the diff line above it:
//!
//! * a `+` line: `new_position`, the line's number in the new version;
//! * a `-` line: `old_position`, its number in the old version;
//! * a context line: `new_position`.
//!
//! Numbers come from the hunk headers (`@@ -12,7 +12,8 @@`). The path is the file's new name, or
//! its old one for a deleted file.
//!
//! **The diff must come back unchanged**, because a changed line moves every anchor below it:
//! an edited, added or removed diff line is refused ([`Mangled`]) and nothing is sent. Trailing
//! whitespace and CRLF line endings are not changes (editors add and strip both).

use std::fmt;

use gitea_core::types::RepoSlug;
use gitea_model::PullReviewComment;

use super::create::{LineComment, Side};

/// The header above the diff. Every line starts with `#`; [`parse`] skips the lines above the
/// diff.
pub const HELP: &str = "\
# Write a comment on the lines below the diff line it is about, each starting with \"# \".
# A \"#\" alone is a blank line in the comment. Lines starting \"###\" are comments already on
# the pull request; they are not sent again.
# Do not change, add or remove the diff's own lines: the comments would land on the wrong
# lines, so an edited diff is refused (what you wrote is kept). Lines above the diff, like
# these, are ignored.
";

/// Why an edited buffer was refused. Lines are counted in the edited buffer, from 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mangled {
    /// This line is not the diff line that belongs there.
    Changed { line: usize },
    /// The buffer ended before the diff did.
    Missing { line: usize },
    /// A comment above every line it could be about (a file header, a hunk header).
    Unanchored { line: usize },
    /// A `###` line that is not one of the comments already on the pull request gea showed.
    Stray { line: usize },
}

impl fmt::Display for Mangled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Changed { line } => write!(
                f,
                "line {line} of the diff was changed; comments go on their own lines, starting \
                 with \"# \""
            ),
            Self::Missing { line } => {
                write!(f, "the diff was cut short at line {line}; lines of it were removed")
            }
            Self::Unanchored { line } => write!(
                f,
                "the comment on line {line} is not under a line of a file's changes (a +, - or \
                 context line)"
            ),
            Self::Stray { line } => write!(
                f,
                "line {line} starts with \"###\", which marks a comment already on the pull \
                 request, but it is not one; write a comment as lines starting with \"# \""
            ),
        }
    }
}

/// Where a comment below a diff line lands.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Anchor {
    path: String,
    line: i64,
    side: Side,
}

/// One line of the diff, and the anchor a comment under it would have.
#[derive(Debug)]
struct DiffLine<'a> {
    text: &'a str,
    anchor: Option<Anchor>,
}

/// The diff's lines, each with its anchor.
fn lines_of(diff: &str) -> Vec<DiffLine<'_>> {
    let mut out = Vec::new();
    let (mut old_path, mut new_path) = (None::<String>, None::<String>);
    let (mut old, mut new) = (0_i64, 0_i64);
    let mut in_hunk = false;
    for text in diff.lines().map(|l| l.trim_end_matches('\r')) {
        let path = || new_path.clone().or_else(|| old_path.clone()).unwrap_or_default();
        let mut anchor = None;
        if text.starts_with("diff --git ") {
            (old_path, new_path, in_hunk) = (None, None, false);
        } else if let Some((o, n)) = hunk_start(text) {
            (old, new, in_hunk) = (o, n, true);
        } else if !in_hunk && let Some(name) = text.strip_prefix("--- ") {
            old_path = file_name(name);
        } else if !in_hunk && let Some(name) = text.strip_prefix("+++ ") {
            new_path = file_name(name);
        } else if in_hunk {
            match text.chars().next() {
                Some('+') => {
                    anchor = Some(Anchor { path: path(), line: new, side: Side::New });
                    new += 1;
                }
                Some('-') => {
                    anchor = Some(Anchor { path: path(), line: old, side: Side::Old });
                    old += 1;
                }
                Some(' ') | None => {
                    anchor = Some(Anchor { path: path(), line: new, side: Side::New });
                    (old, new) = (old + 1, new + 1);
                }
                // `\ No newline at end of file` qualifies the line before it, so a comment under
                // it is about that line.
                Some('\\') => anchor = out.last().and_then(|l: &DiffLine<'_>| l.anchor.clone()),
                // Anything unforeseen: no anchor.
                Some(_) => {}
            }
        }
        out.push(DiffLine { text, anchor });
    }
    out
}

/// `@@ -12,7 +14,8 @@ …` → (12, 14).
fn hunk_start(text: &str) -> Option<(i64, i64)> {
    let rest = text.strip_prefix("@@ -")?;
    let (old, rest) = rest.split_once(" +")?;
    let (new, _) = rest.split_once(' ')?;
    let first = |range: &str| range.split(',').next().and_then(|n| n.parse().ok());
    Some((first(old)?, first(new)?))
}

/// The path of a `---`/`+++` line: `a/src/x.rs` → `src/x.rs`, `/dev/null` → none. git ends a
/// name containing a space with a tab, and quotes an unusual one.
fn file_name(raw: &str) -> Option<String> {
    let raw = crate::cmd::diff_view::marker_path(raw);
    if raw == "/dev/null" {
        return None;
    }
    let name = raw.strip_prefix("a/").or_else(|| raw.strip_prefix("b/")).unwrap_or(&raw);
    Some(name.to_owned())
}

/// The editor's starting text: a title, [`HELP`], then the diff with the comments already on
/// the pull request (`existing`) as `###` lines below the line each is about.
///
/// Only comments on the diff's own `head` are placed under lines: a comment on an earlier commit
/// counts its line in that commit's diff, which today's may number differently. Those are
/// listed apart, as outdated, above the diff (`###` lines, skipped on parse like the rest).
pub fn annotate(
    index: i64,
    slug: &RepoSlug,
    diff: &str,
    head: Option<&str>,
    existing: &[PullReviewComment],
) -> String {
    let mut out = format!("# Reviewing {slug}#{index}\n{HELP}");
    let current =
        |c: &&PullReviewComment| head.is_none_or(|h| c.commit_id.is_empty() || c.commit_id == h);
    let (existing, outdated): (Vec<&PullReviewComment>, Vec<&PullReviewComment>) =
        existing.iter().partition(current);
    if !outdated.is_empty() {
        out.push_str("### Outdated: comments on an earlier commit, not on a line below\n");
        for c in outdated {
            let who = c.user.as_ref().map_or("someone", |u| u.login.as_str());
            let line = if c.position != 0 { c.position } else { c.original_position };
            for (n, text) in c.body.lines().enumerate() {
                if n == 0 {
                    out.push_str(&format!("### {who} (outdated, {}:{line}): {text}\n", c.path));
                } else {
                    out.push_str(&format!("### {text}\n"));
                }
            }
        }
    }
    for line in lines_of(diff) {
        out.push_str(line.text);
        out.push('\n');
        // The marker shares the line before's anchor, whose comments are already shown.
        let Some(anchor) = line.anchor.as_ref().filter(|_| !line.text.starts_with('\\')) else {
            continue;
        };
        for c in existing.iter().filter(|c| is_on(c, anchor)) {
            let who = c.user.as_ref().map_or("someone", |u| u.login.as_str());
            for (n, text) in c.body.lines().enumerate() {
                if n == 0 {
                    out.push_str(&format!("### {who}: {text}\n"));
                } else {
                    out.push_str(&format!("### {text}\n"));
                }
            }
        }
    }
    out
}

/// Whether an existing comment is about this diff line: `position` is a new-side line,
/// `original_position` (with no `position`) an old-side one.
fn is_on(comment: &PullReviewComment, anchor: &Anchor) -> bool {
    if comment.path != anchor.path {
        return false;
    }
    let at = |n: u64| i64::try_from(n).is_ok_and(|n| n == anchor.line);
    match (comment.position, anchor.side) {
        (0, Side::Old) => at(comment.original_position),
        (0, Side::New) => false,
        (new, Side::New) => at(new),
        (_, Side::Old) => false,
    }
}

/// The comments added in `edited`, which [`annotate`] built from `diff` as `shown`.
///
/// A `###` line is skipped only when `shown` has it (a comment already on the pull request);
/// any other is refused ([`Mangled::Stray`]) rather than dropped without a word.
pub fn parse(diff: &str, shown: &str, edited: &str) -> Result<Vec<LineComment>, Mangled> {
    let want = lines_of(diff);
    let existing: std::collections::BTreeSet<&str> = shown
        .lines()
        .map(|l| l.trim_end_matches('\r').trim_end())
        .filter(|l| l.starts_with("###"))
        .collect();
    let mut next = 0;
    let mut out = Vec::new();
    // The comment being written: its anchor and its lines so far.
    let mut open: Option<(Anchor, Vec<String>)> = None;
    let mut last = 0;
    for (i, line) in edited.lines().enumerate() {
        let n = i + 1;
        last = n;
        let line = line.trim_end_matches('\r');
        if line.starts_with("###") {
            if existing.contains(line.trim_end()) {
                continue;
            }
            return Err(Mangled::Stray { line: n });
        }
        if let Some(text) = line.strip_prefix('#') {
            if next == 0 {
                // The help header, or anything else written above the diff.
                continue;
            }
            let Some(anchor) = &want[next - 1].anchor else {
                return Err(Mangled::Unanchored { line: n });
            };
            let text = text.strip_prefix(' ').unwrap_or(text).to_owned();
            match &mut open {
                Some((_, lines)) => lines.push(text),
                None => open = Some((anchor.clone(), vec![text])),
            }
            continue;
        }
        close(&mut open, &mut out);
        match want.get(next) {
            Some(expected) if expected.text.trim_end() == line.trim_end() => next += 1,
            // Blank lines an editor leaves after the end are not a change.
            None if line.trim().is_empty() => {}
            _ => return Err(Mangled::Changed { line: n }),
        }
    }
    close(&mut open, &mut out);
    // Whitespace-only diff lines at the very end (a blank context line) are what an editor
    // trims with the buffer's trailing whitespace: not missing.
    if want[next.min(want.len())..].iter().any(|l| !l.text.trim().is_empty()) {
        return Err(Mangled::Missing { line: last + 1 });
    }
    Ok(out)
}

/// End the comment being written: kept when it has any words, without its edge blank lines.
fn close(open: &mut Option<(Anchor, Vec<String>)>, out: &mut Vec<LineComment>) {
    let Some((anchor, lines)) = open.take() else { return };
    let body = lines.join("\n");
    let body = body.trim_matches('\n').trim_end();
    if body.trim().is_empty() {
        return;
    }
    out.push(LineComment {
        path: anchor.path,
        line: anchor.line,
        body: body.to_owned(),
        side: anchor.side,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIFF: &str = "\
diff --git a/src/a.rs b/src/a.rs
index 1111111..2222222 100644
--- a/src/a.rs
+++ b/src/a.rs
@@ -10,4 +10,4 @@ fn main() {
 keep one
-old line
+new line
 keep two
diff --git a/gone.txt b/gone.txt
deleted file mode 100644
--- a/gone.txt
+++ /dev/null
@@ -1 +0,0 @@
-bye
";

    fn seed() -> String {
        annotate(42, &RepoSlug::new("o", "r"), DIFF, None, &[])
    }

    /// Insert `extra` lines after the line of the seed that equals `after`.
    fn with_after(after: &str, extra: &[&str]) -> String {
        let mut out = String::new();
        for line in seed().lines() {
            out.push_str(line);
            out.push('\n');
            if line == after {
                for e in extra {
                    out.push_str(e);
                    out.push('\n');
                }
            }
        }
        out
    }

    fn c(path: &str, line: i64, side: Side, body: &str) -> LineComment {
        LineComment { path: path.to_owned(), line, body: body.to_owned(), side }
    }

    #[test]
    fn added_removed_and_context_lines_anchor_to_the_right_side() {
        let mut edited = with_after("+new line", &["# on the new line"]);
        edited = edited.replace("-old line\n", "-old line\n# on the old line\n");
        edited = edited.replace(" keep two\n", " keep two\n# on context\n");
        edited = edited.replace("-bye\n", "-bye\n# why delete?\n");
        assert_eq!(
            parse(DIFF, &seed(), &edited).unwrap(),
            [
                c("src/a.rs", 11, Side::Old, "on the old line"),
                c("src/a.rs", 11, Side::New, "on the new line"),
                c("src/a.rs", 12, Side::New, "on context"),
                c("gone.txt", 1, Side::Old, "why delete?"),
            ]
        );
    }

    /// Bug this prevents: a comment written under `\ No newline at end of file` refused as
    /// "not under a line", though it is plainly about the line the marker qualifies. It lands
    /// on that line.
    #[test]
    fn a_comment_under_no_newline_takes_the_line_before() {
        let diff = "\
diff --git a/f b/f
--- a/f
+++ b/f
@@ -1 +1 @@
-old
\\ No newline at end of file
+new
\\ No newline at end of file
";
        let edited = format!("{diff}# about new\n").replacen(
            "-old\n\\ No newline at end of file\n",
            "-old\n\\ No newline at end of file\n# about old\n",
            1,
        );
        let got = parse(diff, diff, &edited).unwrap();
        let at: Vec<(i64, Side)> = got.iter().map(|c| (c.line, c.side)).collect();
        assert_eq!(at, [(1, Side::Old), (1, Side::New)], "{got:?}");
    }

    #[test]
    fn multi_line_comments_join_and_hash_alone_is_blank() {
        let edited = with_after(" keep one", &["# first", "#", "# third", "#second-style"]);
        assert_eq!(
            parse(DIFF, &seed(), &edited).unwrap(),
            [c("src/a.rs", 10, Side::New, "first\n\nthird\nsecond-style")]
        );
    }

    #[test]
    fn existing_comments_are_shown_and_ignored_on_parse() {
        let existing = gitea_model::PullReviewComment {
            path: "src/a.rs".into(),
            position: 11,
            body: "already said\ntwice".into(),
            user: Some(gitea_model::User { login: "bob".into(), ..Default::default() }),
            ..Default::default()
        };
        let seed = annotate(42, &RepoSlug::new("o", "r"), DIFF, None, &[existing]);
        assert!(seed.contains("+new line\n### bob: already said\n### twice\n"), "{seed}");
        assert!(seed.starts_with("# Reviewing o/r#42\n"), "{seed}");
        assert_eq!(parse(DIFF, &seed, &seed).unwrap(), []);
    }

    /// Bug this prevents: a comment made on an earlier commit shown under the line with its old
    /// number in today's diff, where that line is now something else. Only comments on the
    /// diff's own head are shown under lines; the others are listed apart, as outdated, above
    /// the diff, and both are skipped on parse.
    #[test]
    fn comments_on_an_earlier_commit_are_listed_apart_as_outdated() {
        let comment = |body: &str, commit: &str| gitea_model::PullReviewComment {
            path: "src/a.rs".into(),
            position: 11,
            body: body.into(),
            commit_id: commit.into(),
            user: Some(gitea_model::User { login: "bob".into(), ..Default::default() }),
            ..Default::default()
        };
        let existing = [comment("current", "head1"), comment("stale", "old0")];
        let seed = annotate(42, &RepoSlug::new("o", "r"), DIFF, Some("head1"), &existing);
        assert!(seed.contains("+new line\n### bob: current\n"), "{seed}");
        assert!(!seed.contains("+new line\n### bob: stale"), "{seed}");
        let outdated = seed.find("### bob (outdated, src/a.rs:11): stale").expect("listed");
        assert!(outdated < seed.find("diff --git").unwrap(), "above the diff: {seed}");
        assert_eq!(parse(DIFF, &seed, &seed).unwrap(), []);
    }

    #[test]
    fn an_edited_diff_line_is_mangled_with_its_number() {
        let seed = seed();
        let help = seed.lines().take_while(|l| l.starts_with('#')).count();
        let edited = seed.replace("+new line", "+newer line");
        // `+new line` is the 8th line of the diff.
        assert_eq!(parse(DIFF, &seed, &edited), Err(Mangled::Changed { line: help + 8 }));
        let removed = seed.replace(" keep two\n", "");
        assert!(matches!(parse(DIFF, &seed, &removed), Err(Mangled::Changed { .. })));
        let cut = seed.replace("-bye\n", "");
        assert!(matches!(parse(DIFF, &seed, &cut), Err(Mangled::Missing { .. })));
        let header = with_after("@@ -10,4 +10,4 @@ fn main() {", &["# on a header"]);
        assert!(matches!(parse(DIFF, &seed, &header), Err(Mangled::Unanchored { .. })));
    }

    #[test]
    fn crlf_editors_parse_the_same() {
        let lf = with_after("+new line", &["# nit", "# more"]);
        let crlf = lf.replace('\n', "\r\n");
        assert_eq!(parse(DIFF, &seed(), &crlf).unwrap(), parse(DIFF, &seed(), &lf).unwrap());
        assert_eq!(
            parse(DIFF, &seed(), &crlf).unwrap(),
            [c("src/a.rs", 11, Side::New, "nit\nmore")]
        );
    }

    #[test]
    fn no_comments_parses_to_empty() {
        assert_eq!(parse(DIFF, &seed(), &seed()).unwrap(), []);
        // An editor that strips trailing whitespace and adds a final blank line changes nothing.
        let tidied: String = seed().lines().map(|l| format!("{}\n", l.trim_end())).collect();
        assert_eq!(parse(DIFF, &seed(), &format!("{tidied}\n")).unwrap(), []);
    }

    /// Bug this prevents: a diff ending in a blank context line (` `), which an editor strips
    /// with the buffer's trailing whitespace, refused as cut short. Whitespace-only diff lines
    /// missing at the very end are not a change.
    #[test]
    fn trailing_blank_diff_lines_an_editor_trimmed_are_present() {
        let diff = "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1,3 +1,3 @@\n-a\n+b\n \n \n";
        let edited = "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1,3 +1,3 @@\n-a\n+b\n# nit\n";
        assert_eq!(parse(diff, diff, edited).unwrap(), [c("f", 1, Side::New, "nit")]);
        // A line with words in it is still missed.
        let cut = "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1,3 +1,3 @@\n-a\n";
        assert!(matches!(parse(diff, diff, cut), Err(Mangled::Missing { .. })));
    }

    /// Bug this prevents: a `###` line the reviewer wrote (a Markdown heading, say) dropped
    /// without a word, as if it were a comment already on the pull request. Only the `###` lines
    /// gea showed are skipped; another is refused, naming its line, and nothing is sent.
    #[test]
    fn a_hash_hash_hash_line_gea_did_not_show_is_refused() {
        let seed = seed();
        let help = seed.lines().take_while(|l| l.starts_with('#')).count();
        let edited = with_after("+new line", &["### Heading", "# body"]);
        assert_eq!(parse(DIFF, &seed, &edited), Err(Mangled::Stray { line: help + 9 }));
        let said = Mangled::Stray { line: 3 }.to_string();
        assert!(said.contains("line 3") && said.contains("\"# \""), "{said}");
    }

    #[test]
    fn hunk_headers_and_file_names_are_read() {
        assert_eq!(hunk_start("@@ -1 +0,0 @@"), Some((1, 0)));
        assert_eq!(hunk_start("@@ -12,7 +14,8 @@ fn x"), Some((12, 14)));
        assert_eq!(file_name("b/with space.txt\t").as_deref(), Some("with space.txt"));
        assert_eq!(file_name("/dev/null"), None);
    }

    /// A path git C-quoted (octal UTF-8) anchors comments under its real name.
    #[test]
    fn c_quoted_paths_are_decoded() {
        assert_eq!(file_name(r#""b/caf\303\251.txt""#).as_deref(), Some("café.txt"));
        assert_eq!(file_name("b/with space.txt\t").as_deref(), Some("with space.txt"));
        assert_eq!(file_name("\"b/caf\\303\\251 x.txt\"\t").as_deref(), Some("café x.txt"));
        assert_eq!(file_name("/dev/null"), None);
    }
}
