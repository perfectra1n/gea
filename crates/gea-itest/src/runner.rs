//! A real Actions runner, so a run can actually *execute* rather than sit `queued` forever.
//!
//! Without this the suite can drive every part of the run lifecycle except the outcome: a run is
//! born `queued`, no job ever starts, there is no conclusion to read and no log to fetch. That
//! was a deliberate, documented limit of `live_actions.rs`, and it left the commands whose whole
//! job is to report an outcome — `run logs --failed`, `run watch --exit-status`, `run jobs`'
//! conclusions — tested only against `FakeTransport` fixtures we wrote ourselves.
//!
//! # The shape: `gitea/act_runner` in **host mode**
//!
//! [`Instance::attach_runner`] starts the official runner image as a sibling container. Its
//! labels are host-mode labels ([`HOST_LABEL`], `gea-itest:host`), which tell the runner to
//! execute steps *inside its own container* instead of starting a job container per job. That is
//! the entire reason this is cheap and portable:
//!
//! * **No Docker-in-Docker.** A `docker://` label would make the runner talk to a Docker daemon to
//!   start job images, which means mounting the host's socket into it (a privilege escalation we
//!   would be handing a test fixture) or running the `-dind` variant privileged. Host mode needs
//!   neither, so it works anywhere the Gitea container itself does.
//! * **No job images to pull.** The `ubuntu-latest` runner images are ~1 GB each; host mode pulls
//!   nothing beyond the runner itself (~46 MB).
//!
//! The price is the step environment: the runner image is Alpine with `bash`, `sh` (busybox) and
//! `git`, and **no `node`**, so `uses:` actions (checkout, setup-*) cannot run. Test workflows use
//! `run:` steps only. Measured on 0.6.1: with no `shell:` the runner picks
//! `bash --noprofile --norc -e -o pipefail {0}` because bash is present; [`RUN_SHELL`] pins `sh`
//! anyway so a future image without bash does not change what a test means.
//!
//! # How it reaches Gitea, and why `ROOT_URL` does not matter
//!
//! `GITEA_INSTANCE_URL` is the Gitea container's **own** address on the Docker network,
//! `http://<container_ip>:3000`, not [`Instance::base_url`]. `base_url` is the host-published
//! port, which a sibling container cannot reach — and which is also what Gitea's `ROOT_URL` says,
//! so the obvious worry is that Gitea hands the runner URLs built from it. Measured: it does not
//! matter for anything a host-mode `run:` step does. The runner fetches tasks, reports state and
//! uploads logs through the Connect service at `GITEA_INSTANCE_URL` and nowhere else — its log
//! line reads `task 1 repo is geatest/r1 https://github.com http://172.17.0.2:3000` — and every
//! log a job printed was downloadable afterwards. What *would* break is a step that follows a
//! server-supplied URL, such as `actions/checkout` cloning `${{ github.server_url }}`; that cannot
//! run here anyway (no `node`), and a test that needs the repository contents can `git clone`
//! `http://<ip>:3000/...` itself.
//!
//! # Why one shared runner per process, and `attach_runner` as the building block
//!
//! [`shared_runner`] (and [`runner_or_skip!`](crate::runner_or_skip)) start one runner per test
//! binary against the one [`shared`](crate::shared) instance, with [`HOST_LABEL`]. That mirrors the
//! instance's own model for the same reason — startup is paid once — and for one more that is
//! specific to runners: **any runner carrying a label will take any job asking for it.** If two
//! tests each attached their own `gea-itest` runner, test A's job could be claimed by test B's
//! runner, and when test B finished and dropped its guard, A's job would die mid-step and conclude
//! `failure` for a reason that has nothing to do with A. A single runner that lives as long as the
//! process cannot be pulled out from under anybody.
//!
//! [`Instance::attach_runner`] stays public for a test that genuinely needs a runner of its own;
//! it should then give it a label nobody else uses. Tests take turns on the shared runner (see
//! [`shared_runner`]); the config raises `capacity` to [`CAPACITY`] so one test's jobs run side
//! by side.
//!
//! # Unavailability is a skip, and only unavailability
//!
//! `Err` from [`Instance::attach_runner`] means "no runner could be had here": the image could
//! not be pulled, the container exited, or it never reported in within [`ONLINE_TIMEOUT`]. The
//! [`runner_or_skip!`](crate::runner_or_skip) macro turns that into the harness's usual skip —
//! printed on stdout, recorded as nothing covered, and a **panic under `GEA_ITEST_REQUIRE`**, which
//! `cargo xtask itest` sets unless `--allow-skip`. A server misbehaving (it refuses to mint a
//! registration token) is a test failure instead, and panics, exactly as
//! [`Instance::register_runner`] does.
//!
//! # Measured on the pinned versions (Gitea 1.27.3, act_runner 0.6.1, warm image cache)
//!
//! * Runner listed `online` ~1–2 s after the container starts.
//! * A push-triggered two-job workflow (`echo`, `exit 1`) is `completed` ~3 s after the push.
//! * The registration-token route is **POST** `admin/actions/runners/registration-token`; a GET
//!   on the same path is routed to "runner by id" and answers 404 "runner with id 0".
//! * A same-repository pull request triggers **two** runs for the head commit: `push` (with
//!   `head_branch` = the branch) when the branch is pushed, and `pull_request` when the PR opens.
//!   The `pull_request` run has **no `head_branch` key at all** in the API reply (nor do its jobs),
//!   `?branch=` does not find it, and `?head_sha=` and `?event=pull_request` do. Both runs carry
//!   the PR in `pull_requests`. The step sees `GITHUB_REF=refs/pull/<n>/head`,
//!   `GITHUB_HEAD_REF=<branch>`, and the commit status contexts are
//!   `CI / ok (push)` and `CI / ok (pull_request)`.
//! * A run's `conclusion` key is **absent** (not empty) until the run completes.
//! * The run log of a step contains the step's *command text* as well as its output, so a marker
//!   written literally in a `run:` line is in the log even if the step never printed it — see
//!   [`echo_unseen`].

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use testcontainers::runners::SyncRunner;
use testcontainers::{Container, GenericImage, ImageExt};

