//! `--template`: a hand-written Go-template subset.
//!
//! # Why hand-written
//!
//! A Go-template crate would bring the *whole* language — `define`/`block`/`template`,
//! `with`, Go's full `printf` verb and flag set, comparison functions, and reflection
//! semantics that only make sense over Go values. `gh` exposes a small, documented subset, and
//! users copy `gh` templates verbatim. Implementing exactly that subset over
//! `serde_json::Value` is roughly 700 lines including tests, and it means every construct that
//! parses is a construct we have tested, rather than a construct that might work depending on
//! how the crate maps Go's reflection onto JSON.
//!
//! # The subset
//!
//! `{{ }}` actions with `{{-` / `-}}` whitespace trimming · `.field` and `.a.b` paths (a
//! numeric segment indexes an array) · `$`, `$var`, and `:=` assignment · string, number,
//! `true`/`false`/`nil` literals · pipelines (`a | f x`, Go's "piped value is the last
//! argument" rule) · `if`/`else`/`end` · `range`/`else`/`end` with one or two variables ·
//! parenthesized sub-pipelines · the eleven functions in [`funcs::FUNCTIONS`], including
//! `printf` over the verbs in [`funcs::PRINTF_VERBS`].
//!
//! Missing data yields the empty string; only template *authoring* mistakes are errors. See
//! [`eval`].

pub mod eval;
pub mod funcs;
pub mod lex;
pub mod parse;

use gitea_core::Error;
use serde_json::Value;

use super::tty::Term;

/// A parsed template, ready to render many values.
///
/// Parsed once and reused: with `--paginate` the template is applied per page, and reparsing
/// would repay the cost on every HTTP round trip and could report a syntax error on page 7
/// after six pages had printed.
#[derive(Debug, Clone)]
pub struct Template {
    nodes: Vec<parse::Node>,
    source: String,
}

