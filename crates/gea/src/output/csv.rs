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
//! A string cell that a spreadsheet would run as a formula — one starting with `=`, `+`, `-`,
//! `@`, a tab or a carriage return — is written with a leading `'`. Issue titles and branch
//! names come from other people, and `=HYPERLINK(…)` in a title should be text when the export
//! is opened, not a link someone else chose (OWASP's "CSV injection").

use std::io::Write;

use gitea_core::{Error, ErrorKind};
use serde_json::Value;

/// Write `value` — an object, or an array of objects — as CSV with the columns `fields`.
pub fn write(value: &Value, fields: &[String], out: &mut impl Write) -> Result<(), Error> {
    let rows: Vec<&serde_json::Map<String, Value>> = match value {
        Value::Array(items) => items.iter().map(as_object).collect::<Result<_, _>>()?,
        other => vec![as_object(other)?],
    };
    write_row(out, fields.iter().map(String::as_str))?;
    for row in rows {
        let cells: Vec<String> = fields.iter().map(|f| cell(row.get(f))).collect();
        write_row(out, cells.iter().map(String::as_str))?;
    }
    Ok(())
}

fn as_object(v: &Value) -> Result<&serde_json::Map<String, Value>, Error> {
    v.as_object().ok_or_else(|| {
        Error::new(ErrorKind::Usage(
            "--csv needs an object or a list of objects, and this command's output is neither; \
             use --json instead"
                .to_owned(),
        ))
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

/// A string a spreadsheet would read as a formula, made text with a leading `'`.
fn defuse(s: &str) -> String {
    if s.starts_with(['=', '+', '-', '@', '\t', '\r']) { format!("'{s}") } else { s.to_owned() }
}

fn write_row<'a>(
    out: &mut impl Write,
    cells: impl Iterator<Item = &'a str>,
) -> std::io::Result<()> {
    let line: Vec<String> = cells.map(quote).collect();
    writeln!(out, "{}", line.join(","))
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
            {"title": "+1", "n": 1},
            {"title": "@cmd", "n": 2},
            {"title": "-x", "n": 3},
            {"title": "ok", "n": 4}
        ]);
        assert_eq!(
            csv(v, &["title", "n"]),
            "title,n\n\"'=HYPERLINK(\"\"x\"\")\",-5\n'+1,1\n'@cmd,2\n'-x,3\nok,4\n"
        );
    }

    #[test]
    fn an_object_is_one_row_and_a_scalar_is_refused() {
        assert_eq!(csv(json!({"login": "ada", "id": 3}), &["id", "login"]), "id,login\n3,ada\n");
        let mut buf = Vec::new();
        let e = write(&json!("text"), &["x".to_owned()], &mut buf).unwrap_err();
        assert_eq!(e.exit_code(), 2);
    }
}
