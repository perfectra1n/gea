//! `--csv`: the `--json` field selection, written as CSV.
//!
//! RFC 4180 with `\n` line endings, which is what every spreadsheet and `csvkit` reads and what
//! `gh` and `gt` write. One header row of the selected names, in the order they were asked for,
//! then one row per object.
//!
//! A cell is the field's value as a string would read: a string verbatim, a number or boolean
//! as its literal, `null` (or a missing field) empty, and an array or object as compact JSON — a
//! nested value has no CSV form, and JSON is the one a reader can parse back out of the cell.
//!
//! A string cell that a spreadsheet would run as a formula is written with a leading `'`: one
//! starting with `=`, `@`, a tab, a carriage return or a line feed, and one starting with `+` or
//! `-` that goes on to call something (see [`defuse`]). Issue titles and branch names come from
//! other people, and `=HYPERLINK(…)` in a title should be text when the export is opened, not a
//! link someone else chose (OWASP's "CSV injection"). A reaction (`+1`, `-1`), a negative number
//! or a branch called `-fix-branch` is left as it is.
//!
//! A row whose only cell is empty is written `""`, not as a blank line, which many readers skip.

use std::io::Write;

use gitea_core::Error;
use gitea_core::error::usage;
use serde_json::Value;

/// Write `value` — an object, or an array of objects — as CSV with the columns `fields`.
pub fn write(value: &Value, fields: &[String], out: &mut impl Write) -> Result<(), Error> {
    write_rows(value, fields, Header::Write, out)
}

/// Whether [`write_rows`] starts with the header row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Header {
    Write,
    /// A later record of a stream whose header is already out.
    Skip,
}

/// [`write()`], for one record of a stream: the header row only when `header` says so.
pub fn write_rows(
    value: &Value,
    fields: &[String],
    header: Header,
    out: &mut impl Write,
) -> Result<(), Error> {
    let rows: Vec<&serde_json::Map<String, Value>> = match value {
        Value::Array(items) => items.iter().map(as_object).collect::<Result<_, _>>()?,
        other => vec![as_object(other)?],
    };
    if header == Header::Write {
        write_row(out, fields.iter().map(String::as_str))?;
    }
    for row in rows {
        let cells: Vec<String> = fields.iter().map(|f| cell(row.get(f))).collect();
        write_row(out, cells.iter().map(String::as_str))?;
    }
    Ok(())
}

fn as_object(v: &Value) -> Result<&serde_json::Map<String, Value>, Error> {
    v.as_object().ok_or_else(|| {
        usage(
            "--csv needs an object or a list of objects, and this command's output is neither; \
             use --json instead"
                .to_owned(),
        )
    })
}

fn cell(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => defuse(s),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(nested @ (Value::Array(_) | Value::Object(_))) => nested.to_string(),
    }
}

/// A string a spreadsheet would run as a formula, made text with a leading `'`.
///
/// `=`, `@`, a tab, a carriage return and a line feed always start one: OWASP's list, with the
/// line feed a spreadsheet may trim from the front as it trims a carriage return. `+` and `-`
/// start arithmetic as often
/// as a formula, and the data is full of them — `+1`, `-1`, `-5`, `-fix-branch` — so a cell
/// starting with one is defused only when the rest could do harm: a call (`+SUM(A1)`), a
/// comparison or assignment (`=`), a reference to another sheet or a DDE target (`!`, `|`), or
/// an `@` function. Plain arithmetic on literals runs no code and reaches nothing.
fn defuse(s: &str) -> String {
    let always = s.starts_with(['=', '@', '\t', '\r', '\n']);
    let signed_call =
        s.strip_prefix(['+', '-']).is_some_and(|rest| rest.contains(['(', '=', '!', '|', '@']));
    if always || signed_call { format!("'{s}") } else { s.to_owned() }
}

fn write_row<'a>(
    out: &mut impl Write,
    cells: impl Iterator<Item = &'a str>,
) -> std::io::Result<()> {
    let line = cells.map(quote).collect::<Vec<String>>().join(",");
    // A row of one empty cell would be a blank line, which many readers skip as no row at all.
    if line.is_empty() { writeln!(out, "\"\"") } else { writeln!(out, "{line}") }
}

