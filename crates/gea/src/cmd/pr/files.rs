//! `gea pr files` — what a pull request touches, and by how much.
//!
//! `pr diff --name-only` gives the names; this gives the names *with* their status and their line
//! counts, which is the table you want when deciding whether a change is a one-line fix or a
//! rewrite. Filenames are sanitised the same way a diff's contents are — see
//! [`crate::cmd::pr::diff`] for why that is a security property and not a formatting one.

use clap::Args as ClapArgs;
use futures::{StreamExt, TryStreamExt};
use gitea_core::Result;
use gitea_model::ChangedFile;

use super::common;
use crate::args::PrSelector;
use crate::cmd::diff_view::sanitize_line;
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;
use crate::output::Term;
use crate::output::table::Cell;
use crate::output::table::Table;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
List files changed by a pull request.

Filenames are escaped for safe terminal display.

  gea pr files
  gea pr files 42
  gea pr files 42 --json filename,additions,deletions
  gea pr files | cut -f1")]
pub struct Args {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// Maximum number of files. The long form is the global `--limit`
    #[arg(short = 'L', value_name = "N")]
    pub limit: Option<usize>,

    /// Print escape sequences in filenames verbatim
    #[arg(long)]
    pub allow_escape_sequences: bool,
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, args: &Args, emit: &mut Emit) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let limit = cap(args.limit, globals, found.pr.changed_files);

    let query = gitea_client::query::RepoGetPullRequestFilesQuery::default();
    let files: Vec<_> = api
        .repo()
        .get_pull_request_files(&found.slug.owner, &found.slug.name, found.index(), &query)
        .take(limit)
        .try_collect()
        .await?;

    if emit.machine() {
        return emit.json(&files);
    }
    if files.is_empty() {
        support::empty_note(rt.term(), "changed files");
    }
    let drawn = *emit.term();
    emit.screened(&table(&files, &drawn, args.allow_escape_sequences))
}

/// How many files to list.
///
/// A file list is not a 30-row resource: a large pull request touching 400 files should show all
/// of them, so the default cap is the pull request's own `changed_files` when we know it.
/// `--paginate` with no limit lifts the cap altogether.
fn cap(local: Option<usize>, globals: &GlobalOpts, changed_files: i64) -> usize {
    match local.or(globals.limit) {
        Some(n) => n,
        None if globals.paginate => usize::MAX,
        None => usize::try_from(changed_files).unwrap_or(0).max(30),
    }
}

pub(crate) fn table(files: &[ChangedFile], term: &Term, allow_escapes: bool) -> String {
    let mut t = Table::new(term);
    t.headers(["FILE", "STATUS", "+", "-"]);
    for file in files {
        // Under --allow-escape-sequences the path is the user's to see raw, so it is not text
        // for the row to defang again.
        let path = sanitize_line(&display_path(file), allow_escapes);
        t.row([
            if allow_escapes { Cell::drawn(path) } else { Cell::name(display_path(file)) },
            support::render::state_cell(term, &file.status),
            Cell::name(format!("+{}", file.additions)),
            Cell::name(format!("-{}", file.deletions)),
        ]);
    }
    t.render_to_string()
}

/// `old => new` for a rename, so the move is visible instead of looking like an unrelated addition.
fn display_path(file: &ChangedFile) -> String {
    if file.previous_filename.is_empty() || file.previous_filename == file.filename {
        file.filename.clone()
    } else {
        // raw on purpose: the caller defangs the whole path, or not under --allow-escape-sequences
        format!("{} => {}", file.previous_filename, file.filename)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: `pr files --allow-escape-sequences` defanging the new name of a
    /// renamed file anyway, so the flag gave raw bytes for one half of `old => new` only.
    #[test]
    fn a_renamed_files_names_are_raw_under_allow_escape_sequences() {
        let file: ChangedFile = serde_json::from_value(serde_json::json!({
            "filename": "new\u{1b}]0;x\u{7}",
            "previous_filename": "old\u{1b}]0;y\u{7}",
            "status": "renamed",
        }))
        .expect("a changed file");
        let raw = table(std::slice::from_ref(&file), &Term::tty(80), true);
        assert!(raw.contains("old\x1b]0;y\x07 => new\x1b]0;x\x07"), "{raw:?}");
        let safe = table(std::slice::from_ref(&file), &Term::tty(80), false);
        assert!(safe.contains("old^[]0;y^G => new^[]0;x^G"), "{safe:?}");
    }

    /// **Security.** Bug this prevents: a file name holding a newline forging a row of its own
    /// (a file the pull request does not touch) in the table a reviewer reads.
    #[test]
    fn a_file_name_is_one_line() {
        let out = table(&[file("a.txt\nevil.rs\tadded", "added", 1, 0)], &Term::piped(), false);
        assert_eq!(out.lines().count(), 1, "one row: {out:?}");
        // Piped, a newline or a tab is a space; on a terminal, caret notation.
        assert!(out.contains("a.txt evil.rs added"), "{out:?}");
        let shown = table(&[file("a.txt\nevil.rs\tadded", "added", 1, 0)], &Term::tty(80), false);
        assert_eq!(shown.lines().count(), 2, "a header and one row: {shown:?}");
        assert!(shown.contains("a.txt^Jevil.rs^I"), "{shown:?}");
    }

    fn file(name: &str, status: &str, add: i64, del: i64) -> ChangedFile {
        ChangedFile {
            filename: name.to_owned(),
            status: status.to_owned(),
            additions: add,
            deletions: del,
            changes: add + del,
            ..ChangedFile::default()
        }
    }

    /// Bug this prevents: a rename shown as one deletion and one unrelated addition, which is how the
    /// API reports it and not how a reader wants to see it.
    /// Bug this prevents: `pr files --paginate` stopping at the default cap.
    #[test]
    fn paginate_lifts_the_cap_and_a_limit_still_wins() {
        let all = GlobalOpts { paginate: true, ..GlobalOpts::default() };
        assert_eq!(cap(None, &all, 12), usize::MAX);
        assert_eq!(cap(Some(5), &all, 12), 5);
        assert_eq!(cap(None, &GlobalOpts::default(), 400), 400);
        assert_eq!(cap(None, &GlobalOpts::default(), 3), 30);
    }

    #[test]
    fn a_rename_shows_both_names() {
        let mut renamed = file("src/new.rs", "renamed", 0, 0);
        renamed.previous_filename = "src/old.rs".to_owned();
        assert_eq!(display_path(&renamed), "src/old.rs => src/new.rs");
        assert_eq!(display_path(&file("src/a.rs", "modified", 1, 1)), "src/a.rs");
    }

    /// A filename is attacker-controlled text too — a contributor chooses it — and this is the one
    /// path that would print it straight to a terminal.
    #[test]
    fn filenames_are_sanitised_like_diff_contents() {
        let hostile = file("src/\x1b]0;owned\x07a.rs", "added", 1, 0);
        let out = table(std::slice::from_ref(&hostile), &Term::tty(80), false);
        assert!(!out.contains('\x1b'), "{out:?}");
        assert!(out.contains("^["), "{out:?}");
    }

    #[test]
    fn file_table_snapshots_for_a_terminal_and_a_pipe() {
        let files = vec![
            file("src/lib.rs", "modified", 24, 3),
            file("README.md", "added", 10, 0),
            file("old.txt", "deleted", 0, 42),
        ];
        let mut report = String::from("== tty\n");
        report.push_str(&table(&files, &Term::tty(80), false));
        report.push_str("== piped\n");
        report.push_str(&table(&files, &Term::piped(), false));
        insta::assert_snapshot!(report);
    }
}
