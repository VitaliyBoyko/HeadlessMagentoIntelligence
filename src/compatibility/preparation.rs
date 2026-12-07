use std::{
    collections::BTreeMap,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tempfile::NamedTempFile;

use crate::{discovery::read_limited, index::acquire_lock};

use super::{
    archive::{self, MAX_SNAPSHOT_BYTES, Progress, SNAPSHOT_VERSION, Snapshot, Summary},
    releases::Version,
};

const RETENTION: Duration = Duration::from_secs(30 * 24 * 60 * 60);
pub(super) const MAX_REPORTS: usize = 100;
const MAX_REPORT_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum State {
    Running,
    Completed,
    Cancelled,
    Failed,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Run {
    pub id: Option<String>,
    pub version: String,
    pub state: State,
    pub progress: Progress,
    pub summary: Option<Summary>,
    #[serde(default)]
    snapshot_version: Option<u32>,
    pub error: Option<String>,
    pub continuation: Map<String, Value>,
}

impl Run {
    pub(super) fn release_data_ready(&self) -> bool {
        self.state == State::Completed && self.snapshot_version == Some(SNAPSHOT_VERSION)
    }
}

#[derive(Default)]
pub(super) struct Preparation {
    active: Option<Active>,
}

struct Active {
    run: Arc<Mutex<Run>>,
    cancelled: Arc<AtomicBool>,
    worker: JoinHandle<()>,
}

impl Preparation {
    pub(super) fn start(
        &mut self,
        store: &Path,
        version: String,
        continuation: Map<String, Value>,
    ) -> Result<Run> {
        self.start_with(store, version, continuation, archive::download)
    }

    pub(super) fn start_with(
        &mut self,
        store: &Path,
        version: String,
        continuation: Map<String, Value>,
        prepare: impl FnOnce(
            &str,
            &Path,
            &dyn Fn() -> bool,
            &mut dyn FnMut(Progress),
        ) -> Result<Snapshot>
        + Send
        + 'static,
    ) -> Result<Run> {
        self.reap()?;
        ensure!(
            Version::parse(&version).is_some(),
            "Invalid Magento release."
        );
        if let Some(run) = cached_run(store, &version, &continuation) {
            return Ok(run);
        }
        if let Some(active) = &self.active {
            let run = active.run.lock().expect("preparation run");
            if run.state == State::Running && run.version == version {
                return Ok(Run {
                    continuation,
                    ..run.clone()
                });
            }
            bail!("A release preparation is still active. Follow its results or cancel it first.");
        }
        fs::create_dir_all(store.join("releases"))?;
        fs::create_dir_all(store.join("reports"))?;
        let lock = acquire_lock(&store.join("prepare.lock"))?;
        // A different session may have published this release just before releasing the lock.
        if let Some(run) = cached_run(store, &version, &continuation) {
            return Ok(run);
        }
        prune(store, valid_id)?;
        let marker = tempfile::Builder::new()
            .prefix("prepare-")
            .rand_bytes(24)
            .tempfile_in(store)?;
        let id = marker
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .context("Non-UTF-8 run ID")?;
        let report = report_path(store, id);
        let start = Run {
            id: Some(id.into()),
            version,
            state: State::Running,
            progress: Progress::downloading(),
            summary: None,
            snapshot_version: None,
            error: None,
            continuation,
        };
        write_json(&report, &start)?;
        let run = Arc::new(Mutex::new(start.clone()));
        let cancelled = Arc::new(AtomicBool::new(false));
        let running = Arc::clone(&run);
        let stop = Arc::clone(&cancelled);
        let directory = store.to_owned();
        let version = start.version.clone();
        let worker_report = report.clone();
        let worker = match thread::Builder::new()
            .name("magento-release-preparation".into())
            .spawn(move || {
                // Keep the per-project preparation writer until publication is complete.
                let _lock: File = lock;
                let mut info = |progress| {
                    let mut run = running.lock().expect("preparation run");
                    if run.state == State::Running {
                        run.progress = progress;
                    }
                };
                let result = prepare(
                    &version,
                    &directory,
                    &|| stop.load(Ordering::Acquire),
                    &mut info,
                )
                .and_then(|snapshot| {
                    snapshot.validate(&version)?;
                    let destination = snapshot_path(&directory, &version);
                    let staged = stage_json(&destination, &snapshot)?;
                    ensure!(
                        staged.as_file().metadata()?.len() <= MAX_SNAPSHOT_BYTES,
                        "The prepared snapshot exceeds its storage limit."
                    );
                    Ok((snapshot, staged, destination))
                });
                let mut run = running.lock().expect("preparation run");
                if run.state != State::Running {
                    return;
                }
                if stop.load(Ordering::Acquire) {
                    run.state = State::Cancelled;
                    run.progress.phase = "cancelled".into();
                    let _ = write_json(&worker_report, &*run);
                    return;
                }
                let committed = result.and_then(|(snapshot, staged, destination)| {
                    staged.persist(destination)?;
                    Ok(snapshot.summary)
                });
                match committed {
                    Ok(summary) => {
                        run.state = State::Completed;
                        run.progress.phase = "ready".into();
                        run.summary = Some(summary);
                        run.snapshot_version = Some(SNAPSHOT_VERSION);
                    }
                    Err(error) => {
                        run.state = State::Failed;
                        run.progress.phase = "failed".into();
                        run.error = Some(format!("{error:#}"));
                    }
                }
                if let Err(error) = write_json(&worker_report, &*run) {
                    run.state = State::Failed;
                    run.progress.phase = "failed".into();
                    run.error = Some(format!("Could not archive preparation result: {error:#}"));
                }
            }) {
            Ok(worker) => worker,
            Err(error) => {
                let mut failed = start;
                failed.state = State::Failed;
                failed.progress.phase = "failed".into();
                failed.error = Some(format!("Could not start preparation: {error}"));
                write_json(&report, &failed)?;
                return Ok(failed);
            }
        };
        self.active = Some(Active {
            run,
            cancelled,
            worker,
        });
        Ok(start)
    }

    pub(super) fn active_run(&self) -> Option<Run> {
        let run = self.active.as_ref()?.run.lock().expect("preparation run");
        (run.state == State::Running).then(|| run.clone())
    }

    pub(super) fn results(&mut self, store: &Path, id: &str, cancel: bool) -> Result<Option<Run>> {
        ensure!(valid_id(id), "Invalid preparation runId.");
        if let Some(active) = &self.active {
            let mut run = active.run.lock().expect("preparation run");
            if run.id.as_deref() == Some(id) {
                if cancel && run.state == State::Running {
                    let mut cancelled = run.clone();
                    cancelled.state = State::Cancelled;
                    cancelled.progress.phase = "cancelled".into();
                    write_json(&report_path(store, id), &cancelled)?;
                    active.cancelled.store(true, Ordering::Release);
                    *run = cancelled;
                }
                return Ok(Some(run.clone()));
            }
        }
        let path = report_path(store, id);
        let Some(mut run) = read_report(&path, id)? else {
            return Ok(None);
        };
        if run.state == State::Running {
            let lock = match acquire_lock(&store.join("prepare.lock")) {
                Ok(lock) => lock,
                Err(error)
                    if error
                        .downcast_ref::<std::fs::TryLockError>()
                        .is_some_and(|e| matches!(e, std::fs::TryLockError::WouldBlock)) =>
                {
                    ensure!(
                        !cancel,
                        "This preparation is owned by another active session."
                    );
                    return Ok(Some(run));
                }
                Err(error) => return Err(error),
            };
            // Recheck after gaining ownership to avoid changing a just-completed report.
            let Some(latest) = read_report(&path, id)? else {
                return Ok(None);
            };
            run = latest;
            if run.state == State::Running {
                run.state = State::Failed;
                run.progress.phase = "interrupted".into();
                run.error =
                    Some("The previous server stopped before archiving this preparation.".into());
                write_json(&path, &run)?;
            }
            drop(lock);
        }
        Ok(Some(run))
    }

    fn reap(&mut self) -> Result<()> {
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.worker.is_finished())
        {
            let active = self.active.take().expect("finished preparation");
            active.worker.join().map_err(|_| {
                anyhow::anyhow!("The release preparation worker stopped unexpectedly.")
            })?;
        }
        Ok(())
    }
}

impl Drop for Preparation {
    fn drop(&mut self) {
        if let Some(active) = self.active.take() {
            active.cancelled.store(true, Ordering::Release);
            let _ = active.worker.join();
        }
    }
}

pub(super) fn catalog(store: &Path) -> Result<(Vec<String>, BTreeMap<String, String>)> {
    let dir = store.join("releases");
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok((Vec::new(), BTreeMap::new()));
        }
        Err(error) => return Err(error.into()),
    };
    let mut versions = Vec::new();
    let mut warnings = BTreeMap::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let Some(name) = path.file_stem().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(version) = Version::parse(name) else {
            continue;
        };
        match prepared(store, name) {
            Ok(Some(_)) => versions.push((version, name.to_owned())),
            Ok(None) => {}
            Err(error) => {
                warnings.insert(name.to_owned(), format!("{error:#}"));
            }
        }
    }
    versions.sort();
    Ok((
        versions.into_iter().map(|(_, name)| name).collect(),
        warnings,
    ))
}

