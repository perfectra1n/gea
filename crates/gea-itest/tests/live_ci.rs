//! `gea ci` (and the run/job references and hints it brought to `gea run` and `gea pr checks`)
//! driven against runs that really executed.
//!
//! Every test here pushes a workflow to a repository of its own, lets the shared host-mode
//! act_runner (see `gea_itest::runner`) execute it, and then asserts on what a user would see.
//! The waits are done out of band, through the API, so a test does not depend on the command it
//! is testing to know when to start looking.
//!
//! Exit codes are asserted exactly, because they are the interface a script reads: 0 passed,
//! 1 failed (`CiFailed`), 2 usage, 8 still running (`CiPending`) or no run ever appeared
//! (`CiNoRuns`).
//!
//! Job logs contain each step's command text as well as its output, so the markers asserted on
//! are printed in two halves (`echo_unseen`): a marker in the log proves the step ran, not merely
//! that the log quoted the script.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use gea_itest::runner::{SETTLE_DEADLINE, echo_unseen, fail_after, unique_marker, workflow_yaml};
use gea_itest::{
    Instance, TestRepo, commit_and_push, cover, git, instance_or_skip, runner_or_skip,
};
use serde_json::Value;

/// Measured at ~3 s from push to `completed` on a warm runner; the rest is headroom for a loaded
/// machine, kept under nextest's per-test kill so a stuck run fails here with what was seen.
const RUN_DEADLINE: Duration = Duration::from_secs(90);

/// A repository with one workflow pushed to `branch`, and a checkout of it.
struct Pushed {
    repo: TestRepo<'static>,
    /// Holds the checkout alive.
    _dir: tempfile::TempDir,
    clone: PathBuf,
    branch: String,
    sha: String,
}

impl Pushed {
    fn new(
        inst: &'static Instance,
        prefix: &str,
        branch: &str,
        on: &str,
        jobs: &[(&str, &str)],
    ) -> Self {
        let repo = TestRepo::create_initialized(inst, prefix);
        let dir = tempfile::tempdir().expect("a scratch directory");
        let clone = dir.path().join("clone");
        repo.clone_to(&clone);
        std::fs::create_dir_all(clone.join(".github/workflows")).expect("create the workflow dir");
        commit_and_push(
            &clone,
            branch,
            ".github/workflows/ci.yml",
            &workflow_yaml(on, jobs),
            "Add CI",
        );
        let sha = git(&clone, &["rev-parse", "HEAD"]).trim().to_owned();
        Self { repo, _dir: dir, clone, branch: branch.to_owned(), sha }
    }

    fn slug(&self) -> String {
        self.repo.slug()
    }

    /// Wait for `at_least` runs on the pushed commit to complete, panicking with the runner's
    /// logs when they do not.
    fn wait(&self, at_least: usize, runner: &gea_itest::runner::RunnerGuard<'_>) -> Vec<Value> {
        self.repo
            .wait_for_runs_completed(&self.sha, at_least, RUN_DEADLINE)
            .unwrap_or_else(|e| panic!("{e}\nrunner logs:\n{}", runner.logs()))
    }

    /// Wait for what finished runs leave behind after the runs themselves read `completed`,
    /// which Gitea writes from queues: the pushed commit's statuses, one per job, all settled (not
    /// `pending`), which `pr checks` reads, and every one of `markers` in one of `runs`' job logs,
    /// which `ci logs` and `run logs` print. Panics with what it last saw, and the runner's logs,
    /// when either never comes.
    fn settled(
        &self,
        runs: &[Value],
        markers: &[&str],
        runner: &gea_itest::runner::RunnerGuard<'_>,
    ) {
        let jobs: usize = runs.iter().map(|run| self.jobs(id_of(run)).len()).sum();
        let mut seen = String::new();
        let statuses = gea_itest::eventually(SETTLE_DEADLINE, || {
            let (code, body) = self.repo.api("GET", &format!("commits/{}/status", self.sha), None);
            let v: Value = serde_json::from_str(&body).unwrap_or_default();
            let all = v["statuses"].as_array().cloned().unwrap_or_default();
            seen = format!("HTTP {code}: {body}");
            (code == 200 && all.len() >= jobs && all.iter().all(|s| s["status"] != "pending"))
                .then_some(())
        });
        assert!(
            statuses.is_some(),
            "the statuses of {} never settled; last seen: {seen}\nrunner logs:\n{}",
            self.sha,
            runner.logs()
        );
        let mut missing: Vec<&str> = markers.to_vec();
        let logged = gea_itest::eventually(SETTLE_DEADLINE, || {
            let logs: Vec<String> = runs
                .iter()
                .flat_map(|run| self.jobs(id_of(run)))
                .filter_map(|job| {
                    let (code, log) =
                        self.repo.api("GET", &format!("actions/jobs/{}/logs", job["id"]), None);
                    (code == 200).then_some(log)
                })
                .collect();
            missing = markers
                .iter()
                .copied()
                .filter(|m| !logs.iter().any(|log| log.contains(m)))
                .collect();
            missing.is_empty().then_some(())
        });
        assert!(
            logged.is_some(),
            "no job log of {} ever held {}\njobs, as they finished:\n{}\nrunner logs:\n{}",
            self.sha,
            missing.join(", "),
            self.job_report(runs),
            runner.logs()
        );
    }

    /// Each of `runs`' jobs with its status, conclusion and the end of its log: what a failure
    /// that is about a job rather than about gea needs, to say which.
    fn job_report(&self, runs: &[Value]) -> String {
        let mut out = String::new();
        for job in runs.iter().flat_map(|run| self.jobs(id_of(run))) {
            let (code, log) =
                self.repo.api("GET", &format!("actions/jobs/{}/logs", job["id"]), None);
            let lines: Vec<&str> = log.lines().collect();
            let tail = lines[lines.len().saturating_sub(15)..].join("\n    ");
            out.push_str(&format!(
                "  job {} {}: {} {} (log: HTTP {code})\n    {tail}\n",
                job["id"], job["name"], job["status"], job["conclusion"]
            ));
        }
        out
    }

    /// The run as the API has it now.
    fn run(&self, id: i64) -> Value {
        let (code, body) = self.repo.api("GET", &format!("actions/runs/{id}"), None);
        assert_eq!(code, 200, "reading run {id}: {body}");
        serde_json::from_str(&body).expect("a run")
    }

    /// The run's jobs as the API has them now.
    fn jobs(&self, id: i64) -> Vec<Value> {
        let (code, body) = self.repo.api("GET", &format!("actions/runs/{id}/jobs"), None);
        assert_eq!(code, 200, "listing run {id}'s jobs: {body}");
        let v: Value = serde_json::from_str(&body).expect("a job list");
        v["jobs"].as_array().cloned().unwrap_or_default()
    }
}

/// The `ok` + `bad` pair every failing test uses: `ok` prints its marker and passes, `bad` prints
/// its marker and exits 1.
fn ok_and_bad(marker_ok: &str, marker_bad: &str) -> [(String, String); 2] {
    [("ok".to_owned(), echo_unseen(marker_ok)), ("bad".to_owned(), fail_after(marker_bad))]
}

fn as_refs(jobs: &[(String, String)]) -> Vec<(&str, &str)> {
    jobs.iter().map(|(n, s)| (n.as_str(), s.as_str())).collect()
}

fn id_of(run: &Value) -> i64 {
    run["id"].as_i64().unwrap_or_else(|| panic!("a run id: {run}"))
}

