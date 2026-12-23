//! Porcelain plumbing shared by the `issue`, `label`, `milestone` and `release` groups.
//!
//! What is left here is the part that is **about issues, labels, milestones and releases**: the
//! sparse patch bodies, the newtyped API wrappers, and the name-to-id resolvers. The general
//! plumbing this file used to carry — the stderr note, `usage`, the editor split, the limit
//! chain — moved to [`crate::cmd::support`] once `cmd/mod.rs` could be edited again, and `@me` is
//! [`crate::args::UserArg`]. There is one `@me` resolver, which is what stops `-a @me` from coming
//! to mean two things.
//!
//! Three decisions here are worth reading before using any of it.
//!
//! # 1. Sparse patch bodies, not the generated `Edit*Option` models
//!
//! The Gitea Swagger document does not record which properties are Go pointers, so the
//! generated `Edit*Option` structs have plain `String`/`bool`/`Vec` fields with no
//! `skip_serializing_if`. Every one of them therefore serialises **every** field, and Gitea
//! reads a present-but-empty field as an instruction:
//!
//! | sent | Gitea does |
//! | --- | --- |
//! | `"body": ""` | clears the issue body |
//! | `"state": ""` | `"" != "closed"`, so it **reopens a closed issue** |
//! | `"milestone": 0` | unsets the milestone |
//! | `"assignees": []` | unassigns everybody |
//! | `"draft": false` | **publishes a draft release** |
//!
//! So `gea issue close 42` written the obvious way would close the issue and wipe its body,
//! and `gea release edit v1 -n notes` would publish a draft. The bodies in this module are
//! `Option`-per-field and skip `None`, so an unmentioned field is genuinely absent from the
//! JSON.
//!
//! **The emitter has since been fixed** — a generated `Edit*Option` now skips the fields nobody
//! set, which `the_generated_edit_option_sends_nothing_it_was_not_given` below pins. These
//! structs stay because they are also how this module says "clear this field" as distinct from
//! "leave it alone", which the generated models still cannot express.
//!
//! # 2. Field discovery runs before the runtime exists
//!
//! [`Emit::prepare`] is called at the top of a synchronous `run`, before `block_on`, so bare
//! `--json` needs no host, no token, and no network. That is a contract; see `docs/output.md`.
//!
//! Human output goes to stdout (or `--output`) through [`Cx::emit`], notes and progress to
//! stderr, so a command never reaches for `println!` and a test can capture what it wrote
//! without a subprocess.
//!
//! # 3. `IssueIndex` never becomes an `i64` outside this module
//!
//! The generated client takes `index: i64` and `id: i64` — it cannot tell them apart. The
//! wrappers at the bottom of this file take the newtypes, so every call site in layers above
//! is type-checked, and `.get()` appears in exactly one place per operation.

use std::io::Write as _;

use gitea_client::Api;
use gitea_core::error::{Error, ErrorKind, Resource, Result};
use gitea_core::http::Request;
use gitea_core::types::RepoSlug;
use gitea_core::types::ids::{AttachmentId, CommentId, IssueIndex, LabelId, ReleaseId};
use gitea_model::{Comment, Issue, Label, Milestone, Release};
use serde::Serialize;

use crate::args::OpenClosed;
use crate::cmd::support;
use crate::cmd::support::emit::Emit;
#[cfg(test)]
use crate::cmd::support::emit::Sink;
use crate::cmd::support::follow_ups;
use crate::cmd::support::resolve::LabelScope;
use crate::global::GlobalOpts;
use crate::output::Term;
use crate::output::table::{defang_line, defang_prose_line};
use crate::runtime::Runtime;

/// Everything a porcelain command in these four groups needs.
pub struct Cx {
    pub api: Api,
    pub term: Term,
    /// The command's output channel, bound to [`Cx::term`].
    pub emit: Emit,
    /// The instance's web root, for `-w/--web`.
    pub web: support::WebUrl,
    repo: Option<RepoSlug>,
    /// The host as `hosts.toml` saves it, for the `--host` a suggested command carries.
    host: String,
    /// The repository a follow-up command names, when `-R` or `--host` pointed there
    /// ([`follow_ups::carried`]).
    pub carried: follow_ups::Carry,
    /// The editor, resolved — `git config core.editor` and all — only when one is opened, and
    /// the browser for `-w/--web`.
    pub interact: support::Interact,
    debug: bool,
}

impl Cx {
    /// For a command that needs a repository. Resolution happens here, once.
    pub fn in_repo(rt: &Runtime, globals: &GlobalOpts, emit: Emit) -> Result<Self> {
        let slug = rt.repo(globals)?.slug.clone();
        let carried = follow_ups::carried(rt, globals, &slug);
        Ok(Self { repo: Some(slug), carried, ..Self::global(rt, globals, emit) })
    }

    /// For a command that works without one — `gea label list --org acme`.
    pub fn global(rt: &Runtime, globals: &GlobalOpts, emit: Emit) -> Self {
        Self {
            api: support::api(rt),
            term: *rt.term(),
            emit: emit.bind(rt.term()),
            web: support::WebUrl::root(rt),
            repo: None,
            host: rt.host().to_string(),
            carried: follow_ups::Carry::identity(globals),
            interact: support::Interact::of(rt),
            debug: rt.is_debug(),
        }
    }

