//! What to read to learn the state a failed write left behind.
//!
//! A remedy that says "read the current state" or "check whether the request went through"
//! sends a `GET`. For most writes that is a `GET` of the same path: `PATCH repos/o/r/issues/5`
//! is read back with `GET repos/o/r/issues/5`. An *action* route is different: its last
//! segment is a verb (`actions/runs/5/rerun`, `pulls/12/merge`, `…/dispatches`), the API has
//! nothing to `GET` there, and the state the action changed lives on the resource it acted on.
//!
//! [`ACTIONS`] lists those routes explicitly. It is every non-`GET` route of the Gitea API
//! specification whose last literal segment is a verb, each with the resource that answers for
//! it, or with nothing where no `GET` in the API reads what the action changed. A test checks
//! the table against the specification, both ways. Nothing here guesses from the shape of a
//! path: a write the table does not name is read back at its own path, as before.

/// What a remedy reads to learn the state a request left behind.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ReadBack {
    /// `GET` this path, relative to `/api/v1/`, with any query the request carried.
    Path(String),
    /// No `GET` in the API reads what this action changed.
    Unreadable,
}

/// How an action route is read back.
#[derive(Clone, Copy)]
enum Read {
    /// The resource this many trailing segments up: `runs/{run}/rerun` → `runs/{run}` is 1.
    Up(usize),
    /// Nothing reads it.
    Nothing,
}

/// Every non-`GET` route of the API whose last literal segment is a verb, as the specification
/// spells it (placeholders in braces), and how its effect is read.
const ACTIONS: &[(&str, Read)] = &[
    // Workflow runs: a run's status shows what happened to it and to its jobs.
    ("repos/{owner}/{repo}/actions/runs/{run}/approve", Read::Up(1)),
    ("repos/{owner}/{repo}/actions/runs/{run}/cancel", Read::Up(1)),
    ("repos/{owner}/{repo}/actions/runs/{run}/force-cancel", Read::Up(1)),
    ("repos/{owner}/{repo}/actions/runs/{run}/rerun", Read::Up(1)),
    ("repos/{owner}/{repo}/actions/runs/{run}/rerun-failed-jobs", Read::Up(1)),
    ("repos/{owner}/{repo}/actions/runs/{run}/jobs/{job_id}/rerun", Read::Up(3)),
    // Workflows.
    ("repos/{owner}/{repo}/actions/workflows/{workflow_id}/disable", Read::Up(1)),
    ("repos/{owner}/{repo}/actions/workflows/{workflow_id}/dispatches", Read::Up(1)),
    ("repos/{owner}/{repo}/actions/workflows/{workflow_id}/enable", Read::Up(1)),
    // Repositories.
    ("repos/{owner}/{repo}/branch_protections/priority", Read::Up(1)),
    ("repos/{owner}/{repo}/hooks/{id}/tests", Read::Up(1)),
    ("repos/{owner}/{repo}/merge-upstream", Read::Up(1)),
    ("repos/{owner}/{repo}/mirror-sync", Read::Up(1)),
    ("repos/{owner}/{repo}/push_mirrors-sync", Read::Up(1)),
    ("repos/{owner}/{repo}/transfer", Read::Up(1)),
    ("repos/{owner}/{repo}/transfer/accept", Read::Up(2)),
    ("repos/{owner}/{repo}/transfer/reject", Read::Up(2)),
    // The template is not what generating changed; the new repository's name is in the body.
    ("repos/{template_owner}/{template_repo}/generate", Read::Nothing),
    ("repos/migrate", Read::Nothing),
    ("repos/{owner}/{repo}/wiki/new", Read::Nothing),
    // Issues.
    ("repos/{owner}/{repo}/issues/{index}/deadline", Read::Up(1)),
    ("repos/{owner}/{repo}/issues/{index}/lock", Read::Up(1)),
    ("repos/{owner}/{repo}/issues/{index}/pin", Read::Up(1)),
    ("repos/{owner}/{repo}/issues/{index}/pin/{position}", Read::Up(2)),
    ("repos/{owner}/{repo}/issues/{index}/stopwatch/delete", Read::Up(2)),
    ("repos/{owner}/{repo}/issues/{index}/stopwatch/start", Read::Up(2)),
    ("repos/{owner}/{repo}/issues/{index}/stopwatch/stop", Read::Up(2)),
    // Pull requests.
    ("repos/{owner}/{repo}/pulls/{index}/merge", Read::Up(1)),
    ("repos/{owner}/{repo}/pulls/{index}/update", Read::Up(1)),
    ("repos/{owner}/{repo}/pulls/{index}/reviews/{id}/dismissals", Read::Up(1)),
    ("repos/{owner}/{repo}/pulls/{index}/reviews/{id}/undismissals", Read::Up(1)),
    // A review comment is read only through its review, whose id the route does not carry.
    ("repos/{owner}/{repo}/pulls/comments/{id}/resolve", Read::Nothing),
    ("repos/{owner}/{repo}/pulls/comments/{id}/unresolve", Read::Nothing),
    // Projects: a column move is read on the columns, a card move on the project.
    ("repos/{owner}/{repo}/projects/{id}/columns/move", Read::Up(1)),
    ("repos/{owner}/{repo}/projects/{id}/columns/{column_id}/default", Read::Up(1)),
    ("repos/{owner}/{repo}/projects/{id}/issues/{issue_id}/move", Read::Up(3)),
    ("orgs/{org}/projects/{id}/columns/move", Read::Up(1)),
    ("orgs/{org}/projects/{id}/columns/{column_id}/default", Read::Up(1)),
    ("orgs/{org}/projects/{id}/issues/{issue_id}/move", Read::Up(3)),
    ("user/projects/{id}/columns/move", Read::Up(1)),
    ("user/projects/{id}/columns/{column_id}/default", Read::Up(1)),
    ("user/projects/{id}/issues/{issue_id}/move", Read::Up(3)),
    // Renames: the old name answering 404 is the rename having gone through.
    ("orgs/{org}/rename", Read::Up(1)),
    ("admin/users/{username}/rename", Read::Nothing),
    // Packages and keys.
    ("packages/{owner}/{type}/{name}/-/link/{repo_name}", Read::Nothing),
    ("packages/{owner}/{type}/{name}/-/unlink", Read::Nothing),
    // Verifying a key changes nothing the signed-in user's record shows.
    ("user/gpg_key_verify", Read::Nothing),
];