/// Open a pull request from `branch` into `main` over the API, and answer its number.
fn open_pr(repo: &TestRepo<'_>, branch: &str) -> i64 {
    let (code, body) = repo.api(
        "POST",
        "pulls",
        Some(&format!(r#"{{"title":"CI for {branch}","head":"{branch}","base":"main"}}"#)),
    );
    assert_eq!(code, 201, "could not open a pull request from {branch}: {body}");
    let pr: Value = serde_json::from_str(&body).expect("a pull request");
    pr["number"].as_i64().expect("a pull request number")
}

/// Bug this prevents: `gea ci` getting the verdict, the failing job or the next step wrong on a
/// real failed run — exactly what the porcelain exists to say.
///
/// One push, one run, one job passing and one failing. Every `gea ci` subcommand is driven over
/// it: `watch` must exit 1 once finished; `status` must exit 1, name `bad` and the run id, and end
/// with `next: gea ci logs <branch>`; `--json` must decode and keep the exit code; `logs` must
/// print the failing job's output and *only* that; and `rerun` must make the server actually start
/// the failed job again, which is checked through the API rather than through `gea`.
#[test]
fn a_failed_push_run_is_reported_logged_and_rerun_through_gea_ci() {
    let inst = instance_or_skip!();
    let runner = runner_or_skip!(inst);
    cover!(
        porcelain: ["ci", "ci status", "ci watch", "ci logs", "ci rerun"],
        hits: [
            "getWorkflowRuns", "listWorkflowRunJobs", "repoGetBranch", "repoListPullRequests",
            "downloadActionsRunJobLogs", "rerunFailedWorkflowRun",
        ],
    );
    let (marker_ok, marker_bad) = (unique_marker("ci-ok"), unique_marker("ci-bad"));
    let jobs = ok_and_bad(&marker_ok, &marker_bad);
    let p = Pushed::new(inst, "ci-fail", "feature-fail", "[push]", &as_refs(&jobs));
    let (slug, branch) = (p.slug(), p.branch.clone());
    let runs = p.wait(1, runner);
    assert_eq!(runs.len(), 1, "one push, one workflow: {runs:?}");
    let id = id_of(&runs[0]);
    p.settled(&runs, &[&marker_bad], runner);

    inst.gea(["ci", "watch", &branch, "-i", "1", "-R", &slug])
        .assert_code(1, "gea ci watch on a finished, failed run");

    for argv in [vec!["ci", branch.as_str()], vec!["ci", "status", branch.as_str()]] {
        let status = inst.gea(argv.iter().copied().chain(["-R", &slug]));
        status.assert_code(1, "gea ci on a failed run");
        let out = &status.stdout;
        assert!(out.contains(&format!("run {id}")), "the run id is named:\n{out}");
        assert!(
            out.lines().any(|l| l.contains('✗') && l.trim_start().contains("bad")),
            "the failing job is named under its run:\n{out}"
        );
        assert!(
            !out.lines().any(|l| l.trim_start().starts_with("✗ ok")),
            "the passing job is not listed as failed:\n{out}"
        );
        assert!(
            out.contains(&format!("next: gea ci logs {branch}")),
            "the next command is the failed job's logs:\n{out}"
        );
    }

    let json = inst.gea(["ci", &branch, "--json", "id,conclusion", "-R", &slug]);
    json.assert_code(1, "gea ci --json keeps the exit code");
    let v = json.json();
    let arr = v.as_array().unwrap_or_else(|| panic!("--json prints the runs as an array: {v}"));
    assert_eq!(arr.len(), 1, "{v}");
    assert_eq!(arr[0]["id"], id, "{v}");
    assert_eq!(arr[0]["conclusion"], "failure", "{v}");

    let logs = inst.gea(["ci", "logs", &branch, "-R", &slug]);
    logs.assert_ok("gea ci logs").assert_says(&marker_bad);
    assert!(
        !logs.stdout.contains(&marker_ok) && !logs.stderr.contains(&marker_ok),
        "only the failed job's log is printed, but it contains {marker_ok}:\n{}",
        logs.stdout
    );
    assert!(logs.stdout.contains(&format!("ci.yml / bad (run {id}, job ")), "{}", logs.stdout);

    let bad_job = |p: &Pushed| {
        p.jobs(id)
            .into_iter()
            .find(|j| j["name"] == "bad")
            .unwrap_or_else(|| panic!("run {id} has no job named bad"))
    };
    let before = bad_job(&p);
    let attempt_before = p.run(id)["run_attempt"].as_i64();

    let rerun = inst.gea(["ci", "rerun", &branch, "-R", &slug]);
    rerun.assert_ok("gea ci rerun");
    assert!(
        rerun.stderr.contains(&format!("reran failed jobs of ci.yml (run {id})")),
        "{}",
        rerun.stderr
    );
    assert!(rerun.stdout.contains(&format!("next: gea ci watch {branch}")), "{}", rerun.stdout);

    // The server really started the failed job again: a new attempt, or the job is no longer the
    // finished one we read before. Polled, because a fast runner can finish the rerun at once.
    let deadline = Instant::now() + SETTLE_DEADLINE;
    loop {
        let run = p.run(id);
        let attempt_now = run["run_attempt"].as_i64();
        let job = bad_job(&p);
        let moved = attempt_now > attempt_before
            || job["id"] != before["id"]
            || job["status"] != "completed"
            || job["started_at"] != before["started_at"]
            || run["status"] != "completed";
        if moved {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "gea ci rerun exited 0 but run {id} never started again: {run}\njob: {job}"
        );
        std::thread::sleep(Duration::from_millis(250));
    }
    let after = p.wait(1, runner);
    let run = p.run(id);
    assert_eq!(run["status"], "completed", "{after:?}");
    assert_eq!(run["conclusion"], "failure", "the rerun fails again, as written: {run}");
    // The passing job was not rerun: only the failed jobs were asked for.
    let ok_now = p.jobs(id).into_iter().find(|j| j["name"] == "ok").expect("job ok");
    assert_eq!(ok_now["conclusion"], "success", "{ok_now}");
}

/// Bug this prevents: an all-green commit reading as anything but green — a stray `next:` line, or
/// `gea ci logs` exiting non-zero because there was nothing to print.
#[test]
fn an_all_green_run_exits_zero_with_no_next_step_and_no_logs_to_print() {
    let inst = instance_or_skip!();
    let runner = runner_or_skip!(inst);
    cover!(
        porcelain: ["ci status", "ci logs"],
        hits: ["getWorkflowRuns", "repoGetBranch", "repoListPullRequests"],
    );
    let marker = unique_marker("green");
    let p =
        Pushed::new(inst, "ci-green", "feature-green", "[push]", &[("ok", &echo_unseen(&marker))]);
    let (slug, branch) = (p.slug(), p.branch.clone());
    let runs = p.wait(1, runner);
    let id = id_of(&runs[0]);
    assert_eq!(runs[0]["conclusion"], "success", "{runs:?}");

    let status = inst.gea(["ci", &branch, "-R", &slug]);
    status.assert_ok("gea ci on a green run");
    assert!(status.stdout.contains(&format!("run {id}")), "{}", status.stdout);
    assert!(status.stdout.contains("success"), "{}", status.stdout);
    assert!(!status.stdout.contains("next:"), "nothing to do next when green:\n{}", status.stdout);

    let logs = inst.gea(["ci", "logs", &branch, "-R", &slug]);
    logs.assert_ok("gea ci logs with nothing failed");
    assert!(logs.stdout.is_empty(), "no log is printed when nothing failed:\n{}", logs.stdout);
    let short = &p.sha[..7];
    assert!(
        logs.stderr.contains(&format!("no job failed for {short}; --all prints every job")),
        "the nothing-failed note is on stderr even when piped:\n{}",
        logs.stderr
    );

    // And --all does print the green job, so the empty default above means "filtered", not
    // "could not read".
    inst.gea(["ci", "logs", &branch, "--all", "-R", &slug])
        .assert_ok("gea ci logs --all")
        .assert_says(&marker);
}

/// Bug this prevents: `gea status` missing the failing workflow of the repository you are in, or
/// showing one where `--no-runs` asked it not to look.
///
/// Run in the clone, with no `-R`: the runs section is the checkout's, while every other section
/// stays instance-wide.
#[test]
fn status_in_a_checkout_lists_its_failing_workflow() {
    let inst = instance_or_skip!();
    let runner = runner_or_skip!(inst);
    cover!(porcelain: ["status"], hits: ["getWorkflowRuns"]);
    let marker = unique_marker("status-red");
    let p = Pushed::new(inst, "status-red", "main", "[push]", &[("bad", &fail_after(&marker))]);
    let runs = p.wait(1, runner);
    let id = id_of(&runs[0]);
    assert_eq!(runs[0]["conclusion"], "failure", "{runs:?}");

    let board = inst.gea_in(&p.clone, ["status", "--json", "failing_runs"]);
    board.assert_ok("gea status in a checkout with a failing run");
    let failing = &board.json()["failing_runs"];
    assert!(
        failing["repository"].as_str().is_some_and(|r| r.eq_ignore_ascii_case(&p.slug())),
        "the runs section is not the checkout's: {failing}"
    );
    let ids: Vec<i64> =
        failing["runs"].as_array().into_iter().flatten().filter_map(|r| r["id"].as_i64()).collect();
    assert!(ids.contains(&id), "run {id} is missing from the failing runs: {failing}");

    let human = inst.gea_in(&p.clone, ["status"]);
    human.assert_ok("gea status (human) in a checkout");
    human.assert_says("Failing runs in");

    let skipped = inst.gea_in(&p.clone, ["status", "--no-runs", "--json", "failing_runs"]);
    skipped.assert_ok("gea status --no-runs");
    assert!(
        skipped.json()["failing_runs"].is_null(),
        "--no-runs still reported runs:\n{}",
        skipped.stdout
    );
}

/// Bug this prevents — the one the design exists for: CI that ran only as `pull_request` reading
/// as "CI never ran".
///
/// Gitea files a `pull_request` run under no branch (its `head_branch` is empty), so
/// `gea run list --branch` cannot find it. `gea ci` finds runs by commit instead; here the same
/// commit has a `push` run and a `pull_request` run, and both `gea ci <pr>` and `gea ci <branch>`
/// must show the `pull_request` one. The contrast is asserted too, so this test fails if Gitea
/// ever starts filing those runs under their branch and the premise stops holding.
#[test]
fn a_pull_request_run_with_no_branch_is_found_by_pr_number_and_by_branch() {
    let inst = instance_or_skip!();
    let runner = runner_or_skip!(inst);
    cover!(
        porcelain: ["ci status", "run list"],
        hits: [
            "getWorkflowRuns", "repoGetPullRequest", "repoListPullRequests",
            "listWorkflowRunJobs",
        ],
    );
    let (marker_ok, marker_bad) = (unique_marker("pr-ok"), unique_marker("pr-bad"));
    let jobs = ok_and_bad(&marker_ok, &marker_bad);
    let p = Pushed::new(inst, "ci-pr", "feature-pr", "[push, pull_request]", &as_refs(&jobs));
    let (slug, branch) = (p.slug(), p.branch.clone());
    let pr = open_pr(&p.repo, &branch).to_string();
    let runs = p.wait(2, runner);
    let pr_run = runs
        .iter()
        .find(|r| r["event"] == "pull_request")
        .unwrap_or_else(|| panic!("opening the pull request started a pull_request run: {runs:?}"));
    let pr_run_id = id_of(pr_run);
    assert!(
        pr_run["head_branch"].as_str().unwrap_or_default().is_empty(),
        "the premise: Gitea files a pull_request run under no branch: {pr_run}"
    );

    for target in [pr.as_str(), &format!("#{pr}"), branch.as_str()] {
        let found = inst.gea(["ci", target, "--json", "id,event,head_branch", "-R", &slug]);
        found.assert_code(1, &format!("gea ci {target} on a failed pull request"));
        let v = found.json();
        let listed = v.as_array().unwrap_or_else(|| panic!("an array: {v}"));
        let hit = listed
            .iter()
            .find(|r| r["event"] == "pull_request")
            .unwrap_or_else(|| panic!("gea ci {target} lost the pull_request run: {v}"));
        assert_eq!(hit["id"], pr_run_id, "{v}");
        assert!(
            hit["head_branch"].as_str().unwrap_or_default().is_empty(),
            "it is the branchless run: {v}"
        );
        assert!(listed.iter().any(|r| r["event"] == "push"), "and the push run is kept: {v}");

        let human = inst.gea(["ci", target, "-R", &slug]);
        human.assert_code(1, &format!("gea ci {target}"));
        assert!(human.stdout.starts_with(&format!("PR #{pr} ")), "{}", human.stdout);
        assert!(human.stdout.contains(&format!("run {pr_run_id}")), "{}", human.stdout);
        assert!(human.stdout.contains("ci.yml (pull_request)"), "{}", human.stdout);
    }

    // The contrast: the branch filter finds no pull_request run, and says where to look instead.
    let listed = inst.gea([
        "run",
        "list",
        "--branch",
        &branch,
        "--event",
        "pull_request",
        "--json",
        "id",
        "-R",
        &slug,
    ]);
    listed.assert_ok("gea run list --branch --event pull_request");
    assert_eq!(listed.json(), serde_json::json!([]), "the branch filter cannot see it");
    let piped =
        inst.gea(["run", "list", "--branch", &branch, "--event", "pull_request", "-R", &slug]);
    piped.assert_ok("gea run list --branch, piped");
    assert!(piped.stdout.trim().is_empty(), "nothing listed:\n{}", piped.stdout);
    // The pointer at `gea ci` is a support::note, which only a terminal gets.
    let tty = inst.gea_env(
        std::path::Path::new("."),
        &[("GEA_FORCE_TTY", "true")],
        ["run", "list", "--branch", &branch, "--event", "pull_request", "-R", &slug],
    );
    tty.assert_ok("gea run list --branch, on a terminal");
    // On this instance and repository, as every hint names them, from wherever it is pasted.
    assert!(
        tty.stderr.contains(&format!("`gea ci {branch} --host "))
            && tty.stderr.contains(&format!(" -R {slug}` finds them by commit")),
        "the empty listing points at gea ci:\n{}",
        tty.stderr
    );
}

/// Bug this prevents: run and job references that parse in a unit test but address the wrong
/// thing on a real server — ids are instance-global while run numbers are per repository, so the
/// two collide in exactly the way the fallback exists for.
///
/// `#N`, the run's own web URL and a bare number that is not an id of this repository must all
/// land on the same run, the last with a note saying it fell back. `--job` must pick a job by
/// exact name and refuse a substring two jobs share, naming both with their ids.
#[test]
fn run_view_and_logs_accept_numbers_urls_and_job_names() {
    let inst = instance_or_skip!();
    let runner = runner_or_skip!(inst);
    cover!(
        porcelain: ["run view", "run logs"],
        hits: ["GetWorkflowRun", "getWorkflowRuns", "listWorkflowRunJobs", "downloadActionsRunJobLogs"],
    );
    let (ma, mb, mbad) =
        (unique_marker("lint-a"), unique_marker("lint-b"), unique_marker("refs-bad"));
    let p = Pushed::new(
        inst,
        "ci-refs",
        "main",
        "[push]",
        &[
            ("lint-a", &echo_unseen(&ma)),
            ("lint-b", &echo_unseen(&mb)),
            ("bad", &fail_after(&mbad)),
        ],
    );
    let slug = p.slug();
    let runs = p.wait(1, runner);
    p.settled(&runs, &[&ma, &mb, &mbad], runner);
    let run = &runs[0];
    let id = id_of(run);
    let number = run["run_number"].as_i64().expect("a run number");
    let url = run["html_url"].as_str().expect("an html_url").to_owned();

    let view = |what: &str| inst.gea(["run", "view", what, "--json", "id,run_number", "-R", &slug]);
    let by_number = view(&format!("#{number}"));
    assert_eq!(by_number.assert_ok("gea run view #N").json()["id"], id, "#{number}");
    let by_url = view(&url);
    assert_eq!(by_url.assert_ok("gea run view <url>").json()["id"], id, "{url}");

    // A bare number is an id first. Ids are instance-global and this run is one of many the suite
    // makes, so its number (1) is usually not also its id; when it is (this was the instance's
    // first run), the bare form simply resolves by id and there is no fallback to observe, so the
    // note is asserted only otherwise, and the skip is said out loud. A different run of *this*
    // repository can never hold id `number`: this repository has one run.
    let bare = view(&number.to_string());
    assert_eq!(bare.assert_ok("gea run view <bare number>").json()["id"], id, "bare {number}");
    if id == number {
        eprintln!("run {id} is also #{number}; the id-miss fallback cannot be observed this time");
    } else {
        assert!(
            bare.stderr
                .contains(&format!("note: no run has id {number}; using run #{number} (id {id})")),
            "the id miss falls back to the run number, and says so:\n{}",
            bare.stderr
        );
    }

    let logs = inst.gea(["run", "logs", &id.to_string(), "--job", "bad", "-R", &slug]);
    logs.assert_ok("gea run logs --job bad").assert_says(&mbad);
    assert!(!logs.stdout.contains(&ma) && !logs.stdout.contains(&mb), "{}", logs.stdout);

    let exact = inst.gea(["run", "logs", &id.to_string(), "--job", "lint-b", "-R", &slug]);
    exact.assert_ok("gea run logs --job lint-b").assert_says(&mb);
    assert!(!exact.stdout.contains(&ma), "an exact name picks one job:\n{}", exact.stdout);

    let jobs = p.jobs(id);
    let job_id = |name: &str| {
        jobs.iter()
            .find(|j| j["name"] == name)
            .and_then(|j| j["id"].as_i64())
            .unwrap_or_else(|| panic!("no job {name}: {jobs:?}"))
    };
    // A pasted job URL — the job's own `html_url`, `…/runs/<id>/jobs/<job id>` — means that job.
    let job_url = jobs
        .iter()
        .find(|j| j["name"] == "lint-b")
        .and_then(|j| j["html_url"].as_str())
        .expect("lint-b has an html_url")
        .to_owned();
    let by_job_url = inst.gea(["run", "logs", &job_url, "-R", &slug]);
    by_job_url.assert_ok("gea run logs <job url>").assert_says(&mb);
    assert!(
        !by_job_url.stdout.contains(&ma) && !by_job_url.stdout.contains(&mbad),
        "a job URL prints that job only ({job_url}):\n{}",
        by_job_url.stdout
    );

    // Stamps are stripped unless kept, and --tail keeps the last lines.
    let last =
        inst.gea(["run", "logs", &id.to_string(), "--job", "bad", "--tail", "1", "-R", &slug]);
    last.assert_ok("gea run logs --tail 1");
    // The run has several jobs, so the one asked for is under its `==>` header.
    let body: Vec<&str> = last.stdout.lines().filter(|l| !l.starts_with("==> ")).collect();
    assert_eq!(body.len(), 1, "{}", last.stdout);
    assert!(!is_stamped(body[0]), "{}", last.stdout);
    let stamped =
        inst.gea(["run", "logs", &id.to_string(), "--job", "bad", "--timestamps", "-R", &slug]);
    stamped.assert_ok("gea run logs --timestamps");
    assert!(
        stamped.stdout.lines().filter(|l| !l.starts_with("==> ")).all(is_stamped),
        "{}",
        stamped.stdout
    );

    let ambiguous = inst.gea(["run", "logs", &id.to_string(), "--job", "lint", "-R", &slug]);
    ambiguous.assert_code(2, "an ambiguous --job");
    for name in ["lint-a", "lint-b"] {
        ambiguous.assert_says(&format!("{name} (id {})", job_id(name)));
    }
    assert!(!ambiguous.stdout.contains(&ma), "nothing is printed for a refused --job");
}

/// Bug this prevents: `gea pr checks` reporting a red pull request without saying how to see
/// why. Piped, as here, the summary and `next:` hint go to stderr so stdout stays TSV.
#[test]
fn pr_checks_on_a_failing_pull_request_exits_1_and_points_at_gea_ci_logs() {
    let inst = instance_or_skip!();
    let runner = runner_or_skip!(inst);
    cover!(
        porcelain: ["pr checks", "ci logs"],
        hits: [
            "repoGetPullRequest", "repoGetCombinedStatusByRef", "getWorkflowRuns",
            "listWorkflowRunJobs", "downloadActionsRunJobLogs",
        ],
    );
    let (marker_ok, marker_bad) = (unique_marker("chk-ok"), unique_marker("chk-bad"));
    let jobs = ok_and_bad(&marker_ok, &marker_bad);
    let p = Pushed::new(inst, "ci-checks", "feature-checks", "[pull_request]", &as_refs(&jobs));
    let slug = p.slug();
    let pr = open_pr(&p.repo, &p.branch).to_string();
    let runs = p.wait(1, runner);
    // A run reads `completed` before its commit status and its log upload catch up.
    p.settled(&runs, &[&marker_bad], runner);

    let checks = inst.gea(["pr", "checks", &pr, "-R", &slug]);
    checks.assert_code(1, "gea pr checks on a failing pull request");
    assert!(checks.stdout.contains("fail"), "{}", checks.stdout);
    assert!(
        !checks.stdout.contains("next:"),
        "stdout stays pure TSV when piped:\n{}",
        checks.stdout
    );
    assert!(
        checks.stderr.contains(&format!("next: gea ci logs {pr}")),
        "the hint names the next command:\n{}",
        checks.stderr
    );

    // And the hint works as printed.
    inst.gea(["ci", "logs", &pr, "-R", &slug])
        .assert_ok("the hinted gea ci logs")
        .assert_says(&marker_bad);
}

/// Bug this prevents: `gea ci` with no target resolving "here" to the wrong commit — the local
/// HEAD instead of what the server ran CI on — or doing so silently.
#[test]
fn bare_gea_ci_in_a_checkout_shows_the_branch_and_warns_when_local_head_is_ahead() {
    let inst = instance_or_skip!();
    let runner = runner_or_skip!(inst);
    cover!(
        porcelain: ["ci status"],
        hits: ["getWorkflowRuns", "repoGetBranch", "repoListPullRequests"],
    );
    let p = Pushed::new(inst, "ci-here", "feature-here", "[push]", &[("ok", "true")]);
    let runs = p.wait(1, runner);
    let id = id_of(&runs[0]);

    let here = inst.gea_in(&p.clone, ["ci"]);
    here.assert_ok("bare gea ci in a checkout");
    assert!(
        here.stdout.starts_with(&format!("branch {} at {}", p.branch, &p.sha[..7])),
        "{}",
        here.stdout
    );
    assert!(here.stdout.contains(&format!("run {id}")), "{}", here.stdout);
    assert!(!here.stderr.contains("local HEAD"), "in sync, so no warning:\n{}", here.stderr);

    // Commit without pushing: CI is still about the server's commit, and the user is told.
    std::fs::write(p.clone.join("local.txt"), "unpushed\n").expect("write a file");
    git(&p.clone, &["add", "-A"]);
    git(&p.clone, &["commit", "--quiet", "-m", "not pushed"]);
    let local = git(&p.clone, &["rev-parse", "--short=7", "HEAD"]).trim().to_owned();
    let ahead = inst.gea_in(&p.clone, ["ci"]);
    ahead.assert_ok("bare gea ci with an unpushed commit");
    assert!(ahead.stdout.contains(&format!("at {}", &p.sha[..7])), "{}", ahead.stdout);
    assert!(
        ahead.stderr.contains(&format!(
            "note: local HEAD {local} is not what the server has for {} ({})",
            p.branch,
            &p.sha[..7]
        )),
        "the mismatch is warned about even when piped:\n{}",
        ahead.stderr
    );
}

/// Bug this prevents: `gea ci watch` returning while a run is still going — the one thing
/// `gea ci watch && gea pr merge` relies on it never doing.
#[test]
fn ci_watch_waits_for_a_running_job_and_reports_its_transition() {
    let inst = instance_or_skip!();
    let _runner = runner_or_skip!(inst);
    cover!(porcelain: ["ci watch"], hits: ["getWorkflowRuns", "repoGetBranch", "repoListPullRequests"]);
    let marker = unique_marker("slow");
    let p = Pushed::new(
        inst,
        "ci-watch",
        "feature-slow",
        "[push]",
        &[("slow", &format!("sleep 5\n{}", echo_unseen(&marker)))],
    );
    let slug = p.slug();

    // Straight after the push: the run is queued, starting, or not even created yet — never done,
    // since its only step sleeps for 5 s.
    let started = Instant::now();
    let watched = inst.gea_env(
        std::path::Path::new("."),
        &[("GEA_FORCE_TTY", "true")],
        ["ci", "watch", &p.branch, "-i", "1", "-R", &slug],
    );
    let took = started.elapsed();
    watched.assert_ok("gea ci watch on a run that passes");

    // The API agrees it was over by the time watch returned.
    let (code, body) = p.repo.api("GET", &format!("actions/runs?head_sha={}", p.sha), None);
    assert_eq!(code, 200, "{body}");
    let v: Value = serde_json::from_str(&body).expect("runs");
    let runs = v["workflow_runs"].as_array().cloned().unwrap_or_default();
    assert_eq!(runs.len(), 1, "{v}");
    assert_eq!(runs[0]["status"], "completed", "watch returned before the run finished: {v}");
    assert_eq!(runs[0]["conclusion"], "success", "{v}");
    assert!(took >= Duration::from_secs(4), "a 5 s job was watched in {took:?}");

    assert!(
        watched.stderr.lines().any(|l| l.starts_with("ci.yml: ") && l.ends_with("→ success")),
        "a status transition into success was printed:\n{}",
        watched.stderr
    );
    assert!(watched.stdout.contains("success"), "{}", watched.stdout);
    assert!(!watched.stdout.contains("next:"), "{}", watched.stdout);
}

/// Bug this prevents: `gea ci watch` on a commit no workflow ever ran on exiting 0, which
/// `gea ci watch && gea pr merge` reads as green. It must give up after `--appear-timeout` with
/// `CiNoRuns`, exit 8, and say why.
#[test]
fn ci_watch_on_a_branch_with_no_workflow_gives_up_with_exit_8() {
    let inst = instance_or_skip!();
    let _runner = runner_or_skip!(inst);
    cover!(porcelain: ["ci watch"], hits: ["getWorkflowRuns", "repoGetBranch", "repoListPullRequests"]);
    let repo = TestRepo::create_initialized(inst, "ci-none");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let clone = dir.path().join("clone");
    repo.clone_to(&clone);
    commit_and_push(&clone, "no-ci", "README.txt", "no workflow here\n", "No CI");
    let sha = git(&clone, &["rev-parse", "HEAD"]).trim().to_owned();
    let slug = repo.slug();

    let started = Instant::now();
    let watched =
        inst.gea(["ci", "watch", "no-ci", "--appear-timeout", "2", "-i", "1", "-R", &slug]);
    watched.assert_code(8, "gea ci watch on a commit no workflow ran on");
    assert!(started.elapsed() >= Duration::from_secs(2), "it waited out --appear-timeout");
    watched.assert_says(&format!("no Actions run appeared for commit {}", &sha[..7]));
    // `--host`, as saved, beside `-R`: a bare `-R owner/name` reaches whichever host the place
    // the advice is pasted in does.
    let host = gitea_core::config::HostKey::parse(&inst.base_url).expect("the instance's host");
    watched.assert_says(&format!("gea ci watch no-ci --host {host} -R {slug} --appear-timeout"));
    assert!(!watched.stdout.contains("next:"), "{}", watched.stdout);

    // `gea ci status` on the same commit: an empty listing, which is success.
    inst.gea(["ci", "status", "no-ci", "-R", &slug])
        .assert_ok("gea ci status on a commit with no runs")
        .assert_says("no Actions runs for");
}

/// Bug this prevents: the raw Actions operations that only mean something on a run that has
/// executed — reruns, attempts, a single job — being wired to the wrong route or shape and
/// nobody noticing, because without a runner there was never a finished run to call them on.
#[test]
fn raw_rerun_attempt_and_job_operations_work_on_an_executed_run() {
    let inst = instance_or_skip!();
    let runner = runner_or_skip!(inst);
    cover!(raw: [
        "getWorkflowJob", "getWorkflowRunAttempt", "listWorkflowRunAttemptJobs",
        "rerunFailedWorkflowRun", "rerunWorkflowJob", "ActionsGetWorkflow",
    ]);
    let (marker_ok, marker_bad) = (unique_marker("raw-ok"), unique_marker("raw-bad"));
    let jobs = ok_and_bad(&marker_ok, &marker_bad);
    let p = Pushed::new(inst, "ci-raw", "main", "[push]", &as_refs(&jobs));
    let (owner, name) = (p.repo.owner.clone(), p.repo.name.clone());
    let runs = p.wait(1, runner);
    let id = id_of(&runs[0]);
    let rid = id.to_string();
    let jobs = p.jobs(id);
    let bad = jobs.iter().find(|j| j["name"] == "bad").expect("job bad").clone();
    let bad_id = bad["id"].as_i64().expect("a job id").to_string();

    let job =
        inst.gea(["raw", "job", "view", &owner, &name, &bad_id]).assert_ok("raw job view").json();
    assert_eq!(job["name"], "bad", "{job}");
    assert_eq!(job["conclusion"], "failure", "{job}");
    assert_eq!(job["run_id"], id, "{job}");

    let attempt = inst
        .gea(["raw", "run", "attempt", &owner, &name, &rid, "1"])
        .assert_ok("raw run attempt")
        .json();
    assert_eq!(attempt["id"], id, "attempt 1 is the run as it first ran: {attempt}");
    assert_eq!(attempt["conclusion"], "failure", "{attempt}");

    let attempt_jobs = inst
        .gea(["raw", "run", "attempt-jobs", &owner, &name, &rid, "1"])
        .assert_ok("raw run attempt-jobs")
        .json();
    let names: Vec<&str> = attempt_jobs["jobs"]
        .as_array()
        .unwrap_or_else(|| panic!("a job list: {attempt_jobs}"))
        .iter()
        .filter_map(|j| j["name"].as_str())
        .collect();
    assert!(names.contains(&"ok") && names.contains(&"bad"), "{attempt_jobs}");

    let wf = inst
        .gea(["raw", "workflow", "view", &owner, &name, "ci.yml"])
        .assert_ok("raw workflow view")
        .json();
    assert!(wf["path"].as_str().unwrap_or_default().ends_with("ci.yml"), "{wf}");

    // Rerun the failed jobs, wait it out, then rerun one job by id and wait that out too. Each
    // must start the run again, which the run's attempt counter records. A rerun makes a new
    // attempt with new job rows (measured: jobs 1 and 2 become 3 and 4), and the per-job rerun
    // route only knows the current attempt's jobs, so `bad`'s id is read again in between.
    let attempt_of = |p: &Pushed| p.run(id)["run_attempt"].as_i64().unwrap_or(0);
    let wait_new_attempt = |p: &Pushed, last: i64, what: &str| {
        let deadline = Instant::now() + SETTLE_DEADLINE;
        while attempt_of(p) <= last {
            assert!(
                Instant::now() < deadline,
                "{what} exited 0 but run {id} never got a new attempt: {}",
                p.run(id)
            );
            std::thread::sleep(Duration::from_millis(250));
        }
        p.wait(1, runner);
        attempt_of(p)
    };
    let first = attempt_of(&p);
    assert_eq!(first, 1, "{}", p.run(id));
    inst.gea(["raw", "run", "rerun-failed", &owner, &name, &rid]).assert_ok("raw run rerun-failed");
    let second = wait_new_attempt(&p, first, "raw run rerun-failed");

    let bad_now = p
        .jobs(id)
        .into_iter()
        .find(|j| j["name"] == "bad")
        .and_then(|j| j["id"].as_i64())
        .expect("job bad in the new attempt")
        .to_string();
    assert_ne!(bad_now, bad_id, "a rerun gives the job a new row");
    inst.gea(["raw", "run", "rerun-job", &owner, &name, &rid, &bad_now])
        .assert_ok("raw run rerun-job");
    wait_new_attempt(&p, second, "raw run rerun-job");
}

/// Poll a run out of band until `done` accepts it, panicking with the last state and the
/// runner's logs when it never does within [`SETTLE_DEADLINE`].
fn wait_run(
    p: &Pushed,
    id: i64,
    runner: &gea_itest::runner::RunnerGuard<'_>,
    what: &str,
    done: impl Fn(&Value) -> bool,
) -> Value {
    let started = Instant::now();
    loop {
        let run = p.run(id);
        if done(&run) {
            return run;
        }
        assert!(
            started.elapsed() < SETTLE_DEADLINE,
            "run {id} never {what}; last seen: {run}\nrunner logs:\n{}",
            runner.logs()
        );
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// The id of the first run on the pushed commit, once the server has created it.
fn first_run(p: &Pushed, runner: &gea_itest::runner::RunnerGuard<'_>) -> i64 {
    let started = Instant::now();
    loop {
        let (code, body) = p.repo.api("GET", &format!("actions/runs?head_sha={}", p.sha), None);
        assert_eq!(code, 200, "{body}");
        let v: Value = serde_json::from_str(&body).expect("runs");
        if let Some(run) = v["workflow_runs"].as_array().and_then(|r| r.first()) {
            return id_of(run);
        }
        assert!(
            started.elapsed() < SETTLE_DEADLINE,
            "no run appeared for {}\nrunner logs:\n{}",
            p.sha,
            runner.logs()
        );
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// The id of the first run on the pushed commit, once the runner is executing its job.
///
/// A run cancelled before then races with the runner taking it up: cancelled while it waited, its
/// job could still be handed out, and then ran for as long as it sleeps. Cancelled while it runs,
/// it is stopped.
fn running_run(p: &Pushed, runner: &gea_itest::runner::RunnerGuard<'_>) -> i64 {
    let id = first_run(p, runner);
    wait_run(p, id, runner, "started", |r| r["status"] == "in_progress");
    id
}

/// Bug this prevents: Gitea 28's whole-run controls reaching the wrong route or decoding the
/// wrong shape — the log archive in particular is declared with no schema and only
/// `produces: application/zip`, which is the combination that once made a sibling route print
/// nothing (see `response_type` in `overrides.toml`).
///
/// Cancel and force-cancel are each driven against a run whose only step sleeps far past the
/// test, so the run cannot have finished on its own; the cancellation is read back through the
/// API. Approval needs a run from a first-time fork contributor, which the harness cannot
/// produce, so it is driven against a finished run and must be *refused* — by the route, with a
/// 4xx that is not a 404, which is what proves the path and method are right.
#[test]
fn whole_run_controls_cancel_force_cancel_approve_and_download_logs() {
    let inst = instance_or_skip!();
    let runner = runner_or_skip!(inst);
    cover!(raw: [
        "getWorkflowRunLogs",
        "cancelWorkflowRun",
        "forceCancelWorkflowRun",
        "approveWorkflowRun",
    ]);

    let marker = unique_marker("archive");
    let done =
        Pushed::new(inst, "run-ctl", "feature-done", "[push]", &[("quick", &echo_unseen(&marker))]);
    let id = id_of(&done.wait(1, runner)[0]);
    let run = id.to_string();
    let (owner, name) = (done.repo.owner.as_str(), done.repo.name.as_str());

    let archive = done._dir.path().join("logs.zip");
    let archive_arg = archive.display().to_string();
    inst.gea(["raw", "repo", "get-workflow-run-logs", owner, name, &run, "--output", &archive_arg])
        .assert_ok("gea raw repo get-workflow-run-logs");
    let bytes = std::fs::read(&archive).expect("the archive was written");
    assert!(bytes.starts_with(b"PK\x03\x04"), "not a zip archive: {} bytes", bytes.len());

    let approved = inst.gea(["raw", "repo", "approve-workflow-run", owner, name, &run]);
    assert!(!approved.ok(), "a finished run needs no approval:\n{}", approved.stdout);
    assert!(
        approved.stderr.contains("HTTP 4") && !approved.stderr.contains("HTTP 404"),
        "the route should refuse the approval, not be missing:\n{}",
        approved.stderr
    );

    for (prefix, command) in
        [("run-cancel", "cancel-workflow-run"), ("run-force", "force-cancel-workflow-run")]
    {
        let slow = Pushed::new(inst, prefix, "feature-slow", "[push]", &[("slow", "sleep 600")]);
        let id = running_run(&slow, runner);
        let run = id.to_string();
        inst.gea(["raw", "repo", command, &slow.repo.owner, &slow.repo.name, &run])
            .assert_ok(&format!("gea raw repo {command}"));
        let after = wait_run(&slow, id, runner, "was cancelled", |r| r["status"] == "completed");
        assert_eq!(after["conclusion"], "cancelled", "{command} left the run {after}");
    }
}

/// Bug this prevents: `gea run list --commit <short sha>` sending the seven digits as `head_sha`,
/// which Gitea compares whole, so it silently listed nothing; and `-L N` used as the server's
/// page size. Two commits: the first runs `ci.yml` (failing), the second adds `pass.yml`, so it
/// has one failed and one passed run.
#[test]
fn run_list_finds_runs_by_short_commit_head_status_and_window() {
    let inst = instance_or_skip!();
    let runner = runner_or_skip!(inst);
    cover!(porcelain: ["run list"], hits: ["getWorkflowRuns", "repoGetSingleCommit"]);
    let p = Pushed::new(inst, "run-list", "main", "[push]", &[("bad", "exit 1")]);
    p.wait(1, runner);
    commit_and_push(
        &p.clone,
        "main",
        ".github/workflows/pass.yml",
        &workflow_yaml("[push]", &[("ok", "true")]),
        "Add a passing workflow",
    );
    let second = git(&p.clone, &["rev-parse", "HEAD"]).trim().to_owned();
    p.repo
        .wait_for_runs_completed(&second, 2, RUN_DEADLINE)
        .unwrap_or_else(|e| panic!("{e}\nrunner logs:\n{}", runner.logs()));
    let slug = p.slug();

    let ids = |args: &[&str]| -> Vec<i64> {
        let mut argv = vec!["run", "list", "--json", "id", "-R", &slug];
        argv.extend_from_slice(args);
        let run = inst.gea(argv);
        run.assert_ok(&format!("gea run list {args:?}"));
        run.json().as_array().expect("a list").iter().map(id_of).collect()
    };
    let short = &second[..7];
    assert_eq!(ids(&["--commit", short]).len(), 2, "a short SHA is expanded first");
    assert_eq!(ids(&["--commit", short, "-s", "success,failure"]).len(), 2);
    assert_eq!(ids(&["--commit", short, "-s", "failure"]).len(), 1);
    assert_eq!(ids(&["--since", "1h"]).len(), 3);
    assert_eq!(ids(&["-L", "1"]).len(), 1);
    assert_eq!(ids(&["-L", "1", "--page", "2"]).len(), 1);
    assert!(ids(&["--until", "2000-01-01"]).is_empty(), "nothing that old, and exit 0");

    let csv = inst.gea(["run", "list", "--csv", "id,status", "-R", &slug]);
    csv.assert_ok("gea run list --csv");
    assert_eq!(csv.stdout.lines().next(), Some("id,status"), "{}", csv.stdout);

    // In the checkout, `HEAD` is the commit on screen.
    let here = inst.gea_in(&p.clone, ["run", "list", "--commit", "HEAD", "--json", "id"]);
    here.assert_ok("gea run list --commit HEAD in a checkout");
    assert_eq!(here.json().as_array().map(Vec::len), Some(2), "{}", here.stdout);
}

/// Bug this prevents: `gea run cancel` reaching the wrong route, or posting a cancel for a run
/// that already ended. One sleeping run is cancelled, a second one hard-cancelled, and a third
/// cancel of the finished run is refused before anything is sent. With no RUN and no terminal,
/// `run view` names what to pass and where to find it.
#[test]
fn run_cancel_stops_a_sleeping_run_and_hard_cancel_does_too() {
    let inst = instance_or_skip!();
    let runner = runner_or_skip!(inst);
    cover!(
        porcelain: ["run cancel"],
        hits: ["cancelWorkflowRun", "forceCancelWorkflowRun", "GetWorkflowRun"],
    );
    for (prefix, hard) in [("run-cancel-soft", false), ("run-cancel-hard", true)] {
        let slow = Pushed::new(inst, prefix, "main", "[push]", &[("slow", "sleep 600")]);
        let slug = slow.slug();
        let id = running_run(&slow, runner);
        let run = id.to_string();
        let mut argv = vec!["run", "cancel", run.as_str(), "-R", &slug, "--json", "id"];
        if hard {
            argv.push("--hard");
        }
        let cancelled = inst.gea(argv);
        cancelled.assert_ok("gea run cancel");
        assert_eq!(cancelled.json()["id"], id, "{}", cancelled.stdout);
        let after = wait_run(&slow, id, runner, "was cancelled", |r| r["status"] == "completed");
        assert_eq!(after["conclusion"], "cancelled", "hard={hard}: {after}");

        let again = inst.gea(["run", "cancel", &run, "-R", &slug]);
        again.assert_code(2, "cancelling a finished run").assert_says("already finished");

        let unpicked = inst.gea(["run", "view", "-R", &slug]);
        unpicked.assert_code(2, "run view with no RUN off a terminal").assert_says("gea run list");
    }
}

/// Bug this prevents: `run watch` waiting for ever in a script that set a deadline, and watching
/// a run of some other commit than the one just pushed. `--no-jobs` reads the run alone.
#[test]
fn run_watch_times_out_on_a_sleeping_run_and_expect_head_guards_the_commit() {
    let inst = instance_or_skip!();
    let runner = runner_or_skip!(inst);
    cover!(porcelain: ["run watch", "run view"], hits: ["GetWorkflowRun"]);
    let slow = Pushed::new(inst, "run-watch-timeout", "main", "[push]", &[("slow", "sleep 600")]);
    let slug = slow.slug();
    let id = running_run(&slow, runner);
    let run = id.to_string();

    let started = Instant::now();
    let timed_out = inst.gea(["run", "watch", &run, "-i", "1", "--timeout", "3s", "-R", &slug]);
    timed_out.assert_code(8, "run watch --timeout").assert_says("--timeout");
    assert!(started.elapsed() >= Duration::from_secs(3), "it waited the timeout out");

    let zeros = "0000000000000000000000000000000000000000";
    let other = inst.gea(["run", "watch", &run, "--expect-head", zeros, "-R", &slug]);
    other.assert_code(1, "run watch --expect-head of another commit");
    let ours = inst.gea([
        "run",
        "watch",
        &run,
        "--expect-head",
        &slow.sha[..7],
        "--timeout",
        "1s",
        "-R",
        &slug,
    ]);
    ours.assert_code(8, "run watch --expect-head of its own commit waits");

    let alone = inst.gea(["run", "view", &run, "--no-jobs", "--json", "id", "-R", &slug]);
    assert_eq!(alone.assert_ok("run view --no-jobs").json()["id"], id);

    inst.gea(["run", "cancel", &run, "-R", &slug]).assert_ok("free the runner");
    wait_run(&slow, id, runner, "was cancelled", |r| r["status"] == "completed");
}

/// Bug this prevents: `run logs --follow` printing a running job's log only once it ends (or
/// never), and a follow with a deadline hanging a script. The job prints one marker, sleeps, and
/// prints a second.
#[test]
fn run_logs_follow_prints_a_running_jobs_output_as_it_arrives() {
    let inst = instance_or_skip!();
    let runner = runner_or_skip!(inst);
    cover!(
        porcelain: ["run logs"],
        hits: ["getWorkflowJob", "downloadActionsRunJobLogs", "listWorkflowRunJobs"],
    );
    let (m1, m2) = (unique_marker("follow-1"), unique_marker("follow-2"));
    let script = format!("{}\nsleep 4\n{}", echo_unseen(&m1), echo_unseen(&m2));
    let p = Pushed::new(inst, "run-follow", "main", "[push]", &[("steady", &script)]);
    let slug = p.slug();
    let id = first_run(&p, runner).to_string();

    let followed = inst.gea(["run", "logs", &id, "--follow", "-i", "1", "-R", &slug]);
    followed.assert_ok("gea run logs --follow");
    let (a, b) = (followed.stdout.find(&m1), followed.stdout.find(&m2));
    assert!(
        matches!((a, b), (Some(a), Some(b)) if a < b),
        "both markers, in order:\n{}",
        followed.stdout
    );
    let stamped = followed.stdout.lines().any(is_stamped);
    assert!(!stamped, "stamps are stripped:\n{}", followed.stdout);

    let refused = inst.gea(["run", "logs", &id, "--follow", "--dry-run", "-R", &slug]);
    refused.assert_code(2, "--follow under --dry-run").assert_says("--follow");

    let slow = Pushed::new(inst, "run-follow-slow", "main", "[push]", &[("slow", "sleep 600")]);
    let slow_id = running_run(&slow, runner);
    let run = slow_id.to_string();
    let waited = inst.gea(["run", "logs", &run, "--follow", "--timeout", "2s", "-R", &slow.slug()]);
    waited.assert_code(8, "run logs --follow --timeout");
    inst.gea(["run", "cancel", &run, "-R", &slow.slug()]).assert_ok("free the runner");
    wait_run(&slow, slow_id, runner, "was cancelled", |r| r["status"] == "completed");
}

/// A line that starts with the RFC 3339 stamp Gitea puts on every log line.
fn is_stamped(line: &str) -> bool {
    let b = line.as_bytes();
    b.len() > 11
        && b[..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b'T'
}

/// A step that uploads an artifact named `dist` holding `hello.txt` (`hi`), through the v4
/// artifact protocol Gitea serves at `/twirp/github.actions.results.api.v1.ArtifactService`
/// (`routers/api/actions/artifactsv4.go`): `CreateArtifact` answers a signed upload URL, the ZIP
/// is `PUT` there (`comp=block`), and `FinalizeArtifact` confirms it with its size. Only a
/// confirmed v4 artifact is listed by the REST API; v3 uploads are not.
///
/// The host-mode runner has no `node` (so no `actions/upload-artifact`) and no `curl`; busybox
/// `wget` makes the two POSTs, and the PUT goes over bash's `/dev/tcp`. act_runner gives every
/// step `ACTIONS_RESULTS_URL` (Gitea's own address on the Docker network) and
/// `ACTIONS_RUNTIME_TOKEN`, and Gitea's `run_id` is the run's database id, which is the backend
/// id these routes check. Any failure fails the step, and so the test.
const UPLOAD_DIST: &str = r#"set -eu
printf '%s' 'UEsDBBQAAAAAAAAAIVx6em/tAwAAAAMAAAAJAAAAaGVsbG8udHh0aGkKUEsBAhQDFAAAAAAAAAAhXHp6b+0DAAAAAwAAAAkAAAAAAAAAAAAAAIABAAAAAGhlbGxvLnR4dFBLBQYAAAAAAQABADcAAAAqAAAAAAA=' | base64 -d > dist.zip
size=$(wc -c < dist.zip | tr -d ' ')
svc="${ACTIONS_RESULTS_URL%/}/twirp/github.actions.results.api.v1.ArtifactService"
ids="\"workflowRunBackendId\":\"${GITHUB_RUN_ID}\",\"workflowJobRunBackendId\":\"1\",\"name\":\"dist\""
created=$(wget -qO- --header "Authorization: Bearer ${ACTIONS_RUNTIME_TOKEN}" --header 'Content-Type: application/json' --post-data "{${ids},\"version\":4}" "$svc/CreateArtifact")
url=$(printf '%s' "$created" | sed -n 's/.*"signedUploadUrl":"\([^"]*\)".*/\1/p' | sed 's/\\u0026/\&/g')
test -n "$url" || { echo "CreateArtifact answered: $created"; exit 1; }
bash -c 'rest=${1#http://}; hostport=${rest%%/*}; path=/${rest#*/}
exec 3<>"/dev/tcp/${hostport%:*}/${hostport##*:}"
printf "PUT %s&comp=block HTTP/1.1\r\nHost: %s\r\nContent-Type: application/octet-stream\r\nContent-Length: %s\r\nConnection: close\r\n\r\n" "$path" "$hostport" "$2" >&3
cat "$3" >&3
read -r status <&3
case "$status" in *" 200 "*|*" 201 "*) ;; *) echo "UploadArtifact answered: $status"; exit 1;; esac' upload "$url" "$size" dist.zip
wget -qO- --header "Authorization: Bearer ${ACTIONS_RUNTIME_TOKEN}" --header 'Content-Type: application/json' --post-data "{${ids},\"size\":\"${size}\"}" "$svc/FinalizeArtifact""#;

/// Bug this prevents: `run download` writing the wrong bytes, or nothing, for the run's log
/// archive and its artifacts; and a name that matches nothing passing silently.
#[test]
fn run_download_writes_the_log_archive_and_extracts_artifacts() {
    let inst = instance_or_skip!();
    let runner = runner_or_skip!(inst);
    cover!(
        porcelain: ["run download"],
        hits: ["getArtifactsOfRun", "getWorkflowRunLogs", "downloadArtifact"],
    );
    let p = Pushed::new(inst, "run-download", "main", "[push]", &[("build", UPLOAD_DIST)]);
    let slug = p.slug();
    let run = p.wait(1, runner).remove(0);
    let id = id_of(&run).to_string();
    if run["conclusion"] != "success" {
        let log = inst.gea(["run", "logs", &id, "-R", &slug]);
        panic!("the upload step failed ({}):\n{}{}", run["conclusion"], log.stdout, log.stderr);
    }
    let out = tempfile::tempdir().expect("a scratch directory");
    let dir = out.path().display().to_string();

    inst.gea(["run", "download", &id, "--logs", "-D", &dir, "-R", &slug])
        .assert_ok("gea run download --logs");
    let archive = std::fs::read(out.path().join(format!("run-{id}-logs.zip"))).expect("written");
    assert!(archive.starts_with(b"PK\x03\x04"), "not a zip archive: {} bytes", archive.len());
    inst.gea(["run", "download", &id, "--logs", "-D", &dir, "-R", &slug])
        .assert_code(2, "a second download onto the same file")
        .assert_says("--clobber");

    let nope = inst.gea(["run", "download", &id, "-n", "nope", "-D", &dir, "-R", &slug]);
    nope.assert_code(2, "an artifact name the run does not have");

    let (code, body) = p.repo.api("GET", &format!("actions/runs/{id}/artifacts"), None);
    assert_eq!(code, 200, "{body}");
    let listed: Value = serde_json::from_str(&body).expect("artifacts");
    let names: Vec<&str> = listed["artifacts"]
        .as_array()
        .map(|a| a.iter().filter_map(|x| x["name"].as_str()).collect())
        .unwrap_or_default();
    assert_eq!(names, ["dist"], "the run's artifacts: {body}");

    // Every artifact, each into a directory of its name.
    inst.gea(["run", "download", &id, "-D", &dir, "-R", &slug]).assert_ok("gea run download");
    let hello = std::fs::read_to_string(out.path().join("dist/hello.txt")).expect("extracted");
    assert_eq!(hello, "hi\n");
    // One named artifact, straight into the directory.
    let one = out.path().join("one");
    let one_dir = one.display().to_string();
    inst.gea(["run", "download", &id, "-n", "dist", "-D", &one_dir, "-R", &slug])
        .assert_ok("gea run download -n dist");
    assert_eq!(std::fs::read_to_string(one.join("hello.txt")).expect("extracted"), "hi\n");
    inst.gea(["run", "download", &id, "-n", "dist", "--zip", "-D", &dir, "-R", &slug])
        .assert_ok("gea run download --zip");
    let zipped = std::fs::read(out.path().join("dist.zip")).expect("the archive");
    assert!(zipped.starts_with(b"PK\x03\x04"));
}

/// Bug this prevents: `workflow run --follow` returning before the run ends, printing nothing,
/// or exiting 0 for a run that failed; a disabled workflow answering a dispatch with an error
/// that does not say it is disabled; and `workflow view` showing nothing of the runs it started.
#[test]
fn workflow_run_follow_prints_the_jobs_log_and_exits_1_on_failure() {
    let inst = instance_or_skip!();
    let runner = runner_or_skip!(inst);
    cover!(
        porcelain: ["workflow run", "workflow view"],
        hits: ["ActionsDispatchWorkflow", "listWorkflowRunJobs", "downloadActionsRunJobLogs", "ActionsListWorkflowRuns"],
    );
    let marker = unique_marker("dispatched");
    let script = fail_after(&marker);
    let p = Pushed::new(inst, "wf-follow", "main", "[workflow_dispatch]", &[("bad", &script)]);
    let slug = p.slug();

    let followed = inst
        .gea(["workflow", "run", "ci.yml", "--ref", "main", "--follow", "-i", "1", "-R", &slug]);
    followed.assert_code(1, "workflow run --follow of a failing workflow");
    assert!(followed.stdout.contains(&marker), "the job's log is printed:\n{}", followed.stdout);
    let runs = p.wait(1, runner);
    let id = id_of(&runs[0]);

    let by_name = inst.gea(["workflow", "view", "CI", "-R", &slug]);
    by_name.assert_ok("workflow view by display name").assert_says(&format!("run {id}"));
    let web = inst.gea(["workflow", "view", "ci.yml", "--web", "-R", &slug]);
    web.assert_ok("workflow view --web in a pipe").assert_says("/actions?workflow=ci.yml");

    inst.gea(["workflow", "disable", "ci.yml", "-R", &slug]).assert_ok("workflow disable");
    let refused = inst.gea(["workflow", "run", "ci.yml", "--ref", "main", "-R", &slug]);
    refused.assert_code(2, "dispatching a disabled workflow").assert_says("workflow enable");
}
