//! `gea workflow` — Actions workflow files: list, inspect, dispatch, enable, disable.
//!
//! # What the API does and does not give us
//!
//! Gitea 1.27 has workflow routes — list, get, enable, disable, dispatch — but the objects they
//! return know only a workflow's file name, display name and `state`. They say nothing about what
//! the file *does*, and what it does is what this group is for. So:
//!
//! * **`list` and `view` are built from the contents API.** The workflow directories
//!   (`.gitea/workflows` and `.github/workflows` — Gitea reads both) are listed, and each file is
//!   read and scanned by [`yaml`]. That is what makes the `DISPATCH` and `RUNS-ON` columns
//!   possible, and `RUNS-ON` is the column that matters on Gitea, because a label no runner
//!   carries means the run waits forever (see [`crate::cmd::run`]). The Actions listing is read
//!   alongside, for the one thing only it knows: whether the workflow is enabled.
//! * **`enable`, `disable` and `run` use the Actions routes directly.**
//!
//! # Dispatch takes a *filename*, not an id
//!
//! `{workflow_id}` is `ci.yml`, not a number — unlike GitHub, where the same command takes
//! either. `gea workflow run ci.yml` and `gea workflow run .gitea/workflows/ci.yml` both
//! work: the path form is resolved against the discovered files and only the base name is sent.
//! So does the workflow's display `name:` (`gea workflow run CI`), matched exactly or ignoring
//! case; two files with the same name are refused with both listed.
//!
//! # `-f`, `-F`, and where `gh`'s `--json` went
//!
//! Inputs use `crate::api::fields`, the *same* parser as `gea api`, so `-f` (always a string)
//! and `-F` (typed, `@file`, `@-` for stdin) cannot mean two different things at two layers.
//! `gh workflow run --json` reads an input object from stdin; here that is **`--input -`**,
//! spelled like `gea api --input`, because `--json` is a global output selector in `gea` and
//! one flag cannot be both. Note that Actions inputs are strings on the wire — `-F count=3`
//! sends `"3"` — which is Gitea's schema, not a conversion of ours.

pub(crate) mod yaml;

use crate::output::table::Cell;
use std::collections::BTreeMap;

use clap::{Args as ClapArgs, Subcommand};
use futures::{StreamExt, TryStreamExt};
use gitea_client::{Api, query};
use gitea_core::context::RepoContext;
use gitea_core::error::{Error, ErrorKind, Resource, Result};
use gitea_core::types::RepoSlug;
use gitea_core::types::ids::RunId;
use gitea_model::ContentsResponse;
use serde_json::Value;

use crate::api::fields::{self, Typing};
use crate::args::ActionsOutcome;
use crate::cmd::run::follow::{Followed, Tail, follow_jobs};
use crate::cmd::run::log_shape::for_terminal;
use crate::cmd::run::{self};
use crate::cmd::support;
use crate::cmd::support::render::{Blank, YesNo, fact_name, fact_prose};
use crate::cmd::support::resolve::{Matching, Miss};
use crate::cmd::support::{Emit, FieldTable, Prepared, Shown};
use crate::cmd::support::{Interval, Tick, Ticker, Timeout};
use crate::global::GlobalOpts;
use crate::output::Term;
use crate::output::project::{FieldKind, FieldSpec};
use crate::output::table::defang_line;
use crate::runtime::Runtime;

/// Where Gitea looks for workflow files, in the order it prefers them.
///
/// Both are read: `.gitea/workflows` is Gitea's own, and `.github/workflows` is what a
/// repository mirrored from GitHub has. A tool that only looked in one of them would report "no
/// workflows" for a repository whose Actions work. (`.forgejo/workflows` is Forgejo's, and Gitea
/// does not read it.)
///
/// The usual repository has **one** of the two, so the other read exists only to be discarded as
/// a 404 — see [`discover`], which therefore sends both at once rather than paying a serial round
/// trip for an answer it is going to throw away.
const WORKFLOW_DIRS: [&str; 2] = [".gitea/workflows", ".github/workflows"];

/// How many workflow files [`list`] reads at once.
///
/// Bounded rather than "all of them at once": an unbounded burst against a self-hosted instance
/// behind a reverse proxy trips its rate limit, and `gitea_core::http`'s retry layer then spends
/// back in backoff everything the concurrency bought. Six is enough to hide the round trip of the
/// handful of workflows a repository has.
const READ_CONCURRENCY: usize = 6;

/// The shape `list` and `view` emit.
///
/// Ten keys, and none of them invented: `path`, `name`, `sha` and `html_url` are
/// `ContentsResponse`'s own; `state` is `ActionWorkflow`'s; `workflow_name`, `dispatch`,
/// `events`, `runs_on` and `jobs` are named after the keys in the workflow file itself (`name`,
/// `on.workflow_dispatch`, `on`, `runs-on`, `jobs`).
pub(crate) const WORKFLOW_FIELDS: &[FieldSpec] = &[
    FieldSpec { name: "path", kind: FieldKind::Str, doc: "path of the file in the repository" },
    FieldSpec { name: "name", kind: FieldKind::Str, doc: "the file's name" },
    FieldSpec { name: "workflow_name", kind: FieldKind::Str, doc: "the workflow's `name:`" },
    FieldSpec { name: "dispatch", kind: FieldKind::Bool, doc: "declares workflow_dispatch" },
    FieldSpec { name: "events", kind: FieldKind::Json, doc: "the events under `on:`" },
    FieldSpec { name: "runs_on", kind: FieldKind::Json, doc: "runner labels the jobs ask for" },
    FieldSpec { name: "jobs", kind: FieldKind::Json, doc: "job ids in the file" },
    FieldSpec { name: "sha", kind: FieldKind::Str, doc: "blob sha of the file" },
    FieldSpec { name: "html_url", kind: FieldKind::Str, doc: "web URL of the file" },
    FieldSpec { name: "state", kind: FieldKind::Str, doc: "active, or why it is not" },
];

#[derive(Debug, ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List the repository's workflow files, with their triggers and runner labels
    List(ListArgs),
    /// Show one workflow: its triggers, dispatch inputs, jobs and labels
    View(ViewArgs),
    /// Start a workflow that declares `workflow_dispatch`
    Run(RunArgs),
    /// Enable a workflow, so its triggers start runs again
    Enable(ToggleArgs),
    /// Disable a workflow: its triggers stop starting runs until it is enabled
    Disable(ToggleArgs),
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    /// Read the workflows at this ref instead of the default branch
    #[arg(long = "ref", value_name = "REF")]
    pub git_ref: Option<String>,
    /// Only workflows that can be started with `gea workflow run`
    #[arg(long)]
    pub dispatchable: bool,
}

#[derive(Debug, ClapArgs)]
pub struct ViewArgs {
    /// The workflow: its file (`ci.yml`), its path, or its `name:`
    #[arg(value_name = "FILE", value_parser = workflow_arg)]
    pub file: String,
    /// Print the file itself instead of a summary
    #[arg(long)]
    pub yaml: bool,
    /// Read the workflow at this ref instead of the default branch
    #[arg(long = "ref", value_name = "REF")]
    pub git_ref: Option<String>,
    /// Open the workflow's runs in a browser instead
    #[arg(short = 'w', long, conflicts_with = "yaml")]
    pub web: bool,
}

#[derive(Debug, ClapArgs)]
pub struct RunArgs {
    /// The workflow: its file (`ci.yml`), its path, or its `name:`
    #[arg(value_name = "FILE", value_parser = workflow_arg)]
    pub file: String,
    /// The ref to run on; defaults to the checked-out branch, else the default branch
    #[arg(short = 'r', long = "ref", value_name = "REF")]
    pub git_ref: Option<String>,
    /// An input as a string: `-f environment=staging`
    #[arg(short = 'f', long = "raw-field", value_name = "KEY=VALUE")]
    pub raw_field: Vec<String>,
    /// A typed input: `-F verbose=true`, `-F notes=@file`, `-F notes=@-`
    #[arg(short = 'F', long = "field", value_name = "KEY=VALUE")]
    pub field: Vec<String>,
    /// Read all inputs as one JSON object from a file; `-` means stdin
    #[arg(long, value_name = "FILE")]
    pub input: Option<String>,
    /// Follow the run's logs after starting it, and exit non-zero if it fails; the run's id
    /// and URL go to stderr
    #[arg(long = "follow")]
    pub follow: bool,
    /// How long to wait between polls while following (`5`, `5s`, `1m`)
    #[arg(short = 'i', long, value_name = "SECONDS", default_value = "2", requires = "follow")]
    pub interval: Interval,
    /// Stop following after this long, exiting 8 (`10m`, `1h`; `0` waits for ever)
    #[arg(long, value_name = "DURATION", requires = "follow")]
    pub timeout: Option<Timeout>,
}

#[derive(Debug, ClapArgs)]
pub struct ToggleArgs {
    /// The workflow: its file (`ci.yml`), its path, or its `name:`
    #[arg(value_name = "FILE", value_parser = workflow_arg)]
    pub file: String,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let Prepared::Ready(emit) = Emit::prepare(globals, fields_for(&args.command))? else {
        return Ok(());
    };
    support::in_runtime(globals, emit, async |rt, emit| {
        let api = support::api(rt);
        match &args.command {
            Cmd::List(a) => list(rt, emit, globals, &api, a).await,
            Cmd::View(a) => view(rt, emit, globals, &api, a).await,
            Cmd::Run(a) => dispatch(rt, emit, globals, &api, a).await,
            Cmd::Enable(a) => toggle(rt, globals, &api, a, true).await,
            Cmd::Disable(a) => toggle(rt, globals, &api, a, false).await,
        }
    })
}

fn fields_for(cmd: &Cmd) -> FieldTable {
    match cmd {
        Cmd::List(_) => FieldTable::Local(WORKFLOW_FIELDS),
        Cmd::View(a) if a.yaml => {
            FieldTable::None("`--yaml` prints the workflow file, not a JSON document")
        }
        Cmd::View(_) => FieldTable::Local(WORKFLOW_FIELDS),
        Cmd::Run(a) if a.follow => {
            FieldTable::Prose("--follow prints the run's logs, not a JSON document")
        }
        Cmd::Run(_) => FieldTable::Op("ActionsDispatchWorkflow"),
        Cmd::Enable(_) | Cmd::Disable(_) => FieldTable::Prose(
            "this command reports what it changed on stderr and prints no document",
        ),
    }
}

// ------------------------------------------------------------------------------------- list

async fn list(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &ListArgs,
) -> Result<()> {
    let slug = rt.repo(globals)?.slug.clone();
    let files = discover(api, &slug, args.git_ref.as_deref()).await?;
    let limit = support::Window::new(None, globals).cap();

    // `take(limit)` before any fetching, so `--limit` still caps the number of requests rather
    // than only the number of rows printed.
    let entries: Vec<ContentsResponse> = files.into_iter().take(limit).collect();
    // One request per file. That is the price of the columns that matter: without reading the
    // file there is no way to know whether it can be dispatched or which labels it needs, and
    // a repository has a handful of workflows, not hundreds. They are read [`READ_CONCURRENCY`]
    // at a time rather than one after another: nothing is printed until `emit::list` below, so
    // the serial version was N round trips for a table that could not appear until the last one
    // came back anyway.
    let (parsed, states) =
        futures::join!(read_all(api, &slug, &entries, args.git_ref.as_deref()), states(api, &slug));
    let parsed = parsed?;

    let rows: Vec<(ContentsResponse, yaml::Parsed)> = entries
        .into_iter()
        .zip(parsed)
        .filter(|(_, p)| !args.dispatchable || p.dispatchable())
        .collect();

    let state_of = |e: &ContentsResponse| states.get(&e.name).cloned().unwrap_or_default();
    let value = Value::Array(rows.iter().map(|(e, p)| as_json(e, p, &state_of(e))).collect());
    emit.list_value(value, rows.len(), Shown::truncated("workflows"), |t| {
        t.headers(["NAME", "FILE", "STATE", "DISPATCH", "RUNS-ON", "EVENTS", "JOBS"]);
        for (entry, parsed) in &rows {
            t.row([
                Cell::name(parsed.display_name(&entry.path)),
                Cell::name(entry.name.clone()),
                Cell::name(state_of(entry)),
                Cell::name(
                    support::render::yes_no(parsed.dispatchable(), YesNo::YesBlank).to_owned(),
                ),
                Cell::name(join(&parsed.runs_on)),
                Cell::name(join(&parsed.events)),
                Cell::name(join(&parsed.jobs)),
            ]);
        }
    })?;
    if rows.is_empty() {
        support::note(
            rt.term(),
            &format!("no workflow files in {}; Gitea reads {}", slug, WORKFLOW_DIRS.join(", ")),
        );
    }
    Ok(())
}

// ------------------------------------------------------------------------------------- view