    /// A context wired to a fake transport, for unit tests, answering the output flags in
    /// `globals` against `table` and writing what the command prints into `buf`.
    #[cfg(test)]
    pub fn for_test(
        api: Api,
        slug: Option<RepoSlug>,
        term: Term,
        globals: &GlobalOpts,
        table: &'static [gitea_client::meta_types::FieldSpec],
        buf: &crate::output::capture::Buffer,
    ) -> Self {
        let Ok(crate::cmd::support::emit::Prepared::Ready(emit)) =
            Emit::prepare(globals, crate::cmd::support::emit::FieldTable::Model(table))
        else {
            panic!("a test's output flags resolve, and are not a bare --json")
        };
        Self {
            web: support::WebUrl::from_server("https://git.example.org"),
            api,
            term,
            emit: emit.bind(&term).to(Sink::Buffer(buf.clone())),
            repo: slug,
            host: "git.example.org".to_owned(),
            carried: follow_ups::Carry::identity(globals),
            interact: support::Interact::for_test("true"),
            debug: false,
        }
    }

    pub fn repo(&self) -> Result<&RepoSlug> {
        self.repo.as_ref().ok_or_else(|| {
            support::usage(
                "this command needs a repository; pass -R owner/name or run inside a clone",
            )
        })
    }

    /// The host as `hosts.toml` saves it.
    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn owner(&self) -> Result<&str> {
        Ok(self.repo()?.owner.as_str())
    }

    pub fn name(&self) -> Result<&str> {
        Ok(self.repo()?.name.as_str())
    }

    /// Whether `--debug` was given.
    pub fn is_debug(&self) -> bool {
        self.debug
    }

    pub fn trace(&self, message: &str) {
        if self.debug {
            // Discarded rather than `eprintln!`, which panics when stderr is a closed pipe.
            let _ = writeln!(crate::output::stderr(), "debug: {message}");
        }
    }
}

// ------------------------------------------------------------------ sparse patch bodies

/// A partial `PATCH /repos/{o}/{r}/issues/{index}` body. See the module docs for why this is
/// not `gitea_model::EditIssueOption`.
#[derive(Debug, Default, Clone, PartialEq, Serialize)]
pub struct IssuePatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<OpenClosed>,
    /// Gitea replaces the whole set, so a caller that means "add one" must read first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assignees: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub milestone: Option<i64>,
    /// The branch or tag the issue refers to; `""` clears it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub r#ref: Option<String>,
}

impl IssuePatch {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// The patch as applied: without the fields the answer showed `ignored`.
    pub fn without(&self, ignored: Ignored) -> Self {
        Self {
            assignees: self.assignees.clone().filter(|_| !ignored.assignees),
            milestone: self.milestone.filter(|_| !ignored.milestone),
            ..self.clone()
        }
    }
}

/// A partial `PATCH /repos/{o}/{r}/milestones/{id}` body.
#[derive(Debug, Default, Clone, PartialEq, Serialize)]
pub struct MilestonePatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<OpenClosed>,
    /// The day as [`crate::args::DueDay::on_the_day_form`] writes it, which Gitea 1.25 and later
    /// move to the end of that day in their own zone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub due_on: Option<String>,
}

impl MilestonePatch {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// A partial `PATCH` body for a repository or organization label.
#[derive(Debug, Default, Clone, PartialEq, Serialize)]
pub struct LabelPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exclusive: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_archived: Option<bool>,
}

impl LabelPatch {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// A partial `PATCH /repos/{o}/{r}/releases/{id}` body.
#[derive(Debug, Default, Clone, PartialEq, Serialize)]
pub struct ReleasePatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tag_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_commitish: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub draft: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prerelease: Option<bool>,
}

impl ReleasePatch {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

// ------------------------------------------------------------------ newtyped API wrappers
//
// The generated client takes `index: i64` and `id: i64`. Everything above these functions
// speaks in newtypes, so `IssueIndex` and `CommentId` cannot be swapped by accident. `.get()`
// appears once per operation, here, where the surrounding line names the route it builds.

/// An issue (or a pull request, which is an issue too) by the number users type as `#42`.
///
/// Takes the client and the repository rather than a [`Cx`], so a closure acting on several
/// targets can hold these two while the command's [`Emit`] prints.
pub async fn get_issue(api: &Api, slug: &RepoSlug, index: IssueIndex) -> Result<Issue> {
    // GET /repos/{owner}/{repo}/issues/{index}
    api.issue().get_issue(&slug.owner, &slug.name, index.get()).await
}

pub async fn patch_issue(
    api: &Api,
    slug: &RepoSlug,
    index: IssueIndex,
    patch: &IssuePatch,
) -> Result<Issue> {
    let path = format!(
        "/repos/{}/{}/issues/{}",
        gitea_core::http::encode::seg(&slug.owner)?,
        gitea_core::http::encode::seg(&slug.name)?,
        index
    );
    api.client().json(Request::patch(path).json_body(patch)?.scope("write:issue")).await
}

/// An issue a state change was asked of, and whether it changed or was already in that state.
///
/// The machine output is the issue alone: a script reads the state it is in. The line for a
/// person says which of the two happened, so "Locked" never describes a write that was not made.
#[derive(Debug, Clone)]
pub struct Outcome {
    pub issue: Issue,
    pub changed: bool,
}

impl Outcome {
    pub fn changed(issue: Issue) -> Self {
        Self { issue, changed: true }
    }

