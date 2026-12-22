//! `gea run download`: a run's artifacts, unpacked, or its log archive.
//!
//! Every way gea writes a run's files to disk is this one leaf, which `--dry-run` refuses as a
//! whole; `run logs` stays a text pump that the global `--output` can redirect.
//!
//! * **Artifacts.** Gitea serves each as a ZIP archive. They are unpacked by default, as `gh run
//!   download` does — into `<dir>/<name>/`, or straight into `<dir>` when one `-n` picks a single
//!   artifact — and `--zip` keeps the archive as `<dir>/<name>.zip` instead. A rerun uploads its
//!   artifacts again under the same names; the newest of each name (the highest id) is the one
//!   downloaded. Expired artifacts are skipped with a note.
//! * **`--logs`.** The run's log archive, a ZIP of every job's log, written as
//!   `run-<id>-logs.zip`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use gitea_client::Api;
use gitea_core::error::{Error, ErrorKind, Result};
use gitea_core::types::RepoSlug;
use gitea_model::{ActionArtifact, ActionWorkflowRun};

use super::artifacts::list_artifacts;
use super::pick::{Pickable, run_or_pick};
use super::run_ref::{Fallback, resolve_run};
use super::{DownloadArgs, here_for, int};
use crate::cmd::support::download::{self, Unpack};
use crate::cmd::support::resolve::{Matching, Noun, pick};
use crate::cmd::support::transfer::{ProgressBar, SaveArgs, Sink};
use crate::cmd::support::{self, Emit, Window, usage};
use crate::global::GlobalOpts;
use crate::output::table::defang_line;
use crate::output::{Dest, Term};
use crate::runtime::Runtime;

/// An artifact, called by its name.
const ARTIFACT: Noun = Noun {
    one: "artifact",
    many: "artifacts",
    called: "named",
    keys: "names",
    field: "name",
    prose: false,
};

pub(super) async fn download(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &DownloadArgs,
) -> Result<()> {
    check_output(args)?;
    let here = &here_for(rt, globals, args.run.as_ref())?;
    let slug = &here.slug;
    let given = run_or_pick(rt, api, slug, args.run.as_ref(), Pickable::Any).await?;
    let run = resolve_run(api, here, &given, Fallback::ToNumber).await?;
    let term = *rt.term();
    if args.logs {
        return log_archive(emit, &term, globals, api, slug, &run, &args.dest).await;
    }
    let everything = Window::new(None, &GlobalOpts { paginate: true, ..GlobalOpts::default() });
    let listed = list_artifacts(api, slug, Some(run.id), None, everything).await?;
    let chosen = choose(slug, &run, &listed.items, &args.name)?;
    // One `-n` (however often it was repeated) unpacks straight into the directory.
    let one = !args.name.is_empty() && chosen.len() == 1;
    if chosen.is_empty() {
        support::note(&term, &format!("run {} has no artifacts", run.id));
        return Ok(());
    }
    let (live, expired): (Vec<&ActionArtifact>, Vec<&ActionArtifact>) =
        chosen.into_iter().partition(|a| !a.expired);
    for a in &expired {
        support::note(&term, &format!("{} has expired; skipping", defang_line(&a.name)));
    }
    if live.is_empty() {
        return Err(Error::new(ErrorKind::StateConflict {
            resource: Some(format!("the artifacts of run {}", run.id)),
            state: Some("expired".to_owned()),
            server_message: String::new(),
        }));
    }
    if args.zip {
        return keep_archives(emit, &term, globals, api, slug, &live, &args.dest).await;
    }
    // Every archive is spooled to a temporary file and placed before any is unpacked, so a file
    // already there under the last artifact, or one two artifacts would both write, refuses the
    // download before the first artifact is written.
    // -D is made now, right before the first archive is spooled beside it, and taken away again
    // if the plan refuses: nothing was written, so nothing should be left behind.
    let made = download::unpack_dir(&args.dest)?;
    let planned = match plan_all(api, slug, &live, &made.path, one, &args.dest, &term).await {
        Ok(planned) => planned,
        Err(e) => {
            made.undo();
            return Err(e);
        }
    };
    for (artifact, into, unpack) in planned {
        let skipped = unpack.skipped();
        let written = unpack.write()?;
        if emit.machine() {
            continue;
        }
        let name = defang_line(&artifact.name);
        let into = defang_line(&into.display().to_string());
        // Every file kept by --skip-existing is not an empty artifact: say there was nothing to do.
        let line = match (written.len(), skipped) {
            (0, 1) => {
                format!("nothing to download for {name}: its one file already exists in {into}")
            }
            (0, n) if n > 1 => {
                format!("nothing to download for {name}: all {n} files already exist in {into}")
            }
            (n, _) => format!("Downloaded {name} into {into} ({n} files)"),
        };
        emit.text(&format!("{line}\n"))?;
    }
    Ok(())
}