async fn view(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &ViewArgs,
) -> Result<()> {
    let slug = rt.repo(globals)?.slug.clone();
    let entry = resolve_file(api, &slug, &args.file, args.git_ref.as_deref()).await?;
    if args.web {
        let page = support::WebUrl::root(rt)
            .repo(&slug)?
            .segment("actions")?
            .query(&[("workflow", entry.name.as_str())]);
        return support::Interact::of(rt).open(&page);
    }
    let source = read_source(api, &slug, &entry.path, args.git_ref.as_deref()).await?;

    if args.yaml {
        return emit.text(&source);
    }

    let parsed = yaml::parse(&source);
    let state = states(api, &slug).await.remove(&entry.name).unwrap_or_default();
    let mut rows = vec![
        ("name".to_owned(), Cell::name(parsed.display_name(&entry.path))),
        ("path".to_owned(), Cell::name(entry.path.clone())),
        ("state".to_owned(), Cell::name(state.clone())),
        ("events".to_owned(), Cell::name(join(&parsed.events))),
        ("runs-on".to_owned(), Cell::name(join(&parsed.runs_on))),
        ("jobs".to_owned(), Cell::name(join(&parsed.jobs))),
        (
            "dispatch".to_owned(),
            Cell::name(if parsed.dispatchable() {
                let run = rt.repo(globals)?.command_with("workflow run", &[&entry.name]);
                let run = match args.git_ref.as_deref() {
                    Some(r) => run.flag_value("--ref", r),
                    None => run,
                };
                format!("yes: `{run}`")
            } else {
                "no (the file declares no workflow_dispatch trigger)".to_owned()
            }),
        ),
    ];
    // The inputs are the reason to run `view` before `run`: they are the only place the legal
    // values of a `choice` input are written down.
    for input in parsed.dispatch.iter().flatten() {
        let mut described = input.kind_or_default().to_owned();
        if !input.options.is_empty() {
            described.push_str(&format!(" ({})", input.options.join("|")));
        }
        if input.required {
            described.push_str(" [required]");
        }
        if !input.default.is_empty() {
            described.push_str(&format!(" default {}", input.default));
        }
        // raw on purpose: a detail label, defanged by `Table::row`
        rows.push((format!("input {}", input.name), Cell::name(described)));
    }
    rows.push(("url".to_owned(), Cell::name(entry.html_url.clone())));
    // The newest runs, for a person only: `--json` keeps the file's own fields.
    if !emit.machine() {
        rows.extend(recent_runs(api, &slug, &entry.name).await);
    }

    emit.detail(as_json(&entry, &parsed, &state), rows)
}

/// The lines `workflow run --follow` says on stderr before the logs: each value as a cell of its
/// kind shows it, defanged, never as the server sent it.
fn follow_summary(rows: &[(String, Cell)], term: &crate::output::Term) -> Vec<String> {
    rows.iter().map(|(key, value)| format!("{key}: {}", value.shown(term))).collect()
}

/// How many of a workflow's newest runs `workflow view` lists.
const RECENT_RUNS: i32 = 5;

/// `run 6442` → `failure Fix the table · main · 3 minutes ago`, for the newest runs of `file`.
///
/// Best-effort, as [`states`] is: a few rows of context should cost those rows, not the view.
async fn recent_runs(api: &Api, slug: &RepoSlug, file: &str) -> Vec<(String, Cell)> {
    let q = query::ActionsListWorkflowRunsQuery {
        page: Some(1),
        limit: Some(RECENT_RUNS),
        ..Default::default()
    };
    let Ok(listed) = api.workflow().runs(&slug.owner, &slug.name, file, &q).await else {
        return Vec::new();
    };
    listed
        .workflow_runs
        .iter()
        .map(|r| {
            // The branch, a name inside the line, is defanged as a name first.
            // raw on purpose: `fact_prose` defangs the whole line as the table shows it
            let line = format!(
                "{} {} · {} · {}",
                run::outcome(&r.status, &r.conclusion),
                r.display_title,
                defang_line(&r.head_branch),
                support::render::ago(r.started_at.as_ref(), Blank::Dash)
            );
            fact_prose(&format!("run {}", r.id), line)
        })
        .collect()
}

// --------------------------------------------------------------------------------- dispatch

async fn dispatch(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &RunArgs,
) -> Result<()> {
    let here = rt.repo(globals)?;
    let slug = here.slug.clone();
    let mut inputs = collect_inputs(args)?;

    // The ref is settled first: the workflow is looked up, prompted for and checked as it is
    // on the ref it will run on, not as the default branch has it.
    let in_checkout = args.git_ref.is_none() && support::resolve::checkout_is_of(rt, here).await?;
    let git_ref = match &args.git_ref {
        Some(r) => r.clone(),
        // The checkout's branch says something only about the checkout's repository.
        // Git that cannot be run, or that finds no checkout, makes this no checkout: the
        // default branch is the answer, as it was before a checkout was asked about.
        None if in_checkout => {
            support::resolve::current_or_default_branch(rt.git(), api, &slug).await?
        }
        None => support::resolve::default_branch(api, &slug).await?,
    };

    // The file name, not a path and not an id: that is what the endpoint takes.
    let found = resolve_file(api, &slug, &args.file, Some(&git_ref)).await;
    let entry = best_effort(&args.file, found)?;
    let filename = match &entry {
        Some(e) => e.name.clone(),
        None => file_name(&args.file).to_owned(),
    };

    // A disabled workflow answers a dispatch with an error that does not say why; say it first.
    if let WorkflowState::Disabled(why) = WorkflowState::of(&states(api, &slug).await, &filename) {
        return Err(support::usage(format!(
            "{} is {}; enable it with `{}`",
            defang_line(&filename),
            defang_line(&why),
            here.command_with("workflow enable", &[&defang_line(&filename)])
        )));
    }

    // Validate against the file when we can read it. Doing this before the request turns
    // "the run started and did nothing" into a message naming the input.
    if let Some(e) = &entry
        && let Ok(source) = read_source(api, &slug, &e.path, Some(&git_ref)).await
    {
        let parsed = yaml::parse(&source);
        if support::can_prompt(rt)
            && let Some(declared) = &parsed.dispatch
        {
            prompt_inputs(declared, &mut inputs, &Terminal)?;
        }
        check_inputs(rt.term(), here, &parsed, &inputs, &filename)?;
    }

    let body = gitea_model::CreateActionWorkflowDispatch {
        inputs: Some(inputs.clone()),
        r#ref: git_ref.clone(),
    };
    let started = send_dispatch(api, &slug, &filename, &body).await?;
    // The file name and the ref are what was asked for; the URL is the server's: every value
    // reaches the terminal defanged.
    let rows = vec![
        fact_name("workflow", &filename),
        fact_name("ref", &git_ref),
        fact_name("run", started.workflow_run_id.to_string()),
        fact_name("url", &started.html_url),
        fact_name("next", here.command(&format!("run watch {}", started.workflow_run_id))),
    ];
    if !args.follow {
        return emit.detail(support::to_value(&started)?, rows);
    }
    // Following: the logs are the output, so the summary goes to stderr, always: a script that
    // captures the logs still needs to know which run they are.
    for line in follow_summary(&rows[..4], rt.term()) {
        support::warn(&line);
    }
    if started.workflow_run_id == 0 {
        // The dispatch went through, so this is not a failure of the command: there is only no
        // run to follow. Said always, since a script waiting on the follow needs to know.
        let at = Some(defang_line(&started.html_url)).filter(|u| !u.is_empty());
        support::warn(&format!(
            "warning: the workflow was started, but the server did not report its run, so it \
             cannot be followed{}; find it with `{}`",
            at.map(|u| format!(" ({u})")).unwrap_or_default(),
            here.command_with("run list", &[]).flag_value("--workflow", &defang_line(&filename))
        ));
        return Ok(());
    }
    follow(rt, emit, api, here, RunId::new(started.workflow_run_id), args).await
}

/// `workflow run --follow`: wait for the run's jobs to appear, tail them through the same loop
/// as `run logs --follow`, wait for the run's own verdict, and exit as `run watch --exit-status`
/// does: 1 when it failed, 8 at `--timeout`.
async fn follow(
    rt: &Runtime,
    emit: &mut Emit,
    api: &Api,
    here: &RepoContext,
    id: RunId,
    args: &RunArgs,
) -> Result<()> {
    let slug = &here.slug;
    let timeout = args.timeout.unwrap_or(Timeout::NEVER);
    let mut ticker = Ticker::start(args.interval, timeout)?;
    let pending = |ticker: &Ticker| {
        Error::new(ErrorKind::StillPending {
            what: format!("run {id}"),
            waited: ticker.waited(),
            resume: support::Resume::new(&["run", "watch", &id.to_string()])
                .switch("--exit-status", true)
                .interval(args.interval, "3")
                .opt("--timeout", timeout)
                .on(here),
        })
    };
    let jobs = match wait_for_jobs(api, slug, id, &mut ticker).await? {
        Waited::Jobs(jobs) => jobs,
        // A run that ended before any job showed has no log to follow, and would otherwise be
        // waited on forever: its verdict is the answer.
        Waited::Finished(run) => return run::exit_status(true, here, &run, &[]),
        Waited::TimedOut => return Err(pending(&ticker)),
    };
    // The log is drawn for where it goes (`--output /dev/tty` is a terminal even with stdout
    // piped), as `run watch` draws it; the progress notes follow the console.
    let term = *emit.term();
    let console = *rt.term();
    let tail = Tail {
        api,
        here,
        run: id,
        stamps: false,
        overprint: term.tty,
        interval: args.interval,
        timeout,
    };
    let followed = follow_jobs(
        &tail,
        &jobs,
        &mut ticker,
        &mut |text| emit.text(&for_terminal(&term, text)),
        &|line| support::note(&console, line),
    )
    .await?;
    if followed == Followed::TimedOut {
        return Err(pending(&ticker));
    }
    // The logs ended; a blip now must not turn a finished run into a failed command.
    let mut outage = support::Outage::default();
    let run = loop {
        let read = api.run().view(&slug.owner, &slug.name, run::int(id.get())?).await;
        if let Some(run) = outage.record(read)? {
            break run;
        }
        if ticker.next().await == Tick::TimedOut {
            return Err(pending(&ticker));
        }
    };
    match run::watch::poll(&term, api, slug, run, &mut ticker).await? {
        // The jobs as they ended, not as they were when the follow began, so a failure names
        // the jobs that failed; if they cannot be read now, the verdict names the run alone.
        run::watch::Watched::Finished(run) => {
            let ended = match run::fetch_jobs(api, slug, id).await {
                Ok(jobs) => jobs,
                Err(e) if e.kind().is_transient() => Vec::new(),
                Err(e) => return Err(e),
            };
            run::exit_status(true, here, &run, &ended)
        }
        run::watch::Watched::TimedOut(_) => Err(pending(&ticker)),
    }
}

/// How the wait for a started run's jobs ended.
#[derive(Debug)]
enum Waited {
    /// The jobs showed.
    Jobs(Vec<gitea_model::ActionWorkflowJob>),
    /// The run finished before any job showed.
    Finished(Box<gitea_model::ActionWorkflowRun>),
    /// The deadline came first.
    TimedOut,
}

/// Poll run `id` until its jobs show, it finishes without any, or the ticker's deadline passes.
async fn wait_for_jobs(
    api: &Api,
    slug: &RepoSlug,
    id: RunId,
    ticker: &mut Ticker,
) -> Result<Waited> {
    // One grace per route: a run read that keeps failing must not be excused by jobs reads that
    // succeed in between, nor the reverse.
    let (mut jobs_outage, mut run_outage) =
        (support::Outage::default(), support::Outage::default());
    loop {
        if let Some(jobs) = jobs_outage.record(run::fetch_jobs(api, slug, id).await)? {
            if !jobs.is_empty() {
                return Ok(Waited::Jobs(jobs));
            }
            let read = api.run().view(&slug.owner, &slug.name, run::int(id.get())?).await;
            if let Some(run) = run_outage.record(read)?
                && run.run_status().is_finished()
            {
                return Ok(Waited::Finished(Box::new(run)));
            }
        }
        if ticker.next().await == Tick::TimedOut {
            return Ok(Waited::TimedOut);
        }
    }
}

/// Where a workflow stands in the Actions listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WorkflowState {
    Active,
    /// Not starting runs, with the server's word for why: `disabled_manually`,
    /// `disabled_inactivity`.
    Disabled(String),
    /// The listing did not mention it, or could not be read.
    Unknown,
}

impl WorkflowState {
    /// `file`'s state in `states` (the Actions listing, by file name).
    fn of(states: &BTreeMap<String, String>, file: &str) -> Self {
        match states.get(file).map(String::as_str) {
            Some("active") => Self::Active,
            Some(other) if other.starts_with("disabled") => Self::Disabled(other.to_owned()),
            Some(_) | None => Self::Unknown,
        }
    }
}

