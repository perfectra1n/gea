//! Values from the selected instance: one page of at most [`LIMIT`] items, one attempt, inside
//! [`DEADLINE`], from the host a command on this line would use, and only when that host is
//! saved (or the environment names it, the CI pattern), a credential for it exists, and
//! `api_completion` is not `disabled` for it. Anything else — no repository here, a refusal, an
//! error, a slow server — is no candidates, silently: completion's stderr lands on the prompt.
//!
//! Where a route filters on the server, the value typed so far goes with the request: `q` for
//! repositories (`/repos/search`, kept to one owner's by its id for `owner/na`), users
//! (`/users/search`) and branches, `name` for milestones.
//! Everywhere else (issue and pull request numbers, labels, tags, releases, workflows, runs,
//! boards, secrets, variables) the newest [`LIMIT`] are fetched and filtered here, so an older
//! one is not offered. Issue numbers are not searched for: Gitea's issue `q` matches titles and
//! bodies, not numbers.
//!
//! Nothing is cached and nothing is written. The requests go through [`Runtime::inspect_if`] on
//! a worker thread, which decides from the configuration whether to ask at all before it reads a
//! credential, sends every request at once, and hands each answer back as it arrives; whatever
//! has not arrived at the deadline is left behind, and the process exits right after printing.
//! The credential is found as commands find it, through the store `hosts.toml` records as the one
//! that answered last (read, never rewritten here), so a TAB does not probe the keyring afresh.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use gitea_core::config::{ApiCompletion, Origin};
use gitea_core::context::RepoContext;
use gitea_core::http::{Request, RetryPolicy, encode};
use serde_json::Value;

use super::context::Context;
use super::sources::{Item, Source};
use crate::global::GlobalOpts;
use crate::runtime::{CredentialState, Inspect, Runtime, Staged};

/// The most candidates one source offers, and the page size it asks for.
pub const LIMIT: usize = 50;

/// The longest a TAB waits for the instance, the credential lookup included.
pub const DEADLINE: Duration = Duration::from_millis(1500);

/// What the line asks for beyond the repository: the scope of an organization- or user-level
/// source (`--org ORG`, or a group's own `ORG` positional as in `team view ORG <TAB>`, or
/// `--user`), and the state of the issues, pull requests or milestones its command acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    pub org: Option<String>,
    pub user: bool,
    pub state: State,
    /// The organization a bare team name is in, when the line names one: `--org` (or `ORG`),
    /// `--owner`, or the owner of the `OWNER/NAME` a repository is being created as.
    pub team_org: Option<String>,
    /// `--owner`: whose boards a `gea project` command acts on.
    pub owner: Option<String>,
    /// The command, as typed after `gea` (`"issue edit"`).
    pub leaf: String,
    /// Whether the argument names someone who can be assigned (`--assignee`, `--reviewer`),
    /// whom the repository's assignee list holds; any other user is searched for by name.
    pub assignable: bool,
}

impl Scope {
    fn of(ctx: &Context, id: &str) -> Self {
        let org = ctx.value("org").map(str::to_owned);
        let created = ctx.value("name").and_then(|n| n.split_once('/')).map(|(o, _)| o.to_owned());
        let team_org = org.clone().or_else(|| ctx.value("owner").map(str::to_owned)).or(created);
        Self {
            org,
            user: ctx.value("user").is_some(),
            state: State::for_leaf(&ctx.leaf),
            team_org,
            owner: ctx.value("owner").map(str::to_owned),
            leaf: ctx.leaf.clone(),
            assignable: matches!(super::sources::normalise(id).as_str(), "assignee" | "reviewer"),
        }
    }
}

/// Which issues, pull requests or milestones a command can act on, as the list routes' `state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Only open ones: closing, merging, marking ready, reviewing, checking out.
    Open,
    /// Only closed ones: reopening.
    Closed,
    /// Either: viewing, editing, commenting, and everything else.
    All,
}