use crate::{
    GITEA_PORT, Instance, KEEP_LABEL, LABEL, PID_LABEL, TestRepo, daemon_unreachable, split_image,
};

/// The runner release these tests target. Pinned for the same reason as
/// [`GITEA_IMAGE`](crate::GITEA_IMAGE): a floating tag would let a runner release change what a
/// test means with no commit here to show for it. Override with `GEA_ITEST_RUNNER_IMAGE`.
pub const ACT_RUNNER_IMAGE: &str = "docker.io/gitea/act_runner:0.6.1";

/// What a test workflow puts in `runs-on:`. The label a runner offers is this plus a scheme —
/// see [`HOST_LABEL`].
pub const RUNS_ON: &str = "gea-itest";

/// The label the shared runner registers with: [`RUNS_ON`], executed in host mode.
///
/// `name:host` is act_runner's syntax for "run jobs with this label directly in the runner's own
/// environment". Gitea stores and lists only the name part (`gea-itest`), which is what a
/// workflow's `runs-on` is matched against.
pub const HOST_LABEL: &str = "gea-itest:host";

/// The shell test workflows pin in `defaults.run.shell`. See the module docs for why it is
/// pinned even though the image's default (bash) would also work.
pub const RUN_SHELL: &str = "sh";

/// How long a started runner has to be listed as online. Measured at ~1–2 s warm; the rest is
/// for a cold `docker pull` of a 46 MB image, which happens before this clock starts anyway, and
/// for `run.sh`'s own registration retry (5 s between attempts). Well inside nextest's 180 s
/// per-test kill, so the failure is this module's diagnosis and not an anonymous timeout.
pub const ONLINE_TIMEOUT: Duration = Duration::from_secs(60);

/// Jobs one runner executes at once. act_runner's default is 1, which would run one test's jobs
/// (an `ok` and a `bad`, say) one after the other; host-mode jobs here are a few `echo`s, so
/// parallelism is free. Tests themselves take turns: see [`shared_runner`].
pub const CAPACITY: u32 = 8;