fn cached_run(store: &Path, version: &str, continuation: &Map<String, Value>) -> Option<Run> {
    let snapshot = prepared(store, version).ok().flatten()?;
    let processed = snapshot.summary.processed_files;
    Some(Run {
        id: None,
        version: version.into(),
        state: State::Completed,
        progress: Progress {
            phase: "ready".into(),
            processed_files: processed,
            total_files: processed,
            ..Progress::downloading()
        },
        summary: Some(snapshot.summary),
        snapshot_version: Some(SNAPSHOT_VERSION),
        error: None,
        continuation: continuation.clone(),
    })
}

pub(super) fn prepared(store: &Path, version: &str) -> Result<Option<Snapshot>> {
    let file = snapshot_path(store, version);
    let bytes = match read_limited(&file, MAX_SNAPSHOT_BYTES) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let snapshot: Snapshot =
        serde_json::from_slice(&bytes).context("Invalid cached release snapshot")?;
    snapshot.validate(version)?;
    Ok(Some(snapshot))
}

fn snapshot_path(store: &Path, version: &str) -> PathBuf {
    store.join("releases").join(format!("{version}.json"))
}

pub(super) fn report_info(store: &Path, id: &str) -> Value {
    json!({"path":report_path(store, id),"retentionDays":30,"maxReports":MAX_REPORTS})
}