/// What to read after a `method` request to `rel` (relative to `/api/v1/`, query included)
/// failed. A read is read again at its own path; a write is read at its own path unless
/// [`ACTIONS`] names its route.
pub(super) fn read_back(method: Option<&str>, rel: &str) -> ReadBack {
    let reads = matches!(method, None | Some("GET" | "HEAD" | "OPTIONS"));
    if reads {
        return ReadBack::Path(rel.to_owned());
    }
    let path = rel.split_once('?').map_or(rel, |(p, _)| p);
    let segments: Vec<&str> = path.split('/').collect();
    let Some(read) =
        ACTIONS.iter().find_map(|(route, read)| matches(route, &segments).then_some(*read))
    else {
        return ReadBack::Path(rel.to_owned());
    };
    match read {
        Read::Up(n) => ReadBack::Path(segments[..segments.len().saturating_sub(n)].join("/")),
        Read::Nothing => ReadBack::Unreadable,
    }
}

/// Whether `segments` is an instance of `route`: the same number of segments, each literal
/// equal and each `{placeholder}` a non-empty segment.
fn matches(route: &str, segments: &[&str]) -> bool {
    let pattern: Vec<&str> = route.split('/').collect();
    pattern.len() == segments.len()
        && pattern.iter().zip(segments).all(
            |(p, s)| {
                if p.starts_with('{') { !s.is_empty() } else { p == s }
            },
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::BTreeSet;

    /// The last literal segments that make a route an action rather than a resource: what the
    /// table is derived from.
    const VERBS: &[&str] = &[
        "accept",
        "approve",
        "cancel",
        "default",
        "delete",
        "deadline",
        "disable",
        "dismissals",
        "dispatches",
        "enable",
        "force-cancel",
        "generate",
        "gpg_key_verify",
        "link",
        "lock",
        "merge",
        "merge-upstream",
        "migrate",
        "mirror-sync",
        "move",
        "new",
        "pin",
        "priority",
        "push_mirrors-sync",
        "reject",
        "rename",
        "rerun",
        "rerun-failed-jobs",
        "resolve",
        "start",
        "stop",
        "tests",
        "transfer",
        "undismissals",
        "unlink",
        "unresolve",
        "update",
    ];

    /// `(non-GET routes, GET routes)` of the specification the client is generated from,
    /// relative to `/api/v1/` and with every placeholder spelled `{}`.
    fn spec_routes() -> (BTreeSet<String>, BTreeSet<String>) {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../spec/gitea-v28.4.0.json");
        let text = std::fs::read_to_string(path).unwrap_or_default();
        let spec: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
        let (mut writes, mut gets) = (BTreeSet::new(), BTreeSet::new());
        for (route, ops) in spec["paths"].as_object().into_iter().flatten() {
            let route = shape(route.trim_start_matches('/'));
            for method in ops.as_object().into_iter().flatten().map(|(m, _)| m.as_str()) {
                match method {
                    "get" => gets.insert(route.clone()),
                    "post" | "put" | "patch" | "delete" => writes.insert(route.clone()),
                    _ => false,
                };
            }
        }
        assert!(!writes.is_empty(), "read the specification at {path}");
        (writes, gets)
    }

    /// A route with every placeholder spelled `{}`, so routes compare by shape.
    fn shape(route: &str) -> String {
        route
            .split('/')
            .map(|s| if s.starts_with('{') { "{}" } else { s })
            .collect::<Vec<_>>()
            .join("/")
    }

    /// Bug this prevents: a table entry that names a route the API does not have, reads a
    /// resource it cannot `GET`, or says nothing reads a route whose resource can be read; and
    /// an action route the table misses, read back at a path that only takes a write.
    #[test]
    fn the_table_is_the_specifications_action_routes() {
        let (writes, gets) = spec_routes();
        for (route, read) in ACTIONS {
            let shaped = shape(route);
            assert!(writes.contains(&shaped), "{route} is not a write in the specification");
            let segments: Vec<&str> = shaped.split('/').collect();
            match read {
                Read::Up(n) => {
                    let parent = segments[..segments.len() - n].join("/");
                    assert!(gets.contains(&parent), "{route}: nothing GETs {parent}");
                }
                Read::Nothing => {
                    // These two have a readable parent that is not what they change: the
                    // template a repository is generated from, and the signed-in user.
                    let unrelated = ["repos/{}/{}/generate", "user/gpg_key_verify"];
                    let parent = segments[..segments.len() - 1].join("/");
                    assert!(
                        !gets.contains(&parent) || unrelated.contains(&shaped.as_str()),
                        "{route}: {parent} can be read, so say how"
                    );
                }
            }
        }
        let listed: BTreeSet<String> = ACTIONS.iter().map(|(r, _)| shape(r)).collect();
        for route in writes.iter().filter(|r| !gets.contains(*r)) {
            let last = route.split('/').rfind(|s| *s != "{}").unwrap_or_default();
            if VERBS.contains(&last) {
                assert!(listed.contains(route), "{route} is an action route the table misses");
            }
        }
    }

    #[test]
    fn a_read_is_read_again_where_it_was() {
        for method in [None, Some("GET"), Some("HEAD")] {
            assert_eq!(
                read_back(method, "repos/o/r/actions/runs/5/rerun"),
                ReadBack::Path("repos/o/r/actions/runs/5/rerun".into())
            );
        }
    }

    #[test]
    fn a_write_to_a_resource_is_read_at_that_resource() {
        assert_eq!(
            read_back(Some("PATCH"), "repos/o/r/issues/5?x=1"),
            ReadBack::Path("repos/o/r/issues/5?x=1".into())
        );
        // A repository named after a verb is not an action.
        assert_eq!(
            read_back(Some("DELETE"), "repos/o/merge"),
            ReadBack::Path("repos/o/merge".into())
        );
    }

    #[test]
    fn an_action_is_read_on_the_resource_it_acted_on() {
        for (method, rel, read) in [
            ("POST", "repos/o/r/actions/runs/5/rerun", "repos/o/r/actions/runs/5"),
            ("POST", "repos/o/r/actions/runs/5/rerun-failed-jobs", "repos/o/r/actions/runs/5"),
            ("POST", "repos/o/r/actions/runs/5/cancel", "repos/o/r/actions/runs/5"),
            ("POST", "repos/o/r/actions/runs/5/jobs/9/rerun", "repos/o/r/actions/runs/5"),
            (
                "POST",
                "repos/o/r/actions/workflows/ci.yml/dispatches",
                "repos/o/r/actions/workflows/ci.yml",
            ),
            (
                "PUT",
                "repos/o/r/actions/workflows/ci.yml/enable",
                "repos/o/r/actions/workflows/ci.yml",
            ),
            ("POST", "repos/o/r/pulls/12/merge", "repos/o/r/pulls/12"),
            ("DELETE", "repos/o/r/pulls/12/merge", "repos/o/r/pulls/12"),
            ("POST", "repos/o/r/pulls/12/update?style=rebase", "repos/o/r/pulls/12"),
            ("POST", "repos/o/r/mirror-sync", "repos/o/r"),
            ("POST", "repos/o/r/push_mirrors-sync", "repos/o/r"),
            ("POST", "repos/o/r/transfer", "repos/o/r"),
            ("POST", "repos/o/r/transfer/accept", "repos/o/r"),
            ("PUT", "repos/o/r/issues/5/lock", "repos/o/r/issues/5"),
            ("PATCH", "repos/o/r/issues/5/pin/2", "repos/o/r/issues/5"),
            ("POST", "repos/o/r/issues/5/stopwatch/start", "repos/o/r/issues/5"),
            ("POST", "repos/o/r/projects/3/issues/7/move", "repos/o/r/projects/3"),
            ("POST", "orgs/acme/projects/3/columns/4/default", "orgs/acme/projects/3/columns/4"),
        ] {
            assert_eq!(read_back(Some(method), rel), ReadBack::Path(read.into()), "{method} {rel}");
        }
    }

    #[test]
    fn an_action_nothing_reads_is_unreadable() {
        for rel in [
            "repos/o/r/pulls/comments/4/resolve",
            "repos/migrate",
            "repos/o/tpl/generate",
            "admin/users/ann/rename",
            "packages/o/npm/p/-/unlink",
        ] {
            assert_eq!(read_back(Some("POST"), rel), ReadBack::Unreadable, "{rel}");
        }
    }
}