    pub fn already(issue: Issue) -> Self {
        Self { issue, changed: false }
    }

    /// The line for a person: `{done} issue #4 (title)` when it changed, `Issue #4 (title) is
    /// already {state}` when it did not; then the URL. `noun` is `issue` or `pull request`.
    pub fn line(&self, noun: &str, done: &str, state: &str) -> String {
        let Issue { number, title, html_url, .. } = &self.issue;
        let (title, html_url) = (defang_prose_line(title), defang_line(html_url));
        if self.changed {
            format!("{done} {noun} #{number} ({title})\n{html_url}\n")
        } else {
            let mut noun = noun.to_owned();
            if let Some(first) = noun.get_mut(..1) {
                first.make_ascii_uppercase();
            }
            format!("{noun} #{number} ({title}) is already {state}\n{html_url}\n")
        }
    }
}

impl Serialize for Outcome {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        self.issue.serialize(s)
    }
}

/// Which of Gitea's two dependency collections a change is to.
///
/// `/issues/{i}/dependencies` holds the issues that must be finished **before** `i`;
/// `/issues/{i}/blocks` holds the ones waiting **on** `i`. Named the way a person says them, so
/// nobody has to remember which endpoint is which.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// The other issue must be finished first.
    BlockedBy,
    /// This issue must be finished before the other.
    Blocks,
}

/// Whether a dependency is recorded or removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Add,
    Remove,
}

/// Record or remove one dependency between `this` and `other`, both issues (or pull requests)
/// of `slug`, answering with the issue the route returns.
pub async fn link(
    api: &Api,
    slug: &RepoSlug,
    this: IssueIndex,
    other: IssueIndex,
    direction: Direction,
    change: Change,
) -> Result<Issue> {
    let meta = gitea_model::IssueMeta {
        index: Some(other.get()),
        owner: Some(slug.owner.clone()),
        repo: Some(slug.name.clone()),
    };
    // Gitea declares `{index}` as a string on the dependency routes, and as an integer
    // everywhere else.
    let index = &this.get().to_string();
    let (owner, name, ops) = (&slug.owner, &slug.name, api.issue());
    match (direction, change) {
        (Direction::BlockedBy, Change::Add) => {
            ops.create_issue_dependencies(owner, name, index, &meta).await
        }
        (Direction::BlockedBy, Change::Remove) => {
            ops.remove_issue_dependencies(owner, name, index, &meta).await
        }
        (Direction::Blocks, Change::Add) => {
            ops.create_issue_blocking(owner, name, index, &meta).await
        }
        (Direction::Blocks, Change::Remove) => {
            ops.remove_issue_blocking(owner, name, index, &meta).await
        }
    }
}

/// The confirmation for one [`link`], spelled out per case rather than assembled from
/// fragments: "#42 is now blocks #9" is what fragment-joining produces.
pub fn link_sentence(
    this: IssueIndex,
    other: IssueIndex,
    direction: Direction,
    change: Change,
) -> String {
    match (direction, change) {
        (Direction::BlockedBy, Change::Add) => format!("#{this} is now blocked by #{other}"),
        (Direction::BlockedBy, Change::Remove) => {
            format!("#{this} is no longer blocked by #{other}")
        }
        (Direction::Blocks, Change::Add) => format!("#{this} now blocks #{other}"),
        (Direction::Blocks, Change::Remove) => format!("#{this} no longer blocks #{other}"),
    }
}

/// A verb that acts on issues and that `gea pr` has its own spelling of, so a refusal can name
/// it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueVerb {
    Close,
    Reopen,
    Delete,
    Lock,
    Unlock,
}

