//! The compiled `--json` / `--jq` / `--template` triad.
//!
//! Six modules each held these same three fields and the same `pipeline()` built from them.
//! Owning the compiled [`Filter`] and [`Template`] separately from the borrowed [`Pipeline`] is
//! the reason it has to be a struct at all: a `--jq` expression is compiled **once**, before the
//! first request, and then applied to every page.
//!
//! Compiling early is not an optimisation. A typo in `--jq` has to be a usage error *before* the
//! command sends anything, or the user gets a mutation followed by a filter error.

use std::io::Write;

use gitea_core::error::Result;
use serde_json::Value;

use crate::global::GlobalOpts;
use crate::output::{Filter, Pipeline, Template, Term, project};

/// `--json`'s field selection plus the compiled `--jq` and `--template`.
#[derive(Debug, Default)]
pub struct Triad {
    fields: Option<Vec<String>>,
    /// `--csv` or JSON, for whatever `fields` selects.
    encoding: crate::output::Encoding,
    filter: Option<Filter>,
    template: Option<Template>,
}

impl Triad {
    /// Compile `--jq` and `--template`, carrying an already-resolved `--json` selection.
    ///
    /// The selection is passed in rather than resolved here because *which* field table to
    /// validate against is the caller's business, and because a bare `--json` has to be answered
    /// and the command stopped — a decision a constructor cannot express.
    pub fn compile(globals: &GlobalOpts, fields: Option<Vec<String>>) -> Result<Self> {
        Ok(Self {
            fields,
            encoding: globals.encoding,
            filter: globals.jq.as_deref().map(Filter::compile).transpose()?,
            template: globals.template.as_deref().map(Template::parse).transpose()?,
        })
    }

    /// Resolve `--json` against a **hand-declared** field table, then compile the rest.
    ///
    /// `Ok(None)` means bare `--json` was answered on stdout and the command is finished — field
    /// discovery short-circuits before any HTTP request, so it needs neither a token nor a
    /// network. See `docs/output.md`, divergence 2.
    ///
    /// The table is local, not generated, because `auth status`, `config list` and `status`
    /// describe **gea's own state**: there is no operation in `gitea_client::fields` to borrow
    /// names from. `docs/porcelain-conventions.md` forbids inventing field names, and this is the
    /// case it allows — the object is not the API's, so there are no API names to be faithful to.
    /// Declaring one locally keeps the two properties that matter anyway: bare `--json` lists the
    /// names, and an unknown one is a usage error carrying a suggestion instead of a silently
    /// empty column.
    pub fn for_local_table(
        globals: &GlobalOpts,
        table: &[project::FieldSpec],
    ) -> Result<Option<Self>> {
        let fields = match globals.json.as_deref() {
            None => None,
            Some(raw) => match project::resolve(raw, table)? {
                project::Selection::Discover => {
                    let term = Term::detect();
                    let mut out = crate::output::stdout();
                    project::write_field_list(table, &term, &mut out)?;
                    out.flush()?;
                    return Ok(None);
                }
                project::Selection::Fields(f) => Some(f),
            },
        };
        Self::compile(globals, fields).map(Some)
    }

    /// Compile the triad for output that no field table describes — `gea api` and `gea web`
    /// answer for endpoints this build may not know. `--json a,b` selects those keys as typed,
    /// and a bare `--json` selects nothing away: the whole document.
    ///
    /// The one place such a list is split, so the callers cannot disagree about what bare
    /// `--json` means (they did: one projected everything away and printed `{}`).
    pub fn untabled(globals: &GlobalOpts) -> Result<Self> {
        let fields = globals.json.as_deref().map(split_fields).filter(|f| !f.is_empty());
        if globals.encoding == crate::output::Encoding::Csv && fields.is_none() {
            return Err(super::usage(
                "this output has no field list to choose from; name the columns, as in \
                 --csv id,name",
            ));
        }
        Self::compile(globals, fields)
    }

    pub fn pipeline(&self) -> Pipeline<'_> {
        Pipeline::new()
            .fields(self.fields.as_deref())
            .encoding(self.encoding)
            .jq(self.filter.as_ref())
            .template(self.template.as_ref())
    }

    /// True when the caller asked for machine-readable output, so the human view is skipped.
    ///
    /// All three flags, not just `--json`: a command that checked only `--json` would print the
    /// human table *and* the filtered document for `--jq`.
    pub fn is_explicit(&self) -> bool {
        self.fields.is_some() || self.filter.is_some() || self.template.is_some()
    }

    /// Render one document through the pipeline.
    pub fn render(&self, value: Value, term: &Term, out: &mut impl Write) -> Result<()> {
        self.pipeline().render(value, term, out)?;
        out.flush()?;
        Ok(())
    }
}

/// A field list as typed, trimmed, empties dropped: `"id, name,"` is `["id", "name"]`.
pub fn split_fields(list: &str) -> Vec<String> {
    list.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bare `--json` must answer on stdout and stop, without a token or a network.
    #[test]
    fn bare_json_lists_a_local_field_table_and_stops() {
        const TABLE: &[project::FieldSpec] =
            &[project::FieldSpec { name: "host", kind: project::FieldKind::Str, doc: "the host" }];
        let globals = GlobalOpts { json: Some(String::new()), ..GlobalOpts::default() };
        assert!(Triad::for_local_table(&globals, TABLE).unwrap().is_none());

        let globals = GlobalOpts { json: Some("host".to_owned()), ..GlobalOpts::default() };
        assert!(Triad::for_local_table(&globals, TABLE).unwrap().unwrap().is_explicit());

        // An unknown field is a usage error, not an empty column.
        let globals = GlobalOpts { json: Some("hots".to_owned()), ..GlobalOpts::default() };
        assert_eq!(Triad::for_local_table(&globals, TABLE).unwrap_err().exit_code(), 2);

        // None of the three flags means the human view: nothing is explicit.
        assert!(
            !Triad::for_local_table(&GlobalOpts::default(), TABLE).unwrap().unwrap().is_explicit()
        );
    }
}