impl State {
    /// The state the command at `leaf` (`"issue reopen"`) acts on.
    pub fn for_leaf(leaf: &str) -> Self {
        match leaf.rsplit(' ').next().unwrap_or_default() {
            "reopen" => Self::Closed,
            "close" | "merge" | "ready" | "review" | "checkout" => Self::Open,
            _ => Self::All,
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
            Self::All => "all",
        }
    }
}

/// `source`'s values from the instance, for the value typed so far, `current`: whatever has
/// arrived by [`DEADLINE`]. Each request's answer is sent back as it comes, so one slow request
/// loses only its own candidates.
pub fn fetch(ctx: &Context, source: Source, id: &str, current: &str) -> Vec<Item> {
    let deadline = Instant::now() + DEADLINE;
    match ask_in_the_background(ctx, source, id, current) {
        Some(answers) => gather(&answers, deadline),
        None => Vec::new(),
    }
}

/// Start the worker that asks for `source`'s values, and hand back where its answers arrive, one
/// message per request as each answers; `None` when no thread could be started.
fn ask_in_the_background(
    ctx: &Context,
    source: Source,
    id: &str,
    current: &str,
) -> Option<mpsc::Receiver<Vec<Item>>> {
    let globals = ctx.globals.clone();
    let typed = current.to_owned();
    let scope = Scope::of(ctx, id);
    let (tx, rx) = mpsc::channel::<Vec<Item>>();
    #[cfg(test)]
    let seam = crate::runtime::testing::snapshot();
    std::thread::Builder::new()
        .name("gea-complete".into())
        .spawn(move || {
            #[cfg(test)]
            seam.restore();
            begin_worker(&globals);
            ask(&globals, source, &typed, &scope, &tx);
        })
        .ok()
        .map(|_| rx)
}

/// The worker's session, which is its own (sessions are per thread): `--cwd`, then only
/// looking, and answering a TAB, so every git it runs has completion's time limit.
fn begin_worker(globals: &crate::global::GlobalOpts) {
    crate::session::begin(globals);
    crate::session::begin_inspect();
    crate::session::begin_completion();
}

/// Every answer that has arrived by `deadline`, or by the time every request has answered if
/// that is sooner. What is still on its way at the deadline is left behind.
fn gather(answers: &mpsc::Receiver<Vec<Item>>, deadline: Instant) -> Vec<Item> {
    let mut items = Vec::new();
    loop {
        // What has already arrived is taken whatever the time, so a slow machine reaching this
        // late loses nothing that answered.
        match answers.try_recv() {
            Ok(more) => {
                items.extend(more);
                continue;
            }
            Err(mpsc::TryRecvError::Disconnected) => break,
            Err(mpsc::TryRecvError::Empty) => {}
        }
        let Some(left) = deadline.checked_duration_since(Instant::now()) else { break };
        match answers.recv_timeout(left) {
            Ok(more) => items.extend(more),
            // Every request answered, or the deadline passed.
            Err(_) => break,
        }
    }
    items
}

/// The worker's whole job: decide from the configuration alone whether the instance may be
/// asked, and only then read the credential (the keyring, perhaps) and send the requests, all at
/// once, each one's candidates sent to `tx` as it answers.
fn ask(
    globals: &GlobalOpts,
    source: Source,
    current: &str,
    scope: &Scope,
    tx: &mpsc::Sender<Vec<Item>>,
) {
    let how = Inspect { request_timeout: DEADLINE, retry: RetryPolicy::none() };
    // Whether there is anything to ask — a repository for a repository's issues, an organization
    // for its teams — is settled in the gate too, so a line that names neither (`issue view` out
    // of a checkout) reads no credential.
    let mut planned: Option<Vec<Ask>> = None;
    let gate = |staged: &Staged| {
        if !may_ask(staged, globals) {
            return false;
        }
        let repo = repository(staged, globals);
        planned = plan(source, current, repo.as_ref(), scope);
        planned.is_some()
    };
    let Ok(Some(rt)) = Runtime::inspect_if(globals, how, gate) else { return };
    let Some(plan) = planned else { return };
    if !has_credential(rt.credential()) {
        return;
    }
    crate::runtime::block_on_value(async {
        use futures::StreamExt;
        // `owner/…`: the owner's repositories, which need its id first.
        if let Some((owner, name)) = owner_and_name(source, current) {
            if let Ok(items) = owner_repos(rt.client(), owner, name).await {
                let _ = tx.send(items);
            }
            return;
        }
        let mut pending: futures::stream::FuturesUnordered<_> = plan
            .into_iter()
            .map(|(path, query, read)| {
                let mut req = Request::get(path).query("limit", LIMIT);
                for (k, v) in query {
                    req = req.query(k, v);
                }
                let client = rt.client();
                async move { client.value(req).await.map(|v| read(&v)) }
            })
            .collect();
        while let Some(answer) = pending.next().await {
            if let Ok(items) = answer
                && tx.send(items).is_err()
            {
                return;
            }
        }
    });
}