impl IssueVerb {
    /// The verb as typed.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Close => "close",
            Self::Reopen => "reopen",
            Self::Delete => "delete",
            Self::Lock => "lock",
            Self::Unlock => "unlock",
        }
    }

    /// The state the verb leaves an issue in, for `Issue #4 is already closed`.
    pub fn state(self) -> &'static str {
        match self {
            Self::Close => "closed",
            Self::Reopen => "open",
            Self::Delete => "deleted",
            Self::Lock => "locked",
            Self::Unlock => "unlocked",
        }
    }

    /// What the confirmation line says happened: `Closed issue #4 (…)`.
    pub fn done(self) -> &'static str {
        match self {
            Self::Close => "Closed",
            Self::Reopen => "Reopened",
            Self::Delete => "Deleted",
            Self::Lock => "Locked",
            Self::Unlock => "Unlocked",
        }
    }

    /// The refusal for `gea issue <verb> N` on a pull request in `slug`, naming what to run
    /// instead, on the same instance and repository.
    fn refuse_pull_request(self, n: IssueIndex, slug: &RepoSlug) -> gitea_core::Error {
        let pr = |verb: &str| {
            gitea_core::error::render::command(
                &format!("pr {verb} {n}"),
                crate::session::instance().as_deref(),
                Some(slug),
            )
        };
        match self {
            Self::Delete => support::usage(format!(
                "#{n} is a pull request, and `gea issue delete` deletes only issues; close it \
                 with `{}`",
                pr("close")
            )),
            Self::Close | Self::Reopen | Self::Lock | Self::Unlock => {
                support::usage(format!("#{n} is a pull request; use `{}`", pr(self.as_str())))
            }
        }
    }
}

/// The issue `n`, checked for `verb`: read (so a missing number fails the check before anything
/// is written) and refused when it is a pull request.
///
/// `/issues/{index}` answers for pull requests too, so without the check `gea issue close 7`
/// closes pull request 7 — the damage `issue list`'s `type=issues` exists to prevent.
pub async fn issue_target(
    api: &Api,
    slug: &RepoSlug,
    n: IssueIndex,
    verb: IssueVerb,
) -> Result<Issue> {
    let issue = get_issue(api, slug, n).await?;
    if issue.pull_request.is_some() {
        return Err(verb.refuse_pull_request(n, slug));
    }
    Ok(issue)
}

/// What an issue's or pull request's create or `PATCH` asked of the fields Gitea sets only for
/// somebody with write access, and the flags that asked: checked against what came back by
/// [`Asked::ignored`].
#[derive(Debug, Default)]
pub struct Asked<'a> {
    /// The whole assignee set sent, and its flags.
    pub assignees: Option<(&'a [String], &'static str)>,
    /// The milestone id sent (`0` for none), and its flags.
    pub milestone: Option<(i64, &'static str)>,
    /// The milestone id it was in before (`0` for none), when known: an answer in a third one
    /// is somebody else's change, not one ignored.
    pub milestone_before: Option<i64>,
    /// The label ids sent, and their flags.
    pub labels: Option<(&'a [i64], &'static str)>,
}

/// The fields of a create or `PATCH` whose answer does not carry them as sent:
/// [`Asked::ignored`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Ignored {
    pub assignees: bool,
    pub milestone: bool,
    pub labels: bool,
}

impl Asked<'_> {
    /// The fields among these the answer does not carry as sent.
    ///
    /// Gitea answers a create or an edit by an issue's own author who may not write to the
    /// repository with a success, having skipped the assignees, the milestone and (on a create)
    /// the labels without a word (`CreateIssue`, `EditIssue`, `EditPullRequest`). Comparing the
    /// answer with the request is the only way to tell.
    pub fn ignored(
        &self,
        assignees: &[gitea_model::User],
        milestone: Option<&Milestone>,
        labels: &[Label],
    ) -> Ignored {
        let assignees = self.assignees.is_some_and(|(sent, _)| {
            let mut want: Vec<String> = sent.iter().map(|l| l.to_lowercase()).collect();
            let mut got: Vec<String> = assignees.iter().map(|u| u.login.to_lowercase()).collect();
            want.sort_unstable();
            want.dedup();
            got.sort_unstable();
            got.dedup();
            want != got
        });
        // In a third milestone (somebody else's change, [`Asked::moved_by_another`]) is not
        // applied either: it is only not the server ignoring the flag, which `check` says.
        let milestone =
            self.milestone.is_some_and(|(sent, _)| milestone.map_or(0, |m| m.id.get()) != sent);
        // None of them, not some: of two exclusive labels of one scope Gitea keeps one.
        let labels = self.labels.is_some_and(|(sent, _)| {
            !sent.is_empty() && sent.iter().all(|id| labels.iter().all(|l| l.id.get() != *id))
        });
        Ignored { assignees, milestone, labels }
    }

    /// The flags that asked for the fields `ignored`, in the order of the fields.
    fn flags(&self, ignored: Ignored) -> Vec<&'static str> {
        [
            self.assignees.map(|(_, f)| f).filter(|_| ignored.assignees),
            self.milestone.map(|(_, f)| f).filter(|_| ignored.milestone),
            self.labels.map(|(_, f)| f).filter(|_| ignored.labels),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    /// The answer in a milestone that is neither the one asked for nor the one it was in: so
    /// somebody else changed its milestone at the same time, said naming where it is now.
    fn moved_by_another(&self, now: Option<&Milestone>) -> Option<String> {
        let (sent, _) = self.milestone?;
        let before = self.milestone_before?;
        let now_id = now.map_or(0, |m| m.id.get());
        (now_id != sent && now_id != before).then(|| {
            let now = now.map_or("no milestone".to_owned(), |m| {
                format!("milestone {}", crate::output::table::defang_quoted_prose(&m.title))
            });
            format!("it is now in {now}: somebody else changed its milestone at the same time")
        })
    }

    /// Record in `steps` the flags the answer shows were ignored, if any, and answer which
    /// fields they were: what the write did not apply.
    pub fn check(
        &self,
        steps: &mut follow_ups::FollowUps,
        assignees: &[gitea_model::User],
        milestone: Option<&Milestone>,
        labels: &[Label],
    ) -> Ignored {
        let moved = self.moved_by_another(milestone);
        if let Some(moved) = &moved {
            steps.ignored("change the milestone".to_owned(), moved);
        }
        let ignored = self.ignored(assignees, milestone, labels);
        // A milestone somebody else changed is said above, not as one the server ignored.
        let flags =
            self.flags(Ignored { milestone: ignored.milestone && moved.is_none(), ..ignored });
        if flags.is_empty() {
            return ignored;
        }
        let flags = flags.join(", ");
        steps.ignored(
            format!("apply {flags}"),
            &format!(
                "the server ignored {flags}: setting them needs write access to the repository"
            ),
        );
        ignored
    }
}