/// The questions [`prompt_inputs`] asks, so a test can answer them without a terminal.
pub(crate) trait Asker {
    /// A free-text value, `default` pre-filled.
    fn text(&self, input: &yaml::Input) -> Result<String>;
    /// One of `input.options`.
    fn choice(&self, input: &yaml::Input) -> Result<String>;
    /// A boolean input.
    fn yes_no(&self, input: &yaml::Input) -> Result<bool>;
}

/// The person at the keyboard.
struct Terminal;

/// What a refused prompt for an input names: the flag that passes it.
const INPUT_FLAG: support::interact::Needed<'static> =
    support::interact::Needed::Flag("-f NAME=VALUE");

/// Everything a prompt shows comes from the workflow file, which a contributor's branch can
/// write: it reaches the terminal defanged. No default is pre-filled: an input with one is never
/// asked for (see [`prompt_inputs`]).
impl Asker for Terminal {
    fn text(&self, input: &yaml::Input) -> Result<String> {
        // `prompt_inputs` asks only for inputs with no default, so there is none to pre-fill.
        // The prompt shows its help as prose; the name is a name, defanged here as one.
        let help = Some(input.description.as_str()).filter(|d| !d.is_empty());
        let name = defang_line(&input.name);
        support::interact::ask_with_help(INPUT_FLAG, &name, None, help)
    }

    fn choice(&self, input: &yaml::Input) -> Result<String> {
        let shown: Vec<Cell> = input.options.iter().map(|o| Cell::name(o.as_str())).collect();
        let name = defang_line(&input.name);
        let chosen = support::interact::select(INPUT_FLAG, &name, &shown)?;
        input
            .options
            .get(chosen)
            .cloned()
            .ok_or_else(|| support::usage("the picker answered with an option it did not offer"))
    }

    fn yes_no(&self, input: &yaml::Input) -> Result<bool> {
        let name = defang_line(&input.name);
        support::interact::ask_yes_no(INPUT_FLAG, &name)
    }
}

/// Ask for the inputs the command line did not give: every missing *required* input, or every
/// declared input when none was given at all — except an input the file gives a default, which is
/// left out so the server applies the file's own default (the scanner's reading of it is for
/// display, never sent). A choice is picked, a boolean is yes or no, and anything else is text.
pub(crate) fn prompt_inputs(
    declared: &[yaml::Input],
    given: &mut BTreeMap<String, String>,
    asker: &dyn Asker,
) -> Result<()> {
    let ask_all = given.is_empty();
    for input in declared {
        if given.contains_key(&input.name) || !(input.required || ask_all) {
            continue;
        }
        if input.default_declared {
            continue;
        }
        let value = match input.kind_or_default() {
            "choice" if !input.options.is_empty() => asker.choice(input)?,
            "boolean" => asker.yes_no(input)?.to_string(),
            _ => asker.text(input)?,
        };
        given.insert(input.name.clone(), value);
    }
    Ok(())
}

/// The dispatch request itself, split out so a `FakeTransport` test can read what was sent.
///
/// `return_run_details` is always asked for, for two reasons: the caller wants the run id it just
/// created, and the generated method decodes a `RunDetails` — without it the server answers 204
/// with an empty body and the decode fails on a request that in fact succeeded.
async fn send_dispatch(
    api: &Api,
    slug: &RepoSlug,
    filename: &str,
    body: &gitea_model::CreateActionWorkflowDispatch,
) -> Result<gitea_model::RunDetails> {
    let q = query::ActionsDispatchWorkflowQuery {
        return_run_details: Some(true),
        ..Default::default()
    };
    api.workflow().dispatch(&slug.owner, &slug.name, filename, body, &q).await
}

/// `-f`, `-F` and `--input` into the one `inputs` map the endpoint accepts.
///
/// Everything becomes a string, because that is what `CreateActionWorkflowDispatch.inputs` is: a
/// `map[string]string`. `-F verbose=true` therefore sends `"true"`, not `true` — the same value
/// the web UI's checkbox sends. A nested object or array is refused rather than serialised into
/// a string that no workflow could read.
fn collect_inputs(args: &RunArgs) -> Result<BTreeMap<String, String>> {
    let mut specs: Vec<(Typing, String)> = Vec::new();
    specs.extend(args.raw_field.iter().map(|v| (Typing::Raw, v.clone())));
    specs.extend(args.field.iter().map(|v| (Typing::Typed, v.clone())));

    let mut out = BTreeMap::new();
    if let Some(source) = &args.input {
        let bytes = read_input(source)?;
        let value: Value = serde_json::from_slice(&bytes).map_err(|e| {
            support::usage(format!("--input {source}: that is not valid JSON ({e})"))
        })?;
        let Value::Object(map) = value else {
            return Err(support::usage(format!(
                "--input {source}: workflow inputs are a JSON object of key/value pairs, \
                 e.g. {{\"environment\":\"staging\"}}"
            )));
        };
        for (k, v) in map {
            out.insert(k.clone(), scalar(&k, &v)?);
        }
    }

    let parsed = fields::parse(&specs, &mut crate::output::tty::stdin())?;
    for field in parsed {
        if field.key.ends_with("[]") || field.key.contains('.') {
            return Err(support::usage(format!(
                "{:?}: a workflow input is a flat name; arrays and nested keys have no meaning \
                 here because Gitea's inputs are a map of strings",
                field.key
            )));
        }
        let value = scalar(&field.key, &field.value)?;
        // Later wins, so `--input` can be overridden one field at a time.
        out.insert(field.key, value);
    }
    Ok(out)
}

/// A JSON scalar as the string the wire wants.
fn scalar(key: &str, value: &Value) -> Result<String> {
    match value {
        Value::String(s) => Ok(s.clone()),
        Value::Bool(b) => Ok(b.to_string()),
        Value::Number(n) => Ok(n.to_string()),
        // `null` would arrive at the workflow as the string "null"; refusing is the honest
        // reading of "this input has no value".
        Value::Null => Err(support::usage(format!(
            "input {key:?} has no value; workflow inputs are strings, so pass one (or leave the \
             input out to use the workflow's default)"
        ))),
        Value::Array(_) | Value::Object(_) => Err(support::usage(format!(
            "input {key:?} is a {}; Gitea's workflow inputs are strings, so pass a single value",
            if value.is_array() { "list" } else { "object" }
        ))),
    }
}

/// Compare the given inputs with the ones the file declares.
///
/// A missing **required** input is an error before the request: Gitea would either refuse it
/// with a less specific message or start a run that immediately does the wrong thing. An
/// *unknown* input is only a warning, because [`yaml`] is a shallow scanner and being wrong here
/// must not block a dispatch that would have worked.
fn check_inputs(
    term: &Term,
    here: &RepoContext,
    parsed: &yaml::Parsed,
    given: &BTreeMap<String, String>,
    filename: &str,
) -> Result<()> {
    let Some(declared) = &parsed.dispatch else {
        return Err(support::usage(format!(
            "{} declares no workflow_dispatch trigger, so it cannot be started from the API; add \
             `on: workflow_dispatch:` to the file, or run `{}` to see which workflows can",
            defang_line(filename),
            here.command("workflow list --dispatchable")
        )));
    };
    if declared.is_empty() {
        return Ok(());
    }

    let names: Vec<&str> = declared.iter().map(|i| i.name.as_str()).collect();

    // **Every** missing required input, not just the first. This was a `for` loop whose body
    // returned unconditionally, so it reported one input and stopped: a workflow with three
    // required inputs and none given took three dispatches to find out what it wanted, each one
    // a round trip that ended in the same refusal. Reporting before the request is the whole
    // point of this function, and it is only worth anything if it reports all of it at once.
    // A required input with a default is not missing: the server applies the default.
    let missing: Vec<&yaml::Input> = declared
        .iter()
        .filter(|i| i.required && !i.default_declared && !given.contains_key(&i.name))
        .collect();
    match missing.as_slice() {
        [] => {}
        [only] => {
            return Err(support::usage(format!(
                "{filename} requires the input {}; pass it with {}",
                crate::output::table::defang_quoted(&only.name),
                flag_for(only)
            )));
        }
        many => {
            return Err(support::usage(format!(
                "{filename} requires {} inputs that were not given; pass them with:\n{}",
                many.len(),
                many.iter().map(|i| format!("  {}", flag_for(i))).collect::<Vec<_>>().join("\n")
            )));
        }
    }
    for key in given.keys() {
        match declared.iter().find(|i| &i.name == key) {
            None => support::note(
                term,
                &defang_line(&format!(
                    "warning: {filename} declares no input {key:?} (it declares {}); sending it \
                     anyway",
                    names.join(", ")
                )),
            ),
            Some(input) if !input.options.is_empty() => {
                let value = &given[key];
                if !input.options.contains(value) {
                    support::note(
                        term,
                        &defang_line(&format!(
                            "warning: {key} is a choice input and {value:?} is not one of {}",
                            input.options.join(", ")
                        )),
                    );
                }
            }
            Some(_) => {}
        }
    }
    Ok(())
}

/// `-f name=<value>`, with the choices spelled out when the input declares any.
fn flag_for(input: &yaml::Input) -> String {
    format!(
        "-f {}=<value>{}",
        defang_line(&input.name),
        if input.options.is_empty() {
            String::new()
        } else {
            format!(" (one of {})", input.options.join(", "))
        }
    )
}

// -------------------------------------------------------------------------- enable / disable

/// `PUT …/actions/workflows/{file}/{enable,disable}`.
async fn toggle(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    args: &ToggleArgs,
    enable: bool,
) -> Result<()> {
    let slug = rt.repo(globals)?.slug.clone();
    let entry = best_effort(&args.file, resolve_file(api, &slug, &args.file, None).await)?;
    let filename = entry.map(|e| e.name).unwrap_or_else(|| file_name(&args.file).to_owned());
    let workflows = api.workflow();
    if enable {
        workflows.enable(&slug.owner, &slug.name, &filename).await?;
    } else {
        workflows.disable(&slug.owner, &slug.name, &filename).await?;
    }
    let verb = if enable { "enabled" } else { "disabled" };
    support::note(rt.term(), &format!("{verb} {}", defang_line(&filename)));
    Ok(())
}

// ---------------------------------------------------------------------------------- plumbing

