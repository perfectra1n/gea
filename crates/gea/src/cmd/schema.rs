//! `gea schema` — the fields `--json` and `--csv` select, for every command at once.
//!
//! Bare `--json` answers the same question for one command. This answers it for all of them, as
//! one JSON document a program can read without running anything else, and it is what a tool
//! generating bindings or completions for gea's output should read.
//!
//! # Adding a command
//!
//! A command that takes `--json` gets a row in [`SCHEMA`] naming the same field table it resolves
//! `--json` against. `crates/gea/tests/schema.rs` runs every command's bare `--json` and fails
//! when a command lists fields with no row here, or a row that disagrees with what the command
//! lists — so this table cannot drift from the commands it describes.

use clap::Args as ClapArgs;
use gitea_client::fields as f;
use gitea_core::Result;
use serde_json::{Value, json};

use super::support::{self, FieldTable};
use crate::cmd::support::{Emit, Prepared};
use crate::global::GlobalOpts;

/// The layout of the document, bumped when a key changes meaning.
pub const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, ClapArgs)]
#[command(after_long_help = LONG_HELP)]
pub struct Args {
    /// Only the commands under this one, e.g. `pr` or `issue list`
    #[arg(value_name = "COMMAND", num_args = 0.., trailing_var_arg = true)]
    pub command: Vec<String>,
}

const LONG_HELP: &str = "\
Print, as JSON, the fields --json and --csv select for every command that has them.

  gea schema
  gea schema issue list
  gea schema --jq '.commands[] | select(.command == \"gea pr view\") | .fields[].name'

Each command lists its fields with a JSON type and a description. The document
carries a schema_version that changes only when its own layout does.";