/// What an issue's or pull request's edit writes through routes of their own, after its
/// `PATCH`: see [`side_writes`].
#[derive(Debug, Default)]
pub struct SideWrites<'a> {
    /// The label change, and the names typed with `--add-label` and `--remove-label`.
    pub labels: Option<(&'a support::resolve::LabelChange, &'a [String], &'a [String])>,
    /// The due date to set or clear.
    pub due: Option<super::meta::DueDate>,
    /// Take a pull request out of its milestone through the issue route (`pr edit -m ""`).
    pub clear_milestone: bool,
}

/// `e`, a write through an issue route refused for want of a token scope, with a hint naming
/// the scope and the flags of `gea {command}` that need it (`pr edit`, `pr create`): a pull
/// request's labels, due date and milestone clear go through its issue's routes, which want
/// `write:issue` where the rest of `pr edit` wants `write:repository`.
pub fn needs_issue_scope(e: gitea_core::Error, command: &str, flags: &str) -> gitea_core::Error {
    if !matches!(e.kind(), gitea_core::ErrorKind::InsufficientScope { .. }) {
        return e;
    }
    e.with_hint(format!(
        "{command} {flags} needs a token with write:issue: these go through the issue's own \
         routes"
    ))
}

/// Write `w` to issue or pull request `n` of `slug` once its `PATCH` has gone through (`group`
/// is `issue` or `pr`, for the commands that finish one): each a step of `steps`, so a failed
/// one is reported with what the `PATCH` and the others did, and does not stop the rest.
/// Answers whether any was written, and whether the milestone was cleared.
pub async fn side_writes(
    api: &Api,
    slug: &RepoSlug,
    n: IssueIndex,
    group: &str,
    w: &SideWrites<'_>,
    steps: &mut follow_ups::FollowUps,
) -> Result<(bool, bool)> {
    let mut wrote = false;
    let mut cleared = false;
    // The added labels (`POST …/labels`) and the removed ones (a `DELETE` each), each a step: a
    // `POST` that went through is written, whatever a `DELETE` after it answers. Never the whole
    // set, as `PUT …/labels` or a pull request's `PATCH` with `labels` would send it: Gitea
    // replaces a whole set keeping one label per exclusive scope, the last in name order, so
    // `--add-label prio/high` over `prio/low` would keep `prio/low`; a label added alone takes
    // the others of its scope off.
    if let Some((change, add, _)) = w.labels {
        let scoped =
            |e| needs_issue_scope(e, &format!("{group} edit"), "--add-label/--remove-label");
        if !change.add.is_empty() {
            let mut retry = steps.gea(format_args!("{group} edit {n}"));
            for name in add {
                retry = retry.flag_value("--add-label", name);
            }
            let result = add_labels(api, slug, n, &change.add).await.map(|_| ()).map_err(scoped);
            wrote |= steps.record("add the labels".to_owned(), retry, result)?;
        }
        // Each removal a step of its own, named as the label is called: one that went through is
        // written, whatever the next answers.
        let issues = api.issue();
        for (id, name) in change.remove.iter().zip(&change.remove_names) {
            let retry =
                steps.gea(format_args!("{group} edit {n}")).flag_value("--remove-label", name);
            let result = issues
                .remove_label(&slug.owner, &slug.name, n.get(), id.get())
                .await
                .map_err(scoped);
            let what = format!("remove label {}", crate::output::table::defang_quoted(name));
            wrote |= steps.record(what, retry, result)?;
        }
    }
    if let Some(due) = w.due {
        let (what, retry) = match due {
            super::meta::DueDate::Set(day) => (
                "set the due date",
                steps
                    .gea(format_args!("{group} edit {n}"))
                    .flag_value("--deadline", &day.to_string()),
            ),
            super::meta::DueDate::Clear => (
                "clear the due date",
                steps.gea(format_args!("{group} edit {n}")).flag("--remove-deadline"),
            ),
        };
        let result = super::meta::set_due(api, slug, n, due).await.map(|_| ());
        let result = result.map_err(|e| {
            needs_issue_scope(e, &format!("{group} edit"), "--deadline/--remove-deadline")
        });
        wrote |= steps.record(what.to_owned(), retry, result)?;
    }
    if w.clear_milestone {
        // `PATCH /issues/{n}` on the pull request's number, which takes a milestone of 0 as
        // none; the pull request route skips it.
        let clear = IssuePatch { milestone: Some(0), ..IssuePatch::default() };
        let retry = steps.gea(format_args!("{group} edit {n}")).flag_value("-m", "");
        let result = patch_issue(api, slug, n, &clear).await.map(|_| ());
        let result = result.map_err(|e| needs_issue_scope(e, &format!("{group} edit"), "-m \"\""));
        cleared = steps.record("take it out of its milestone".to_owned(), retry, result)?;
        wrote |= cleared;
    }
    Ok((wrote, cleared))
}