/// The runner image, honouring `GEA_ITEST_RUNNER_IMAGE`.
fn runner_image() -> String {
    std::env::var("GEA_ITEST_RUNNER_IMAGE").unwrap_or_else(|_| ACT_RUNNER_IMAGE.to_owned())
}

/// act_runner's config, written into the container as `CONFIG_FILE`.
///
/// * `capacity` — see [`CAPACITY`].
/// * `cache.enabled: false` — the cache server binds a port and advertises an address to jobs;
///   no test uses `actions/cache` (it cannot: no `node`), so it would be a moving part for nothing.
/// * `fetch_interval: 1s` — the default 2s, backing off to 5s, is most of a test's wall time when
///   the job itself takes milliseconds.
/// * `timeout: 10m` — a job that hangs should fail the run long before the 3h default, and well
///   after anything a test workflow legitimately does.
/// * **No `labels:` key.** When present it overrides what the runner registered with, at daemon
///   start; absent, the labels come from registration (`GITEA_RUNNER_LABELS`), so the caller's
///   `labels` argument is the one source of truth.
fn config_yaml() -> String {
    format!(
        "log:\n  level: info\n\
         runner:\n  file: .runner\n  capacity: {CAPACITY}\n  timeout: 10m\n  \
         fetch_timeout: 5s\n  fetch_interval: 1s\n  fetch_interval_max: 2s\n  \
         log_report_interval: 1s\n  state_report_interval: 1s\n\
         cache:\n  enabled: false\n"
    )
}

/// A running act_runner, registered against an [`Instance`].
///
/// Dropping it removes the container and then deletes the runner's record from Gitea, so a later
/// listing does not accumulate dead `offline` runners. The shared runner in [`shared_runner`] is
/// never dropped (it lives in a `OnceLock`, like the shared instance) and is collected by
/// [`reap_stale`](crate::reap_stale) on the next run, which finds it by the same labels.
pub struct RunnerGuard<'a> {
    inst: &'a Instance,
    /// The name it registered under, unique per process.
    pub name: String,
    /// Gitea's id for it, as found in the admin listing.
    pub id: i64,
    /// The labels it registered with, scheme included (e.g. `gea-itest:host`).
    pub labels: Vec<String>,
    container: Option<Container<GenericImage>>,
    keep: bool,
}

// Hand-written for the same reason as `Instance`'s: `Container`'s `Debug` calls the daemon.
impl std::fmt::Debug for RunnerGuard<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunnerGuard")
            .field("name", &self.name)
            .field("id", &self.id)
            .field("labels", &self.labels)
            .field("container", &self.container.as_ref().map(|c| c.id().to_owned()))
            .finish_non_exhaustive()
    }
}

impl RunnerGuard<'_> {
    /// The runner container's recent output, for a failure message.
    pub fn logs(&self) -> String {
        self.container.as_ref().map(container_logs).unwrap_or_default()
    }
}

impl Drop for RunnerGuard<'_> {
    fn drop(&mut self) {
        let Some(container) = self.container.take() else { return };
        if self.keep {
            eprintln!("GEA_ITEST_KEEP set: leaving runner {} ({})", self.name, container.id());
            std::mem::forget(container);
            return;
        }
        // Container first, so it is not polling for work while its record disappears.
        drop(container);
        let _ = self.inst.api("DELETE", &format!("admin/actions/runners/{}", self.id), None);
    }
}

fn container_logs(container: &Container<GenericImage>) -> String {
    let out = container.stdout_to_vec().unwrap_or_default();
    let err = container.stderr_to_vec().unwrap_or_default();
    let all = format!("{}{}", String::from_utf8_lossy(&out), String::from_utf8_lossy(&err));
    let lines: Vec<&str> = all.lines().collect();
    lines[lines.len().saturating_sub(40)..].join("\n")
}