impl Template {
    pub fn parse(source: &str) -> Result<Self, Error> {
        Ok(Self { nodes: parse::parse(source)?, source: source.to_string() })
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    /// Render one value.
    ///
    /// Table rows buffered by `tablerow` are flushed at the end even if the template never
    /// calls `tablerender`. See [`eval::render`].
    ///
    /// Drawn for a terminal, every string in `data` is [defanged](crate::output::table::defang_block)
    /// first, and a key where `range` prints it: the server's text reaches the template clean,
    /// so what `color`, `autocolor` and `hyperlink` add is the only control in the output and is
    /// trusted as it is. Numbers, booleans and the shape of the data are untouched, so truthiness and
    /// `printf` see what they always saw. Into a pipe or an `--output` file the data is used as
    /// it came: those get the exact bytes. (`--json` and `--jq` never come here, and stay raw.)
    pub fn render(&self, data: &Value, term: &Term) -> Result<String, Error> {
        if term.tty {
            eval::render(&self.nodes, &defanged(data), term)
        } else {
            eval::render(&self.nodes, data, term)
        }
    }
}

/// `value` with every string in it, at any depth, defanged as a block (its lines and tabs kept).
/// Object keys are left as they are, so a lookup finds the field it names; `range`, the one
/// place a template prints a key, defangs it there.
fn defanged(value: &Value) -> Value {
    use crate::output::table::defang_block;
    match value {
        Value::String(s) => Value::String(defang_block(s)),
        Value::Array(items) => Value::Array(items.iter().map(defanged).collect()),
        Value::Object(map) => {
            Value::Object(map.iter().map(|(k, v)| (k.clone(), defanged(v))).collect())
        }
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::tty::MapEnv;
    use serde_json::json;

    fn prs() -> Value {
        json!([
            {"number": 1, "title": "add the widget subsystem, which is quite a long title",
             "state": "open", "draft": false, "html_url": "https://forge.example/o/r/pulls/1",
             "labels": [{"name": "bug"}, {"name": "ui"}], "created_at": "2024-06-01T15:04:05Z"},
            {"number": 22, "title": "fix", "state": "merged", "draft": true,
             "html_url": "https://forge.example/o/r/pulls/22",
             "labels": [], "created_at": "2024-06-01T09:00:00Z"}
        ])
    }

    fn render(src: &str, term: &Term) -> String {
        Template::parse(src).expect(src).render(&prs(), term).expect(src)
    }

    /// Bug this prevents: object keys rewritten in the data a template looks up, so a key the
    /// name filter changes (one with an RLM, a zero-width space) no longer matched the field the
    /// template named, and a key printed by `range` escaped the marks prose keeps. Keys are
    /// left as they are for lookups and defanged, as prose, only where `range` prints one.
    #[test]
    fn keys_are_looked_up_as_they_are_and_defanged_where_printed() {
        let term = Term::tty(80);
        let data = json!({"x\u{200f}y": 1, "k\u{1b}": 2});
        let t = Template::parse("{{range $k, $v := .}}{{$k}}={{$v}} {{end}}").unwrap();
        assert_eq!(t.render(&data, &term).unwrap(), "x\u{200f}y=1 k^[=2 ");
        assert_eq!(defanged(&data), json!({"x\u{200f}y": 1, "k\u{1b}": 2}));
    }

    #[test]
    fn tablerow_cells_are_defanged_and_only_styling_is_drawn() {
        // **Security.** Bug this prevents: a value the server sent passing into a template's
        // table with its escapes, so an SGR in a title could hide the row. The data is
        // defanged before the template sees it, so only what `color`, `autocolor` and
        // `hyperlink` add reaches the terminal as a sequence.
        let term = Term { color: true, ..Term::tty(80) };
        let data = serde_json::json!([{"title": "x\u{1b}[8mhidden", "state": "open\u{1b}]0;t\u{7}"}, {"title": "y", "state": "open"}]);
        let out = Template::parse("{{range .}}{{tablerow .title (autocolor .state)}}{{end}}")
            .unwrap()
            .render(&data, &term)
            .unwrap();
        assert!(out.contains("x^[[8mhidden"), "{out:?}");
        assert!(out.contains("open^[]0;t^G"), "{out:?}");
        // Gea's own colour around the defanged state survives.
        assert!(out.contains('\x1b'), "{out:?}");
    }

    /// **Security.** Bug this prevents: a `--template` table piped to `less -R` passing a
    /// title's escape sequences through: in a pipe the data is raw, and every
    /// `tablerow` cell was drawn as it was. A cell is prose wherever it goes, and only what
    /// `color`, `autocolor` or `hyperlink` made is drawn.
    #[test]
    fn tablerow_cells_are_prose_in_a_pipe_too() {
        let data = serde_json::json!([{"title": "x\u{1b}[8mhidden\tcol", "state": "open"}]);
        let piped = Template::parse("{{range .}}{{tablerow .title .state}}{{end}}")
            .unwrap()
            .render(&data, &Term::piped())
            .unwrap();
        assert_eq!(piped, "x^[[8mhidden col\topen\n");
    }

    /// Bug this prevents: gea's own colour escaped once it passed through a variable
    /// (`{{$s := autocolor .state}}{{$s}}`, `{{tablerow $s}}`), because whether text was drawn
    /// was read from the expression's syntax. What gea drew is known by the value itself.
    #[test]
    fn styling_survives_a_variable() {
        let term = Term { color: true, ..Term::tty(80) };
        let data = serde_json::json!([{"title": "t", "state": "open"}]);
        let render = |src: &str| Template::parse(src).unwrap().render(&data, &term).unwrap();
        let direct = render("{{range .}}{{$s := autocolor .state}}{{$s}}{{end}}");
        assert!(direct.contains("\u{1b}[") && !direct.contains("^["), "{direct:?}");
        let row = render("{{range .}}{{$s := autocolor .state}}{{tablerow $s .title}}{{end}}");
        assert!(row.contains("\u{1b}[") && !row.contains("^["), "{row:?}");
    }

    /// **Security.** Bug this prevents: a `range` key wrapped in `color` skipping the last
    /// defang, so `{{color "red" $k}}` ran an OSC sequence a key held. Only gea's own
    /// sequences are drawn; the text inside them is defanged.
    #[test]
    fn a_coloured_key_is_still_defanged() {
        let term = Term { color: true, ..Term::tty(80) };
        let data = serde_json::json!({"k\u{1b}]0;x\u{7}": 1});
        let out = Template::parse(r#"{{range $k, $v := .}}{{color "red" $k}}{{end}}"#)
            .unwrap()
            .render(&data, &term)
            .unwrap();
        assert!(out.contains("k^[]0;x^G"), "{out:?}");
        assert!(out.contains("\u{1b}["), "gea's colour stays: {out:?}");
    }

    /// **Security.** Bug this prevents: in a pipe, a `tablerow` cell holding any styling call
    /// passing the rest of the cell raw (`printf "%s %s" .title (autocolor .state)`). The parts
    /// gea did not draw are defanged there too.
    #[test]
    fn a_mixed_tablerow_cell_is_defanged_in_a_pipe() {
        let data = serde_json::json!([{"title": "x\u{1b}[8mhidden", "state": "open"}]);
        let out = Template::parse(
            r#"{{range .}}{{tablerow (printf "%s %s" .title (autocolor .state))}}{{end}}"#,
        )
        .unwrap()
        .render(&data, &Term::piped())
        .unwrap();
        assert_eq!(out, "x^[[8mhidden open\n");
    }

    /// Bug this prevents: an explicit `{{tablerender}}` on a terminal escaping the reset the
    /// table adds when it truncates a styled cell, so the row ended `^[[0m`, while the implicit
    /// flush at the end of the template did not; and a truncated link left open, so every line
    /// after it was part of the link. Both flushes are one, and a truncation closes a link.
    #[test]
    fn a_truncated_styled_cell_ends_cleanly_however_the_table_is_flushed() {
        let term = Term { color: true, hyperlinks: true, width: 24, tty: true };
        let long = "a title long enough to be cut at this width";
        let data = serde_json::json!([{"title": long, "url": "https://git.example.org/o/r"}]);
        for src in [
            r#"{{range .}}{{tablerow "x" (color "red" .title)}}{{end}}{{tablerender}}"#,
            r#"{{range .}}{{tablerow "x" (color "red" .title)}}{{end}}"#,
            r#"{{range .}}{{tablerow "x" (hyperlink .url .title)}}{{end}}{{tablerender}}"#,
        ] {
            let out = Template::parse(src).unwrap().render(&data, &term).unwrap();
            assert!(!out.contains("^["), "{src}: {out:?}");
            let opened = out.matches("\x1b]8;;https").count();
            assert_eq!(opened, out.matches("\x1b]8;;\x1b\\").count(), "{src}: {out:?}");
        }
    }

    /// Bug this prevents: `{{printf "%s== end ==" tablerender}}` printing `== end ==` before
    /// the table, because `tablerender` held its table until the action was written. The table
    /// is the call's value, written where the call is.
    #[test]
    fn tablerender_writes_its_table_where_it_is_called() {
        let out = render(
            r#"{{range .}}{{tablerow .number}}{{end}}{{printf "%s== end ==" tablerender}}"#,
            &Term::piped(),
        );
        assert_eq!(out, "1\n22\n== end ==");
    }

    /// Bug this prevents: a styling call around another (`hyperlink .url (color "cyan" .title)`,
    /// `color "bold" (autocolor .state)`) escaping the inner call's sequences as `^[[36m`,
    /// because the outer one defanged its whole argument. Only the data in it is defanged.
    #[test]
    fn styling_nests() {
        let term = Term { color: true, hyperlinks: true, ..Term::tty(80) };
        let data = serde_json::json!({"title": "t", "state": "open", "url": "https://h/x"});
        for src in [
            r#"{{hyperlink .url (color "cyan" .title)}}"#,
            r#"{{color "bold" (autocolor .state)}}"#,
        ] {
            let out = Template::parse(src).unwrap().render(&data, &term).unwrap();
            assert!(!out.contains("^["), "{src}: {out:?}");
            assert!(out.matches('\u{1b}').count() >= 4, "{src}: {out:?}");
        }
    }

    /// **Security.** Bug this prevents: a `range` key holding exactly a sequence gea draws
    /// (`\x1b[0m`, or a colour a call in the same template drew) passing through as gea's own,
    /// because what gea drew was recognised by its text. It is recognised by where it came
    /// from: the key's copy is shown, not obeyed.
    #[test]
    fn a_key_spelling_a_drawn_sequence_is_still_shown() {
        let term = Term { color: true, ..Term::tty(80) };
        let data = serde_json::json!({"\u{1b}[0m\u{1b}[31mk": "open"});
        let out = Template::parse(r#"{{range $k, $v := .}}{{autocolor $v}}{{$k}}{{end}}"#)
            .unwrap()
            .render(&data, &term)
            .unwrap();
        assert!(out.contains("^[[0m^[[31mk"), "{out:?}");
    }

    /// Bug this prevents: a styled value losing its styling (its SGR escaped as `^[`) once a
    /// template truncated, formatted or joined it. Styling survives `truncate`, `printf` and
    /// `join`, and the server text mixed into it was defanged before the template saw it.
    #[test]
    fn styling_survives_truncate_printf_and_join() {
        let term = Term { color: true, ..Term::tty(80) };
        let data = serde_json::json!([{"title": "t\u{1b}]0;x\u{7}", "state": "open"}]);
        for src in [
            "{{range .}}{{tablerow (truncate 3 (autocolor .state))}}{{end}}",
            "{{range .}}{{tablerow (printf \"%s %s\" .title (autocolor .state))}}{{end}}",
            "{{range .}}{{tablerow (join \", \" (pluck \"state\" $))}}{{end}}",
        ] {
            let out = Template::parse(src).unwrap().render(&data, &term).unwrap();
            assert!(!out.contains("^[["), "{src}: gea's colour was escaped: {out:?}");
            assert!(!out.contains("\x1b]0;x"), "{src}: the title reached the terminal: {out:?}");
        }
        let out = Template::parse("{{range .}}{{tablerow (truncate 3 (autocolor .state))}}{{end}}")
            .unwrap()
            .render(&data, &term)
            .unwrap();
        assert!(out.contains("\x1b[32m"), "{out:?}");
    }

    /// Bug this prevents: styled values carried as marker objects, which made an empty styled
    /// value truthy (`{{if autocolor .missing}}` ran its body) and changed what `printf`
    /// saw. Every server string is defanged before the template sees it, so values stay what
    /// they are and styling is trusted as it comes.
    #[test]
    fn values_are_plain_and_already_defanged() {
        let term = Term { color: true, ..Term::tty(80) };
        let data = serde_json::json!({"title": "t\u{1b}]0;x\u{7}", "state": "open", "n": 1.7});
        let render = |src: &str| Template::parse(src).unwrap().render(&data, &term);
        assert_eq!(render("{{if autocolor .missing}}X{{end}}").unwrap(), "");
        assert!(render("{{printf \"%d\" .n}}").is_err(), "%d on a float is still an error");
        assert_eq!(render("{{printf \"%s\" .title}}").unwrap(), "t^[]0;x^G");
        let row = render("{{tablerow .title (truncate 3 (autocolor .state))}}").unwrap();
        assert!(row.contains("t^[]0;x^G") && row.contains("\x1b[32m"), "{row:?}");
    }

    /// Bug this prevents: a template's output defanged into a pipe or an `--output` file,
    /// which the docs promise exact bytes, and a map key reaching a terminal raw. Only output
    /// drawn for a terminal is defanged, and there the keys are too.
    #[test]
    fn data_is_defanged_for_a_terminal_only_keys_included() {
        let data = serde_json::json!({"title": "t\u{1b}]0;x\u{7}", "k\u{1b}[2J": 1});
        let render =
            |term: &Term, src: &str| Template::parse(src).unwrap().render(&data, term).unwrap();
        let tty = Term::tty(80);
        assert_eq!(render(&Term::piped(), "{{.title}}"), "t\u{1b}]0;x\u{7}");
        assert_eq!(render(&tty, "{{.title}}"), "t^[]0;x^G");
        let keys = "{{range $k, $v := .}}{{$k}};{{end}}";
        assert!(render(&tty, keys).contains("k^[[2J;"), "{}", render(&tty, keys));
        assert!(render(&Term::piped(), keys).contains("k\u{1b}[2J;"));
    }

    /// Bug this prevents: a template that builds rows but never calls `{{tablerender}}`
    /// exiting 0 with no output, which reads exactly like "the API returned nothing".
    #[test]
    fn tablerow_without_tablerender_auto_flushes() {
        let src = "{{range .}}{{tablerow .number .state .title}}{{end}}";
        let with = "{{range .}}{{tablerow .number .state .title}}{{end}}{{tablerender}}";
        let term = Term::tty(80);
        assert_eq!(render(src, &term), render(with, &term));
        assert!(render(src, &term).contains("open"));
    }

    /// Bug this prevents: `tablerender` leaving the buffer full, so a second table repeats the
    /// first table's rows.
    #[test]
    fn tablerender_clears_the_buffer() {
        let src = "{{range .}}{{tablerow .number}}{{end}}{{tablerender}}--\n{{tablerender}}";
        assert_eq!(render(src, &Term::tty(80)), "1\n22\n--\n");
    }

    /// Bug this prevents: `tablerender` growing its own width algorithm, so the same data
    /// renders differently under `--template` than under the default human view.
    #[test]
    fn tablerender_uses_the_same_renderer_as_the_default_view() {
        let src = "{{range .}}{{tablerow .number .state}}{{end}}";
        // On a TTY: padded columns.
        insta::assert_snapshot!(render(src, &Term::tty(80)), @r"
        1   open
        22  merged
        ");
        // Piped: TSV, no padding.
        assert_eq!(render(src, &Term::piped()), "1\topen\n22\tmerged\n");
    }

    /// Bug this prevents: `tablerow` printing its arguments as it goes, so the row appears
    /// twice (once inline, once in the table).
    #[test]
    fn tablerow_itself_prints_nothing() {
        let src = "[{{tablerow \"a\" \"b\"}}]";
        assert_eq!(render(src, &Term::piped()), "[]a\tb\n");
    }

    /// Bug this prevents: `{{-` / `-}}` not trimming, so a `range` written readably across
    /// several lines emits a blank line and two spaces of indentation per iteration.
    #[test]
    fn whitespace_trimming() {
        let trimmed = "{{range . -}}\n  {{.number}}\n{{- end}}";
        assert_eq!(render(trimmed, &Term::piped()), "122");
        // Without the markers, the template's own layout leaks into the output.
        let untrimmed = "{{range .}}\n  {{.number}}\n{{end}}";
        assert_eq!(render(untrimmed, &Term::piped()), "\n  1\n\n  22\n");
    }

    /// Every template function, in one golden, on a TTY with color forced so the styling
    /// functions actually emit something.
    ///
    /// Bug this prevents: a function silently changing shape (arity, argument order, output)
    /// during a refactor. Argument order is the fragile part — `truncate 30 .title` and
    /// `.title | truncate 30` must agree.
    #[test]
    fn all_functions() {
        let term = Term { tty: true, width: 80, color: true, hyperlinks: true };
        let src = concat!(
            "truncate:   [{{truncate 10 (index_placeholder)}}]\n",
            "truncate-p: [{{(index_placeholder) | truncate 10}}]\n",
            "join:       [{{.labels | pluck \"name\" | join \",\"}}]\n",
            "pluck:      [{{pluck \"name\" .labels}}]\n",
            "color:      [{{color \"bold+green\" .state}}]\n",
            "autocolor:  [{{autocolor .state}}]\n",
            "autocolor2: [{{autocolor \"cyan\" .state}}]\n",
            "hyperlink:  [{{hyperlink .html_url .title}}]\n",
            "timefmt:    [{{timefmt \"2006-01-02\" .created_at}}]\n",
            "printf:     [{{printf \"#%v %s (%d%%)\" .number .state .number}}]\n",
            "printf-p:   [{{printf \"#%v\" .number | autocolor \"green\"}}]\n",
            "tablerow:   [{{tablerow .number .state}}]{{tablerender}}",
        )
        .replace("(index_placeholder)", ".title");
        let out = Template::parse(&src)
            .unwrap()
            .render(&prs()[0], &term)
            .unwrap()
            // Escapes are replaced with visible markers so the golden stays readable and a
            // change to *which* escape is emitted still shows up in the diff.
            .replace('\x1b', "<ESC>");
        insta::assert_snapshot!(out);
    }

    /// The `--template` example from `docs/output.md`, **verbatim**.
    ///
    /// Bug this prevents: documentation rot. This exact expression was the reason `printf` had
    /// to exist at all — without it the headline example in our own docs failed with "unknown
    /// function". Copy any change to the doc into this string, or delete it from the doc.
    ///
    /// It also exercises Go's last-argument pipe rule against a real case: `printf` produces
    /// `#1`, and `| autocolor "green"` receives *that*, not `.number`.
    #[test]
    fn the_documented_template_example_works() {
        // docs/output.md, "## `--template`" — the argument to --template, unchanged.
        // `r##` because the expression itself contains `"#`.
        const DOC_EXAMPLE: &str = r##"{{range .}}{{tablerow (printf "#%v" .number | autocolor "green") .title .head_branch (timeago .updated_at)}}{{end}}"##;

        // Shaped like the `--json number,title,head_branch,updated_at` the doc pairs it with,
        // including the projected `null` for a field the server did not send.
        let data = json!([
            {"number": 1, "title": "add a thing", "head_branch": "feat/a",
             "updated_at": "2024-06-01T12:00:00Z"},
            {"number": 22, "title": "fix a thing", "head_branch": "fix/b", "updated_at": null}
        ]);

        let piped = Template::parse(DOC_EXAMPLE).unwrap().render(&data, &Term::piped()).unwrap();
        let rows: Vec<Vec<&str>> = piped.lines().map(|l| l.split('\t').collect()).collect();
        assert_eq!(rows.len(), 2, "{piped}");
        assert_eq!(rows[0][0], "#1", "printf's result, not .number");
        assert_eq!(rows[0][1], "add a thing");
        assert_eq!(rows[0][2], "feat/a");
        assert!(rows[0][3].ends_with(" ago"), "{:?}", rows[0][3]);
        // An absent timestamp yields an empty cell, and the cell is still there.
        assert_eq!(rows[1], vec!["#22", "fix a thing", "fix/b", ""]);

        // On a TTY the same expression colors the first column and pads instead of tabbing.
        let term = Term { tty: true, width: 100, color: true, hyperlinks: false };
        let tty = Template::parse(DOC_EXAMPLE).unwrap().render(&data, &term).unwrap();
        assert!(tty.contains("\x1b[32m#1\x1b[0m"), "{tty:?}");
        assert!(!tty.contains('\t'), "{tty:?}");
    }

    /// The `--jq` example from `docs/output.md` (the camelCase workaround offered in place of a
    /// `--json-case` flag), **verbatim**.
    ///
    /// Bug this prevents: shipping a documented `--jq` one-liner that `jaq` cannot even compile.
    /// It is long enough that nobody would notice by reading, and it is the answer we give to
    /// every user who asks for camelCase.
    #[test]
    fn the_documented_jq_camel_case_example_works() {
        // docs/output.md, "## Divergence 1" — the argument to --jq, unchanged.
        const DOC_EXAMPLE: &str = r#"map(with_entries(.key |= (split("_") | .[0] + (.[1:] | map(. | ascii_upcase[0:1] + .[1:]) | join(""))))) "#;

        let filter =
            crate::output::Filter::compile(DOC_EXAMPLE).expect("the doc example must compile");
        let data = json!([{"number": 1, "head_branch": "feat/a", "html_url": "u"}]);
        let out = filter.run(&data).unwrap();
        assert_eq!(
            serde_json::to_string(&out[0]).unwrap(),
            r#"[{"number":1,"headBranch":"feat/a","htmlUrl":"u"}]"#
        );
    }

    /// `timeago` is exercised separately because it reads the clock; the bucket boundaries are
    /// pinned by `funcs::timeago_between`. Here we only assert the plumbing: a real timestamp
    /// produces a relative phrase, and an unset one produces nothing.
    #[test]
    fn timeago_plumbing() {
        let t = Template::parse("[{{timeago .a}}][{{timeago .b}}]").unwrap();
        let data = json!({"a": "2020-01-01T00:00:00Z", "b": "0001-01-01T00:00:00Z"});
        let out = t.render(&data, &Term::piped()).unwrap();
        assert!(out.ends_with("ago][]"), "{out}");
    }

    /// Bug this prevents: an unknown function producing a bare "template error" with no clue
    /// which function was wrong or what is available.
    #[test]
    fn unknown_function_lists_what_exists() {
        let err =
            Template::parse("{{nope .x}}").unwrap().render(&json!({}), &Term::piped()).unwrap_err();
        let gitea_core::ErrorKind::Template { message, .. } = &*err.kind else { panic!() };
        assert!(message.contains("nope"), "{message}");
        assert!(message.contains("tablerender"), "{message}");
    }

    /// Bug this prevents: an arity mistake being absorbed (extra arguments ignored, missing
    /// ones defaulted), which turns a typo into wrong output instead of a message.
    #[test]
    fn arity_errors_name_the_function() {
        let err = Template::parse("{{truncate .x}}")
            .unwrap()
            .render(&json!({}), &Term::piped())
            .unwrap_err();
        let gitea_core::ErrorKind::Template { message, .. } = &*err.kind else { panic!() };
        assert!(message.contains("truncate takes 2"), "{message}");
    }

    /// Bug this prevents: styling functions emitting escapes when color is off, which would
    /// put them into TSV output.
    #[test]
    fn functions_respect_no_color() {
        let term = Term::detect_with(&MapEnv::new().with("NO_COLOR", "1"), true, Some(80));
        let out = Template::parse("{{color \"green\" .state}}{{autocolor .state}}")
            .unwrap()
            .render(&prs()[0], &term)
            .unwrap();
        assert_eq!(out, "openopen");
    }
}