/// Spool every artifact into `dir` and place its entries, refusing before anything is written
/// when a file is already there or two artifacts would write one path.
async fn plan_all<'a>(
    api: &Api,
    slug: &RepoSlug,
    live: &[&'a ActionArtifact],
    dir: &Path,
    one: bool,
    save: &SaveArgs,
    term: &Term,
) -> Result<Vec<(&'a ActionArtifact, PathBuf, Unpack<std::fs::File>)>> {
    let mut planned = Vec::with_capacity(live.len());
    let mut claimed: BTreeMap<String, &str> = BTreeMap::new();
    for artifact in live {
        let (_, mut body) =
            api.artifact().download(&slug.owner, &slug.name, &artifact.id.to_string()).await?;
        let size = u64::try_from(artifact.size_in_bytes).ok();
        let bar = ProgressBar::for_transfer(term, &artifact.name, size);
        let spooled = download::spool(&mut body, dir, &bar).await?;
        bar.finish();
        let into = if one { dir.to_owned() } else { dir.join(base_name(&artifact.name)?) };
        let unpack = Unpack::plan(spooled, &into, save, term)?;
        for path in unpack.files() {
            claim(&mut claimed, path, &artifact.name)?;
        }
        planned.push((*artifact, into, unpack));
    }
    Ok(planned)
}

/// `--zip`: each artifact's archive as `<name>.zip`, every destination checked before any is
/// written.
async fn keep_archives(
    emit: &mut Emit,
    term: &Term,
    globals: &GlobalOpts,
    api: &Api,
    slug: &RepoSlug,
    live: &[&ActionArtifact],
    dest: &SaveArgs,
) -> Result<()> {
    let mut wanted = Vec::with_capacity(live.len());
    let mut claimed: BTreeMap<String, &str> = BTreeMap::new();
    for artifact in live {
        // raw on purpose: a file name, which `destination` checks before anything is written
        let name = format!("{}.zip", artifact.name);
        let to = dest.destination(&name)?;
        if let Dest::File(path) = &to {
            claim(&mut claimed, path, &artifact.name)?;
        }
        if dest.proceed(term, &to)? {
            wanted.push((artifact, name, to));
        }
    }
    let mut sink = Sink { emit, term, force: globals.force, debug: globals.debug };
    for (artifact, name, to) in wanted {
        let (mime, mut body) =
            api.artifact().download(&slug.owner, &slug.name, &artifact.id.to_string()).await?;
        let size = u64::try_from(artifact.size_in_bytes).ok();
        sink.save(mime.as_str(), &mut body, &to, &name, size).await?;
    }
    Ok(())
}

/// Record that `artifact` writes `path`, refusing a path another artifact of the same download
/// already writes: the second would silently replace the first, whatever `--clobber` says.
fn claim<'a>(
    claimed: &mut BTreeMap<String, &'a str>,
    path: &Path,
    artifact: &'a str,
) -> Result<()> {
    // Keyed as the file system tells names apart: `Build/out.txt` and `build/out.txt` are one
    // file where it ignores case.
    match claimed.insert(download::collision_key(path), artifact) {
        Some(other) => Err(usage(format!(
            "artifacts {} and {} would both write {}; download them one at a time with -n, into \
             different directories with -D",
            defang_line(other),
            defang_line(artifact),
            defang_line(&path.display().to_string())
        ))),
        _ => Ok(()),
    }
}

/// `-O` names one file: the log archive, or one artifact kept as its archive.
fn check_output(args: &DownloadArgs) -> Result<()> {
    if args.dest.output.is_some() && !args.logs && !(args.zip && distinct(&args.name) == 1) {
        return Err(usage(
            "-O writes one file: use it with --logs, or with --zip and a single -n/--name; \
             -D/--dir takes every artifact",
        ));
    }
    Ok(())
}

/// How many different names `names` holds: `-n dist -n dist` is one.
fn distinct(names: &[String]) -> usize {
    names.iter().collect::<std::collections::BTreeSet<_>>().len()
}