/// `POST /repos/{owner}/{repo}/issues/{index}/labels` with label **ids**.
///
/// The generated `IssueLabelsOption` carries names only, and a name lets the server choose
/// between a repository label and an organization label of that name; an id is the label meant.
async fn add_labels(
    api: &Api,
    slug: &RepoSlug,
    index: IssueIndex,
    ids: &[LabelId],
) -> Result<Vec<Label>> {
    let path = format!(
        "/repos/{}/{}/issues/{}/labels",
        gitea_core::http::encode::seg(&slug.owner)?,
        gitea_core::http::encode::seg(&slug.name)?,
        index
    );
    let ids: Vec<i64> = ids.iter().map(|id| id.get()).collect();
    let body = serde_json::json!({ "labels": ids });
    api.client().json(Request::post(path).json_body(&body)?.scope("write:issue")).await
}

/// `PATCH /repos/{owner}/{repo}/milestones/{id}` of `existing` with `patch`. An answer for
/// another milestone ([`same_milestone`]) is refused.
///
/// A patch that leaves the due date alone does not send it: Gitea 28 keeps a due date a `PATCH`
/// does not name. Gitea up to 1.26 sets it from every `PATCH`
/// (`ParseAPIDeadlineToEndOfDay(form.Deadline)`), so one without `due_on` clears it; told by its
/// answer, not by a version (see `gitea_core::capabilities`), the due date is then sent again as
/// the server wrote it, offset included, which names the same day there. Re-sending it on 28 as
/// well would move it on a server whose display zone is not its process zone.
pub async fn patch_milestone(
    cx: &Cx,
    existing: &Milestone,
    patch: &MilestonePatch,
) -> Result<Milestone> {
    let path = milestone_path(cx, existing)?;
    // The due date as it is right before the `PATCH`, read only when the patch leaves one the
    // listing showed alone: what an answer without it is weighed against.
    let had = match (existing.due_on.filter(|at| !at.is_unset()), &patch.due_on) {
        (Some(_), None) => due_on_now(cx, existing, &path).await?,
        _ => None,
    };
    let answered: Milestone =
        cx.api.client().json(Request::patch(path.clone()).json_body(patch)?).await?;
    same_milestone(existing, &answered, Changed::Yes)?;
    let (Some(had), None) = (had, answered.due_on) else {
        return Ok(answered);
    };
    let restore = MilestonePatch { due_on: Some(had.as_written()), ..MilestonePatch::default() };
    let restored: Milestone =
        cx.api.client().json(Request::patch(path).json_body(&restore)?).await?;
    same_milestone(existing, &restored, Changed::Yes)?;
    Ok(restored)
}

/// Whether the request [`same_milestone`] checks the answer of changed what it reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Changed {
    /// A read.
    No,
    /// A write: the milestone answered is the one it changed.
    Yes,
}

/// Refuse `answered`, the server's answer for `existing` by its id, when it is another
/// milestone: Gitea 28's route reads `{id}` as a title when no milestone has that id, so with
/// `existing` gone, a milestone titled like its id answers in its place. A write has changed
/// that one, which is said.
fn same_milestone(existing: &Milestone, answered: &Milestone, changed: Changed) -> Result<()> {
    if answered.id == existing.id {
        return Ok(());
    }
    let instead = match changed {
        Changed::No => String::new(),
        Changed::Yes => format!(
            ", and the change went to that one instead: milestone {} (id {})",
            crate::output::table::defang_quoted_prose(&answered.title),
            answered.id
        ),
    };
    Err(gitea_core::Error::new(gitea_core::ErrorKind::StateConflict {
        resource: Some(format!(
            "milestone {}",
            crate::output::table::defang_quoted_prose(&existing.title)
        )),
        state: Some("gone".to_owned()),
        server_message: format!(
            "milestone {} is no longer there; its id answered with another milestone{instead}",
            existing.id
        ),
    }))
}