impl Instance {
    /// Start an act_runner registered against this instance, offering `labels`, and wait until
    /// Gitea lists it online.
    ///
    /// `labels` are act_runner label specs, e.g. [`HOST_LABEL`]. Prefer [`shared_runner`] unless
    /// the test needs a runner of its own — and then give it a label no other test asks for; the
    /// module docs explain what goes wrong otherwise.
    ///
    /// `Err` means **no runner is available here**, and is meant to become a skip (see
    /// [`runner_or_skip!`](crate::runner_or_skip)): the image could not be pulled, the container
    /// died, or it never came online. The message carries the runner's logs. A server that
    /// refuses to mint a registration token is not "unavailable" but broken, and panics.
    ///
    /// Only for an instance this harness started: the runner reaches Gitea at the container's own
    /// address, which an instance attached through `GEA_TEST_HOST` does not have.
    pub fn attach_runner(&self, labels: &[&str]) -> Result<RunnerGuard<'_>, String> {
        let Some(ip) = self.container_ip() else {
            return Err("this instance was not started by the harness (GEA_TEST_HOST), so there \
                        is no container address for a runner to reach it at; attach your own \
                        runner offering `gea-itest` to that instance instead"
                .to_owned());
        };
        if labels.is_empty() || labels.iter().any(|l| l.contains([',', ' '])) {
            // `run.sh` splices GITEA_RUNNER_LABELS into a command line unquoted.
            panic!("runner labels must be non-empty and free of commas and spaces: {labels:?}");
        }

