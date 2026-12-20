//! Values from the selected instance: one page of at most [`LIMIT`] items, one attempt, inside
//! [`DEADLINE`], from the host a command on this line would use, and only when that host is
//! saved (or the environment names it, the CI pattern), a credential for it exists, and
//! `api_completion` is not `disabled` for it. Anything else — no repository here, a refusal, an
//! error, a slow server — is no candidates, silently: completion's stderr lands on the prompt.
//!
//! Nothing is cached and nothing is written. The requests go through [`Runtime::inspect`] on a
//! worker thread, which is abandoned at the deadline; the process exits right after printing.

use std::sync::mpsc;
use std::time::Duration;

use gitea_core::config::{ApiCompletion, Origin};
use gitea_core::context::RepoContext;
use gitea_core::http::{Request, RetryPolicy, encode};
use serde_json::Value;

use super::context::Context;
use super::sources::{Item, Source};
use crate::global::GlobalOpts;
use crate::runtime::{CredentialState, Inspect, Runtime};

/// The most candidates one source offers, and the page size it asks for.
pub const LIMIT: usize = 50;

/// The longest a TAB waits for the instance, the credential lookup included.
pub const DEADLINE: Duration = Duration::from_millis(1500);

/// `source`'s values from the instance, for the value typed so far, `current`.
pub fn fetch(ctx: &Context, source: Source, current: &str) -> Vec<Item> {
    let globals = ctx.globals.clone();
    let typed = current.to_owned();
    // The organization the line names: `--org`, or a group's own `ORG` (`team view ORG <TAB>`).
    let org = ctx.value("org").map(str::to_owned);
    let (tx, rx) = mpsc::channel();
    #[cfg(test)]
    let seam = crate::runtime::testing::snapshot();
    let worker = std::thread::Builder::new().name("gea-complete".into()).spawn(move || {
        #[cfg(test)]
        seam.restore();
        // The session is the worker's own (it is per thread): `--cwd`, then only looking.
        crate::session::begin(&globals);
        let items = ask(&globals, source, &typed, org.as_deref());
        let _ = tx.send(items);
    });
    if worker.is_err() {
        return Vec::new();
    }
    rx.recv_timeout(DEADLINE).unwrap_or_default()
}

/// The worker's whole job: a runtime that only looks, the checks that decide whether the
/// instance may be asked at all, then the one request.
fn ask(globals: &GlobalOpts, source: Source, current: &str, org: Option<&str>) -> Vec<Item> {
    let how = Inspect { request_timeout: DEADLINE, retry: RetryPolicy::none() };
    let Ok(rt) = Runtime::inspect(globals, how) else { return Vec::new() };
    if !may_ask(&rt, globals) {
        return Vec::new();
    }
    let repo = rt.repo(globals).ok().filter(|r| &r.host == rt.host()).cloned();
    let Some(plan) = plan(source, current, repo.as_ref(), org) else { return Vec::new() };
    crate::runtime::block_on_value(async move {
        let mut items = Vec::new();
        for (path, query, read) in plan {
            let mut req = Request::get(path).query("limit", LIMIT);
            for (k, v) in query {
                req = req.query(k, v);
            }
            if let Ok(v) = rt.client().value(req).await {
                items.extend(read(&v));
            }
        }
        items
    })
}

/// Whether the instance may be asked: a host the line did not invent, a credential to ask with,
/// and `api_completion` not turned off for it.
fn may_ask(rt: &Runtime, globals: &GlobalOpts) -> bool {
    // A host typed on the line (`--host`, or inside `-R`) must be one `hosts.toml` saves: a
    // half-typed name is not an instance to send a token to. The environment's host is adopted
    // as every command adopts it.
    let typed = globals.host.is_some() || globals.repo.as_ref().is_some_and(|r| r.host.is_some());
    if typed && rt.host_origin() != Some(Origin::File) {
        return false;
    }
    // `-R host/owner/name` on a host that is not the one selected asks nothing of either.
    if globals.repo.as_ref().is_some_and(|r| r.host.is_some())
        && !rt.repo(globals).is_ok_and(|c| &c.host == rt.host())
    {
        return false;
    }
    let has_credential = match rt.credential() {
        CredentialState::None | CredentialState::Unusable { .. } => false,
        CredentialState::Token { .. }
        | CredentialState::Oauth { .. }
        | CredentialState::Signed { .. } => true,
    };
    has_credential
        && rt.config().api_completion(Some(rt.host().as_str())) != ApiCompletion::Disabled
}