/// Quote a cell only when it must be: it holds a separator, a quote, or a line break.
fn quote(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn csv(v: Value, fields: &[&str]) -> String {
        let fields: Vec<String> = fields.iter().map(|s| (*s).to_owned()).collect();
        let mut buf = Vec::new();
        write(&v, &fields, &mut buf).unwrap();
        String::from_utf8(buf).unwrap()
    }

    #[test]
    fn a_list_becomes_a_header_and_one_row_per_item_in_the_order_asked() {
        let v = json!([
            {"number": 1, "title": "plain", "draft": false, "labels": [{"name": "bug"}]},
            {"number": 22, "title": "has, comma \"and\" quote\nand newline", "draft": null}
        ]);
        insta::assert_snapshot!(csv(v, &["title", "number", "draft", "labels"]), @r#"
        title,number,draft,labels
        plain,1,false,"[{""name"":""bug""}]"
        "has, comma ""and"" quote
        and newline",22,,
        "#);
    }

    /// Bug this prevents: an issue titled `=HYPERLINK("https://evil.example","click")` becoming
    /// a live formula in whoever opens the export. Numbers are left alone: `-5` is a number.
    #[test]
    fn a_cell_a_spreadsheet_would_run_is_written_as_text() {
        let v = json!([
            {"title": "=HYPERLINK(\"x\")", "n": -5},
            {"title": "@cmd", "n": 2},
            {"title": "ok", "n": 4}
        ]);
        assert_eq!(
            csv(v, &["title", "n"]),
            "title,n\n\"'=HYPERLINK(\"\"x\"\")\",-5\n'@cmd,2\nok,4\n"
        );
    }

    /// Bug this prevents: every reaction, negative number and dash-led branch name in an export
    /// turned into `'+1`, `'-5`, `'-fix-branch`, because any leading sign was taken for a
    /// formula. A sign is defused only when what follows could call something.
    #[test]
    fn a_leading_sign_is_defused_only_before_a_call() {
        for kept in ["+1", "-1", "-5", "-fix-branch", "+", "-", "-2.5e3"] {
            assert_eq!(defuse(kept), kept);
        }
        for formula in [
            "+SUM(A1)",
            "-cmd|' /C calc'!A0",
            "-2+3=5",
            "+A1!B2",
            "-@SUM(1)",
            "=HYPERLINK(\"https://evil.example\",\"x\")",
            "@SUM(1)",
            "\t=1",
            "\r=1",
        ] {
            assert_eq!(defuse(formula), format!("'{formula}"), "{formula:?}");
        }
    }

    /// Bug this prevents: a cell starting with a line feed left live. OWASP's list of characters
    /// that start a formula is `=`, `+`, `-`, `@`, tab and carriage return, and a spreadsheet that
    /// trims a leading line break reads what follows it as the cell's start; a leading `\n` is
    /// defused like a leading `\r`.
    #[test]
    fn a_cell_starting_with_a_line_break_is_written_as_text() {
        for formula in ["\n=1+1", "\n", "\r\n=HYPERLINK(\"x\")"] {
            assert_eq!(defuse(formula), format!("'{formula}"), "{formula:?}");
        }
        assert_eq!(csv(json!([{"title": "\n=1+1"}]), &["title"]), "title\n\"'\n=1+1\"\n");
    }

    /// Bug this prevents: a row whose one cell is empty written as a blank line, which many CSV
    /// readers skip, so the export lost a row. An empty row is one quoted empty cell.
    #[test]
    fn a_row_of_one_empty_cell_is_not_a_blank_line() {
        assert_eq!(
            csv(json!([{"body": ""}, {"body": null}, {"body": "x"}, {}]), &["body"]),
            "body\n\"\"\n\"\"\nx\n\"\"\n"
        );
        // With two columns the separator already keeps the row; an empty cell stays bare there.
        assert_eq!(csv(json!([{"a": "", "b": ""}]), &["a", "b"]), "a,b\n,\n");
    }

    #[test]
    fn an_object_is_one_row_and_a_scalar_is_refused() {
        assert_eq!(csv(json!({"login": "ada", "id": 3}), &["id", "login"]), "id,login\n3,ada\n");
        let mut buf = Vec::new();
        let e = write(&json!("text"), &["x".to_owned()], &mut buf).unwrap_err();
        assert_eq!(e.exit_code(), 2);
    }
}