pub(super) fn valid_id(id: &str) -> bool {
    valid_run_id("prepare-", id)
}

pub(super) fn valid_run_id(prefix: &str, id: &str) -> bool {
    id.strip_prefix(prefix).is_some_and(|suffix| {
        suffix.len() == 24 && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
    })
}

pub(super) fn report_path(store: &Path, id: &str) -> PathBuf {
    store.join("reports").join(format!("{id}.json"))
}

fn read_report(path: &Path, id: &str) -> Result<Option<Run>> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if expired(metadata.modified()?) {
        return Ok(None);
    }
    let bytes = read_limited(path, MAX_REPORT_BYTES)?;
    let run: Run = serde_json::from_slice(&bytes).context("Invalid preparation report")?;
    ensure!(
        run.id.as_deref() == Some(id) && Version::parse(&run.version).is_some(),
        "Invalid preparation report identity."
    );
    Ok(Some(run))
}

pub(super) fn expired(modified: SystemTime) -> bool {
    modified.elapsed().is_ok_and(|age| age >= RETENTION)
}

pub(super) fn prune(store: &Path, valid_id: impl Fn(&str) -> bool) -> Result<()> {
    let mut newest = Vec::new();
    for report in fs::read_dir(store.join("reports"))? {
        let report = report?;
        let path = report.path();
        if path.extension().is_some_and(|ext| ext == "json")
            && path
                .file_stem()
                .and_then(|name| name.to_str())
                .is_some_and(&valid_id)
            && report.file_type()?.is_file()
        {
            newest.push((report.metadata()?.modified()?, path));
        }
    }
    newest.sort_by(|a, b| b.cmp(a));
    for (index, (modified, path)) in newest.into_iter().enumerate() {
        if index >= MAX_REPORTS - 1 || expired(modified) {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

pub(super) fn stage_json(path: &Path, value: &impl Serialize) -> Result<NamedTempFile> {
    let mut file = NamedTempFile::new_in(path.parent().expect("state file directory"))?;
    {
        use io::Write;
        let mut writer = io::BufWriter::new(file.as_file_mut());
        serde_json::to_writer(&mut writer, value)?;
        writer.flush()?;
    }
    file.as_file().sync_all()?;
    Ok(file)
}

pub(super) fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    stage_json(path, value)?.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn finished(preparation: &mut Preparation, store: &Path, id: &str) -> Run {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            let run = preparation.results(store, id, false).unwrap().unwrap();
            if run.state != State::Running {
                return run;
            }
            assert!(std::time::Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn archives_a_successful_preparation_and_reuses_it_after_restart() {
        let store = tempfile::tempdir().unwrap();
        let store = store.path();
        let continuation = json!({"currentVersion":"2.4.8-p5","targetVersion":"2.4.9","path":"src/app/code/Acme/Example"})
            .as_object().unwrap().clone();
        let id = {
            let mut preparation = Preparation::default();
            let start = preparation
                .start_with(
                    store,
                    "2.4.8-p5".into(),
                    continuation.clone(),
                    |version, _, stop, progress| archive::fixture(version, &[], stop, progress),
                )
                .unwrap();
            assert!(start.state == State::Running);
            let id = start.id.unwrap();
            let done = finished(&mut preparation, store, &id);
            assert!(done.state == State::Completed, "{:?}", done.error);
            assert_eq!(done.summary.unwrap().processed_files, 2);
            id
        };
        let mut reopened = Preparation::default();
        let persisted = reopened.results(store, &id, false).unwrap().unwrap();
        assert!(persisted.release_data_ready());
        assert_eq!(persisted.continuation, continuation);
        let mut old_report = serde_json::to_value(&persisted).unwrap();
        old_report
            .as_object_mut()
            .unwrap()
            .remove("snapshotVersion");
        write_json(&report_path(store, &id), &old_report).unwrap();
        let historical = reopened.results(store, &id, false).unwrap().unwrap();
        assert!(historical.state == State::Completed);
        assert!(!historical.release_data_ready());

        assert_eq!(catalog(store).unwrap().0, ["2.4.8-p5"]);
        let cached = reopened
            .start_with(
                store,
                "2.4.8-p5".into(),
                continuation.clone(),
                |_, _, _, _| panic!("prepared version must not download again"),
            )
            .unwrap();
        assert!(cached.state == State::Completed && cached.id.is_none());
        assert_eq!(cached.continuation, continuation);
        let other = tempfile::tempdir().unwrap();
        assert!(
            reopened
                .results(other.path(), &id, false)
                .unwrap()
                .is_none()
        );
        assert!(reopened.results(store, "../../cache", false).is_err());
    }

    #[test]
    fn cancellation_cannot_publish_a_snapshot_and_failed_cache_can_be_rebuilt() {
        let store = tempfile::tempdir().unwrap();
        let store = store.path();
        let mut preparation = Preparation::default();
        let (ready, ready_rx) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let start = preparation
            .start_with(
                store,
                "2.4.9".into(),
                Map::new(),
                move |version, _, _, progress| {
                    let snapshot = archive::fixture(version, &[], &|| false, progress)?;
                    ready.send(())?;
                    release_rx.recv_timeout(Duration::from_secs(2))?;
                    Ok(snapshot)
                },
            )
            .unwrap();
        let id = start.id.unwrap();
        ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let mut observer = Preparation::default();
        let remote = observer.results(store, &id, false).unwrap().unwrap();
        assert!(remote.state == State::Running);
        assert!(observer.results(store, &id, true).is_err());
        let cancelled = preparation.results(store, &id, true).unwrap().unwrap();
        assert!(cancelled.state == State::Cancelled);
        release.send(()).unwrap();
        drop(preparation);
        let mut reopened = Preparation::default();
        assert!(reopened.results(store, &id, false).unwrap().unwrap().state == State::Cancelled);
        assert!(catalog(store).unwrap().0.is_empty());

        fs::write(snapshot_path(store, "2.4.9"), "{bad}").unwrap();
        assert!(catalog(store).unwrap().1.contains_key("2.4.9"));
        let retry = reopened
            .start_with(
                store,
                "2.4.9".into(),
                Map::new(),
                |version, _, stop, progress| archive::fixture(version, &[], stop, progress),
            )
            .unwrap();
        assert!(finished(&mut reopened, store, &retry.id.unwrap()).state == State::Completed);
        assert_eq!(catalog(store).unwrap().0, ["2.4.9"]);
    }
    #[test]
    fn reports_an_interrupted_preparation_after_restart() {
        let directory = tempfile::tempdir().unwrap();
        let store = directory.path();
        fs::create_dir(store.join("reports")).unwrap();
        let id = "prepare-abcdefghijklmnopqrstuvwx";
        write_json(
            &report_path(store, id),
            &Run {
                id: Some(id.into()),
                version: "2.4.9".into(),
                state: State::Running,
                progress: Progress::downloading(),
                summary: None,
                snapshot_version: None,
                error: None,
                continuation: json!({"targetVersion":"2.4.9"})
                    .as_object()
                    .unwrap()
                    .clone(),
            },
        )
        .unwrap();
        let current = Preparation::default()
            .results(store, id, false)
            .unwrap()
            .unwrap();
        assert!(current.state == State::Failed);
        assert_eq!(current.progress.phase, "interrupted");
        assert!(current.error.unwrap().contains("previous server stopped"));
        assert!(catalog(store).unwrap().0.is_empty());
    }
}