/// `run-<id>-logs.zip`, the run's log archive.
async fn log_archive(
    emit: &mut Emit,
    term: &Term,
    globals: &GlobalOpts,
    api: &Api,
    slug: &RepoSlug,
    run: &ActionWorkflowRun,
    dest: &SaveArgs,
) -> Result<()> {
    let name = format!("run-{}-logs.zip", run.id);
    let to = dest.destination(&name)?;
    if !dest.proceed(term, &to)? {
        return Ok(());
    }
    let (mime, mut body) =
        api.repo().get_workflow_run_logs(&slug.owner, &slug.name, int(run.id.get())?).await?;
    let mut sink = Sink { emit, term, force: globals.force, debug: globals.debug };
    sink.save(mime.as_str(), &mut body, &to, &name, None).await?;
    Ok(())
}

/// The artifacts to download: the newest of each name (a rerun uploads again under the same
/// name), narrowed to `names` when given. A name the run has no artifact of is refused with the
/// names it has.
pub(super) fn choose<'a>(
    slug: &RepoSlug,
    run: &ActionWorkflowRun,
    artifacts: &'a [ActionArtifact],
    names: &[String],
) -> Result<Vec<&'a ActionArtifact>> {
    let mut newest: Vec<&ActionArtifact> = Vec::new();
    for a in artifacts {
        match newest.iter_mut().find(|n| n.name == a.name) {
            Some(n) if n.id.get() < a.id.get() => *n = a,
            Some(_) => {}
            None => newest.push(a),
        }
    }
    if names.is_empty() {
        return Ok(newest);
    }
    let place = format!("run {}", run.id);
    let collection = format!("repos/{slug}/actions/artifacts");
    let mut chosen: Vec<&ActionArtifact> = Vec::with_capacity(names.len());
    for name in names {
        let a =
            pick(&newest, name, |a| a.name.as_str(), Matching::Exact).copied().map_err(|miss| {
                miss.into_error(ARTIFACT, name, &place, &collection, |a| a.id.to_string())
            })?;
        // `-n dist -n dist` asks for one artifact, not for it to be written twice.
        if !chosen.iter().any(|c| c.id == a.id) {
            chosen.push(a);
        }
    }
    Ok(chosen)
}