        let (code, body) = self.api("POST", "admin/actions/runners/registration-token", None);
        assert!(
            (200..300).contains(&code),
            "could not mint an instance registration token: HTTP {code}: {body}"
        );
        let token = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| v["token"].as_str().map(str::to_owned))
            .unwrap_or_else(|| panic!("the registration-token reply names no token: {body}"));

        static N: AtomicU32 = AtomicU32::new(0);
        let name =
            format!("{LABEL}-runner-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed));
        let keep = std::env::var_os("GEA_ITEST_KEEP").is_some();
        let (image, tag) = split_image(&runner_image());
        let request = GenericImage::new(image, tag)
            .with_container_name(&name)
            .with_label(LABEL, "1")
            .with_label(PID_LABEL, std::process::id().to_string())
            .with_label(KEEP_LABEL, if keep { "1" } else { "" })
            .with_env_var("GITEA_INSTANCE_URL", format!("http://{ip}:{GITEA_PORT}"))
            .with_env_var("GITEA_RUNNER_REGISTRATION_TOKEN", token)
            .with_env_var("GITEA_RUNNER_NAME", &name)
            .with_env_var("GITEA_RUNNER_LABELS", labels.join(","))
            .with_env_var("CONFIG_FILE", "/config.yaml")
            .with_copy_to("/config.yaml", config_yaml().into_bytes());

        let started = Instant::now();
        let container = request.start().map_err(|e| {
            let daemon = daemon_unreachable().map(|w| format!(" ({w})")).unwrap_or_default();
            format!("could not start the runner container from {}: {e}{daemon}", runner_image())
        })?;

        let mut guard = RunnerGuard {
            inst: self,
            name,
            id: 0,
            labels: labels.iter().map(|s| (*s).to_owned()).collect(),
            container: Some(container),
            keep,
        };
        guard.id = self.wait_runner_online(&guard, started)?;
        Ok(guard)
    }

    /// Poll the admin runner listing until `guard` is there and not `offline`, returning its id.
    ///
    /// "Not offline" rather than "== online": the listing's status is derived from the runner's
    /// last contact and whether it is running a task, and a runner that came up and immediately
    /// claimed a job is every bit as available as one that is idle.
    fn wait_runner_online(&self, guard: &RunnerGuard<'_>, started: Instant) -> Result<i64, String> {
        let mut last = String::from("not yet listed");
        while started.elapsed() < ONLINE_TIMEOUT {
            let (code, body) = self.api("GET", "admin/actions/runners?limit=50", None);
            if (200..300).contains(&code) {
                let v: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
                let mine = v["runners"]
                    .as_array()
                    .and_then(|rs| rs.iter().find(|r| r["name"] == guard.name.as_str()));
                if let Some(r) = mine {
                    let status = r["status"].as_str().unwrap_or("?").to_owned();
                    if status != "offline"
                        && let Some(id) = r["id"].as_i64()
                    {
                        return Ok(id);
                    }
                    last = format!("listed, status {status}");
                }
            } else {
                last = format!("the admin runner listing answered HTTP {code}: {body}");
            }
            let running = guard.container.as_ref().is_some_and(|c| c.is_running().unwrap_or(false));
            if !running {
                return Err(format!(
                    "the runner container {} exited after {:?} ({last}). Its logs:\n{}",
                    guard.name,
                    started.elapsed(),
                    guard.logs()
                ));
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        Err(format!(
            "runner {} did not come online within {ONLINE_TIMEOUT:?} ({last}). It was told to \
             reach Gitea at the container's own address; if its logs below show connection \
             errors, the two containers are not on a network they share. Its logs:\n{}",
            guard.name,
            guard.logs()
        ))
    }
}

/// One host-mode runner offering [`HOST_LABEL`], shared by every test in this binary, attached to
/// the [`shared`](crate::shared) instance. See the module docs for why sharing is the safe default.
///
/// `Err` is the unavailability reason, remembered: a second test in the same binary gets the
/// same answer without paying a second 60 s timeout.
///
/// # One test at a time on it
///
/// Getting it also takes this process's Actions lease, held by the calling test's thread until
/// that thread ends (libtest gives every test its own), so tests that run jobs run one after
/// another. With the runner shared, a test's wait for its own job otherwise depended on how many
/// other tests' jobs were ahead of it: on a loaded CI machine the single runner was busy with a
/// dozen of them, and a bounded wait ran out before it got to the job — a failure that said
/// nothing about gea. Held this way, a test's jobs are the only ones on the runner, and every
/// wait measures that test alone. A thread that already holds the lease (one test asking twice,
/// or `--test-threads=1` running every test on one thread) keeps it rather than deadlocking.
pub fn shared_runner(inst: &'static Instance) -> Result<&'static RunnerGuard<'static>, String> {
    static SHARED: OnceLock<Result<RunnerGuard<'static>, String>> = OnceLock::new();
    let runner = SHARED.get_or_init(|| inst.attach_runner(&[HOST_LABEL])).as_ref();
    let runner = runner.map_err(Clone::clone)?;
    take_actions_lease();
    Ok(runner)
}

/// Whether [`TestRepo::wait_for_runs_completed`] stops waiting: `idle` (time with no run in
/// progress) has used up `timeout`, or the whole wait has run past the hard cap, which is
/// [`JOB_HARD_LIMIT`] or `timeout` if that is longer — a caller's longer timeout is never cut
/// short by the cap.
fn gave_up(idle: Duration, elapsed: Duration, timeout: Duration) -> bool {
    idle >= timeout || elapsed >= timeout.max(JOB_HARD_LIMIT)
}

/// Whether a run in API status `status` stops the idle clock of
/// [`TestRepo::wait_for_runs_completed`]: only a run a runner is executing. `queued`, `waiting`,
/// `requested` and `pending` wait for a runner, and count.
fn pauses_the_clock(status: Option<&str>) -> bool {
    status == Some("in_progress")
}

/// The lock behind [`shared_runner`]'s one-test-at-a-time rule.
static ACTIONS: std::sync::Mutex<()> = std::sync::Mutex::new(());

thread_local! {
    /// This thread's hold on [`ACTIONS`], released when the thread ends — which, for a test, is
    /// when the test does, passed or panicked (a panic has unwound by then, so nothing is
    /// poisoned; a poisoned lock is recovered anyway, since `()` cannot be left half-written).
    static LEASE: std::cell::RefCell<Option<std::sync::MutexGuard<'static, ()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Take [`ACTIONS`] for the calling thread, unless it holds it already.
fn take_actions_lease() {
    LEASE.with(|lease| {
        let mut lease = lease.borrow_mut();
        if lease.is_none() {
            *lease = Some(ACTIONS.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
        }
    });
}

/// How long a run may stay in progress before a wait gives up on it regardless (unless the
/// caller's own timeout is longer): the runner's own job `timeout` (see [`config_yaml`]) and a
/// minute for it to report. Not a test's
/// budget — a run that is moving is waited for — only the bound that keeps `cargo test`, which
/// has no timeout of its own, from waiting forever on a runner that died.
pub const JOB_HARD_LIMIT: Duration = Duration::from_secs(11 * 60);

/// How long a test waits for what the server and the runner do on their own once a run's state
/// has moved: a run created for a push, its job taken up, its logs uploaded, a cancellation or a
/// rerun carried out, the commit's statuses written. All of it goes through Gitea's queues and
/// the runner's polling, which a loaded machine runs late; measured at seconds on an idle one.
///
/// Not a budget: every wait polls for the condition itself and returns the moment it holds. It
/// is only the bound at which a server that never gets there fails the test, with what was seen,
/// rather than leaving `cargo test`, which has no clock of its own, waiting for ever.
pub const SETTLE_DEADLINE: Duration = Duration::from_secs(5 * 60);

/// Get the [`shared_runner`] for `inst`, or skip the test — the runner's counterpart of
/// [`instance_or_skip!`](crate::instance_or_skip), with the same contract: the skip is printed on
/// stdout, and **`GEA_ITEST_REQUIRE` turns it into a panic**, so `cargo xtask itest` cannot go
/// green over a suite whose runner never started. Put it before `cover!`.
#[macro_export]
macro_rules! runner_or_skip {
    ($inst:expr) => {
        match $crate::runner::shared_runner($inst) {
            Ok(r) => r,
            Err(reason) => {
                let msg = format!(
                    "no Actions runner available: {reason}\n\
                     Make the image {} pullable (or set GEA_ITEST_RUNNER_IMAGE), or run with \
                     --allow-skip to accept skipping the tests that need jobs to execute.",
                    $crate::runner::ACT_RUNNER_IMAGE
                );
                if ::std::env::var_os("GEA_ITEST_REQUIRE").is_some() {
                    panic!("GEA_ITEST_REQUIRE is set but {msg}");
                }
                println!("SKIPPED ({}): {msg}", ::std::module_path!());
                eprintln!("SKIPPED: {msg}");
                return;
            }
        }
    };
}

// ------------------------------------------------------------------------- workflow helpers

/// A workflow file for the host-mode runner: `on:` is spliced in verbatim, and each `(job, script)`
/// becomes a job on [`RUNS_ON`] with one `run:` step holding `script` as a block scalar.
///
/// `defaults.run.shell` is pinned to [`RUN_SHELL`]. `on` is YAML for the `on:` value, e.g.
/// `"[push]"`, `"[push, pull_request]"`, or `"\n  workflow_dispatch:"`.
///
/// ```
/// let yaml = gea_itest::runner::workflow_yaml("[push]", &[("ok", "echo fine"), ("bad", "exit 1")]);
/// assert!(yaml.contains("runs-on: gea-itest"));
/// ```
pub fn workflow_yaml(on: &str, jobs: &[(&str, &str)]) -> String {
    let mut y = format!("name: CI\non: {on}\ndefaults:\n  run:\n    shell: {RUN_SHELL}\njobs:\n");
    for (name, script) in jobs {
        y.push_str(&format!("  {name}:\n    runs-on: {RUNS_ON}\n    steps:\n      - run: |\n"));
        for line in script.lines() {
            if line == NEXT_STEP {
                y.push_str("      - run: |\n");
            } else {
                y.push_str(&format!("          {line}\n"));
            }
        }
    }
    y
}

/// A line of a [`workflow_yaml`] script that ends one step and starts the next.
pub const NEXT_STEP: &str = "--- next step ---";

/// A job's script that prints `marker` ([`echo_unseen`]) and then fails, as two steps: the
/// marker from a step that succeeds, then `exit 1` alone.
///
/// Never the two in one step: act_runner can drop the last output of a step that exits non-zero
/// (seen: a failing job's log with no line from its `printf`, where the passing job's identical
/// step had one), so a test waiting for that marker would wait on a flush race.
pub fn fail_after(marker: &str) -> String {
    format!("{}\n{NEXT_STEP}\nexit 1", echo_unseen(marker))
}

/// A marker unique to this process and call, for asserting that a job's output (and only that
/// job's) reached a log.
pub fn unique_marker(tag: &str) -> String {
    static N: AtomicU32 = AtomicU32::new(0);
    format!("gea-marker-{tag}-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed))
}

/// A shell line that prints `marker` without `marker` appearing in the line itself.
///
/// The job log carries each step's command text as well as its output (measured: the
/// `::group::Run echo ...` header and a `Wrote command ... to 'workflow/0.sh'` line), so
/// `echo MARKER` would put `MARKER` in the log even if the step never ran its echo. Printing it in
/// two halves means the joined marker can only be in the log because the shell printed it.
pub fn echo_unseen(marker: &str) -> String {
    let mid = marker.len() / 2;
    let (a, b) = marker.split_at(mid);
    format!("printf '%s%s\\n' '{a}' '{b}'")
}

impl TestRepo<'_> {
    /// Wait until every one of `markers` is in some job log of run `run` (the raw API's
    /// `actions/jobs/{id}/logs`), or `timeout` passes.
    ///
    /// A run reads `completed` before its logs are all on the server: the runner uploads them
    /// after it reports the steps' results, so a log read the moment the run completes can lack
    /// the last lines. A test asserting on a log waits for the lines it asserts on, here, out of
    /// band, rather than on the clock.
    pub fn wait_for_logs(
        &self,
        run: &str,
        markers: &[&str],
        timeout: Duration,
    ) -> Result<(), String> {
        let started = Instant::now();
        loop {
            let (code, body) = self.api("GET", &format!("actions/runs/{run}/jobs"), None);
            let mut logs = String::new();
            if code == 200 {
                let v: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
                for job in v["jobs"].as_array().cloned().unwrap_or_default() {
                    let id = job["id"].to_string();
                    let (code, log) = self.api("GET", &format!("actions/jobs/{id}/logs"), None);
                    if code == 200 {
                        logs.push_str(&log);
                    }
                }
            }
            if markers.iter().all(|m| logs.contains(m)) {
                return Ok(());
            }
            if started.elapsed() > timeout {
                let missing: Vec<&&str> = markers.iter().filter(|m| !logs.contains(**m)).collect();
                return Err(format!("run {run}'s logs never held {missing:?}; they held:\n{logs}"));
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    /// Wait until at least `at_least` Actions runs exist for `sha` and every one of them is
    /// `completed`, returning them (the API's run objects, newest first).
    ///
    /// Through the raw API with `?head_sha=`, which — measured — finds `pull_request` runs too,
    /// where `?branch=` does not (they carry no `head_branch`). `at_least` is needed because runs
    /// are created asynchronously after a push: "all runs for this commit are complete" is
    /// vacuously true for the moment before the first one exists.
    ///
    /// `Err` on timeout describes what was seen, so the failure says whether the runs never
    /// appeared (the workflow did not trigger) or appeared and never finished (no runner took
    /// them).
    ///
    /// `timeout` bounds the time no job is running: before the server has created the runs,
    /// while they wait for the runner, or when they are all finished and still fewer than
    /// `at_least`. Only while a run is in progress is the clock paused ([`pauses_the_clock`]): a
    /// job the runner is executing is waited for, up to [`JOB_HARD_LIMIT`], while a queued one
    /// that no runner picks up — a dead runner — still fails the test within `timeout`. Tests
    /// take turns on the runner ([`shared_runner`]), so a queued run is never waiting on another
    /// test's jobs.
    pub fn wait_for_runs_completed(
        &self,
        sha: &str,
        at_least: usize,
        timeout: Duration,
    ) -> Result<Vec<serde_json::Value>, String> {
        let started = Instant::now();
        let mut idle = Duration::ZERO;
        let mut last = Instant::now();
        loop {
            let (code, body) = self.api("GET", &format!("actions/runs?head_sha={sha}"), None);
            let mut moving = false;
            let seen;
            if code == 200 {
                let v: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
                let runs = v["workflow_runs"].as_array().cloned().unwrap_or_default();
                seen = runs
                    .iter()
                    .map(|r| format!("#{} {} {}", r["id"], r["event"], r["status"]))
                    .collect::<Vec<_>>()
                    .join(", ");
                if runs.len() >= at_least && runs.iter().all(|r| r["status"] == "completed") {
                    return Ok(runs);
                }
                moving = runs.iter().any(|r| pauses_the_clock(r["status"].as_str()));
            } else {
                seen = format!("HTTP {code}: {body}");
            }
            let now = Instant::now();
            if !moving {
                idle += now - last;
            }
            last = now;
            if gave_up(idle, started.elapsed(), timeout) {
                return Err(format!(
                    "after {:?} ({idle:?} of it with no run in progress), {} still did \
                     not have {at_least} completed run(s) for {sha}: [{seen}]",
                    started.elapsed(),
                    self.slug()
                ));
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The hard cap never undercuts a caller's own, longer, timeout.
    #[test]
    fn the_hard_cap_is_the_longer_of_the_two() {
        let long = JOB_HARD_LIMIT * 2;
        let past_cap = JOB_HARD_LIMIT + Duration::from_secs(1);
        assert!(!gave_up(Duration::ZERO, past_cap, long), "a longer timeout is honoured");
        assert!(gave_up(Duration::ZERO, long, long));
        let short = Duration::from_secs(90);
        assert!(gave_up(Duration::ZERO, past_cap, short), "the cap ends a run that never ends");
        assert!(gave_up(short, Duration::from_secs(100), short), "idle time runs out");
        assert!(!gave_up(Duration::from_secs(10), Duration::from_secs(100), short));
    }

    /// Bug this prevents: a dead runner's queued run pausing the wait's clock, so the test hung
    /// until the hard limit instead of failing within its timeout.
    #[test]
    fn only_a_run_in_progress_pauses_the_wait() {
        assert!(pauses_the_clock(Some("in_progress")));
        for status in ["queued", "waiting", "requested", "pending", "completed"] {
            assert!(!pauses_the_clock(Some(status)), "{status}");
        }
        assert!(!pauses_the_clock(None));
    }

    /// The YAML is assembled by hand, so the one thing worth pinning without Docker is that it is
    /// shaped the way the runner reads it: job under `jobs`, the step's script indented under a
    /// block scalar, and the host-mode label's *name* (not the `:host` spec) in `runs-on`.
    #[test]
    fn a_built_workflow_targets_the_host_label_by_name_with_the_pinned_shell() {
        let y = workflow_yaml("[push]", &[("ok", "echo a\necho b"), ("bad", "exit 1")]);
        assert!(y.contains("on: [push]\n"), "{y}");
        assert!(y.contains("    shell: sh\n"), "{y}");
        assert!(y.contains("  ok:\n    runs-on: gea-itest\n"), "{y}");
        assert!(y.contains("      - run: |\n          echo a\n          echo b\n"), "{y}");
        assert!(y.contains("  bad:\n"), "{y}");
        assert!(!y.contains(":host"), "runs-on names the label, not the spec: {y}");
    }

    /// Bug this prevents: a failing job's marker missing from its log, so a test waited for a
    /// line that never came. act_runner can drop the last output of a step that exits non-zero,
    /// so a marker printed by the failing step itself is a race. The marker is printed by a step
    /// that succeeds, and the failure is a step of its own after it.
    #[test]
    fn a_failing_jobs_marker_is_printed_by_a_step_that_succeeds() {
        let y = workflow_yaml("[push]", &[("bad", &fail_after("m-k"))]);
        let steps: Vec<&str> = y.split("      - run: |\n").skip(1).collect();
        assert_eq!(steps.len(), 2, "{y}");
        assert!(steps[0].contains("printf") && !steps[0].contains("exit 1"), "{y}");
        assert_eq!(steps[1].trim(), "exit 1", "{y}");
    }

    #[test]
    fn an_unseen_echo_never_contains_the_marker_it_prints() {
        let m = unique_marker("x");
        let line = echo_unseen(&m);
        assert!(!line.contains(&m), "{line}");
        let out = gea_testenv::command("sh").args(["-c", &line]).output().expect("sh runs");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), m);
    }
}