/// Every command with a `--json` field table, and that table.
pub const SCHEMA: &[(&str, FieldTable)] = &[
    ("activity", FieldTable::Model(f::FIELDS_ACTIVITY)),
    ("admin cron list", FieldTable::Model(f::FIELDS_CRON)),
    ("admin email search", FieldTable::Model(f::FIELDS_EMAIL)),
    ("admin org create", FieldTable::Model(f::FIELDS_ORGANIZATION)),
    ("admin org list", FieldTable::Model(f::FIELDS_ORGANIZATION)),
    ("admin repo create", FieldTable::Model(f::FIELDS_REPOSITORY)),
    ("admin repo list", FieldTable::Model(f::FIELDS_REPOSITORY)),
    ("admin runner list", FieldTable::Model(f::FIELDS_ACTION_RUNNER)),
    ("admin user badge list", FieldTable::Model(f::FIELDS_BADGE)),
    ("admin user create", FieldTable::Model(f::FIELDS_USER)),
    ("admin user edit", FieldTable::Model(f::FIELDS_USER)),
    ("admin user key add", FieldTable::Model(f::FIELDS_PUBLIC_KEY)),
    ("admin user key list", FieldTable::Model(f::FIELDS_PUBLIC_KEY)),
    ("admin user list", FieldTable::Model(f::FIELDS_USER)),
    ("admin user view", FieldTable::Model(f::FIELDS_USER)),
    ("alias list", FieldTable::Local(super::alias::FIELDS)),
    ("auth status", FieldTable::Local(super::auth::status::FIELDS)),
    ("block list", FieldTable::Model(f::FIELDS_USER)),
    ("branch create", FieldTable::Model(f::FIELDS_BRANCH)),
    ("branch list", FieldTable::Model(f::FIELDS_BRANCH)),
    ("branch protect", FieldTable::Model(f::FIELDS_BRANCH_PROTECTION)),
    ("branch protection list", FieldTable::Model(f::FIELDS_BRANCH_PROTECTION)),
    ("branch protection view", FieldTable::Model(f::FIELDS_BRANCH_PROTECTION)),
    ("branch view", FieldTable::Model(f::FIELDS_BRANCH)),
    ("ci", FieldTable::Model(f::FIELDS_ACTION_WORKFLOW_RUN)),
    ("ci status", FieldTable::Model(f::FIELDS_ACTION_WORKFLOW_RUN)),
    ("commit compare", FieldTable::Model(f::FIELDS_COMPARE)),
    ("commit list", FieldTable::Model(f::FIELDS_COMMIT)),
    ("commit pr", FieldTable::Model(f::FIELDS_PULL_REQUEST)),
    ("commit status", FieldTable::Model(f::FIELDS_COMBINED_STATUS)),
    ("commit view", FieldTable::Model(f::FIELDS_COMMIT)),
    ("config get", FieldTable::Local(super::config::FIELDS)),
    ("config list", FieldTable::Local(super::config::FIELDS)),
    ("config path", FieldTable::Local(super::config::PATH_FIELDS)),
    ("deploy-key add", FieldTable::Model(f::FIELDS_DEPLOY_KEY)),
    ("deploy-key list", FieldTable::Model(f::FIELDS_DEPLOY_KEY)),
    ("deploy-key view", FieldTable::Model(f::FIELDS_DEPLOY_KEY)),
    ("doctor", FieldTable::Local(super::doctor::FIELDS)),
    ("git-hook edit", FieldTable::Model(f::FIELDS_GIT_HOOK)),
    ("git-hook list", FieldTable::Model(f::FIELDS_GIT_HOOK)),
    ("git-hook view", FieldTable::Model(f::FIELDS_GIT_HOOK)),
    ("issue attachment delete", FieldTable::Model(f::FIELDS_ATTACHMENT)),
    ("issue attachment download", FieldTable::Model(f::FIELDS_ATTACHMENT)),
    ("issue attachment edit", FieldTable::Model(f::FIELDS_ATTACHMENT)),
    ("issue attachment list", FieldTable::Model(f::FIELDS_ATTACHMENT)),
    ("issue attachment upload", FieldTable::Model(f::FIELDS_ATTACHMENT)),
    ("issue close", FieldTable::Model(f::FIELDS_ISSUE)),
    ("issue comment", FieldTable::Model(f::FIELDS_COMMENT)),
    ("issue create", FieldTable::Model(f::FIELDS_ISSUE)),
    ("issue delete", FieldTable::Model(f::FIELDS_ISSUE)),
    ("issue depends add", FieldTable::Model(f::FIELDS_ISSUE)),
    ("issue depends list", FieldTable::Model(f::FIELDS_ISSUE)),
    ("issue depends remove", FieldTable::Model(f::FIELDS_ISSUE)),
    ("issue edit", FieldTable::Model(f::FIELDS_ISSUE)),
    ("issue list", FieldTable::Model(f::FIELDS_ISSUE)),
    ("issue lock", FieldTable::Model(f::FIELDS_ISSUE)),
    ("issue pin", FieldTable::Model(f::FIELDS_ISSUE)),
    ("issue reopen", FieldTable::Model(f::FIELDS_ISSUE)),
    ("issue timeline", FieldTable::Model(f::FIELDS_TIMELINE_COMMENT)),
    ("issue unlock", FieldTable::Model(f::FIELDS_ISSUE)),
    ("issue unpin", FieldTable::Model(f::FIELDS_ISSUE)),
    ("issue view", FieldTable::Model(f::FIELDS_ISSUE)),
    ("label clone", FieldTable::Model(f::FIELDS_LABEL)),
    ("label create", FieldTable::Model(f::FIELDS_LABEL)),
    ("label delete", FieldTable::Model(f::FIELDS_LABEL)),
    ("label edit", FieldTable::Model(f::FIELDS_LABEL)),
    ("label export", FieldTable::Model(f::FIELDS_LABEL)),
    ("label import", FieldTable::Model(f::FIELDS_LABEL)),
    ("label list", FieldTable::Model(f::FIELDS_LABEL)),
    ("milestone close", FieldTable::Model(f::FIELDS_MILESTONE)),
    ("milestone create", FieldTable::Model(f::FIELDS_MILESTONE)),
    ("milestone delete", FieldTable::Model(f::FIELDS_MILESTONE)),
    ("milestone edit", FieldTable::Model(f::FIELDS_MILESTONE)),
    ("milestone issue add", FieldTable::Model(f::FIELDS_ISSUE)),
    ("milestone issue remove", FieldTable::Model(f::FIELDS_ISSUE)),
    ("milestone issues", FieldTable::Model(f::FIELDS_ISSUE)),
    ("milestone list", FieldTable::Model(f::FIELDS_MILESTONE)),
    ("milestone reopen", FieldTable::Model(f::FIELDS_MILESTONE)),
    ("milestone view", FieldTable::Model(f::FIELDS_MILESTONE)),
    ("mirror add", FieldTable::Model(f::FIELDS_PUSH_MIRROR)),
    ("mirror list", FieldTable::Model(f::FIELDS_PUSH_MIRROR)),
    ("mirror status", FieldTable::Model(f::FIELDS_PUSH_MIRROR)),
    ("nodeinfo limits", FieldTable::Model(f::FIELDS_GENERAL_API_SETTINGS)),
    ("notification list", FieldTable::Model(f::FIELDS_NOTIFICATION_THREAD)),
    ("notification pin", FieldTable::Model(f::FIELDS_NOTIFICATION_THREAD)),
    ("notification read", FieldTable::Model(f::FIELDS_NOTIFICATION_THREAD)),
    ("notification unpin", FieldTable::Model(f::FIELDS_NOTIFICATION_THREAD)),
    ("notification unread", FieldTable::Model(f::FIELDS_NOTIFICATION_THREAD)),
    ("notification view", FieldTable::Model(f::FIELDS_NOTIFICATION_THREAD)),
    ("notification watch", FieldTable::Model(f::FIELDS_NOTIFICATION_THREAD)),
    ("org create", FieldTable::Model(f::FIELDS_ORGANIZATION)),
    ("org edit", FieldTable::Model(f::FIELDS_ORGANIZATION)),
    ("org list", FieldTable::Model(f::FIELDS_ORGANIZATION)),
    ("org member list", FieldTable::Model(f::FIELDS_USER)),
    ("org view", FieldTable::Model(f::FIELDS_ORGANIZATION)),
    ("package files", FieldTable::Model(f::FIELDS_PACKAGE_FILE)),
    ("package list", FieldTable::Model(f::FIELDS_PACKAGE)),
    ("package versions", FieldTable::Model(f::FIELDS_PACKAGE)),
    ("package view", FieldTable::Model(f::FIELDS_PACKAGE)),
    ("pr attachment delete", FieldTable::Model(f::FIELDS_ATTACHMENT)),
    ("pr attachment download", FieldTable::Model(f::FIELDS_ATTACHMENT)),
    ("pr attachment edit", FieldTable::Model(f::FIELDS_ATTACHMENT)),
    ("pr attachment list", FieldTable::Model(f::FIELDS_ATTACHMENT)),
    ("pr attachment upload", FieldTable::Model(f::FIELDS_ATTACHMENT)),
    ("pr backport", FieldTable::Model(f::FIELDS_PULL_REQUEST)),
    ("pr checks", FieldTable::Model(f::FIELDS_COMBINED_STATUS)),
    ("pr comment", FieldTable::Model(f::FIELDS_COMMENT)),
    ("pr create", FieldTable::Model(f::FIELDS_PULL_REQUEST)),
    ("pr delete", FieldTable::Model(f::FIELDS_PULL_REQUEST)),
    ("pr edit", FieldTable::Model(f::FIELDS_PULL_REQUEST)),
    ("pr files", FieldTable::Model(f::FIELDS_CHANGED_FILE)),
    ("pr list", FieldTable::Model(f::FIELDS_PULL_REQUEST)),
    // A flag variant: `--local` lists branches, not pull requests.
    ("pr list --local", FieldTable::Local(crate::cmd::pr::local::FIELDS)),
    ("pr lock", FieldTable::Model(f::FIELDS_ISSUE)),
    ("pr pin", FieldTable::Model(f::FIELDS_PULL_REQUEST)),
    ("pr reply", FieldTable::Model(f::FIELDS_PULL_REVIEW_COMMENT)),
    ("pr review", FieldTable::Model(f::FIELDS_PULL_REVIEW)),
    ("pr review dismiss", FieldTable::Model(f::FIELDS_PULL_REVIEW)),
    ("pr review list", FieldTable::Model(f::FIELDS_PULL_REVIEW)),
    ("pr review submit", FieldTable::Model(f::FIELDS_PULL_REVIEW)),
    ("pr review undismiss", FieldTable::Model(f::FIELDS_PULL_REVIEW)),
    ("pr review view", FieldTable::Model(f::FIELDS_PULL_REVIEW)),
    ("pr status", FieldTable::Model(f::FIELDS_PULL_REQUEST)),
    ("pr threads", FieldTable::Model(f::FIELDS_PULL_REVIEW_COMMENT)),
    ("pr timeline", FieldTable::Model(f::FIELDS_TIMELINE_COMMENT)),
    ("pr unlock", FieldTable::Model(f::FIELDS_ISSUE)),
    ("pr unpin", FieldTable::Model(f::FIELDS_PULL_REQUEST)),
    ("pr view", FieldTable::Model(f::FIELDS_PULL_REQUEST)),
    ("project list", FieldTable::Local(super::project::LIST_FIELDS)),
    ("project view", FieldTable::Local(super::project::BOARD_FIELDS)),
    ("reaction add", FieldTable::Model(f::FIELDS_REACTION)),
    ("reaction list", FieldTable::Model(f::FIELDS_REACTION)),
    ("release create", FieldTable::Model(f::FIELDS_RELEASE)),
    ("release delete", FieldTable::Model(f::FIELDS_RELEASE)),
    ("release delete-asset", FieldTable::Model(f::FIELDS_ATTACHMENT)),
    ("release download", FieldTable::Model(f::FIELDS_RELEASE)),
    ("release edit", FieldTable::Model(f::FIELDS_RELEASE)),
    ("release edit-asset", FieldTable::Model(f::FIELDS_ATTACHMENT)),
    ("release list", FieldTable::Model(f::FIELDS_RELEASE)),
    ("release upload", FieldTable::Model(f::FIELDS_ATTACHMENT)),
    ("release view", FieldTable::Model(f::FIELDS_RELEASE)),
    ("repo activity", FieldTable::Model(f::FIELDS_ACTIVITY)),
    ("repo create", FieldTable::Model(f::FIELDS_REPOSITORY)),
    ("repo edit", FieldTable::Model(f::FIELDS_REPOSITORY)),
    ("repo fork", FieldTable::Model(f::FIELDS_REPOSITORY)),
    ("repo gitignore list", FieldTable::Local(super::repo::templates::NAME_FIELDS)),
    ("repo gitignore view", FieldTable::Model(f::FIELDS_GITIGNORE_TEMPLATE_INFO)),
    ("repo label-set list", FieldTable::Local(super::repo::templates::NAME_FIELDS)),
    ("repo label-set view", FieldTable::Model(f::FIELDS_LABEL_TEMPLATE)),
    ("repo license list", FieldTable::Model(f::FIELDS_LICENSES_TEMPLATE_LIST_ENTRY)),
    ("repo license view", FieldTable::Model(f::FIELDS_LICENSE_TEMPLATE_INFO)),
    ("repo list", FieldTable::Model(f::FIELDS_REPOSITORY)),
    ("repo migrate", FieldTable::Model(f::FIELDS_REPOSITORY)),
    ("repo view", FieldTable::Model(f::FIELDS_REPOSITORY)),
    ("run artifacts", FieldTable::Model(f::FIELDS_ACTION_ARTIFACT)),
    ("run cancel", FieldTable::Model(f::FIELDS_ACTION_WORKFLOW_RUN)),
    ("run jobs", FieldTable::Model(f::FIELDS_ACTION_WORKFLOW_JOB)),
    ("run list", FieldTable::Model(f::FIELDS_ACTION_WORKFLOW_RUN)),
    ("run runners", FieldTable::Model(f::FIELDS_ACTION_RUNNER)),
    ("run view", FieldTable::Model(f::FIELDS_ACTION_WORKFLOW_RUN)),
    ("runner list", FieldTable::Model(f::FIELDS_ACTION_RUNNER)),
    ("runner view", FieldTable::Model(f::FIELDS_ACTION_RUNNER)),
    ("search issues", FieldTable::Model(f::FIELDS_ISSUE)),
    ("search prs", FieldTable::Model(f::FIELDS_ISSUE)),
    ("search repos", FieldTable::Model(f::FIELDS_REPOSITORY)),
    ("search topics", FieldTable::Local(super::search::TOPIC_FIELDS)),
    ("search users", FieldTable::Model(f::FIELDS_USER)),
    ("secret list", FieldTable::Model(f::FIELDS_SECRET)),
    ("status", FieldTable::Local(super::status::FIELDS)),
    ("stopwatch cancel", FieldTable::Op("userGetStopWatches")),
    ("stopwatch start", FieldTable::Op("userGetStopWatches")),
    ("stopwatch status", FieldTable::Op("userGetStopWatches")),
    ("stopwatch stop", FieldTable::Op("userGetStopWatches")),
    ("tag create", FieldTable::Model(f::FIELDS_TAG)),
    ("tag list", FieldTable::Model(f::FIELDS_TAG)),
    ("tag protect", FieldTable::Model(f::FIELDS_TAG_PROTECTION)),
    ("tag protection list", FieldTable::Model(f::FIELDS_TAG_PROTECTION)),
    ("tag view", FieldTable::Model(f::FIELDS_TAG)),
    ("team create", FieldTable::Model(f::FIELDS_TEAM)),
    ("team edit", FieldTable::Model(f::FIELDS_TEAM)),
    ("team list", FieldTable::Model(f::FIELDS_TEAM)),
    ("team member list", FieldTable::Model(f::FIELDS_USER)),
    ("team repo list", FieldTable::Model(f::FIELDS_REPOSITORY)),
    ("team view", FieldTable::Model(f::FIELDS_TEAM)),
    ("times add", FieldTable::Model(f::FIELDS_TRACKED_TIME)),
    ("times list", FieldTable::Model(f::FIELDS_TRACKED_TIME)),
    ("topic add", FieldTable::Op("repoListTopics")),
    ("topic list", FieldTable::Op("repoListTopics")),
    ("topic remove", FieldTable::Op("repoListTopics")),
    ("topic set", FieldTable::Op("repoListTopics")),
    ("transfer accept", FieldTable::Model(f::FIELDS_REPOSITORY)),
    ("transfer reject", FieldTable::Model(f::FIELDS_REPOSITORY)),
    ("transfer start", FieldTable::Model(f::FIELDS_REPOSITORY)),
    ("transfer status", FieldTable::Model(f::FIELDS_REPOSITORY)),
    ("upgrade", FieldTable::Local(super::upgrade::FIELDS)),
    ("user gpg-key add", FieldTable::Model(f::FIELDS_GPG_KEY)),
    ("user gpg-key list", FieldTable::Model(f::FIELDS_GPG_KEY)),
    ("user gpg-key verify", FieldTable::Model(f::FIELDS_GPG_KEY)),
    ("user gpg-key view", FieldTable::Model(f::FIELDS_GPG_KEY)),
    ("user list", FieldTable::Model(f::FIELDS_USER)),
    ("user ssh-key add", FieldTable::Model(f::FIELDS_PUBLIC_KEY)),
    ("user ssh-key list", FieldTable::Model(f::FIELDS_PUBLIC_KEY)),
    ("user ssh-key view", FieldTable::Model(f::FIELDS_PUBLIC_KEY)),
    ("user stars", FieldTable::Model(f::FIELDS_REPOSITORY)),
    ("user token create", FieldTable::Model(f::FIELDS_ACCESS_TOKEN)),
    ("user token list", FieldTable::Model(f::FIELDS_ACCESS_TOKEN)),
    ("user view", FieldTable::Model(f::FIELDS_USER)),
    ("variable get", FieldTable::Model(f::FIELDS_ACTION_VARIABLE)),
    ("variable list", FieldTable::Model(f::FIELDS_ACTION_VARIABLE)),
    ("variable view", FieldTable::Model(f::FIELDS_ACTION_VARIABLE)),
    ("webhook create", FieldTable::Model(f::FIELDS_HOOK)),
    ("webhook edit", FieldTable::Model(f::FIELDS_HOOK)),
    ("webhook list", FieldTable::Model(f::FIELDS_HOOK)),
    ("webhook view", FieldTable::Model(f::FIELDS_HOOK)),
    ("wiki create", FieldTable::Model(f::FIELDS_WIKI_PAGE)),
    ("wiki edit", FieldTable::Model(f::FIELDS_WIKI_PAGE)),
    ("wiki list", FieldTable::Model(f::FIELDS_WIKI_PAGE_META_DATA)),
    ("wiki revisions", FieldTable::Model(f::FIELDS_WIKI_COMMIT)),
    ("workflow list", FieldTable::Local(super::workflow::WORKFLOW_FIELDS)),
    ("workflow run", FieldTable::Model(f::FIELDS_RUN_DETAILS)),
    ("workflow view", FieldTable::Local(super::workflow::WORKFLOW_FIELDS)),
];

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    // `--json` would select fields of this document, which has none worth selecting; `--jq` is
    // how to narrow it, and `--csv` cannot hold a nested document.
    if globals.json.is_some() || globals.template.is_some() {
        return Err(support::usage(
            "gea schema prints its own JSON document; narrow it with --jq instead of --json, \
             --csv or --template",
        ));
    }
    let why = "`gea schema` prints its own JSON document";
    let Prepared::Ready(emit) = Emit::prepare(globals, FieldTable::None(why))? else {
        return Ok(());
    };
    let doc = document(&args.command)?;
    emit.bind(&crate::output::Term::detect()).json(&doc)
}