/// How one response becomes candidates.
type Read = fn(&Value) -> Vec<Item>;

/// One request: its path, its query beyond `limit`, and how to read the answer.
type Ask = (String, Vec<(&'static str, String)>, Read);

/// The requests for `source`: each a path, its query beyond `limit`, and how to read it. `None`
/// when the line does not give what the source needs (a repository, an organization).
fn plan(
    source: Source,
    current: &str,
    repo: Option<&RepoContext>,
    org: Option<&str>,
) -> Option<Vec<Ask>> {
    let org = org.and_then(|o| encode::seg(o).ok());
    let in_repo = |tail: &str| -> Option<String> {
        let r = repo?;
        let owner = encode::seg(&r.slug.owner).ok()?;
        let name = encode::seg(&r.slug.name).ok()?;
        Some(format!("/repos/{owner}/{name}/{tail}"))
    };
    let none = Vec::new;
    let one = |path: Option<String>, query: Vec<(&'static str, String)>, read: Read| {
        path.map(|p| vec![(p, query, read)])
    };
    match source {
        Source::Issue => {
            one(in_repo("issues"), vec![("state", "open".into()), ("type", "issues".into())], |v| {
                list(v, |i| Some(Item::new(number(i)?, text(i, "title"))))
            })
        }
        Source::Pull => one(in_repo("pulls"), vec![("state", "open".into())], |v| {
            list(v, |i| Some(Item::new(number(i)?, text(i, "title"))))
        }),
        Source::Label => {
            let mut plan = one(in_repo("labels"), none(), labels)?;
            if let Some(org) = repo.and_then(|r| encode::seg(&r.slug.owner).ok()) {
                plan.push((format!("/orgs/{org}/labels"), none(), labels));
            }
            Some(plan)
        }
        Source::Milestone => one(in_repo("milestones"), vec![("state", "open".into())], |v| {
            list(v, |i| Some(Item::new(text(i, "title"), text(i, "description"))))
        }),
        Source::Branch => one(in_repo("branches"), none(), branches),
        Source::Tag => one(in_repo("tags"), none(), tags),
        Source::Revision => {
            let mut plan = one(in_repo("branches"), none(), branches)?;
            plan.extend(one(in_repo("tags"), none(), tags)?);
            Some(plan)
        }
        Source::Release => one(in_repo("releases"), none(), |v| {
            list(v, |i| Some(Item::new(text(i, "tag_name"), text(i, "name"))))
        }),
        Source::Workflow => one(in_repo("actions/workflows"), none(), |v| {
            list(&v["workflows"], |i| {
                let path = text(i, "path");
                let file = path.rsplit('/').next().unwrap_or_default().to_owned();
                Some(Item::new(file, text(i, "name")))
            })
        }),
        Source::Run => one(in_repo("actions/runs"), none(), |v| {
            list(&v["workflow_runs"], |i| {
                let help = format!("{} · {}", text(i, "status"), text(i, "display_title"));
                Some(Item::new(number_at(i, "id")?, help))
            })
        }),
        Source::Secret | Source::Variable => {
            let kind = if source == Source::Secret { "secrets" } else { "variables" };
            let path = match &org {
                Some(org) => Some(format!("/orgs/{org}/actions/{kind}")),
                None => in_repo(&format!("actions/{kind}")),
            };
            one(path, none(), |v| list(v, |i| Some(Item::new(text(i, "name"), ""))))
        }
        Source::Project => one(in_repo("projects"), vec![("state", "open".into())], |v| {
            list(v, |i| Some(Item::new(text(i, "title"), text(i, "description"))))
        }),
        Source::User => match repo {
            Some(_) => one(in_repo("assignees"), none(), users),
            None if !current.is_empty() => Some(vec![(
                "/users/search".to_owned(),
                vec![("q", current.to_owned())],
                |v: &Value| users(&v["data"]),
            )]),
            None => None,
        },
        Source::Org | Source::Owner => Some(vec![("/user/orgs".to_owned(), none(), orgs)]),
        Source::Team | Source::Principal => match current.split_once('/') {
            Some((org, _)) => {
                let org = encode::seg(org).ok()?;
                Some(vec![(format!("/orgs/{org}/teams"), none(), teams_of_org)])
            }
            // A command whose organization is its own argument (`team view ORG <TAB>`) takes the
            // bare name; with no organization, each is offered as `org/` to continue from.
            None if source == Source::Team => match &org {
                Some(org) => Some(vec![(format!("/orgs/{org}/teams"), none(), bare_teams)]),
                None => Some(vec![("/user/orgs".to_owned(), none(), orgs_to_continue)]),
            },
            None => {
                let mut plan = match repo {
                    Some(_) => one(in_repo("assignees"), none(), users)?,
                    None => Vec::new(),
                };
                plan.push(("/user/orgs".to_owned(), none(), orgs_to_continue));
                Some(plan)
            }
        },
        Source::Repo => match current.split_once('/') {
            Some((owner, _)) => {
                let owner = encode::seg(owner).ok()?;
                Some(vec![(format!("/users/{owner}/repos"), none(), repos)])
            }
            None => Some(vec![("/user/repos".to_owned(), none(), repos)]),
        },
        Source::Host
        | Source::Login
        | Source::Alias
        | Source::HelpTopic
        | Source::Fields
        | Source::Remote => None,
    }
}

/// Every element of the array `v`, read by `item`.
fn list(v: &Value, item: impl Fn(&Value) -> Option<Item>) -> Vec<Item> {
    v.as_array().map(|a| a.iter().filter_map(&item).collect()).unwrap_or_default()
}

fn text(v: &Value, key: &str) -> String {
    v[key].as_str().unwrap_or_default().to_owned()
}

fn number(v: &Value) -> Option<String> {
    number_at(v, "number")
}

fn number_at(v: &Value, key: &str) -> Option<String> {
    v[key].as_u64().map(|n| n.to_string())
}

fn labels(v: &Value) -> Vec<Item> {
    list(v, |i| Some(Item::new(text(i, "name"), text(i, "description"))))
}

fn branches(v: &Value) -> Vec<Item> {
    list(v, |i| {
        let protected = i["protected"].as_bool().unwrap_or(false);
        Some(Item::new(text(i, "name"), if protected { "protected" } else { "branch" }))
    })
}

fn tags(v: &Value) -> Vec<Item> {
    list(v, |i| Some(Item::new(text(i, "name"), "tag")))
}

fn users(v: &Value) -> Vec<Item> {
    list(v, |i| Some(Item::new(text(i, "login"), text(i, "full_name"))))
}

fn orgs(v: &Value) -> Vec<Item> {
    list(v, |i| Some(Item::new(text(i, "username"), text(i, "full_name"))))
}

/// Each organization as `org/`, to go on to one of its teams.
fn orgs_to_continue(v: &Value) -> Vec<Item> {
    list(v, |i| Some(Item::new(format!("{}/", text(i, "username")), "organization")))
}

/// `org/team`, from `GET /orgs/{org}/teams`.
fn teams_of_org(v: &Value) -> Vec<Item> {
    list(v, |i| {
        let org = i["organization"]["username"]
            .as_str()
            .or_else(|| i["organization"]["name"].as_str())?;
        Some(Item::new(format!("{org}/{}", text(i, "name")), text(i, "description")))
    })
}

/// A team's bare name, for a command whose organization is its own argument.
fn bare_teams(v: &Value) -> Vec<Item> {
    list(v, |i| Some(Item::new(text(i, "name"), text(i, "description"))))
}

fn repos(v: &Value) -> Vec<Item> {
    list(v, |i| Some(Item::new(text(i, "full_name"), text(i, "description"))))
}