/// `existing`'s due date as the server has it now, by id: what tells a due date this `PATCH`
/// cleared (a server up to 1.26, which sets it from every `PATCH`) from one somebody else
/// cleared since it was listed, which is left cleared. Gitea 28's route reads `{id}` as a title
/// when no milestone has that id: an answer for another milestone is refused.
///
/// Why a read and not a version: `gitea_core::capabilities` forbids gating on version strings
/// (forks, `+dev` builds and proxies all report misleading ones), and no capability says how
/// `EditMilestone` treats a missing `due_on`. The read narrows the race with another user's
/// clear to the moment between it and the `PATCH`.
async fn due_on_now(
    cx: &Cx,
    existing: &Milestone,
    path: &str,
) -> Result<Option<gitea_core::types::Timestamp>> {
    let now: Milestone = cx.api.client().json(Request::get(path.to_owned())).await?;
    same_milestone(existing, &now, Changed::No)?;
    Ok(now.due_on.filter(|at| !at.is_unset()))
}

/// `existing`'s due date as the server wrote it, in its own zone with its offset, or `None`
/// when it has none: what tells whether it is the end of a given day there
/// ([`crate::args::DueDay::is_due_on`]).
pub fn due_on_as_written(existing: &Milestone) -> Option<String> {
    existing.due_on.filter(|at| !at.is_unset()).map(gitea_core::types::Timestamp::as_written)
}

/// `/repos/{owner}/{repo}/milestones/{id}` of `existing`.
fn milestone_path(cx: &Cx, existing: &Milestone) -> Result<String> {
    Ok(format!(
        "/repos/{}/{}/milestones/{}",
        gitea_core::http::encode::seg(cx.owner()?)?,
        gitea_core::http::encode::seg(cx.name()?)?,
        existing.id
    ))
}

pub async fn patch_release(cx: &Cx, id: ReleaseId, patch: &ReleasePatch) -> Result<Release> {
    let path = format!(
        "/repos/{}/{}/releases/{}",
        gitea_core::http::encode::seg(cx.owner()?)?,
        gitea_core::http::encode::seg(cx.name()?)?,
        id
    );
    cx.api.client().json(Request::patch(path).json_body(patch)?).await
}

/// `PATCH /repos/{o}/{r}/labels/{id}` or `PATCH /orgs/{org}/labels/{id}`.
pub async fn patch_label(
    cx: &Cx,
    scope: &LabelScope,
    id: LabelId,
    patch: &LabelPatch,
) -> Result<Label> {
    let path = match scope {
        LabelScope::Org(org) => {
            format!("/orgs/{}/labels/{}", gitea_core::http::encode::seg(org)?, id)
        }
        LabelScope::Repo(slug) => format!(
            "/repos/{}/{}/labels/{}",
            gitea_core::http::encode::seg(&slug.owner)?,
            gitea_core::http::encode::seg(&slug.name)?,
            id
        ),
    };
    cx.api.client().json(Request::patch(path).json_body(patch)?).await
}

/// The release of exactly `tag`, with a message that says which tag when there is none.
///
/// Gitea looks a tag up by its lower case and answers with whichever release that finds first
/// (`GetRelease` in models/repo/release.go), though a repository can have both `v1` and `V1`.
/// So an answer for another tag is not one, and neither is a 404, which it also gives when what
/// it finds first is a tag without a release: the release is then looked for in the list, and
/// one that is not there is refused, naming what Gitea found instead.
pub async fn release_by_tag(cx: &Cx, tag: &str) -> Result<Release> {
    use futures::TryStreamExt as _;
    let (owner, name) = (cx.owner()?, cx.name()?);
    let found = match cx.api.repo().get_release_by_tag(owner, name, tag).await {
        Ok(found) if found.tag_name == tag => return Ok(found),
        Err(e) if !e.answered_not_found() => {
            return Err(e.retarget_not_found(Resource::Release, tag, cx.repo().ok()));
        }
        other => other,
    };
    // A 404 is in doubt only when a git tag in another case exists: Gitea's lookup may have come
    // to that tag's own entry first. With none, there is no release of `tag`.
    let found = match found {
        Err(e) => {
            let twin = |tags: Vec<String>| {
                tags.iter().any(|t| t != tag && crate::cmd::support::resolve::same_name_ci(t, tag))
            };
            if git_tags(cx).await.is_some_and(|tags| !twin(tags)) {
                return Err(e.retarget_not_found(Resource::Release, tag, cx.repo().ok()));
            }
            Err(e)
        }
        found => found,
    };
    let query = gitea_client::query::RepoListReleasesQuery::default();
    let mut all = std::pin::pin!(cx.api.repo().list_releases(owner, name, &query));
    while let Some(release) = all.try_next().await? {
        if release.tag_name == tag {
            return Ok(release);
        }
    }
    let found = found.map_err(|e| e.retarget_not_found(Resource::Release, tag, cx.repo().ok()))?;
    let none = Error::new(ErrorKind::ResourceNotFound {
        kind: Resource::Release,
        id: tag.to_owned(),
        slug: cx.repo().ok().cloned(),
        org: None,
        server_message: None,
    });
    Err(none.with_hint(format!(
        "there is a release {}, whose tag differs in case; name it as it is written to use it",
        crate::output::table::defang_line(&found.tag_name)
    )))
}