/// The document for every command under `prefix` (all of them when it is empty).
pub fn document(prefix: &[String]) -> Result<Value> {
    let prefix = prefix.join(" ");
    let commands: Vec<Value> = SCHEMA
        .iter()
        .filter(|(leaf, _)| prefix.is_empty() || *leaf == prefix || leaf.starts_with(&format!("{prefix} ")))
        .map(|(leaf, fields)| json!({ "command": format!("gea {leaf}"), "fields": describe(*fields) }))
        .collect();
    if commands.is_empty() && !prefix.is_empty() {
        return Err(support::usage(format!(
            "`gea {prefix}` has no --json fields (or is not a command); `gea schema` lists every \
             command that has them"
        )));
    }
    Ok(json!({ "schema_version": SCHEMA_VERSION, "commands": commands }))
}

fn describe(fields: FieldTable) -> Vec<Value> {
    fields
        .specs()
        .iter()
        .map(
            |spec| json!({ "name": spec.name, "type": spec.kind.label(), "description": spec.doc }),
        )
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_row_names_a_command_and_has_fields() {
        let mut leaves = Vec::new();
        for (leaf, fields) in SCHEMA {
            assert!(!fields.specs().is_empty(), "{leaf} has an empty table");
            assert!(!leaves.contains(leaf), "{leaf} is listed twice");
            leaves.push(*leaf);
        }
        let mut sorted = leaves.clone();
        sorted.sort_unstable();
        assert_eq!(leaves, sorted, "keep SCHEMA sorted so a new row has one obvious place");
    }

    #[test]
    fn a_prefix_narrows_the_document_and_an_unknown_one_is_a_usage_error() {
        let doc = document(&["issue".to_owned(), "list".to_owned()]).unwrap();
        assert_eq!(doc["schema_version"], SCHEMA_VERSION);
        assert_eq!(doc["commands"].as_array().map(Vec::len), Some(1));
        assert_eq!(doc["commands"][0]["command"], "gea issue list");
        let number = doc["commands"][0]["fields"]
            .as_array()
            .and_then(|f| f.iter().find(|f| f["name"] == "number"))
            .cloned()
            .unwrap();
        assert_eq!(number["type"], "int");

        let pr = document(&["pr".to_owned()]).unwrap();
        assert!(pr["commands"].as_array().is_some_and(|c| c.len() > 5));
        assert_eq!(document(&["nosuch".to_owned()]).unwrap_err().exit_code(), 2);
    }
}