/// Whether the instance may be asked, from `config.toml`, `hosts.toml` and the selection alone,
/// before any credential is read: a host the line did not invent, and `api_completion` not turned
/// off for it.
fn may_ask(staged: &Staged, globals: &GlobalOpts) -> bool {
    let host = &staged.selection.host;
    let saved = |name: &str| matches!(staged.hosts.resolve(name), Ok(Some(e)) if e.origin == Origin::File && &e.name == host);
    // A host typed on the line (`--host`, or inside `-R`) must be the selected one, and saved in
    // `hosts.toml`: a half-typed name is not an instance to send a token to. The environment's
    // host is adopted as every command adopts it.
    if globals.host.as_deref().is_some_and(|h| !saved(h)) {
        return false;
    }
    if globals.repo.as_ref().and_then(|r| r.host.as_deref()).is_some_and(|h| !saved(h)) {
        return false;
    }
    staged.config.api_completion(Some(host.as_str())) != ApiCompletion::Disabled
}

/// The repository the line names on the selected host, without a credential: the one the
/// selection resolved, or resolution run now (an explicit `--host` skips it in the selection).
fn repository(staged: &Staged, globals: &GlobalOpts) -> Option<RepoContext> {
    let found = match &staged.selection.repo {
        Some(ctx) => Some(ctx.clone()),
        None => {
            let git = crate::runtime::completion_git();
            let options = crate::runtime::resolve_options(globals);
            gitea_core::context::resolve_repo(
                &options,
                &staged.hosts,
                git.as_ref(),
                &crate::env::PROCESS,
            )
            .ok()
        }
    };
    found.filter(|r| r.host == staged.selection.host)
}

