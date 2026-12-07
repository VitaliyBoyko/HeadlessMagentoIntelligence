use std::{
    fs, io,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
};

use anyhow::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{discovery::read_limited, index::acquire_lock};

use super::{
    Context, Plan, Reply,
    archive::Snapshot,
    next_call,
    preparation::{self, State, expired, report_path, valid_run_id, write_json},
};

mod php;
mod rules;
mod scope;

use rules::{Analysis, Progress, Severity, scan};
use scope::Scope;
pub(super) use scope::request;

const MAX_REPORT_BYTES: u64 = 128 * 1024 * 1024;

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Request {
    scope: Scope,
    current_version: Option<String>,
    target_version: String,
    minimum_severity: Severity,
    ignore_current_version: bool,
    explain_suppressed: bool,
}

impl Request {
    fn new(scope: Scope, plan: &Plan) -> Self {
        Self {
            scope,
            current_version: plan.current.clone(),
            target_version: plan.target.clone().expect("required target"),
            minimum_severity: match plan.scope.get("minimumSeverity").and_then(Value::as_str) {
                Some("error") => Severity::Error,
                Some("critical") => Severity::Critical,
                _ => Severity::Warning,
            },
            ignore_current_version: plan.ignore,
            explain_suppressed: plan.scope.get("explainSuppressed") == Some(&Value::Bool(true)),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Run {
    #[serde(rename = "runId")]
    id: String,
    request: Request,
    state: State,
    progress: Progress,
    result: Option<Analysis>,
    error: Option<String>,
    report_error: Option<String>,
}

#[derive(Default)]
pub(super) struct Runs {
    active: Option<Active>,
}

struct Active {
    run: Arc<Mutex<Run>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Runs {
    pub(super) fn active_id(&self) -> Option<String> {
        let run = self.active.as_ref()?.run.lock().expect("analysis run");
        (run.state == State::Running).then(|| run.id.clone())
    }

    pub(super) fn start(
        &mut self,
        store: &Path,
        request: Request,
        (target, current): (Snapshot, Option<Snapshot>),
    ) -> Result<Run> {
        self.start_with(store, request, move |request, stop, update| {
            scan(request, &target, current.as_ref(), stop, update)
        })
    }

    fn start_with(
        &mut self,
        store: &Path,
        request: Request,
        scan: impl FnOnce(&Request, &dyn Fn() -> bool, &mut dyn FnMut(Progress)) -> Result<Analysis>
        + Send
        + 'static,
    ) -> Result<Run> {
        if let Some(active) = &self.active {
            let run = active.run.lock().expect("analysis run");
            ensure!(
                run.state != State::Running,
                "An analysis is already running. Follow its results or cancel it first."
            );
            if run.report_error.is_some() {
                let mut saved = run.clone();
                saved.report_error = None;
                write_json(&report_path(store, &run.id), &saved)
                    .context("Could not save the previous analysis")?;
            }
            drop(run);
            self.join()?;
        }
        fs::create_dir_all(store.join("reports"))?;
        let lock = acquire_lock(&store.join("analyze.lock"))?;
        preparation::prune(store, valid_id)?;
        let marker = tempfile::Builder::new()
            .prefix("analyze-")
            .rand_bytes(24)
            .tempfile_in(store)?;
        let id = marker
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .context("Non-UTF-8 run ID")?;
        let report = report_path(store, id);
        let start = Run {
            id: id.into(),
            request,
            state: State::Running,
            progress: Progress::default(),
            result: None,
            error: None,
            report_error: None,
        };
        write_json(&report, &start)?;
        let run = Arc::new(Mutex::new(start.clone()));
        let running = Arc::clone(&run);
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let request = start.request.clone();
        let worker_report = report.clone();
        let worker = thread::Builder::new()
            .name("magento-compatibility-analysis".into())
            .spawn(move || {
                let _lock = lock;
                let cancelled = || stopped.load(Ordering::Acquire);
                let mut last_saved = std::time::Instant::now();
                let result = scan(&request, &cancelled, &mut |progress| {
                    let mut run = running.lock().expect("analysis run");
                    run.progress = progress;
                    if last_saved.elapsed() >= std::time::Duration::from_secs(1) {
                        let _ = write_json(&worker_report, &*run);
                        last_saved = std::time::Instant::now();
                    }
                });
                let mut run = running.lock().expect("analysis run");
                if cancelled() {
                    run.state = State::Cancelled;
                } else {
                    match result {
                        Ok(result) => {
                            run.state = State::Completed;
                            run.result = Some(result);
                        }
                        Err(error) => {
                            run.state = State::Failed;
                            run.error = Some(format!("{error:#}"));
                        }
                    }
                }
                if let Err(error) = write_json(&worker_report, &*run) {
                    run.report_error = Some(format!("{error:#}"));
                }
            });
        let worker = match worker {
            Ok(worker) => worker,
            Err(error) => {
                let mut failed = start;
                failed.state = State::Failed;
                failed.error = Some(format!("Could not start analysis: {error}"));
                write_json(&report, &failed)?;
                return Ok(failed);
            }
        };
        self.active = Some(Active {
            run,
            stop,
            worker: Some(worker),
        });
        Ok(start)
    }

    pub(super) fn results(&mut self, store: &Path, id: &str, cancel: bool) -> Result<Option<Run>> {
        ensure!(valid_id(id), "Invalid analysis run ID.");
        if let Some(active) = &self.active {
            let run = Arc::clone(&active.run);
            let current = run.lock().expect("analysis run");
            if current.id == id {
                if cancel && current.state == State::Running {
                    active.stop.store(true, Ordering::Release);
                    drop(current);
                    self.join()?;
                    return Ok(Some(run.lock().expect("analysis run").clone()));
                }
                return Ok(Some(current.clone()));
            }
        }

        let report = report_path(store, id);
        let Some(mut run) = read_report(&report, id)? else {
            return Ok(None);
        };
        if run.state != State::Running {
            return Ok(Some(run));
        }
        let lock = match acquire_lock(&store.join("analyze.lock")) {
            Ok(lock) => lock,
            Err(error)
                if matches!(
                    error.downcast_ref::<fs::TryLockError>(),
                    Some(fs::TryLockError::WouldBlock)
                ) =>
            {
                if cancel {
                    bail!("This analysis is owned by another active session.");
                }
                return read_report(&report, id);
            }
            Err(error) => return Err(error),
        };
        if let Some(latest) = read_report(&report, id)? {
            run = latest;
            if run.state == State::Running {
                run.state = State::Failed;
                run.error =
                    Some("The previous server stopped before archiving this analysis.".into());
                write_json(&report, &run)?;
            }
        }
        drop(lock);
        Ok(Some(run))
    }

    fn join(&mut self) -> Result<()> {
        if let Some(worker) = self.active.as_mut().and_then(|active| active.worker.take()) {
            worker
                .join()
                .map_err(|_| anyhow::anyhow!("The analysis worker stopped unexpectedly."))?;
        }
        Ok(())
    }
}

impl Drop for Runs {
    fn drop(&mut self) {
        if let Some(active) = &self.active {
            let _run = active.run.lock().expect("analysis run");
            active.stop.store(true, Ordering::Release);
        }
        let _ = self.join();
    }
}

pub(super) fn valid_id(id: &str) -> bool {
    valid_run_id("analyze-", id)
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
    let run: Run = serde_json::from_slice(&bytes).context("Invalid analysis report")?;
    ensure!(
        run.id == id && (run.state == State::Completed) == run.result.is_some(),
        "Invalid analysis report identity or state."
    );
    Ok(Some(run))
}

pub(super) fn view(context: &Context<'_>, run: &Run, offset: usize, limit: usize) -> Value {
    let request = &run.request;
    let findings = run
        .result
        .as_ref()
        .map(|result| result.findings.as_slice())
        .unwrap_or_default();
    let end = (offset + limit).min(findings.len());
    let page = findings.get(offset..end).unwrap_or_default();
    let has_more = end < findings.len();
    let next = match run.state {
        State::Running => next_call(
            context.project,
            "results",
            json!({"runId":run.id,"offset":offset,"limit":limit}),
        ),
        State::Completed if has_more => next_call(
            context.project,
            "results",
            json!({"runId":run.id,"offset":end,"limit":limit}),
        ),
        _ => Value::Null,
    };
    let report = (run.state != State::Running).then(|| {
        json!({"path":report_path(context.store,&run.id),"saved":run.report_error.is_none(),
            "error":run.report_error,"retentionDays":30,"maxRunsPerOperation":preparation::MAX_REPORTS})
    });
    let mut body = json!({
        "operation":"analyze","runId":run.id,"state":run.state,"report":report,
        "paths":[request.scope.relative_path],"currentVersion":request.current_version,"targetVersion":request.target_version,
        "minimumSeverity":request.minimum_severity,"ignoreCurrentVersion":request.ignore_current_version,
        "findingsScope":if request.ignore_current_version {"upgrade_changes"} else {"target_including_baseline"},
        "explainSuppressed":request.explain_suppressed,"excludedPaths":request.scope.relative_exclusions,
        "analysisIdentity":run.result.as_ref().map(|result| &result.identity),
        "scope":run.result.as_ref().map(Analysis::scope),
        "suppression":run.result.as_ref().and_then(Analysis::suppression),
        "processedFiles":run.progress.processed,"totalFiles":run.progress.total,
        "error":run.error.as_ref().map(|message| json!({"code":"analysis_failed","message":message,"recoverable":false})),
        "summary":run.result.as_ref().map(Analysis::summary),
        "findings":page,"hasMore":has_more,"nextOffset":has_more.then_some(end),"nextCall":next,
        "retryAfterMs":(run.state==State::Running).then_some(500),
    });
    context.attach(&mut body);
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{compatibility::PlanPurpose, project::Project};

    #[test]
    fn cancellation_discards_results_and_survives_restart() {
        let project_dir = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let project = Project::open(project_dir.path(), state.path()).unwrap();
        fs::write(project.path.join("Test.php"), "<?php").unwrap();
        let store = project.compatibility_store();
        let context = Context {
            project: &project,
            root: None,
            enabled: true,
            detected: None,
            store: &store,
        };
        let args = json!({"path":"Test.php","targetVersion":"2.4.9"});
        let plan = Plan::parse(
            &project,
            args.as_object().unwrap(),
            None,
            Some("2.4.9"),
            PlanPurpose::Analyze,
        )
        .unwrap();
        let request = request(&context, &plan).unwrap();
        let (ready, running) = std::sync::mpsc::channel();
        let mut runs = Runs::default();
        let started = runs
            .start_with(&store, request, move |_, cancelled, update| {
                update(Progress {
                    processed: 1,
                    total: 2,
                });
                ready.send(()).unwrap();
                while !cancelled() {
                    thread::park_timeout(std::time::Duration::from_millis(5));
                }
                Ok(Analysis::default())
            })
            .unwrap();
        running
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert_eq!(runs.active_id().as_deref(), Some(started.id.as_str()));
        let mut another = Runs::default();
        assert!(
            another
                .results(&store, &started.id, false)
                .unwrap()
                .unwrap()
                .state
                == State::Running
        );
        assert!(another.results(&store, &started.id, true).is_err());
        let cancelled = runs.results(&store, &started.id, true).unwrap().unwrap();
        assert!(cancelled.state == State::Cancelled);
        assert!(cancelled.result.is_none());
        assert_eq!(cancelled.progress.processed, 1);
        assert!(runs.active_id().is_none());

        drop(runs);
        let reopened = another.results(&store, &started.id, true).unwrap().unwrap();
        let body = view(&context, &reopened, 0, 100);
        assert_eq!(body["state"], "cancelled");
        assert_eq!(body["findings"], json!([]));
        assert_eq!(body["report"]["saved"], true);
        assert_eq!(body["nextCall"], Value::Null);
    }

    #[test]
    fn interrupted_analysis_reports_fail_without_claiming_findings() {
        let project_dir = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let project = Project::open(project_dir.path(), state.path()).unwrap();
        fs::write(project.path.join("Test.php"), "<?php").unwrap();
        let store = project.compatibility_store();
        let context = Context {
            project: &project,
            root: None,
            enabled: true,
            detected: None,
            store: &store,
        };
        let args = json!({"path":"Test.php","targetVersion":"2.4.9"});
        let plan = Plan::parse(
            &project,
            args.as_object().unwrap(),
            None,
            Some("2.4.9"),
            PlanPurpose::Analyze,
        )
        .unwrap();
        let request = request(&context, &plan).unwrap();
        let id = "analyze-123456789012345678901234";
        fs::create_dir_all(store.join("reports")).unwrap();
        write_json(
            &report_path(&store, id),
            &Run {
                id: id.into(),
                request,
                state: State::Running,
                progress: Progress {
                    processed: 1,
                    total: 2,
                },
                result: None,
                error: None,
                report_error: None,
            },
        )
        .unwrap();
        let mut runs = Runs::default();
        let found = runs.results(&store, id, false).unwrap().unwrap();
        let body = view(&context, &found, 0, 100);
        assert_eq!(body["state"], "failed");
        assert_eq!(body["error"]["code"], "analysis_failed");
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("previous server stopped")
        );
        assert_eq!(body["findings"], json!([]));
        assert_eq!(body["processedFiles"], 1);
    }
}
