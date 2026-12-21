//! Which arguments get which source, held to the whole tree.

use clap::{Arg, Command};

use super::*;

#[test]
fn ids_are_normalised_before_matching() {
    assert_eq!(normalise("add_label"), "label");
    assert_eq!(normalise("remove_labels"), "label");
    assert_eq!(normalise("g:host"), "host");
    assert_eq!(normalise("branches"), "branch");
    assert_eq!(normalise("prs"), "pr");
    assert_eq!(normalise("assignees"), "assignee");
    assert_eq!(normalise("s"), "s");
}

#[test]
fn type_match_beats_id_match() {
    let typed = Arg::new("label").long("label").value_parser(crate::args::refusing::<RepoArg>);
    assert_eq!(source_for("x", &typed), Some(Source::Repo));
    let plain = Arg::new("label").long("label");
    assert_eq!(source_for("x", &plain), Some(Source::Label));
    // A command-specific rule beats both.
    let positional = Arg::new("name").index(1);
    assert_eq!(source_for("secret get", &positional), Some(Source::Secret));
    assert_eq!(source_for("variable view", &positional), Some(Source::Variable));
    assert_eq!(source_for("x", &positional), None);
}

#[test]
fn an_argument_with_its_own_values_or_a_path_is_left_to_clap() {
    let path = Arg::new("label").long("label").value_hint(clap::ValueHint::FilePath);
    assert_eq!(source_for("x", &path), None);
    let flag = Arg::new("label").long("label").action(clap::ArgAction::SetTrue);
    assert_eq!(source_for("x", &flag), None);
    let values = Arg::new("label").long("label").value_parser(["a", "b"]);
    assert_eq!(source_for("x", &values), None);
}

#[test]
fn a_new_name_completes_nothing() {
    let name = Arg::new("branch").index(1);
    assert_eq!(source_for("branch create", &name), None);
    assert_eq!(source_for("branch view", &name), Some(Source::Branch));
}

fn tree() -> Command {
    let mut cmd = crate::cmd::completion::root();
    cmd.build();
    cmd
}

/// The audit: an argument that names something on the instance has a source, or a reason in
/// [`NO_SOURCE`] for having none. This is what holds a command added later to completion.
#[test]
fn every_api_addressable_argument_has_a_completion_source() {
    fn visit(cmd: &Command, path: &str, missing: &mut Vec<String>) {
        for arg in cmd.get_arguments().filter(|a| path.is_empty() || !a.is_global_set()) {
            if left_to_clap(arg) {
                continue;
            }
            let id = normalise(arg.get_id().as_str());
            let names: Vec<String> = arg
                .get_value_names()
                .map(|v| v.iter().map(ToString::to_string).collect())
                .unwrap_or_default();
            let addressable = ADDRESSABLE.contains(&id.as_str())
                || names.iter().any(|n| ADDRESSABLE_NAMES.contains(&n.as_str()));
            let excused = NO_SOURCE.iter().any(|(under, i, _)| is_under(path, under) && *i == id);
            if addressable && !excused && source_for(path, arg).is_none() {
                missing.push(format!("{path}: {} ({})", arg.get_id(), names.join(",")));
            }
        }
        for sub in cmd.get_subcommands().filter(|s| !(path.is_empty() && s.get_name() == "raw")) {
            let deeper = if path.is_empty() {
                sub.get_name().to_owned()
            } else {
                format!("{path} {}", sub.get_name())
            };
            visit(sub, &deeper, missing);
        }
    }
    let mut missing = Vec::new();
    visit(&tree(), "", &mut missing);
    assert!(
        missing.is_empty(),
        "these arguments name something on the instance and complete nothing; give each a source \
         in completion::sources, or a reason in NO_SOURCE:\n{}",
        missing.join("\n")
    );
}

/// Every [`NO_SOURCE`] entry names a real argument, so the list cannot rot into excuses for
/// arguments that no longer exist.
#[test]
fn every_no_source_entry_names_a_real_argument() {
    fn has(cmd: &Command, path: &str, under: &str, id: &str) -> bool {
        let here = is_under(path, under)
            && cmd.get_arguments().any(|a| normalise(a.get_id().as_str()) == id);
        here || cmd.get_subcommands().any(|s| {
            let deeper = if path.is_empty() {
                s.get_name().to_owned()
            } else {
                format!("{path} {}", s.get_name())
            };
            has(s, &deeper, under, id)
        })
    }
    let tree = tree();
    for (under, id, reason) in NO_SOURCE {
        assert!(!reason.is_empty());
        assert!(
            has(&tree, "", under, id),
            "NO_SOURCE names {under}: {id}, which is not an argument"
        );
    }
}

/// The whole inventory, so a reviewer sees which arguments a change gave or took a source.
#[test]
fn completion_sources() {
    let lines: Vec<String> = inventory(&tree())
        .into_iter()
        .map(|(path, id, source, rule)| format!("{path:<34} {id:<22} {source:<12?} {rule:?}"))
        .collect();
    insta::assert_snapshot!(lines.join("\n"));
}

#[test]
fn hosts_and_logins_come_from_hosts_toml_without_a_request() {
    crate::runtime::testing::install(crate::runtime::testing::Seam {
        transport: std::sync::Arc::new(crate::cmd::support::testing::transport()),
        git: crate::cmd::support::testing::checkout,
    });
    let ctx = Context::read(
        super::super::Shell::Fish,
        vec!["gea".into(), "--host".into(), "".into()],
        2,
        &super::super::root(),
    );
    let hosts = local(Source::Host, &ctx);
    let logins = local(Source::Login, &ctx);
    crate::runtime::testing::clear();
    assert_eq!(hosts, [Item::new("forge.test", "tester")]);
    assert_eq!(logins, [Item::new("tester", "(active)")]);
}

#[test]
fn help_topics_and_commands_are_offered_to_help() {
    let ctx = Context::read(
        super::super::Shell::Fish,
        vec!["gea".into(), "help".into()],
        2,
        &super::super::root(),
    );
    let found: Vec<String> = local(Source::HelpTopic, &ctx).into_iter().map(|i| i.value).collect();
    for want in ["environment", "exit-codes", "pr", "doctor"] {
        assert!(found.contains(&want.to_owned()), "{want}: {found:?}");
    }
}

/// Bug this prevents: an id such as `commit` or `target` taken for a revision where the value
/// name says it is a SHA, a path or a method (`pr merge --commit SHA`, `browse [NUMBER | SHA |
/// PATH]`, `web [METHOD] PATH`).
#[test]
fn a_value_name_that_says_otherwise_is_no_revision() {
    let tree = tree();
    let found: Vec<(String, String)> =
        inventory(&tree).into_iter().map(|(p, id, _, _)| (p, id)).collect();
    for (leaf, id) in
        [("pr merge", "commit"), ("browse", "commit"), ("browse", "target"), ("web", "target")]
    {
        assert!(!found.contains(&(leaf.to_owned(), id.to_owned())), "{leaf} {id} got a source");
    }
    // A REF stays one.
    assert!(found.contains(&("run list".to_owned(), "commit".to_owned())));
    // A push mirror is not a git remote, and a remote being added has no name to offer.
    let sources = inventory(&tree);
    let of = |leaf: &str, id: &str| {
        sources.iter().find(|(p, i, _, _)| p == leaf && i == id).map(|(_, _, s, _)| *s)
    };
    assert_eq!(of("mirror delete", "remote"), Some(Source::PushMirror));
    assert_eq!(of("repo create", "remote"), None);
    assert_eq!(of("pr create", "remote"), Some(Source::Remote));
}