/// Whether there is a credential to ask with.
fn has_credential(state: &CredentialState) -> bool {
    match state {
        CredentialState::None | CredentialState::Unusable { .. } => false,
        CredentialState::Token { .. }
        | CredentialState::Oauth { .. }
        | CredentialState::Signed { .. } => true,
    }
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
    scope: &Scope,
) -> Option<Vec<Ask>> {
    let org = scope.org.as_deref().and_then(|o| encode::seg(o).ok());
    let state = scope.state.as_str();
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
            one(in_repo("issues"), vec![("state", state.into()), ("type", "issues".into())], |v| {
                list(v, |i| Some(Item::new(number(i)?, text(i, "title"))))
            })
        }
        // A merged pull request is closed too, and cannot be reopened.
        Source::Pull => {
            let read: Read = if scope.leaf == "pr reopen" { unmerged_pulls } else { pulls };
            one(in_repo("pulls"), vec![("state", state.into())], read)
        }
        // An organization's labels with `--org` (`label edit NAME --org acme`), else the
        // repository's.
        Source::Label => match &org {
            Some(org) => one(Some(format!("/orgs/{org}/labels")), none(), labels),
            None => one(in_repo("labels"), none(), labels),
        },
        Source::Milestone => {
            let mut query = vec![("state", state.into())];
            query.extend(typed("name", current));
            one(in_repo("milestones"), query, |v| {
                list(v, |i| Some(Item::new(text(i, "title"), text(i, "description"))))
            })
        }
        Source::Branch => one(in_repo("branches"), typed("q", current), branches),
        Source::Tag => one(in_repo("tags"), none(), tags),
        Source::Revision => {
            let mut plan = one(in_repo("branches"), typed("q", current), branches)?;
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
        // The scope the line gives, and never another: an organization's with `--org`, the
        // user's with `--user` (Gitea lists user variables but not user secrets, so those offer
        // nothing), else the repository's.
        Source::Secret | Source::Variable => {
            let kind = if source == Source::Secret { "secrets" } else { "variables" };
            let path = match (&org, scope.user, source) {
                (Some(org), _, _) => Some(format!("/orgs/{org}/actions/{kind}")),
                (None, true, Source::Variable) => Some("/user/actions/variables".to_owned()),
                (None, true, _) => None,
                (None, false, _) => in_repo(&format!("actions/{kind}")),
            };
            one(path, none(), |v| list(v, |i| Some(Item::new(text(i, "name"), ""))))
        }
        // `gea project … --owner X` acts on X's boards; without it on the repository's. Putting
        // an issue on a board (`-p`, `--add-project`) takes the repository's and its owner's.
        // Whether an owner is a user or an organization is not known without asking, so both
        // owner routes are asked; the one that does not apply answers 404, which offers nothing.
        Source::Project => {
            let owner_boards = |owner: &str| -> Option<Vec<Ask>> {
                let owner = encode::seg(owner).ok()?;
                let query = || vec![("state", state.into())];
                Some(vec![
                    (format!("/orgs/{owner}/projects"), query(), boards as Read),
                    (format!("/users/{owner}/projects"), query(), boards as Read),
                ])
            };
            match (&scope.owner, scope.leaf.starts_with("project")) {
                (Some(owner), _) => owner_boards(owner),
                (None, true) => one(in_repo("projects"), vec![("state", state.into())], boards),
                (None, false) => {
                    let mut plan = one(in_repo("projects"), vec![("state", state.into())], boards)?;
                    plan.extend(repo.and_then(|r| owner_boards(&r.slug.owner)).unwrap_or_default());
                    Some(plan)
                }
            }
        }
        // Someone to assign or ask for review is one of the repository's assignees; any other
        // user (an author, a member to add, someone to block) is anyone on the instance, searched
        // for once something is typed. An assignee argument searches too, beside the list.
        Source::User => {
            let mut plan = match (scope.assignable, repo) {
                (true, Some(_)) => one(in_repo("assignees"), none(), users)?,
                _ => Vec::new(),
            };
            plan.extend(search_users(current));
            (!plan.is_empty()).then_some(plan)
        }
        Source::Org => Some(vec![("/user/orgs".to_owned(), none(), orgs)]),
        // An owner may be a user: the signed-in one, and once something is typed, the users
        // whose names match it, beside the user's organizations.
        Source::Owner => {
            let mut plan: Vec<Ask> =
                vec![("/user/orgs".to_owned(), none(), orgs), ("/user".to_owned(), none(), me)];
            if !current.is_empty() {
                plan.push((
                    "/users/search".to_owned(),
                    vec![("q", current.to_owned())],
                    found_users,
                ));
            }
            Some(plan)
        }
        // A bare team name, in the organization the line names, else the repository's owner;
        // with neither there is nothing to list.
        Source::Team => {
            let team_org = scope.team_org.as_deref().or(repo.map(|r| r.slug.owner.as_str()));
            let org = encode::seg(team_org?).ok()?;
            Some(vec![(format!("/orgs/{org}/teams"), none(), bare_teams)])
        }
        // `org/team`: once a `/` is typed, that organization's teams; before it, each
        // organization as `org/` to continue from (and for a principal, the users too).
        Source::TeamRef | Source::Principal => match current.split_once('/') {
            Some((org, _)) => {
                let org = encode::seg(org).ok()?;
                Some(vec![(format!("/orgs/{org}/teams"), none(), teams_of_org)])
            }
            None => {
                let mut plan = match source {
                    Source::Principal => search_users(current),
                    _ => Vec::new(),
                };
                plan.push(("/user/orgs".to_owned(), none(), orgs_to_continue));
                Some(plan)
            }
        },
        // Nothing typed: your own repositories. A name typed: the instance's search for it.
        // `owner/` or `owner/na`: that owner's own repositories, newest first or searched for
        // `na` ([`owner_repos`], which looks the owner's id up first, so the plan here is empty).
        Source::Repo => match owner_and_name(source, current) {
            Some(_) => Some(Vec::new()),
            None if current.is_empty() => Some(vec![("/user/repos".to_owned(), none(), repos)]),
            None => Some(vec![("/repos/search".to_owned(), typed("q", current), searched_repos)]),
        },
        Source::PushMirror => one(in_repo("push_mirrors"), none(), |v| {
            // The address without any credentials it carries.
            list(v, |i| {
                let address =
                    gitea_core::http::redact::without_sensitive_params(&text(i, "remote_address"));
                Some(Item::new(text(i, "remote_name"), address))
            })
        }),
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

fn pulls(v: &Value) -> Vec<Item> {
    list(v, |i| Some(Item::new(number(i)?, text(i, "title"))))
}

/// The pull requests in `v` that were closed without being merged.
fn unmerged_pulls(v: &Value) -> Vec<Item> {
    list(v, |i| match i["merged"].as_bool() {
        Some(true) => None,
        Some(false) | None => Some(Item::new(number(i)?, text(i, "title"))),
    })
}

fn boards(v: &Value) -> Vec<Item> {
    list(v, |i| Some(Item::new(text(i, "title"), text(i, "description"))))
}

/// The signed-in user, from `GET /user`.
fn me(v: &Value) -> Vec<Item> {
    vec![Item::new(text(v, "login"), "you")]
}

/// The users whose names match `current`, once something is typed: an instance's whole user list
/// is no list to page through at a prompt.
fn search_users(current: &str) -> Vec<Ask> {
    match current.trim().is_empty() {
        true => Vec::new(),
        false => vec![("/users/search".to_owned(), vec![("q", current.to_owned())], found_users)],
    }
}

/// `GET /users/search`'s users, inside its `data`.
fn found_users(v: &Value) -> Vec<Item> {
    users(&v["data"])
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

/// The owner and the start of a name of a repository typed as `owner/na`.
fn owner_and_name(source: Source, current: &str) -> Option<(&str, &str)> {
    let (owner, name) = current.split_once('/')?;
    (source == Source::Repo && !owner.is_empty() && !name.contains('/')).then_some((owner, name))
}

/// The repositories `owner` (a user or an organization) owns: its id from `GET /users/{owner}`
/// (which answers for an organization too), then `/repos/search` with that id, owned ones only,
/// searched for `name` once one is typed, newest first.
async fn owner_repos(
    client: &gitea_core::http::Client,
    owner: &str,
    name: &str,
) -> gitea_core::Result<Vec<Item>> {
    let user = client.value(Request::get(format!("/users/{}", encode::seg(owner)?))).await?;
    let Some(uid) = user["id"].as_i64() else { return Ok(Vec::new()) };
    let mut req = Request::get("/repos/search")
        .query("uid", uid)
        .query("exclusive", true)
        .query("sort", "created")
        .query("order", "desc")
        .query("limit", LIMIT);
    if !name.is_empty() {
        req = req.query("q", name);
    }
    Ok(searched_repos(&client.value(req).await?))
}

/// `GET /repos/search`'s repositories, inside its `data`.
fn searched_repos(v: &Value) -> Vec<Item> {
    repos(&v["data"])
}

/// `key=current` as a query, for a route that filters on the server; nothing when nothing is
/// typed.
fn typed(key: &'static str, current: &str) -> Vec<(&'static str, String)> {
    match current.is_empty() {
        true => Vec::new(),
        false => vec![(key, current.to_owned())],
    }
}

fn repos(v: &Value) -> Vec<Item> {
    list(v, |i| Some(Item::new(text(i, "full_name"), text(i, "description"))))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use futures::FutureExt as _;
    use futures::future::BoxFuture;
    use gitea_core::http::transport::{Canned, FakeTransport, HttpRequest, Response, Transport};

    use super::super::Shell;
    use super::*;
    use crate::cmd::support::testing as t;

    /// Bug this prevents: the worker thread that asks the instance building its runtime, and
    /// the git that runtime resolves the repository with, in a session that was neither
    /// completing nor only looking (sessions are per thread), so that git had no time limit and
    /// could hold up the TAB.
    #[test]
    fn the_workers_session_completes_and_only_looks() {
        let globals = crate::global::GlobalOpts::default();
        let (completing, inspecting) = std::thread::spawn(move || {
            begin_worker(&globals);
            (crate::session::completing(), crate::session::inspecting())
        })
        .join()
        .unwrap();
        assert!(completing && inspecting, "completing {completing}, inspecting {inspecting}");
    }
    use crate::runtime::testing as seam;

    /// `branches` answers at once; `tags` only when the test says so.
    struct HeldTags {
        fake: FakeTransport,
        release: Mutex<Option<futures::channel::oneshot::Receiver<()>>>,
    }

    impl Transport for HeldTags {
        fn execute(&self, req: HttpRequest) -> BoxFuture<'_, gitea_core::Result<Response>> {
            let held = req.url.contains("/tags").then(|| self.release.lock().unwrap().take());
            async move {
                if let Some(Some(release)) = held {
                    let _ = release.await;
                }
                self.fake.execute(req).await
            }
            .boxed()
        }
    }

    fn names(items: &[Item]) -> Vec<String> {
        items.iter().map(|i| i.value.clone()).collect()
    }

    /// One slow request costs only its own candidates. Each request's answer comes back on its
    /// own, as it arrives: the branches are there while the tags are still held, and the tags
    /// follow when they answer. No clock is involved, so a loaded machine cannot change it.
    #[test]
    fn each_request_answers_on_its_own_as_it_arrives() {
        let fake = t::on(
            t::on(
                t::transport(),
                "GET",
                "/api/v1/repos/o/r/branches",
                Canned::json(200, r#"[{"name":"fast-branch"}]"#),
            ),
            "GET",
            "/api/v1/repos/o/r/tags",
            Canned::json(200, r#"[{"name":"slow-tag"}]"#),
        );
        let (release, held) = futures::channel::oneshot::channel();
        let transport = Arc::new(HeldTags { fake, release: Mutex::new(Some(held)) });
        seam::install(seam::Seam { transport, git: t::checkout });
        let line: Vec<std::ffi::OsString> =
            ["gea", "commit", "view", ""].into_iter().map(Into::into).collect();
        let ctx = Context::read(Shell::Fish, line, 3, &crate::cli::command());
        let answers = ask_in_the_background(&ctx, Source::Revision, "rev", "").unwrap();
        seam::clear();
        // A deadline that only guards against a hang; the order is what is asserted.
        let wait = Duration::from_secs(60);
        let first = answers.recv_timeout(wait).expect("the branches, before the tags answer");
        assert_eq!(names(&first), ["fast-branch"]);
        release.send(()).unwrap();
        let second = answers.recv_timeout(wait).expect("the tags, once they answer");
        assert_eq!(names(&second), ["slow-tag"]);
    }

    /// What arrived before the deadline is kept and what had not is left behind, even when the
    /// gathering starts after the deadline has passed (a loaded machine): the answers already
    /// there are not dropped for being read late.
    #[test]
    fn the_deadline_keeps_what_arrived_and_leaves_what_did_not() {
        let item = |v: &str| Item::new(v, "");
        let (tx, rx) = mpsc::channel();
        tx.send(vec![item("fast-branch")]).unwrap();
        // `tx` stays alive: a request still on its way.
        let passed =
            Instant::now().checked_sub(Duration::from_secs(1)).unwrap_or_else(Instant::now);
        assert_eq!(names(&gather(&rx, passed)), ["fast-branch"]);
        tx.send(vec![item("slow-tag")]).unwrap();
        drop(tx);
        // Every request answered: gathering ends without waiting for the deadline.
        let far = Instant::now() + Duration::from_secs(3_600);
        assert_eq!(names(&gather(&rx, far)), ["slow-tag"]);
    }
}