/// Every workflow file in the repository, across both directories Gitea reads.
///
/// # Both at once, and `join!` is not `try_join!`
///
/// A repository normally has exactly one of the two directories, so one of these reads is a 404
/// that the arm below deliberately discards — and read in series that is a round trip spent on an
/// answer nobody wants, charged to every `gea workflow` subcommand because [`resolve_file`] comes
/// through here too. [`futures::join!`] drives both to completion; [`futures::try_join!`] would
/// cancel the other the moment one returned, and **a 404 here is the normal case**, so the missing
/// directory would take the present one down with it.
///
/// The results are then triaged in `WORKFLOW_DIRS` order rather than in the order they arrived,
/// so `first_error` still means "the first directory's error" and the message the user sees does
/// not depend on which request the network happened to answer first.
async fn discover(
    api: &Api,
    slug: &RepoSlug,
    git_ref: Option<&str>,
) -> Result<Vec<ContentsResponse>> {
    // Destructured rather than indexed: adding a fourth directory to `WORKFLOW_DIRS` then fails
    // to compile here instead of quietly becoming a directory that is never read.
    let [gitea, github] = WORKFLOW_DIRS;
    let (a, b) =
        futures::join!(list_dir(api, slug, gitea, git_ref), list_dir(api, slug, github, git_ref));

    let mut out: Vec<ContentsResponse> = Vec::new();
    let mut first_error: Option<Error> = None;

    for result in [a, b] {
        match result {
            Ok(entries) => out.extend(
                entries.into_iter().filter(|e| e.r#type == "file" && is_workflow_file(&e.name)),
            ),
            // A repository without `.github/workflows` is the normal case, not a failure.
            Err(e) if e.is_not_found() => {}
            Err(e) => first_error = first_error.or(Some(e)),
        }
    }
    // Every directory failing for a reason other than absence — a missing repository, a token
    // without `read:repository` — must surface, not read as "no workflows".
    if out.is_empty()
        && let Some(e) = first_error
    {
        return Err(e);
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

/// List one directory.
///
/// `get_contents` returns a `ContentsResponseOrList` because the route answers with a single
/// entry for a file and an array for a directory, which the specification does not say — see
/// `[one_or_many]` in the generator's `overrides.toml`. Here the path is always a directory, so
/// `into_vec` is the whole of the difference.
async fn list_dir(
    api: &Api,
    slug: &RepoSlug,
    dir: &str,
    git_ref: Option<&str>,
) -> Result<Vec<ContentsResponse>> {
    let mut query = query::RepoGetContentsQuery::default();
    if let Some(r) = git_ref {
        query = query.with_ref(r);
    }
    let entries = api.repo().get_contents(&slug.owner, &slug.name, dir, &query).await?;
    Ok(entries.into_vec())
}

/// Turn what the user typed into the file we will act on: its path, its file name, or its
/// display `name:`.
///
/// A path or a file name is matched against the discovered files with no further request. Any
/// other value is a display name: every file is read ([`read_all`]) and the one whose `name:` it
/// is wins — exactly, else ignoring case — and several with that name are refused with their
/// files listed, since only the file tells them apart.
pub(crate) async fn resolve_file(
    api: &Api,
    slug: &RepoSlug,
    given: &str,
    git_ref: Option<&str>,
) -> Result<ContentsResponse> {
    let files = discover(api, slug, git_ref).await?;
    let wanted = file_name(given);
    if let Some(hit) = files.iter().find(|e| e.path == given || e.name == wanted) {
        return Ok(hit.clone());
    }
    let not_found = || {
        Error::new(ErrorKind::ResourceNotFound {
            kind: Resource::Workflow,
            // As typed, masked only if it surely carries credentials: a display name may be
            // anything, and one that cannot be told from a name is shown as it is.
            id: gitea_core::types::shown(given, gitea_core::types::echoed),
            slug: Some(slug.clone()),
            org: None,
            // Discovered locally: there was no server reply to quote.
            server_message: None,
        })
    };
    // A file is decided by its name alone, before any file is read: not found here, and sent
    // as typed where a file may be, whatever it holds.
    if looks_like_file(given) {
        return Err(not_found());
    }
    // A display name with an `@` after a `//` in it is refused, bluntly, unless a workflow has
    // that name (exactly, else ignoring case, as any name is matched): an address with an `@`
    // may hide a password in more shapes than any reading tells apart (a space in it, a
    // port-like start, an ssh token for a user). Nothing was sent with it: the names are
    // compared here. It is not quoted.
    let blunt = gitea_core::types::holds_unreadable_url(given);
    let parsed = read_all(api, slug, &files, git_ref).await?;
    let named: Vec<(String, &ContentsResponse)> =
        files.iter().zip(&parsed).map(|(e, p)| (p.display_name(&e.path), e)).collect();
    if blunt {
        // Matched as any name is (exactly, else ignoring case); one no workflow has, or more
        // than one has, is refused without quoting it.
        return match support::resolve::pick(&named, given, |(name, _)| name, Matching::IgnoreCase) {
            Ok((_, entry)) => Ok((*entry).clone()),
            Err(Miss::None { .. }) => Err(unquoted_refusal().into()),
            Err(Miss::Ambiguous { hits }) => Err(support::usage(format!(
                "{} workflows in {slug} have that name ({}); pass the file name instead",
                hits.len(),
                hits.iter().map(|(_, e)| defang_line(&e.name)).collect::<Vec<_>>().join(", ")
            ))),
        };
    }
    // A name that looks like an address with a password is the workflow of that name, when one
    // has it (exactly, else ignoring case, as any name is matched); otherwise it is refused as
    // the address it looks like, before it is quoted or matched loosely.
    if gitea_core::types::carries_credentials(given) {
        // Matched as any name is (`pick`: exactly, else ignoring case); more than one is
        // refused, as `pick` refuses.
        return match support::resolve::pick(&named, given, |(name, _)| name, Matching::IgnoreCase) {
            Ok((_, entry)) => Ok((*entry).clone()),
            Err(Miss::None { .. }) => Err(address_refused(given).into()),
            Err(Miss::Ambiguous { hits }) => Err(support::usage(format!(
                "{} workflows in {slug} are named {} ({}); pass the file name instead",
                hits.len(),
                gitea_core::types::shown_quoted(given, gitea_core::types::echoed),
                hits.iter().map(|(_, e)| defang_line(&e.name)).collect::<Vec<_>>().join(", ")
            ))),
        };
    }
    match support::resolve::pick(&named, given, |(name, _)| name, Matching::IgnoreCase) {
        Ok((_, entry)) => Ok((*entry).clone()),
        Err(Miss::None { .. }) => Err(not_found()),
        Err(Miss::Ambiguous { hits }) => Err(support::usage(format!(
            "{} workflows in {slug} are named {} ({}); pass the file name instead",
            hits.len(),
            gitea_core::types::shown_quoted(given, gitea_core::types::echoed),
            hits.iter()
                .map(|(name, e)| format!("{} ({})", defang_line(name), defang_line(&e.name)))
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

/// Refuse a `--workflow` that names no file: not at `sha`, the commit the runs were looked up
/// for, and not on the default branch, whose files run for `pull_request_target`. A commit with
/// no run of a workflow that is not there says nothing about the commit, and must not pass.
///
/// Lenient, because it only stands between a typo and a pass: refused only when the workflow
/// directories were listed and the file is in none of them. A listing refused (a 403, a token
/// without `read:repository`), one that failed on the way, or no workflow directory on either
/// ref leaves the answer unknown, and nothing is refused. A display name (`name:` in the
/// file) is never refused: matching one means reading every file.
pub(crate) async fn must_exist(
    api: &Api,
    slug: &RepoSlug,
    given: &str,
    sha: &gitea_core::types::CommitSha,
) -> Result<()> {
    if !looks_like_file(given) {
        return Ok(());
    }
    let given = given.trim_start_matches("./");
    let wanted = file_name(given);
    let mut listed = false;
    for git_ref in [Some(sha.as_str()), None] {
        for dir in WORKFLOW_DIRS {
            match list_dir(api, slug, dir, git_ref).await {
                Ok(entries) => {
                    listed = true;
                    if entries.iter().any(|e| e.path == given || e.name == wanted) {
                        return Ok(());
                    }
                }
                // The directory is not on this ref.
                Err(e) if e.answered_not_found() => {}
                Err(_) => return Ok(()),
            }
        }
    }
    if !listed {
        return Ok(());
    }
    Err(Error::new(ErrorKind::ResourceNotFound {
        kind: Resource::Workflow,
        id: given.to_owned(),
        slug: Some(slug.clone()),
        org: None,
        server_message: None,
    }))
}

/// A workflow file for a command that can act on the name as typed when it cannot be read (no
/// contents permission, a file since removed): the file when it was found, `None` otherwise — but
/// an ambiguous display name is still refused, since acting on it would act on a guess.
fn best_effort(given: &str, found: Result<ContentsResponse>) -> Result<Option<ContentsResponse>> {
    match found {
        Ok(entry) => Ok(Some(entry)),
        // A refusal of what was typed (exit 2: an ambiguous name) stands.
        Err(e) if e.exit_code() == 2 => Err(e),
        // A display name that was not found has no file to fall back on: sending it as one
        // would dispatch (or toggle) a workflow file nobody named.
        Err(e) if !looks_like_file(given) => Err(e),
        // A file that could not be read is sent as typed: the server knows removed files too.
        Err(_) => Ok(None),
    }
}

/// A workflow as typed: its file (`ci.yml`), its path, or its display `name:`, which may hold
/// a `:` or an `@` (`Publish: @acme/widgets`), and may mention a URL. Refused here when written
/// as a URL, punctuation around it aside, which would be matched by its last segment; or when a
/// file (which is sent as typed when it cannot be read) holds a URL with any userinfo, or surely
/// a password ([`gitea_core::types::carries_credentials`]). Each refusal names the file name,
/// which always works. A display name that looks like an address, or holds both an `@` and a
/// `//`, is compared with the repository's names first, in [`resolve_file`], and refused there
/// only when none is it.
pub(crate) fn workflow_arg(raw: &str) -> std::result::Result<String, crate::args::Refusal> {
    use gitea_core::types::unwrapped;
    if gitea_core::types::written_as_url(unwrapped(raw))
        || (looks_like_file(unwrapped(raw))
            && (gitea_core::types::written_as_address(raw)
                || gitea_core::types::carries_credentials(unwrapped(raw))))
    {
        return Err(address_refused(raw));
    }
    Ok(raw.to_owned())
}

/// A workflow *file* as `gea ci -W` takes it, matched against runs here and never compared
/// with names: a URL, or anything that surely holds a password, is refused outright.
pub(crate) fn workflow_file_arg(raw: &str) -> std::result::Result<String, crate::args::Refusal> {
    if gitea_core::types::written_as_address(raw)
        || gitea_core::types::carries_credentials(gitea_core::types::unwrapped(raw))
    {
        return Err(address_refused(raw));
    }
    Ok(raw.to_owned())
}

/// The refusal of a workflow argument holding an address with an `@`, which may hide a
/// password, naming the way that works. It does not quote the value: what such an address
/// hides cannot always be told, so no masking of it is sure.
fn unquoted_refusal() -> crate::args::Refusal {
    crate::args::Refusal::withholding(
        "that value is not a workflow: it holds an address with an '@', which may hide a \
         password; name the workflow by its file name (ci.yml), which always works, or by its \
         path",
    )
}

/// The refusal of a workflow argument that is an address, which names the way that works:
/// quoted masked, or not at all when it holds an address no reading can make safe.
fn address_refused(raw: &str) -> crate::args::Refusal {
    if gitea_core::types::holds_unreadable_url(raw) {
        return unquoted_refusal();
    }
    crate::args::Refusal::new(format!(
        "{} is an address, not a workflow; name the workflow by its file name (ci.yml), which \
         always works, or by its path",
        gitea_core::types::masked(raw)
    ))
}

/// Whether a workflow argument is a file (`ci.yml`, `.gitea/workflows/ci.yml`) rather than a
/// workflow's display name. A file is what the Actions routes take, and the server knows the
/// runs of a file that has since been removed, so a file is passed on even when no such file
/// exists now.
///
/// Only the extension decides: a display name may hold a slash (`Build / Deploy`), and a
/// workflow file always ends in `.yml` or `.yaml`, whatever directory it is in.
pub(crate) fn looks_like_file(given: &str) -> bool {
    is_workflow_file(given)
}

/// Read a workflow file's text.
///
/// `raw/{filepath}` rather than `contents/{filepath}`: the contents endpoint answers with
/// base64, and `gea` has no base64 decoder (nor a reason to grow one for this).
async fn read_source(
    api: &Api,
    slug: &RepoSlug,
    path: &str,
    git_ref: Option<&str>,
) -> Result<String> {
    let q = query::RepoGetRawFileQuery { r#ref: git_ref.map(str::to_owned) };
    let (_, mut body) = api.repo().get_raw_file(&slug.owner, &slug.name, path, &q).await?;
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = body.next().await {
        buf.extend_from_slice(&chunk?);
    }
    // Lossy: a workflow file is text, and a stray byte should not fail the command that was
    // going to tell you which labels it needs.
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

async fn read_workflow(
    api: &Api,
    slug: &RepoSlug,
    path: &str,
    git_ref: Option<&str>,
) -> Result<yaml::Parsed> {
    Ok(yaml::parse(&read_source(api, slug, path, git_ref).await?))
}

/// Read every discovered file, [`READ_CONCURRENCY`] at a time, **in `entries` order**.
///
/// `buffered` rather than `buffer_unordered`: the returned vector is zipped straight back onto
/// `entries`, which [`discover`] has already sorted by path, and an unordered stream would
/// silently pair each row's columns with a different file's body. It also means the error this
/// returns is the first *in path order*, not the first to arrive — the same error the serial
/// loop this replaced used to report.
///
/// Split out from [`list`] so a `FakeTransport` test can count the requests without a
/// [`Runtime`].
async fn read_all(
    api: &Api,
    slug: &RepoSlug,
    entries: &[ContentsResponse],
    git_ref: Option<&str>,
) -> Result<Vec<yaml::Parsed>> {
    futures::stream::iter(
        entries.iter().map(|entry| read_workflow(api, slug, &entry.path, git_ref)),
    )
    .buffered(READ_CONCURRENCY)
    .try_collect()
    .await
}

/// Each workflow's `state` from the Actions listing, keyed by file name (which is what Gitea uses
/// as a workflow's id).
///
/// Best-effort: it is one column, and a token or instance that cannot answer it should cost that
/// column, not the command. An empty map leaves the column blank.
async fn states(api: &Api, slug: &RepoSlug) -> BTreeMap<String, String> {
    match api.workflow().list(&slug.owner, &slug.name).await {
        Ok(r) => r.workflows.into_iter().map(|w| (w.id, w.state)).collect(),
        Err(_) => BTreeMap::new(),
    }
}

fn as_json(entry: &ContentsResponse, parsed: &yaml::Parsed, state: &str) -> Value {
    serde_json::json!({
        "path": entry.path,
        "name": entry.name,
        "workflow_name": parsed.display_name(&entry.path),
        "dispatch": parsed.dispatchable(),
        "events": parsed.events,
        "runs_on": parsed.runs_on,
        "jobs": parsed.jobs,
        "sha": entry.sha,
        "html_url": entry.html_url,
        "state": state,
    })
}

fn is_workflow_file(name: &str) -> bool {
    name.ends_with(".yml") || name.ends_with(".yaml")
}

pub(crate) fn file_name(given: &str) -> &str {
    given.rsplit('/').next().unwrap_or(given)
}

fn join(values: &[String]) -> String {
    if values.is_empty() { "-".to_owned() } else { values.join(", ") }
}

fn read_input(source: &str) -> Result<Vec<u8>> {
    if source == "-" {
        return support::read_stdin_bytes("--input -", &mut crate::output::tty::stdin());
    }
    std::fs::read(source).map_err(|e| support::usage(format!("--input {source}: {e}")))
}

#[cfg(test)]
mod tests {
    /// **Security.** Bug this prevents: `workflow run --follow` printing the run's URL, as
    /// the server sent it, in the summary it writes before the logs: an SGR or a hyperlink in it
    /// passed the stderr filter. Each value is shown as its cell shows it, defanged.
    #[test]
    fn the_follow_summary_shows_values_defanged() {
        let rows = vec![("url".to_owned(), Cell::name("https://x\x1b[8mhidden\x1b[0m"))];
        let lines = super::follow_summary(&rows, &crate::output::Term::tty(80));
        assert_eq!(lines, ["url: https://x^[[8mhidden^[[0m"]);
    }

    /// The repository the tests' commands run against.
    fn here() -> RepoContext {
        crate::cmd::support::testing::here("o", "r")
    }

    use super::*;
    use gitea_core::http::transport::Canned;
    use gitea_core::http::{Auth, Client, FakeTransport, RetryPolicy};
    use std::sync::Arc;

    fn api_for(fake: Arc<FakeTransport>) -> Api {
        Api::new(
            Client::builder("https://git.example.org", Auth::token("t"))
                .transport(fake)
                .retry(RetryPolicy { max: 1, ..RetryPolicy::default() })
                .probe_404(false)
                .build()
                .expect("a well-formed base URL"),
        )
    }

    fn run_args(raw: &[&str], typed: &[&str], input: Option<&str>) -> RunArgs {
        RunArgs {
            file: "ci.yml".to_owned(),
            git_ref: Some("main".to_owned()),
            raw_field: raw.iter().map(|s| (*s).to_owned()).collect(),
            field: typed.iter().map(|s| (*s).to_owned()).collect(),
            input: input.map(str::to_owned),
            follow: false,
            interval: "2".parse().unwrap(),
            timeout: None,
        }
    }

    /// One `workflow_dispatch` workflow, `ci.yml`, in the state `state`; dispatching it starts run
    /// 7, whose one job logs `hello` and ends `conclusion`.
    fn dispatchable(state: &str, conclusion: &str) -> Arc<FakeTransport> {
        dispatched(state, conclusion, 7)
    }

    /// [`dispatchable`], with the dispatch answering `run_id`.
    fn dispatched(state: &str, conclusion: &str, run_id: i64) -> Arc<FakeTransport> {
        let jobs = format!(
            r#"{{"total_count":1,"jobs":[{{"id":11,"name":"build","status":"completed","conclusion":"{conclusion}"}}]}}"#
        );
        dispatched_with_jobs(state, conclusion, run_id, &jobs)
    }

    /// [`dispatched`], with run 7's job listing answering `jobs`.
    fn dispatched_with_jobs(
        state: &str,
        conclusion: &str,
        run_id: i64,
        jobs: &str,
    ) -> Arc<FakeTransport> {
        use crate::cmd::support::testing as t;
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/repos/o/r/contents/.gitea/workflows",
            Canned::json(
                200,
                r#"[{"name":"ci.yml","path":".gitea/workflows/ci.yml","type":"file"}]"#,
            ),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/contents/.github/workflows",
            Canned::json(404, r#"{"message":"no","url":"https://git.example.org/api/swagger"}"#),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/raw/.gitea/workflows/ci.yml",
            Canned::text(
                200,
                "name: CI\non:\n  workflow_dispatch:\njobs:\n  build:\n    runs-on: x\n",
            ),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/actions/workflows",
            Canned::json(
                200,
                format!(r#"{{"total_count":1,"workflows":[{{"id":"ci.yml","state":"{state}"}}]}}"#),
            ),
        );
        let fake = t::on(
            fake,
            "POST",
            "/api/v1/repos/o/r/actions/workflows/ci.yml/dispatches",
            Canned::json(
                200,
                format!(
                    r#"{{"workflow_run_id":{run_id},"html_url":"https://forge.test/o/r/actions/runs/{run_id}"}}"#
                ),
            ),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/actions/runs/7/jobs",
            Canned::json(200, jobs.to_owned()),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/actions/jobs/11",
            Canned::json(
                200,
                format!(r#"{{"id":11,"status":"completed","conclusion":"{conclusion}"}}"#),
            ),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/actions/jobs/11/logs",
            Canned::text(200, "hello\n"),
        );
        Arc::new(t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/actions/runs/7",
            Canned::json(
                200,
                format!(r#"{{"id":7,"status":"completed","conclusion":"{conclusion}"}}"#),
            ),
        ))
    }

    /// A disabled workflow answers a dispatch with an error that does not say why: it is refused
    /// first, naming the command that enables it, and nothing is posted.
    #[test]
    fn a_disabled_workflow_is_refused_before_dispatch() {
        use crate::cmd::support::testing as t;
        let fake = dispatchable("disabled_manually", "success");
        let (result, _) = t::run_captured(
            &["workflow", "run", "ci.yml", "--ref", "main", "-R", "o/r"],
            Arc::clone(&fake),
            t::checkout,
        );
        let err = result.unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        assert!(err.to_string().contains("gea workflow enable ci.yml"), "{err}");
        assert!(fake.calls().iter().all(|c| c.method == "GET"));
    }

    /// `--follow` prints the job's log and exits 1 for a failed run, as `run watch --exit-status`.
    #[test]
    fn follow_fails_with_exit_1_when_the_run_fails() {
        use crate::cmd::support::testing as t;
        let (result, out) = t::run_captured(
            &["workflow", "run", "ci.yml", "--ref", "main", "--follow", "-i", "1", "-R", "o/r"],
            dispatchable("active", "failure"),
            t::checkout,
        );
        assert_eq!(out, "hello\n");
        let err = result.unwrap_err();
        assert_eq!(err.exit_code(), 1);
        match err.kind() {
            ErrorKind::RunFailed { failed_jobs, .. } => assert_eq!(failed_jobs, &["build"]),
            other => panic!("{other:?}"),
        }
        let (result, out) = t::run_captured(
            &["workflow", "run", "ci.yml", "--ref", "main", "--follow", "-R", "o/r"],
            dispatchable("active", "success"),
            t::checkout,
        );
        result.unwrap();
        assert_eq!(out, "hello\n");
    }

    /// Bug this prevents: `--follow` (no deadline by default) polling forever for the jobs of a
    /// run that ended before any job showed. The run's own verdict ends the wait.
    #[test]
    fn follow_ends_on_a_run_that_finished_with_no_jobs() {
        use crate::cmd::support::testing as t;
        let fake = dispatched_with_jobs("active", "cancelled", 7, r#"{"total_count":0,"jobs":[]}"#);
        let (result, out) = t::run_captured(
            &["workflow", "run", "ci.yml", "--ref", "main", "--follow", "-R", "o/r"],
            fake,
            t::checkout,
        );
        assert_eq!(out, "");
        let err = result.unwrap_err();
        assert_eq!(err.exit_code(), 1, "{err}");
        assert!(matches!(err.kind(), ErrorKind::RunFailed { .. }), "{err:?}");
    }

    /// A dispatch that succeeded is never a usage error: with no run id to follow, the command
    /// says so on stderr and exits 0.
    #[test]
    fn a_started_run_without_an_id_is_a_warning_not_a_failure() {
        use crate::cmd::support::testing as t;
        let fake = dispatched("active", "success", 0);
        let (result, out) = t::run_captured(
            &["workflow", "run", "ci.yml", "--ref", "main", "--follow", "-R", "o/r"],
            fake,
            t::checkout,
        );
        result.unwrap();
        assert_eq!(out, "");
    }

    /// Answers every question from a script.
    struct Scripted;

    impl Asker for Scripted {
        fn text(&self, input: &yaml::Input) -> Result<String> {
            Ok(format!("typed-{}", input.name))
        }
        fn choice(&self, input: &yaml::Input) -> Result<String> {
            Ok(input.options.last().cloned().unwrap_or_default())
        }
        fn yes_no(&self, _: &yaml::Input) -> Result<bool> {
            Ok(true)
        }
    }

    #[test]
    fn prompt_inputs_asks_only_for_missing_required_ones() {
        let input = |name: &str, kind: &str, required: bool, options: &[&str]| yaml::Input {
            name: name.into(),
            kind: kind.into(),
            required,
            options: options.iter().map(|o| (*o).to_owned()).collect(),
            ..Default::default()
        };
        let declared = [
            input("env", "choice", true, &["staging", "prod"]),
            input("dry", "boolean", false, &[]),
            input("note", "", true, &[]),
        ];
        // Something given: only the missing required ones are asked for.
        let mut given = BTreeMap::from([("env".to_owned(), "staging".to_owned())]);
        prompt_inputs(&declared, &mut given, &Scripted).unwrap();
        assert_eq!(given.get("note").map(String::as_str), Some("typed-note"));
        assert!(!given.contains_key("dry"));
        assert_eq!(given["env"], "staging");
        // Nothing given: every input, each by its kind.
        let mut given = BTreeMap::new();
        prompt_inputs(&declared, &mut given, &Scripted).unwrap();
        assert_eq!(given["env"], "prod");
        assert_eq!(given["dry"], "true");

        // An input with a default goes unasked and unsent: the server applies the file's own,
        // which is the one value Enter could not get wrong.
        let unread = yaml::Input { default_declared: true, ..input("notes", "", true, &[]) };
        let mut given = BTreeMap::new();
        prompt_inputs(&[unread], &mut given, &Scripted).unwrap();
        assert!(given.is_empty(), "{given:?}");
    }

    /// The five newest runs of that workflow, on its own route.
    #[test]
    fn view_lists_the_five_newest_runs_of_that_workflow_only() {
        use crate::cmd::support::testing as t;
        let fake = dispatchable("active", "success");
        let fake = Arc::new(t::on(
            Arc::try_unwrap(fake).unwrap_or_else(|_| unreachable!()),
            "GET",
            "/api/v1/repos/o/r/actions/workflows/ci.yml/runs",
            Canned::json(
                200,
                r#"{"total_count":1,"workflow_runs":[{"id":42,"status":"completed","conclusion":"success","display_title":"Fix","head_branch":"main"}]}"#,
            ),
        ));
        let (result, out) = t::run_captured(
            &["workflow", "view", "ci.yml", "-R", "o/r"],
            Arc::clone(&fake),
            t::checkout,
        );
        result.unwrap();
        assert!(out.contains("run 42") && out.contains("success Fix · main"), "{out}");
        let runs = t::calls(&fake, "GET", "/api/v1/repos/o/r/actions/workflows/ci.yml/runs");
        assert_eq!(runs[0].query_param("limit"), Some("5"));
    }

    /// Bug this prevents: a run's title shown through the name filter inside a prose fact, so
    /// an RLM in a Hebrew title came out as `\u{200f}`. The fact is built from the raw values
    /// and defanged once, as prose, by the table.
    #[test]
    fn a_run_title_in_view_is_prose() {
        use crate::cmd::support::testing as t;
        let fake = dispatchable("active", "success");
        let fake = Arc::new(t::on(
            Arc::try_unwrap(fake).unwrap_or_else(|_| unreachable!()),
            "GET",
            "/api/v1/repos/o/r/actions/workflows/ci.yml/runs",
            Canned::json(
                200,
                r#"{"total_count":1,"workflow_runs":[{"id":42,"status":"completed","conclusion":"success","display_title":"\u05e9\u200f 1 2","head_branch":"main\u200b"}]}"#,
            ),
        ));
        let (result, out) = t::run_captured(
            &["workflow", "view", "ci.yml", "-R", "o/r"],
            Arc::clone(&fake),
            t::checkout,
        );
        result.unwrap();
        assert!(out.contains("\u{5e9}\u{200f} 1 2"), "{out}");
        // The branch is a name inside the prose line: its zero-width space is shown.
        assert!(out.contains("main\\u{200b}"), "{out}");
    }

    /// Two workflows, `ci.yml` named "CI" and `release.yml` and `nightly.yml` both named
    /// "Release".
    fn named_workflows() -> Arc<FakeTransport> {
        let get = || "GET".parse().unwrap();
        Arc::new(
            FakeTransport::new()
                .on(
                    get(),
                    "/api/v1/repos/o/r/contents/.gitea/workflows",
                    Canned::json(
                        200,
                        r#"[{"name":"ci.yml","path":".gitea/workflows/ci.yml","type":"file"},
                            {"name":"nightly.yml","path":".gitea/workflows/nightly.yml","type":"file"},
                            {"name":"release.yml","path":".gitea/workflows/release.yml","type":"file"}]"#,
                    ),
                )
                .on(get(), "/api/v1/repos/o/r/raw/.gitea/workflows/ci.yml", Canned::text(200, "name: CI\non: push\n"))
                .on(get(), "/api/v1/repos/o/r/raw/.gitea/workflows/nightly.yml", Canned::text(200, "name: Release\non: push\n"))
                .on(get(), "/api/v1/repos/o/r/raw/.gitea/workflows/release.yml", Canned::text(200, "name: Release\non: push\n"))
                .fallback(Canned::json(404, r#"{"message":"path does not exist","url":"https://git.example.org/api/swagger"}"#)),
        )
    }

    /// Bug this prevents: the run's own read failing on every poll while the jobs read answers
    /// (empty) in between, the jobs' successes excusing the run's failures, so the wait went on
    /// forever instead of giving up after the outage grace. Each route has its own grace.
    #[tokio::test(start_paused = true)]
    async fn a_failing_run_read_is_not_excused_by_the_jobs_read() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    crate::cmd::support::testing::method("GET"),
                    "/api/v1/repos/o/r/actions/runs/7/jobs",
                    Canned::json(200, r#"{"total_count":0,"jobs":[]}"#),
                )
                .on(
                    crate::cmd::support::testing::method("GET"),
                    "/api/v1/repos/o/r/actions/runs/7",
                    Canned::json(502, r#"{"message":"bad gateway"}"#),
                ),
        );
        let api = api_for(fake);
        let mut ticker = Ticker::start("1".parse().unwrap(), Timeout::NEVER).unwrap();
        let waited = tokio::time::timeout(
            support::poll::OUTAGE_GRACE * 2,
            wait_for_jobs(&api, &RepoSlug::new("o", "r"), RunId::new(7), &mut ticker),
        )
        .await
        .expect("the wait gives up within the outage grace");
        let err = waited.unwrap_err();
        assert!(matches!(err.kind(), ErrorKind::ServerError { status: 502, .. }), "{err:?}");
    }

    /// `gea workflow view CI` and `gea run list -W CI`: the name the web UI shows reaches its
    /// file, and a file name costs no read of any file.
    #[tokio::test]
    async fn a_display_name_resolves_to_its_file() {
        let fake = named_workflows();
        let api = api_for(fake.clone());
        let slug = RepoSlug::new("o", "r");
        assert_eq!(resolve_file(&api, &slug, "CI", None).await.unwrap().name, "ci.yml");
        assert_eq!(resolve_file(&api, &slug, "ci", None).await.unwrap().name, "ci.yml");
        let before = fake.call_count();
        assert_eq!(resolve_file(&api, &slug, "ci.yml", None).await.unwrap().name, "ci.yml");
        assert!(
            fake.calls()[before..].iter().all(|c| !c.path.contains("/raw/")),
            "a file name reads no file"
        );
        let err = resolve_file(&api, &slug, "gone.yml", None).await.unwrap_err();
        assert_eq!(err.exit_code(), 5, "{err}");
        let err = resolve_file(&api, &slug, "Deploy", None).await.unwrap_err();
        assert_eq!(err.exit_code(), 5, "{err}");
        // A display name nothing has is that error, never a file name to dispatch.
        assert_eq!(best_effort("Deploy", Err(err)).unwrap_err().exit_code(), 5);
        let gone = resolve_file(&api, &slug, "gone.yml", None).await;
        assert!(best_effort("gone.yml", gone).unwrap().is_none(), "a file is sent as typed");
        // A workflow's name is named as typed in the not-found, a `: @` in it included.
        let err = resolve_file(&api, &slug, "Publish: @acme/widgets", None).await.unwrap_err();
        let shown =
            gitea_core::error::render::render(&err, gitea_core::error::render::Color::Never);
        assert!(shown.contains("Publish: @acme/widgets"), "{shown}");
        // A display name that is an address is named masked in the not-found.
        let err = resolve_file(&api, &slug, "ada:p@ss@forge.test/o/r", None).await.unwrap_err();
        let shown =
            gitea_core::error::render::render(&err, gitea_core::error::render::Color::Never);
        assert!(!shown.contains("p@ss"), "{shown}");
    }

    /// Bug this prevents: an address given as a workflow matched by its last segment (so
    /// `…/o/r/ci.yml` on any repository was this one's `ci.yml`), or named, password and all,
    /// in the not-found that answered it. Every workflow argument refuses an address, masked.
    #[test]
    fn an_address_is_no_workflow_and_its_password_is_not_shown() {
        // A URL is refused, and a file that looks like an address with a password (sent as
        // typed when it cannot be read); a name is compared first (see below).
        for raw in [
            "ada:s3cret@forge.test/o/r/ci.yml",
            "ada:pw@localhost/o/r/ci.yml",
            "git+ssh://forge.test/o/r",
            "//forge.test/o/r/ci.yml",
            // Wrapped in punctuation, a URL all the same.
            "<https://forge.test/o/r/ci.yml>",
            // A file wrapped in punctuation is read without it.
            "(ada:s3cret@forge.test/o/r/ci.yml)",
            // A file is sent as typed when it cannot be read, so a user in a URL in it is too.
            "x=https://TOKEN@forge.test/o/r/ci.yml",
        ] {
            let e = workflow_arg(raw).unwrap_err().to_string();
            let shown = !e.contains("s3cret") && !e.contains("p@ss") && !e.contains("cret@");
            assert!(e.contains("not a workflow") && shown, "{e}");
            // The way that always works is named.
            assert!(e.contains("file name") && e.contains("always works"), "{e}");
        }
        for ok in [
            // A workflow's name may mention a URL; only a value that is one is refused.
            "Mirror to https://github.com/acme/x",
            "deploy@prod.yml",
            ".gitea/workflows/ci.yml",
            "CI: lint",
            "x:y.yaml",
            "Publish: @acme/widgets",
            // A port with no `@` after it.
            "Publish to https://npm.example:4873/widgets",
            // A URL no parser reads but with no `@` to hide a password behind.
            "Check http:// links",
            "Lint (*://)",
            "Probe https://localhost:99999/x",
        ] {
            assert_eq!(workflow_arg(ok).unwrap(), ok);
        }
        // A display name with an `@` and a `//` in it is compared with the repository's names
        // first (see below): the parser takes it.
        assert!(workflow_arg("Lint //forge.test/o?code=style@acme.io").is_ok());
        // One written as a URL is refused as it is parsed, unquoted when it holds an `@`.
        let e = workflow_arg("https://ada:my p/ss@forge.test/o/r").unwrap_err().to_string();
        assert!(e.contains("holds an address with an '@'") && !e.contains("forge.test"), "{e}");
        let url = "https://ada:s3cret@forge.test/o/r/ci.yml";
        for argv in [
            &["workflow", "view", url][..],
            &["workflow", "enable", url],
            &["workflow", "run", url],
            &["run", "list", "-W", url],
            &["ci", "-W", url],
        ] {
            let words: Vec<std::ffi::OsString> =
                std::iter::once("gea").chain(argv.iter().copied()).map(Into::into).collect();
            let Err(crate::exit::Fail::Run(e)) = crate::cli::Parsed::from_argv(&words) else {
                panic!("{argv:?} was not refused as gea's usage error");
            };
            assert_eq!(e.exit_code(), 2, "{argv:?}: {e}");
            assert!(e.to_string().contains("not a workflow"), "{argv:?}: {e}");
            assert!(!e.to_string().contains("s3cret"), "{argv:?}: {e}");
        }
    }

    /// A workflow file that holds an address no reading can make safe is refused without
    /// quoting it, with the display names' words.
    #[test]
    fn an_unreadable_workflow_file_is_refused_unquoted() {
        for raw in
            ["x=https://ada:my s3cret@forge.test/o/r/ci.yml", "https://ada:pa/ss@forge.test/ci.yml"]
        {
            for e in [workflow_arg(raw).unwrap_err(), workflow_file_arg(raw).unwrap_err()] {
                let e = e.to_string();
                assert!(e.starts_with("that value is not a workflow: it holds an address"), "{e}");
                assert!(!e.contains("forge.test") && !e.contains("s3cret"), "{e}");
            }
        }
    }

    /// Bug this prevents: two workflows whose names look like an address with a password and
    /// differ only in case refused as ambiguous, though one has the name exactly. As any name
    /// is matched: exactly first, then ignoring case.
    #[tokio::test]
    async fn a_name_like_an_address_is_matched_exactly_before_ignoring_case() {
        let get = || "GET".parse().unwrap();
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    get(),
                    "/api/v1/repos/o/r/contents/.gitea/workflows",
                    Canned::json(
                        200,
                        r#"[{"name":"a.yml","path":".gitea/workflows/a.yml","type":"file"},{"name":"b.yml","path":".gitea/workflows/b.yml","type":"file"},{"name":"c.yml","path":".gitea/workflows/c.yml","type":"file"}]"#,
                    ),
                )
                .on(
                    get(),
                    "/api/v1/repos/o/r/raw/.gitea/workflows/a.yml",
                    Canned::text(200, "name: docker:latest@ghcr.io/acme/app\non: push\n"),
                )
                .on(
                    get(),
                    "/api/v1/repos/o/r/raw/.gitea/workflows/b.yml",
                    Canned::text(200, "name: Docker:Latest@ghcr.io/acme/app\non: push\n"),
                )
                .on(
                    get(),
                    "/api/v1/repos/o/r/raw/.gitea/workflows/c.yml",
                    Canned::text(200, "name: docker:latést@ghcr.io/acme/app\non: push\n"),
                )
                .fallback(Canned::json(404, r#"{"message":"path does not exist","url":"https://git.example.org/api/swagger"}"#)),
        );
        let api = api_for(fake);
        let slug = RepoSlug::new("o", "r");
        for (name, file) in [
            ("docker:latest@ghcr.io/acme/app", "a.yml"),
            ("Docker:Latest@ghcr.io/acme/app", "b.yml"),
        ] {
            assert_eq!(resolve_file(&api, &slug, name, None).await.unwrap().name, file, "{name}");
        }
        // Ignoring case as any name is, beyond ASCII too.
        let upper = "docker:LATÉST@ghcr.io/acme/app";
        assert!(gitea_core::types::carries_credentials(upper));
        assert_eq!(resolve_file(&api, &slug, upper, None).await.unwrap().name, "c.yml");
        // Neither exactly: both ignoring case, which only the file name tells apart.
        let e =
            resolve_file(&api, &slug, "DOCKER:LATEST@ghcr.io/acme/app", None).await.unwrap_err();
        assert!(e.to_string().contains("pass the file name"), "{e}");
    }

    /// Bug this prevents: a workflow whose `name:` looks like an address with a password
    /// (`docker:latest@ghcr.io/acme/app`) refused before its name was ever compared. A name
    /// the repository has is that workflow; one it does not have is refused as the address it
    /// looks like, pointing at the file name, which always works.
    #[tokio::test]
    async fn a_workflow_named_like_an_address_is_found_by_its_name() {
        let get = || "GET".parse().unwrap();
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    get(),
                    "/api/v1/repos/o/r/contents/.gitea/workflows",
                    Canned::json(
                        200,
                        r#"[{"name":"app.yml","path":".gitea/workflows/app.yml","type":"file"}]"#,
                    ),
                )
                .on(
                    get(),
                    "/api/v1/repos/o/r/raw/.gitea/workflows/app.yml",
                    Canned::text(200, "name: docker:latest@ghcr.io/acme/app\non: push\n"),
                )
                .fallback(Canned::json(404, r#"{"message":"path does not exist","url":"https://git.example.org/api/swagger"}"#)),
        );
        let api = api_for(fake);
        let slug = RepoSlug::new("o", "r");
        let name = "docker:latest@ghcr.io/acme/app";
        assert_eq!(workflow_arg(name).unwrap(), name, "a name is compared before it is refused");
        assert_eq!(resolve_file(&api, &slug, name, None).await.unwrap().name, "app.yml");
        // Ignoring case, as any name is matched.
        let upper = "Docker:Latest@ghcr.io/acme/app";
        assert_eq!(resolve_file(&api, &slug, upper, None).await.unwrap().name, "app.yml");
        let e = resolve_file(&api, &slug, "ada:s3cret@forge.test/o/r", None).await.unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        let said = e.to_string();
        assert!(said.contains("file name") && !said.contains("s3cret"), "{said}");
    }

    /// A display name with an `@` and a `//` in it is that workflow when one has it (exactly,
    /// else ignoring case, as any name is matched), and is compared before anything else:
    /// nothing is sent with it. One the repository does not have is refused, bluntly and
    /// unquoted: an address with an `@` may hide a password in more shapes than any reading
    /// tells apart. The file name always works.
    #[tokio::test]
    async fn a_name_with_an_at_and_a_double_slash_is_compared_first_then_refused() {
        let get = || "GET".parse().unwrap();
        let named = "Mirror to //forge.test/@acme.io";
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    get(),
                    "/api/v1/repos/o/r/contents/.gitea/workflows",
                    Canned::json(
                        200,
                        r#"[{"name":"mirror.yml","path":".gitea/workflows/mirror.yml","type":"file"}]"#,
                    ),
                )
                .on(
                    get(),
                    "/api/v1/repos/o/r/raw/.gitea/workflows/mirror.yml",
                    Canned::text(200, format!("name: {named}\non: push\n")),
                )
                .fallback(Canned::json(404, r#"{"message":"path does not exist"}"#)),
        );
        let api = api_for(fake);
        let slug = RepoSlug::new("o", "r");
        assert_eq!(workflow_arg(named).unwrap(), named);
        assert_eq!(resolve_file(&api, &slug, named, None).await.unwrap().name, "mirror.yml");
        // A name whose `@` comes before its `//` holds no such address: not found, as any name
        // no workflow has.
        let e = resolve_file(&api, &slug, "Notify ops@corp.org via https://chat.example/x", None)
            .await
            .unwrap_err();
        assert_eq!(e.exit_code(), 5, "{e}");
        // Ignoring case, as any name is matched.
        let upper = "MIRROR TO //FORGE.TEST/@ACME.IO";
        assert_eq!(resolve_file(&api, &slug, upper, None).await.unwrap().name, "mirror.yml");
        for blunt in [
            "x=https://ada:2024#Winter@forge.test/o/r",
            "Mirror to https://ada:2024#Winter@forge.test/o/r",
            "Mirror to https://ada:2024 Winter@forge.test/o/r",
            "Mirror to ssh://ghp_s3cret0123@github.com/acme/x",
            "Mirror to https://git@github.com/acme/x",
            "Lint //forge.test/o?code=style@acme.io",
            "Notify // notify:team@example.com",
            "Check http:// links and ping @ops",
            "Publish to https://npm.example:4873/@acme.io/widgets",
            "Mirror to //ada:s3cret@forge.test/o/r",
            "Mirror to https://ada:s3cret@forge.test/acme/x",
            "Mirror to https://ghp_s3cretTokenValue0123@github.com/acme/x",
            "Mirror to https://s3cret@github.com/acme/x",
        ] {
            let e = resolve_file(&api, &slug, blunt, None).await.unwrap_err();
            assert_eq!(e.exit_code(), 2, "{e}");
            let e = e.to_string();
            assert!(
                e.contains(
                    "is not a workflow: it holds an address with an '@', which may hide a password"
                ) && e.contains("file name (ci.yml), which always works"),
                "{e}"
            );
            assert!(!e.contains("cret") && !e.contains("Winter") && !e.contains("acme"), "{e}");
        }
    }

    /// Two workflows with the same name holding an `@` and a `//` are refused, their files
    /// listed, as any ambiguous name is: only the file tells them apart.
    #[tokio::test]
    async fn two_workflows_named_with_an_at_and_a_double_slash_are_refused_by_file() {
        let get = || "GET".parse().unwrap();
        let named = "Mirror to //forge.test/@acme.io";
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    get(),
                    "/api/v1/repos/o/r/contents/.gitea/workflows",
                    Canned::json(
                        200,
                        r#"[{"name":"a.yml","path":".gitea/workflows/a.yml","type":"file"},
                            {"name":"b.yml","path":".gitea/workflows/b.yml","type":"file"}]"#,
                    ),
                )
                .on(
                    get(),
                    "/api/v1/repos/o/r/raw/.gitea/workflows/a.yml",
                    Canned::text(200, format!("name: {named}\non: push\n")),
                )
                .on(
                    get(),
                    "/api/v1/repos/o/r/raw/.gitea/workflows/b.yml",
                    Canned::text(200, format!("name: {named}\non: push\n")),
                )
                .fallback(Canned::json(404, r#"{"message":"path does not exist"}"#)),
        );
        let e =
            resolve_file(&api_for(fake), &RepoSlug::new("o", "r"), named, None).await.unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        let e = e.to_string();
        assert!(e.contains("a.yml") && e.contains("b.yml") && e.contains("file name"), "{e}");
        assert!(!e.contains("acme"), "{e}");
    }

    /// A workflow file with an `@` in its path is a file, as any `.yml` is: not found when no
    /// file is it, sent as typed where a file may be, and never compared with every workflow's
    /// name, which would read every file. One with a `//` before its `@` is refused unquoted.
    #[tokio::test]
    async fn a_file_with_an_at_and_a_double_slash_is_a_file() {
        let get = || "GET".parse().unwrap();
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    get(),
                    "/api/v1/repos/o/r/contents/.gitea/workflows",
                    Canned::json(
                        200,
                        r#"[{"name":"ci.yml","path":".gitea/workflows/ci.yml","type":"file"}]"#,
                    ),
                )
                .fallback(Canned::json(404, r#"{"message":"path does not exist"}"#)),
        );
        // One holding an `@` after a `//` is refused as it is parsed, unquoted, as every
        // argument holding such an address is.
        let e = workflow_arg(".gitea/workflows//deploy@v2.yml").unwrap_err().to_string();
        assert!(e.contains("holds an address with an '@'") && !e.contains("deploy"), "{e}");
        let given = ".gitea/workflows/deploy@v2.yml";
        assert_eq!(workflow_arg(given).unwrap(), given);
        let e = resolve_file(&api_for(fake.clone()), &RepoSlug::new("o", "r"), given, None)
            .await
            .unwrap_err();
        assert_eq!(e.exit_code(), 5, "{e}");
        let raw = fake.calls().into_iter().filter(|c| c.path.contains("/raw/")).count();
        assert_eq!(raw, 0, "no file was read");
    }

    #[tokio::test]
    async fn an_ambiguous_name_lists_candidates() {
        let api = api_for(named_workflows());
        let err = resolve_file(&api, &RepoSlug::new("o", "r"), "Release", None).await.unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        let msg = err.to_string();
        assert!(
            msg.contains("Release (nightly.yml)") && msg.contains("Release (release.yml)"),
            "{msg}"
        );
        // And a command that would act on a guess refuses rather than falling back to the
        // name as typed.
        assert!(best_effort("Release", Err(err)).is_err());
    }

    /// `list` must look in both directories Gitea reads, and must not fail because one of them is
    /// absent — which is the normal case.
    #[tokio::test]
    async fn discovery_reads_both_directories_and_tolerates_a_missing_one() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    "GET".parse().unwrap(),
                    "/api/v1/repos/o/r/contents/.gitea/workflows",
                    Canned::json(
                        200,
                        r#"[{"name":"ci.yml","path":".gitea/workflows/ci.yml","type":"file"},
                            {"name":"README.md","path":".gitea/workflows/README.md","type":"file"}]"#,
                    ),
                )
                .fallback(Canned::json(404, r#"{"message":"path does not exist","url":"https://git.example.org/api/swagger"}"#)),
        );
        let files = discover(&api_for(fake.clone()), &RepoSlug::new("o", "r"), None).await.unwrap();
        // The non-YAML file is not a workflow.
        assert_eq!(files.len(), 1, "{files:?}");
        assert_eq!(files[0].path, ".gitea/workflows/ci.yml");
        let paths: Vec<String> = fake.calls().iter().map(|c| c.path.clone()).collect();
        for dir in WORKFLOW_DIRS {
            assert!(paths.iter().any(|p| p.ends_with(dir)), "{dir} was never listed: {paths:?}");
        }
    }

    /// Bug this prevents: the directory listings overlap, so the error the user is shown
    /// would otherwise be whichever request the network happened to answer first — a message that
    /// changes between runs of the same command against the same broken instance. The triage runs
    /// in `WORKFLOW_DIRS` order, so the *first directory's* error is the one that survives.
    #[tokio::test]
    async fn a_concurrent_discovery_still_reports_the_first_directorys_error() {
        // `.gitea` is scope-shaped, `.github` is a 500. Whatever order they come back in, the
        // scope error is the one the user is told about.
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    "GET".parse().unwrap(),
                    "/api/v1/repos/o/r/contents/.gitea/workflows",
                    Canned::json(403, r#"{"message":"token does not have scope"}"#),
                )
                .fallback(Canned::json(500, r#"{"message":"boom"}"#)),
        );
        let e = discover(&api_for(fake.clone()), &RepoSlug::new("o", "r"), None).await.unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::InsufficientScope { .. }), "{e:?}");
        // Both are still asked for, concurrently: neither was cancelled by an early return, the
        // way `try_join!` would have cancelled it.
        let paths: Vec<String> = fake.calls().iter().map(|c| c.path.clone()).collect();
        for dir in WORKFLOW_DIRS {
            assert!(paths.iter().any(|p| p.ends_with(dir)), "{dir} was never listed: {paths:?}");
        }
        assert_eq!(fake.call_count(), WORKFLOW_DIRS.len(), "{paths:?}");

        // Swap the two failures over and the *other* error wins, which is what makes this a test
        // of position rather than of which error happens to look more interesting.
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    "GET".parse().unwrap(),
                    "/api/v1/repos/o/r/contents/.gitea/workflows",
                    Canned::json(500, r#"{"message":"boom"}"#),
                )
                .fallback(Canned::json(403, r#"{"message":"token does not have scope"}"#)),
        );
        let e = discover(&api_for(fake), &RepoSlug::new("o", "r"), None).await.unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::ServerError { .. }), "{e:?}");
    }

    /// Bug this prevents: one request per file and no more — `--limit` caps the *requests* by
    /// capping the slice this is given, and a concurrent read that fanned out over everything
    /// `discover` found would quietly undo that.
    ///
    /// The pairing is asserted alongside it, because the failure mode of getting the ordering
    /// wrong is a plausible-looking table with each row's `DISPATCH`/`RUNS-ON` columns taken from
    /// a different file. That half cannot fail here — `FakeTransport` resolves without ever
    /// returning `Pending`, so even `buffer_unordered` comes back in order (the same caveat
    /// `gitea_core::capabilities`' own concurrency test records) — and it is written down so
    /// that the pairing is at least stated where the code that must preserve it can be read.
    #[tokio::test]
    async fn every_workflow_file_is_read_once_and_the_bodies_stay_in_path_order() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    "GET".parse().unwrap(),
                    "/api/v1/repos/o/r/raw/.gitea/workflows/a.yml",
                    Canned::text(
                        200,
                        "name: A
on: push
",
                    ),
                )
                .on(
                    "GET".parse().unwrap(),
                    "/api/v1/repos/o/r/raw/.gitea/workflows/b.yml",
                    Canned::text(
                        200,
                        "name: B
on: push
",
                    ),
                )
                .on(
                    "GET".parse().unwrap(),
                    "/api/v1/repos/o/r/raw/.gitea/workflows/c.yml",
                    Canned::text(
                        200,
                        "name: C
on: push
",
                    ),
                ),
        );
        let entries: Vec<ContentsResponse> = ["a.yml", "b.yml", "c.yml"]
            .iter()
            .map(|n| ContentsResponse {
                name: (*n).to_owned(),
                path: format!(".gitea/workflows/{n}"),
                r#type: "file".to_owned(),
                ..Default::default()
            })
            .collect();

        let parsed = read_all(&api_for(fake.clone()), &RepoSlug::new("o", "r"), &entries, None)
            .await
            .unwrap();
        let names: Vec<String> =
            parsed.iter().zip(&entries).map(|(p, e)| p.display_name(&e.path)).collect();
        assert_eq!(names, ["A", "B", "C"], "the bodies came back paired with the wrong files");
        assert_eq!(fake.call_count(), entries.len());
    }

    /// Bug this prevents: every directory 404ing because the *repository* is gone, and the command
    /// cheerfully reporting "no workflows" — which sends the user looking for the wrong bug.
    #[tokio::test]
    async fn a_real_failure_is_not_reported_as_no_workflows() {
        let fake = Arc::new(
            FakeTransport::new().fallback(Canned::json(403, r#"{"message":"token has no scope"}"#)),
        );
        let e = discover(&api_for(fake), &RepoSlug::new("o", "r"), None).await.unwrap_err();
        // The classifier turns a scope-shaped 403 into `InsufficientScope`, which names the scope
        // to ask for — the point being that the error survives at all rather than being swallowed
        // into an empty list.
        assert!(matches!(e.kind(), ErrorKind::InsufficientScope { .. }), "{e:?}");
        assert_eq!(e.exit_code(), 4);
    }

    /// Dispatch takes the workflow *filename*, and a path is reduced to it. Bug this prevents:
    /// posting to `…/workflows/.gitea%2Fworkflows%2Fci.yml/dispatches`, which 404s.
    #[tokio::test]
    async fn dispatch_posts_to_the_filename_with_string_inputs() {
        let fake = Arc::new(FakeTransport::new().on(
            "POST".parse().unwrap(),
            "/api/v1/repos/o/r/actions/workflows/ci.yml/dispatches",
            Canned::json(
                200,
                r#"{"workflow_run_id":12,"html_url":"https://x/o/r/actions/runs/3"}"#,
            ),
        ));
        let api = api_for(fake.clone());
        let inputs =
            collect_inputs(&run_args(&["environment=staging"], &["verbose=true"], None)).unwrap();
        let body = gitea_model::CreateActionWorkflowDispatch {
            inputs: Some(inputs),
            r#ref: "main".into(),
        };
        let started = send_dispatch(
            &api,
            &RepoSlug::new("o", "r"),
            file_name(".gitea/workflows/ci.yml"),
            &body,
        )
        .await
        .unwrap();
        assert_eq!(started.workflow_run_id, 12);

        // Matched on path, not on `calls()[0]`: an assertion that depends on *arrival order* is
        // one concurrent request away from going flaky instead of failing honestly.
        let posted = fake
            .calls()
            .into_iter()
            .find(|c| c.path == "/api/v1/repos/o/r/actions/workflows/ci.yml/dispatches")
            .expect("the dispatch POST");
        // Without this the server answers 204 and the typed method fails to decode a success.
        assert!(posted.query.contains("return_run_details=true"), "{}", posted.query);
        let sent: Value = serde_json::from_slice(&posted.body.expect("a JSON body")).unwrap();
        // Every input is a string on the wire, `-F verbose=true` included: that is what
        // `CreateActionWorkflowDispatch.inputs` is, and a boolean here is rejected by the server.
        assert_eq!(sent["inputs"]["environment"], "staging");
        assert_eq!(sent["inputs"]["verbose"], "true");
        assert_eq!(sent["ref"], "main");
    }

    /// Bug this prevents: `enable`/`disable` hand-building a route the spec now has, and drifting
    /// from it — the generated method is the one kept in step with the vendored spec.
    #[tokio::test]
    async fn toggles_address_the_workflow_by_file_name() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    "PUT".parse().unwrap(),
                    "/api/v1/repos/o/r/actions/workflows/ci.yml/disable",
                    Canned::new(204),
                )
                .on(
                    "PUT".parse().unwrap(),
                    "/api/v1/repos/o/r/actions/workflows/ci.yml/enable",
                    Canned::new(204),
                ),
        );
        let api = api_for(fake.clone());
        api.workflow().disable("o", "r", "ci.yml").await.unwrap();
        api.workflow().enable("o", "r", "ci.yml").await.unwrap();
        assert_eq!(fake.call_count(), 2);
    }

    /// The STATE column must come from the Actions listing, keyed by file name, and must not take
    /// the command down with it when that listing cannot be read.
    #[tokio::test]
    async fn states_are_keyed_by_file_name_and_best_effort() {
        let fake = Arc::new(FakeTransport::new().on(
            "GET".parse().unwrap(),
            "/api/v1/repos/o/r/actions/workflows",
            Canned::json(
                200,
                r#"{"total_count":1,"workflows":[{"id":"ci.yml","name":"CI","state":"disabled_manually"}]}"#,
            ),
        ));
        let got = states(&api_for(fake), &RepoSlug::new("o", "r")).await;
        assert_eq!(got["ci.yml"], "disabled_manually");

        let fake = Arc::new(FakeTransport::new().fallback(Canned::json(500, r#"{"message":"x"}"#)));
        assert!(states(&api_for(fake), &RepoSlug::new("o", "r")).await.is_empty());
    }

    /// Bug this prevents: a display name with a slash (`Build / Deploy`) taken for a path, so
    /// `run list -W` read the runs of a file called ` Deploy` and listed nothing.
    #[test]
    fn only_the_extension_makes_a_workflow_argument_a_file() {
        for file in ["ci.yml", "ci.yaml", ".gitea/workflows/ci.yml"] {
            assert!(looks_like_file(file), "{file}");
        }
        for name in ["CI", "Build / Deploy", "CI/CD"] {
            assert!(!looks_like_file(name), "{name}");
        }
    }

    /// `--input -` is this build's spelling of `gh workflow run --json`, and it must agree with
    /// `gea api`'s field convention: `-f`/`-F` override the JSON object key by key.
    #[test]
    fn inputs_come_from_json_and_are_overridden_by_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("inputs.json");
        std::fs::write(&path, r#"{"environment":"production","count":3,"verbose":false}"#).unwrap();
        let args = run_args(&["environment=staging"], &[], Some(path.to_str().unwrap()));
        let inputs = collect_inputs(&args).unwrap();
        assert_eq!(inputs["environment"], "staging", "an explicit -f wins over --input");
        assert_eq!(inputs["count"], "3", "a JSON number becomes its string form");
        assert_eq!(inputs["verbose"], "false");
    }

    /// Bug this prevents: an array or object silently becoming `["a","b"]` in an input the
    /// workflow then reads as literal JSON.
    #[test]
    fn a_non_scalar_input_is_refused_with_the_reason() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.json");
        std::fs::write(&path, r#"{"tags":["a","b"]}"#).unwrap();
        let e = collect_inputs(&run_args(&[], &[], Some(path.to_str().unwrap()))).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("strings"), "{e}");

        let e = collect_inputs(&run_args(&["tags[]=a"], &[], None)).unwrap_err();
        assert!(e.to_string().contains("flat name"), "{e}");
    }

    /// A workflow with no `workflow_dispatch` cannot be started, and saying so beats the server's
    /// 404 — which is indistinguishable from a misspelled file name.
    #[test]
    fn a_workflow_without_dispatch_is_refused_before_the_request() {
        let parsed = yaml::parse("on: push\njobs:\n  a:\n    runs-on: docker\n");
        let e =
            check_inputs(&Term::piped(), &here(), &parsed, &BTreeMap::new(), "ci.yml").unwrap_err();
        assert!(e.to_string().contains("workflow_dispatch"), "{e}");
    }

    /// A required input that was not given is an error naming the flag to pass, before any
    /// request. Bug this prevents: starting a run that immediately fails on an empty input.
    #[test]
    fn a_missing_required_input_names_the_flag() {
        let parsed = yaml::parse(
            "on:\n  workflow_dispatch:\n    inputs:\n      environment:\n        required: true\n        type: choice\n        options:\n          - staging\n",
        );
        let e =
            check_inputs(&Term::piped(), &here(), &parsed, &BTreeMap::new(), "ci.yml").unwrap_err();
        assert!(e.to_string().contains("-f environment="), "{e}");
        assert!(e.to_string().contains("staging"), "{e}");

        let mut given = BTreeMap::new();
        given.insert("environment".to_owned(), "staging".to_owned());
        assert!(check_inputs(&Term::piped(), &here(), &parsed, &given, "ci.yml").is_ok());
        // An input the file does not declare is a warning, not a refusal: the scanner is
        // shallow, and being wrong here must not block a dispatch that would have worked.
        let mut odd = BTreeMap::new();
        odd.insert("environment".to_owned(), "staging".to_owned());
        odd.insert("typo".to_owned(), "1".to_owned());
        assert!(check_inputs(&Term::piped(), &here(), &parsed, &odd, "ci.yml").is_ok());
    }

    /// Bug this prevents: `check_inputs` reporting only the *first* missing required input, so a
    /// workflow wanting three of them costs three dispatches to discover — each one a request
    /// that ends in the same refusal. Every name must be in the one message.
    #[test]
    fn every_missing_required_input_is_named_at_once() {
        let parsed = yaml::parse(
            "on:\n  workflow_dispatch:\n    inputs:\n      environment:\n        required: true\n        type: choice\n        options:\n          - staging\n      version:\n        required: true\n      notes:\n        required: false\n",
        );
        let e =
            check_inputs(&Term::piped(), &here(), &parsed, &BTreeMap::new(), "ci.yml").unwrap_err();
        assert_eq!(e.exit_code(), 2);
        let text = e.to_string();
        assert!(text.contains("-f environment="), "{text}");
        assert!(text.contains("-f version="), "{text}");
        assert!(text.contains("staging"), "{text}");
        // An input that is not required must not be demanded.
        assert!(!text.contains("notes"), "{text}");

        // Give one of the two and only the other is still asked for.
        let mut given = BTreeMap::new();
        given.insert("environment".to_owned(), "staging".to_owned());
        let e = check_inputs(&Term::piped(), &here(), &parsed, &given, "ci.yml").unwrap_err();
        assert!(e.to_string().contains("-f version="), "{e}");
        assert!(!e.to_string().contains("-f environment="), "{e}");
    }

    /// Snapshot of `workflow list` in both modes.
    #[test]
    fn workflow_list_output_goldens() {
        use crate::output::Term;
        let entry = ContentsResponse {
            name: "ci.yml".to_owned(),
            path: ".gitea/workflows/ci.yml".to_owned(),
            sha: "abc123".to_owned(),
            html_url: "https://git.example.org/o/r/src/branch/main/.gitea/workflows/ci.yml"
                .to_owned(),
            r#type: "file".to_owned(),
            ..Default::default()
        };
        let parsed = yaml::parse(
            "name: CI\non:\n  push:\n  workflow_dispatch:\njobs:\n  build:\n    runs-on: docker\n",
        );
        let mut report = String::new();
        for (label, term, globals) in [
            ("human/tty", Term::tty(100), GlobalOpts::default()),
            ("human/piped", Term::piped(), GlobalOpts::default()),
            (
                "json/piped",
                Term::piped(),
                GlobalOpts {
                    json: Some("path,state,dispatch,runs_on".into()),
                    ..Default::default()
                },
            ),
        ] {
            let out = crate::cmd::support::testing::emitted(
                &globals,
                FieldTable::Local(WORKFLOW_FIELDS),
                &term,
                |e| {
                    e.list_value(
                        Value::Array(vec![as_json(&entry, &parsed, "active")]),
                        1,
                        Shown::truncated("workflows"),
                        |t| {
                            t.headers([
                                "NAME", "FILE", "STATE", "DISPATCH", "RUNS-ON", "EVENTS", "JOBS",
                            ]);
                            t.row([
                                Cell::name(parsed.display_name(&entry.path)),
                                Cell::name(entry.name.clone()),
                                Cell::name("active".to_owned()),
                                Cell::name("yes".to_owned()),
                                Cell::name(join(&parsed.runs_on)),
                                Cell::name(join(&parsed.events)),
                                Cell::name(join(&parsed.jobs)),
                            ]);
                        },
                    )
                },
            );
            report.push_str(&format!("== {label}\n{}", out));
        }
        insta::assert_snapshot!(report);
    }
}

#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use gitea_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const DIR: &str = r#"[{"name":"ci.yml","path":".gitea/workflows/ci.yml","type":"file","html_url":"https://forge.test/o/r/src/branch/main/.gitea/workflows/ci.yml"}]"#;
    const CI: &str = "name: CI\non:\n  push:\n  workflow_dispatch:\n    inputs:\n      env:\n        type: choice\n        options: [staging, prod]\njobs:\n  build:\n    runs-on: ubuntu-latest\n";
    const STATES: &str =
        r#"{"total_count":1,"workflows":[{"id":"ci.yml","name":"CI","state":"active"}]}"#;

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, the empty list, the text view,
    /// and the leaves that print no document.
    #[test]
    fn every_leaf_in_every_output_mode() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/repos/o/r/contents/.gitea/workflows",
            Canned::json(200, DIR),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/contents/.github/workflows",
            Canned::json(
                404,
                r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
            ),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/raw/.gitea/workflows/ci.yml",
            Canned::text(200, CI),
        );
        let fake =
            t::on(fake, "GET", "/api/v1/repos/o/r/actions/workflows", Canned::json(200, STATES));
        let fake =
            t::on(fake, "PUT", "/api/v1/repos/o/r/actions/workflows/ci.yml/disable", t::empty());
        let fake = t::on(
            fake,
            "POST",
            "/api/v1/repos/o/r/actions/workflows/ci.yml/dispatches",
            Canned::json(
                200,
                r#"{"workflow_run_id":77,"run_url":"https://forge.test/api/v1/repos/o/r/actions/runs/77","html_url":"https://forge.test/o/r/actions/runs/77"}"#,
            ),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/none/contents/.gitea/workflows",
            Canned::json(200, "[]"),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/none/contents/.github/workflows",
            Canned::json(200, "[]"),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/none/actions/workflows",
            Canned::json(200, r#"{"total_count":0,"workflows":[]}"#),
        );

        let runs: [&[&str]; 15] = [
            &["workflow", "list"],
            &["workflow", "list", "--json", "name,state"],
            &["workflow", "list", "--jq", ".[].path"],
            &["workflow", "list", "--json"],
            &["workflow", "list", "-R", "o/none"],
            &["workflow", "list", "-R", "o/none", "--json", "name"],
            &["workflow", "view", "ci.yml"],
            &["workflow", "view", "ci.yml", "--json", "name,dispatch"],
            &["workflow", "view", "ci.yml", "--yaml"],
            &["workflow", "view", "ci.yml", "--yaml", "--json"],
            &["workflow", "view", "ci.yml", "--yaml", "--jq", "."],
            &[
                "workflow",
                "run",
                "ci.yml",
                "--ref",
                "main",
                "-f",
                "env=prod",
                "--json",
                "workflow_run_id",
            ],
            &["workflow", "disable", "ci.yml"],
            &["workflow", "disable", "ci.yml", "--json"],
            &["workflow", "disable", "ci.yml", "--jq", "."],
        ];
        insta::assert_snapshot!(t::output_report(&runs, &Arc::new(fake), t::checkout));
    }
}
