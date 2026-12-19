//! The label file: Gitea's own label-template format, which `label export` writes and
//! `label import` reads.
//!
//! One label per line, `#rrggbb name ; description ; flags`, where the description and the
//! flags (`exclusive`, `archived`, or both comma-separated, always the last field) are optional.
//! Blank lines and comments are skipped. A comment is a `#` followed by a space, a tab, another
//! `#` or nothing, which is what tells it apart from a row whose colour starts with `#`: so
//! `#00ff0 typo` is a bad row, not a comment. This is the format of Gitea's `options/label`
//! templates and of the official CLI's `label import`, so a file written by either works here.

use std::fmt::Write as _;
use std::str::FromStr;

use gitea_core::error::{Error, Result};
use gitea_core::types::HexColor;
use gitea_model::Label;

use crate::cmd::support;

/// One label as a file row names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabelSpec {
    pub name: String,
    pub color: HexColor,
    pub description: String,
    pub exclusive: bool,
    pub archived: bool,
}

impl TryFrom<&Label> for LabelSpec {
    type Error = Error;

    /// A label as the server has it. Its colour is the one thing that can fail: Gitea stores
    /// what it was given, and an old instance may hold a value that is not hex.
    fn try_from(label: &Label) -> Result<Self> {
        let color = label.color.parse::<HexColor>().map_err(|e| {
            support::usage(format!("label {:?} has a colour gea cannot copy: {e}", label.name))
        })?;
        Ok(Self {
            name: label.name.clone(),
            color,
            description: label.description.clone(),
            exclusive: label.exclusive,
            archived: label.is_archived,
        })
    }
}

impl LabelSpec {
    /// The row for this label, or `None` when no row can hold it: a name with `;` in it, a
    /// line break anywhere, or a description that would read back as flags.
    fn row(&self) -> Option<String> {
        let mut row = format!("{} {}", self.color, self.name);
        let flags = self.flags();
        if !self.description.is_empty() || !flags.is_empty() {
            let _ = write!(row, " ;{}", self.description);
        }
        if !flags.is_empty() {
            let _ = write!(row, " ;{}", flags.join(","));
        }
        // Proved by reading it back, so the two directions cannot disagree.
        let back = parse_row(&row, 1).ok().flatten();
        (back.as_ref() == Some(self) && !row.contains(['\r', '\n'])).then_some(row)
    }

    fn flags(&self) -> Vec<&'static str> {
        [(self.exclusive, "exclusive"), (self.archived, "archived")]
            .into_iter()
            .filter_map(|(on, flag)| on.then_some(flag))
            .collect()
    }
}

/// A whole label file, every row checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabelFile(Vec<LabelSpec>);

impl LabelFile {
    /// The labels, in file order.
    pub fn specs(&self) -> &[LabelSpec] {
        &self.0
    }

    /// `labels` as a label file. A label no row can hold is refused, naming it, rather than
    /// written as a row that would import as something else.
    pub fn render(labels: &[Label]) -> Result<String> {
        let mut text = String::new();
        for label in labels {
            let row = LabelSpec::try_from(label)?.row().ok_or_else(|| {
                support::usage(format!(
                    "label {:?} cannot be written as a label file row (its name has a ';' or \
                     its text a line break); use `gea label export --json` to keep it whole",
                    label.name
                ))
            })?;
            text.push_str(&row);
            text.push('\n');
        }
        Ok(text)
    }
}

impl FromStr for LabelFile {
    type Err = Error;

    /// Every row is checked before any label is used, and an error names its line, so a file
    /// with a typo on line 40 changes nothing.
    fn from_str(text: &str) -> Result<Self> {
        let mut specs = Vec::new();
        for (index, line) in text.lines().enumerate() {
            if let Some(spec) = parse_row(line, index + 1)? {
                specs.push(spec);
            }
        }
        if specs.is_empty() {
            return Err(support::usage("the label file has no labels in it"));
        }
        Ok(Self(specs))
    }
}

/// One line: `None` for a blank line or a comment.
fn parse_row(text: &str, line: usize) -> Result<Option<LabelSpec>> {
    let raw = text.trim().trim_start_matches('\u{feff}');
    if raw.is_empty() || is_comment(raw) {
        return Ok(None);
    }
    let bad = |what: String| support::usage(format!("line {line}: {what}"));
    let (head, rest) = match raw.split_once(';') {
        Some((head, rest)) => (head, Some(rest)),
        None => (raw, None),
    };
    let mut words = head.split_whitespace();
    let color = words.next().unwrap_or_default();
    let name = words.collect::<Vec<_>>().join(" ");
    if name.is_empty() {
        return Err(bad(format!("{raw:?} needs a colour and a name, as `#e11d21 bug`")));
    }
    let color = color.parse::<HexColor>().map_err(|e| bad(e.to_string()))?;

    let (mut description, mut exclusive, mut archived) = (String::new(), false, false);
    if let Some(rest) = rest {
        let mut fields: Vec<&str> = rest.split(';').collect();
        // The flags are the last field, and may be the only one: `name ;exclusive`.
        if let Some(flags) = fields.last().and_then(|f| flags(f)) {
            (exclusive, archived) = flags;
            fields.pop();
        }
        if fields.iter().any(|f| flags(f).is_some()) {
            return Err(bad(
                "write the flags as one last field, such as ` ;exclusive,archived`".to_owned()
            ));
        }
        description = fields.join(";").trim().to_owned();
    }
    Ok(Some(LabelSpec { name, color, description, exclusive, archived }))
}