/// The repository's git tags, all of them in one request, or `None` when they cannot be listed.
async fn git_tags(cx: &Cx) -> Option<Vec<String>> {
    match cx.api.repo().list_git_refs(cx.owner().ok()?, cx.name().ok()?, "tags").await {
        Ok(refs) => Some(
            refs.iter()
                .filter_map(|r| r.r#ref.strip_prefix("refs/tags/").map(str::to_owned))
                .collect(),
        ),
        // Gitea's answer when there is none.
        Err(e) if e.answered_not_found() => Some(Vec::new()),
        Err(_) => None,
    }
}

/// The latest published release: the newest that is neither a draft nor a prerelease.
pub async fn latest_release(cx: &Cx) -> Result<Release> {
    cx.api.repo().get_latest_release(cx.owner()?, cx.name()?).await.map_err(|e| {
        // A missing route is a server without the endpoint, not a repository without releases.
        if !e.answered_not_found() {
            return e;
        }
        let slug = cx.repo().ok();
        e.retarget_not_found(Resource::Release, "latest", slug).with_hint(format!(
            "{} has no published release (drafts and prereleases do not count); pass a tag, \
             as `{}` shows them",
            slug.map(ToString::to_string).unwrap_or_default(),
            gitea_core::error::render::command("release list", Some(&cx.host), slug),
        ))
    })
}

/// A release by tag, or the latest published one when there is no tag, saying which on stderr.
pub async fn release_for(cx: &Cx, tag: Option<&str>) -> Result<Release> {
    match tag {
        Some(tag) => release_by_tag(cx, tag).await,
        None => {
            let release = latest_release(cx).await?;
            // Always, not only on a terminal: a script that left the tag out still has to be
            // able to tell which release it got.
            support::warn(&format!("using the latest release, {}", defang_line(&release.tag_name)));
            Ok(release)
        }
    }
}

pub fn attachment_id(asset: &gitea_model::Attachment) -> AttachmentId {
    asset.id
}

pub fn comment_id(comment: &Comment) -> CommentId {
    comment.id
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: `issue view --web | cat` (and release's) starting a browser and
    /// blocking until it exits, instead of printing the URL like every other `--web`.
    #[test]
    fn web_in_a_pipe_prints_the_url_instead_of_starting_a_browser() {
        let api = crate::cmd::support::testing::api(std::sync::Arc::new(
            crate::cmd::support::testing::transport(),
        ));
        let globals = GlobalOpts::default();
        let buf = crate::output::capture::Buffer::default();
        let cx = Cx::for_test(
            api,
            None,
            Term::piped(),
            &globals,
            gitea_client::fields::FIELDS_ISSUE,
            &buf,
        );
        cx.interact
            .open(&support::WebUrl::from_server("https://git.example.org/o/r/issues/1"))
            .expect("printed, not opened");
    }

    /// Bug this prevents: a sparse patch that serialises its unset fields. `{"state":""}` on
    /// `PATCH /issues/{index}` **reopens a closed issue**, and `{"body":""}` erases the body.
    #[test]
    fn a_patch_body_contains_only_the_fields_that_were_set() {
        let patch = IssuePatch { title: Some("new".to_owned()), ..IssuePatch::default() };
        assert_eq!(serde_json::to_string(&patch).unwrap(), r#"{"title":"new"}"#);

        let close = IssuePatch { state: Some(OpenClosed::Closed), ..IssuePatch::default() };
        assert_eq!(serde_json::to_string(&close).unwrap(), r#"{"state":"closed"}"#);

        // The same property for the other three resources, because the failure mode differs:
        // a release's `draft: false` publishes it.
        assert_eq!(
            serde_json::to_string(&ReleasePatch {
                body: Some("notes".to_owned()),
                ..ReleasePatch::default()
            })
            .unwrap(),
            r#"{"body":"notes"}"#
        );
        assert_eq!(
            serde_json::to_string(&LabelPatch {
                color: Some("e11d21".to_owned()),
                ..LabelPatch::default()
            })
            .unwrap(),
            r#"{"color":"e11d21"}"#
        );
        assert_eq!(
            serde_json::to_string(&MilestonePatch {
                state: Some(OpenClosed::Closed),
                ..MilestonePatch::default()
            })
            .unwrap(),
            r#"{"state":"closed"}"#
        );
    }

    /// The hazard this module was written around, now fixed in the emitter: an unset
    /// request-body field is omitted rather than sent as its zero value, so a default
    /// `EditIssueOption` is an empty JSON object and not an instruction to clear the body,
    /// unset the milestone, unassign everybody and reopen the issue.
    ///
    /// Kept as a regression test. The patch structs above stay for now because they are also
    /// how this module distinguishes "clear this field" from "leave it alone".
    #[test]
    fn the_generated_edit_option_sends_nothing_it_was_not_given() {
        let sent = serde_json::to_string(&gitea_model::EditIssueOption::default()).unwrap();
        assert_eq!(sent, "{}", "an unset request-body field must not reach the wire");

        let one = serde_json::to_string(&gitea_model::EditIssueOption {
            state: Some("closed".to_owned()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(one, r#"{"state":"closed"}"#);
    }
}