/// The directory an artifact unpacks into: its name, which the server chose, as one path
/// component and nothing more.
fn base_name(name: &str) -> Result<&std::ffi::OsStr> {
    Path::new(name).file_name().filter(|base| *base == std::ffi::OsStr::new(name)).ok_or_else(
        || {
            usage(format!(
                "the artifact name {} is not a usable directory name",
                crate::output::table::defang_quoted(name)
            ))
        },
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gitea_core::http::transport::Canned;
    use gitea_core::types::ids::{ArtifactId, RunId};

    use super::*;
    use crate::cmd::support::testing;

    fn artifact(id: i64, name: &str, expired: bool) -> ActionArtifact {
        ActionArtifact { id: ArtifactId::new(id), name: name.into(), expired, ..Default::default() }
    }

    fn run() -> ActionWorkflowRun {
        ActionWorkflowRun { id: RunId::new(7), ..Default::default() }
    }

    /// Bug this prevents: two artifacts of one download writing the same file, the second
    /// silently replacing the first though nothing said `--clobber`.
    #[test]
    fn two_artifacts_writing_one_path_are_refused() {
        let mut claimed = BTreeMap::new();
        claim(&mut claimed, Path::new("out/a.txt"), "dist").unwrap();
        claim(&mut claimed, Path::new("out/b.txt"), "docs").unwrap();
        let err = claim(&mut claimed, Path::new("out/a.txt"), "docs").unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        assert!(err.to_string().contains("dist and docs would both write"), "{err}");
    }

    #[test]
    fn newest_artifact_per_name_wins_after_a_rerun() {
        let all =
            [artifact(1, "dist", false), artifact(3, "dist", false), artifact(2, "docs", false)];
        let ids = |names: &[String]| -> Vec<i64> {
            choose(&RepoSlug::new("o", "r"), &run(), &all, names)
                .unwrap()
                .iter()
                .map(|a| a.id.get())
                .collect()
        };
        assert_eq!(ids(&[]), [3, 2]);
        assert_eq!(ids(&["dist".into()]), [3]);
        assert_eq!(ids(&["dist".into(), "docs".into(), "dist".into()]), [3, 2]);
        let err = choose(&RepoSlug::new("o", "r"), &run(), &all, &["nope".into()]).unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        assert!(err.to_string().contains("dist, docs"), "{err}");
    }

    /// Bug this prevents: a run with more than one page of artifacts losing the rest, because
    /// the route pages though the specification declares no page parameters.
    #[tokio::test]
    async fn every_page_of_a_runs_artifacts_is_read() {
        let fake = Arc::new(testing::on_fn(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/actions/runs/7/artifacts",
            |call| {
                let page: i64 = call.query_param("page").and_then(|p| p.parse().ok()).unwrap_or(1);
                let size: i64 =
                    call.query_param("limit").and_then(|p| p.parse().ok()).unwrap_or(30);
                let items: Vec<String> = ((page - 1) * size + 1..=(page * size).min(70))
                    .map(|id| format!(r#"{{"id":{id},"name":"a{id}"}}"#))
                    .collect();
                Canned::json(
                    200,
                    format!(r#"{{"total_count":70,"artifacts":[{}]}}"#, items.join(",")),
                )
            },
        ));
        let everything = Window::new(None, &GlobalOpts { paginate: true, ..GlobalOpts::default() });
        let found = list_artifacts(
            &testing::api(Arc::clone(&fake)),
            &RepoSlug::new("o", "r"),
            Some(RunId::new(7)),
            None,
            everything,
        )
        .await
        .unwrap();
        assert_eq!(found.items.len(), 70);
        assert_eq!(
            testing::page_requests(&fake, "/api/v1/repos/o/r/actions/runs/7/artifacts"),
            ["page=1 limit=50", "page=2 limit=50"]
        );
    }

    #[test]
    fn o_needs_zip_and_one_name() {
        let args = |name: &[&str], zip: bool, logs: bool| DownloadArgs {
            run: None,
            name: name.iter().map(|s| (*s).to_owned()).collect(),
            zip,
            logs,
            dest: SaveArgs { output: Some("out.zip".into()), ..SaveArgs::default() },
        };
        assert!(check_output(&args(&[], false, true)).is_ok());
        assert!(check_output(&args(&["dist"], true, false)).is_ok());
        assert_eq!(check_output(&args(&["dist"], false, false)).unwrap_err().exit_code(), 2);
        assert_eq!(check_output(&args(&["a", "b"], true, false)).unwrap_err().exit_code(), 2);
    }

    #[test]
    fn an_artifact_name_cannot_choose_the_directory() {
        assert!(base_name("dist").is_ok());
        assert!(base_name("../dist").is_err());
        assert!(base_name("a/b").is_err());
    }

    fn fake_run(artifacts: &str) -> Arc<gitea_core::http::FakeTransport> {
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/actions/runs/7",
            Canned::json(200, r#"{"id":7,"status":"completed","conclusion":"success"}"#),
        );
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/actions/runs/7/artifacts",
            Canned::json(200, artifacts),
        );
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/actions/runs/7/logs",
            Canned::bytes(200, "application/zip", "PK\x03\x04logs"),
        );
        Arc::new(testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/actions/artifacts/5/zip",
            Canned::bytes(
                200,
                "application/zip",
                crate::cmd::support::download::tests::zip_of(&[("hello.txt", "hi")]),
            ),
        ))
    }

    /// Bug this prevents: the first artifact unpacked before a file already there under the
    /// second refuses the download, leaving half of it on disk.
    #[test]
    fn a_conflict_in_any_artifact_writes_none_of_them() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("docs")).unwrap();
        std::fs::write(tmp.path().join("docs/hello.txt"), "mine").unwrap();
        let dir = tmp.path().display().to_string();
        let fake = Arc::try_unwrap(fake_run(
            r#"{"total_count":2,"artifacts":[{"id":5,"name":"dist"},{"id":6,"name":"docs"}]}"#,
        ))
        .unwrap_or_else(|_| unreachable!());
        let fake = Arc::new(testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/actions/artifacts/6/zip",
            Canned::bytes(
                200,
                "application/zip",
                crate::cmd::support::download::tests::zip_of(&[("hello.txt", "hi")]),
            ),
        ));
        let (result, _) = testing::run_captured(
            &["run", "download", "7", "-D", &dir, "-R", "o/r"],
            fake,
            testing::checkout,
        );
        assert_eq!(result.unwrap_err().exit_code(), 2);
        assert!(!tmp.path().join("dist").exists(), "nothing was unpacked");
        assert_eq!(std::fs::read_to_string(tmp.path().join("docs/hello.txt")).unwrap(), "mine");
    }

    /// Bug this prevents: a second `--skip-existing` download, where every file was already
    /// there, reporting `Downloaded dist into … (0 files)`, which reads as an empty artifact.
    #[test]
    fn skip_existing_with_every_file_there_says_there_was_nothing_to_download() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("dist")).unwrap();
        std::fs::write(tmp.path().join("dist/hello.txt"), "mine").unwrap();
        let dir = tmp.path().display().to_string();
        let fake = fake_run(r#"{"total_count":1,"artifacts":[{"id":5,"name":"dist"}]}"#);
        let (result, out) = testing::run_captured(
            &["run", "download", "7", "--skip-existing", "-D", &dir, "-R", "o/r"],
            fake,
            testing::checkout,
        );
        result.unwrap();
        assert!(!out.contains("Downloaded"), "{out}");
        assert!(out.contains("nothing to download for dist: its one file already exists"), "{out}");
        assert_eq!(std::fs::read_to_string(tmp.path().join("dist/hello.txt")).unwrap(), "mine");
    }

    /// Bug this prevents: `--zip` printing an artifact's server-chosen name raw in its
    /// "Downloaded" line, so an escape sequence in the name reached the terminal.
    #[test]
    fn a_kept_archives_report_defangs_the_artifact_name() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().display().to_string();
        let fake =
            fake_run(r#"{"total_count":1,"artifacts":[{"id":5,"name":"ev\u001b]0;x\u0007il"}]}"#);
        let (result, out) = testing::run_captured(
            &["run", "download", "7", "--zip", "-D", &dir, "-R", "o/r"],
            fake,
            testing::checkout,
        );
        result.unwrap();
        assert!(out.contains("Downloaded"), "{out}");
        assert!(!out.contains('\x1b') && !out.contains('\x07'), "{out:?}");
    }

    /// Bug this prevents: a refused download leaving behind the -D directory it created, when
    /// its help says it is created only when the first file is written.
    #[test]
    fn a_refused_unpack_leaves_no_directory_it_created() {
        let tmp = tempfile::tempdir().unwrap();
        let fresh = tmp.path().join("fresh/out");
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/actions/runs/7",
            Canned::json(200, r#"{"id":7,"status":"completed","conclusion":"success"}"#),
        );
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/actions/runs/7/artifacts",
            Canned::json(200, r#"{"total_count":1,"artifacts":[{"id":5,"name":"dist"}]}"#),
        );
        // An archive whose entry climbs out of the directory: refused once it is read.
        let fake = Arc::new(testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/actions/artifacts/5/zip",
            Canned::bytes(
                200,
                "application/zip",
                crate::cmd::support::download::tests::zip_of(&[("../evil.txt", "x")]),
            ),
        ));
        let (result, _) = testing::run_captured(
            &["run", "download", "7", "-D", &fresh.display().to_string(), "-R", "o/r"],
            fake,
            testing::checkout,
        );
        assert_eq!(result.unwrap_err().exit_code(), 2);
        assert!(!tmp.path().join("fresh").exists(), "the refused run left -D behind");
    }

    #[test]
    fn logs_archive_is_written_to_run_id_logs_zip() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().display().to_string();
        let fake = fake_run(r#"{"total_count":0,"artifacts":[]}"#);
        let (result, out) = testing::run_captured(
            &["run", "download", "7", "--logs", "-D", &dir, "-R", "o/r"],
            Arc::clone(&fake),
            testing::checkout,
        );
        result.unwrap();
        let bytes = std::fs::read(tmp.path().join("run-7-logs.zip")).unwrap();
        assert!(bytes.starts_with(b"PK\x03\x04"));
        assert!(out.contains("run-7-logs.zip"), "{out}");
    }

    #[test]
    fn an_artifact_is_unpacked_into_a_directory_of_its_name() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().display().to_string();
        let fake = fake_run(
            r#"{"total_count":2,"artifacts":[{"id":5,"name":"dist"},{"id":4,"name":"old","expired":true}]}"#,
        );
        let (result, _) = testing::run_captured(
            &["run", "download", "7", "-D", &dir, "-R", "o/r"],
            Arc::clone(&fake),
            testing::checkout,
        );
        result.unwrap();
        assert_eq!(std::fs::read_to_string(tmp.path().join("dist/hello.txt")).unwrap(), "hi");

        // Every chosen artifact expired: an error, not an empty success.
        let (result, _) = testing::run_captured(
            &["run", "download", "7", "-n", "old", "-D", &dir, "-R", "o/r"],
            Arc::clone(&fake),
            testing::checkout,
        );
        let err = result.unwrap_err();
        assert_eq!(err.exit_code(), 1, "{err}");
        assert!(err.to_string().contains("expired"), "{err}");
    }
}