/// A trimmed line that is a comment rather than a `#rrggbb` row.
fn is_comment(raw: &str) -> bool {
    raw.strip_prefix('#').is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', '\t', '#']))
}

/// A flags field, `exclusive`, `archived` or both, as `(exclusive, archived)`.
fn flags(field: &str) -> Option<(bool, bool)> {
    let (mut exclusive, mut archived) = (false, false);
    for flag in field.split(',').map(str::trim) {
        match flag {
            "exclusive" => exclusive = true,
            "archived" => archived = true,
            _ => return None,
        }
    }
    Some((exclusive, archived))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(name: &str, color: &str, description: &str) -> LabelSpec {
        LabelSpec {
            name: name.to_owned(),
            color: color.parse().unwrap(),
            description: description.to_owned(),
            exclusive: false,
            archived: false,
        }
    }

    /// Rows from Gitea's own `options/label/Default` template.
    #[test]
    fn a_gitea_template_file_parses() {
        let file: LabelFile = "\
#ee0701 Kind/Bug ; Something is not working
#84b6eb Kind/Enhancement ; Improve existing functionality
#e11d21 Priority/Critical ; The priority is critical ; exclusive
#c2e0c6 Status/Abandoned ; Somebody has started to work on this but abandoned work
"
        .parse()
        .unwrap();
        let specs = file.specs();
        assert_eq!(specs.len(), 4);
        assert_eq!(specs[0], spec("Kind/Bug", "ee0701", "Something is not working"));
        assert!(specs[2].exclusive && !specs[2].archived);
        assert_eq!(specs[2].description, "The priority is critical");
    }

    #[test]
    fn comments_and_blank_lines_are_skipped() {
        let file: LabelFile = "# a comment\n\n## another\n#\n#00ff00 ok\n   \n".parse().unwrap();
        assert_eq!(file.specs(), [spec("ok", "00ff00", "")]);
    }

    #[test]
    fn flags_may_be_the_only_field_and_a_name_may_have_spaces() {
        let file: LabelFile = "#123456 good first issue ;archived,exclusive".parse().unwrap();
        let got = &file.specs()[0];
        assert_eq!(got.name, "good first issue");
        assert_eq!((got.description.as_str(), got.exclusive, got.archived), ("", true, true));
    }

    #[test]
    fn a_bad_colour_names_its_line() {
        let e = "#00ff00 fine\n#00ff0 typo\n".parse::<LabelFile>().unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().starts_with("line 2: \"#00ff0\" is not a colour"), "{e}");
        let e = "\n\n#00ff00\n".parse::<LabelFile>().unwrap_err();
        assert!(e.to_string().starts_with("line 3: "), "{e}");
        let e = "#00ff00 x ;exclusive ;more".parse::<LabelFile>().unwrap_err();
        assert!(e.to_string().contains("one last field"), "{e}");
        assert!("# only a comment\n".parse::<LabelFile>().is_err(), "no labels at all");
    }

    fn label(name: &str, color: &str, description: &str, exclusive: bool) -> Label {
        serde_json::from_value(serde_json::json!({
            "id": 1, "name": name, "color": color, "description": description,
            "exclusive": exclusive, "is_archived": false
        }))
        .unwrap()
    }

    #[test]
    fn render_then_parse_round_trips() {
        let labels = [
            label("bug", "e11d21", "Something is broken", false),
            label("scope/one", "#0075CA", "", true),
            label("plain", "fff", "", false),
        ];
        let text = LabelFile::render(&labels).unwrap();
        assert_eq!(
            text,
            "#e11d21 bug ;Something is broken\n#0075ca scope/one ; ;exclusive\n#fff plain\n"
        );
        let back: LabelFile = text.parse().unwrap();
        let want: Vec<LabelSpec> = labels.iter().map(|l| LabelSpec::try_from(l).unwrap()).collect();
        assert_eq!(back.specs(), want);
    }

    /// Bug this prevents: a label exported as a row that imports as a different label.
    #[test]
    fn a_label_no_row_can_hold_is_refused() {
        for bad in [
            label("a;b", "e11d21", "", false),
            label("x", "e11d21", "two\nlines", false),
            label("y", "e11d21", "exclusive", false),
        ] {
            let e = LabelFile::render(&[bad]).unwrap_err();
            assert!(e.to_string().contains("--json"), "{e}");
        }
    }
}
