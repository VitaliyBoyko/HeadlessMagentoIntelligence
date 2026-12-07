use std::path::{Component, Path};

use serde_json::{Map, Value, json};

use crate::{discovery, project::Project, protocol::Cancellation};

mod analysis;
mod archive;
mod preparation;
mod releases;
mod surface;

use preparation::{Preparation, Run, State};
use releases::{Catalog, Version};

pub(crate) const NAME: &str = "magento_compatibility";
pub(crate) const DESCRIPTION: &str = "Analyze Magento upgrade compatibility for saved PHP, PHTML, XML, and HTML files. Use status or upgrade to get a guided workflow, prepare to cache official release data, and results or cancel to manage runs.";

const HELP: &str = "Use status for the installed composer.lock version and local release coverage. Use releases for published Magento Open Source versions. Use upgrade with exactly one path or moduleName. Follow nextCall to prepare each required release, analyze the scope, and retrieve results. Analyze also accepts a targetVersion directly. Saved reports are accessible by runId.";
const SCHEMA: &str = "Modes: status, releases, upgrade, prepare, analyze, results, cancel, help, detailed_schema. Pass typed arguments directly. Use targetVersion and currentVersion for exact releases such as 2.4.8-p5. Analyze requires one path or moduleName. Paths are relative to the connected project, including a nested Magento root prefix. projectPath is optional and must identify the connected project. Prepare downloads an exact official tag. Use results with runId, offset (default 0), and limit (default 100, maximum 500). Cancel takes runId. Follow nextCall through preparation, analysis, and remaining result pages. ignoreCurrentVersion suppresses baseline diagnostics. explainSuppressed includes counts. Snapshots cover Magento Open Source symbols. Analysis resolves static references in saved files.";
const SCOPE: &[&str] = &[
    "path",
    "moduleName",
    "minimumSeverity",
    "explainSuppressed",
    "excludedPaths",
];
const PLAN: &[&str] = &["targetVersion", "currentVersion", "ignoreCurrentVersion"];
const RESUME: &[&str] = &[
    "analysisTargetVersion",
    "currentVersion",
    "ignoreCurrentVersion",
];

pub(crate) fn properties() -> Value {
    json!({
        "mode":{"type":"string","description":"status (default), releases, upgrade, prepare, analyze, results, cancel, help, detailed_schema."},
        "projectPath":{"type":"string","description":"Absolute directory of the connected project."},
        "targetVersion":{"type":"string","description":"Exact upgrade target or release to prepare."},
        "currentVersion":{"type":"string","description":"Explicit baseline. Defaults to the configured Magento root's composer.lock."},
        "path":{"type":"string","description":"Project-relative or absolute in-project analysis path."},
        "moduleName":{"type":"string","description":"Exact Vendor_Module identifier. Use instead of path."},
        "minimumSeverity":{"type":"string","description":"warning (default), error, or critical. Preserved across preparation."},
        "ignoreCurrentVersion":{"type":"boolean","description":"Suppress baseline issues in the scan. Defaults to true for upgrade."},
        "explainSuppressed":{"type":"boolean","description":"Include suppression counts in the scan. Requires ignoreCurrentVersion."},
        "excludedPaths":{"type":"array","items":{"type":"string"},"description":"Explicit project paths to exclude. Empty overrides defaults."},
        "includeReleases":{"type":"boolean","description":"Include the full published catalog on releases."},
        "runId":{"type":"string","description":"Preparation or analysis ID for results or cancel."},
        "offset":{"type":"integer","minimum":0,"description":"Zero-based offset for an analysis results page."},
        "limit":{"type":"integer","minimum":1,"maximum":500,"description":"Page size for analysis results. Defaults to 100."},
        "analysisTargetVersion":{"type":"string","description":"Preserved original target when preparing a different baseline release."}
    })
}

#[derive(Default)]
pub(crate) struct Service {
    published: Catalog,
    preparation: Preparation,
    analysis: analysis::Runs,
}

#[derive(Debug)]
struct Failure {
    code: &'static str,
    message: String,
    details: Map<String, Value>,
}

type Reply<T> = std::result::Result<T, Failure>;

impl Failure {
    fn invalid(parameter: &str, message: impl Into<String>) -> Self {
        Self {
            code: "invalid_request",
            message: message.into(),
            details: json!({"parameter":parameter})
                .as_object()
                .expect("error fields")
                .clone(),
        }
    }

    fn unavailable(error: anyhow::Error) -> Self {
        Self {
            code: "unavailable",
            message: format!("{error:#}"),
            details: Map::new(),
        }
    }

    fn body(self, project: &Project) -> Value {
        let mut details = self.details;
        details.extend([
            ("code".into(), json!(self.code)),
            ("message".into(), json!(self.message)),
            ("recoverable".into(), json!(false)),
        ]);
        json!({"projectPath":project.path,"pathBase":project.path,"state":"failed","error":details})
    }
}

impl Service {
    pub(crate) fn execute(
        &mut self,
        project: &Project,
        args: &Value,
        cancelled: &Cancellation,
    ) -> (String, bool) {
        let mut mode = String::from("unknown");
        let body = (|| {
            let args = args
                .as_object()
                .ok_or_else(|| Failure::invalid("arguments", "Expected a JSON object."))?;
            mode = optional_text(args, "mode")?
                .unwrap_or("status")
                .to_ascii_lowercase()
                .replace('-', "_");
            if let Some(path) = optional_text(args, "projectPath")? {
                let supplied = Path::new(path);
                if !supplied.is_absolute()
                    || supplied.canonicalize().ok().as_deref() != Some(&project.path)
                {
                    return Err(Failure::invalid(
                        "projectPath",
                        format!(
                            "projectPath must match the connected project: {}",
                            project.path.display()
                        ),
                    ));
                }
            }
            self.command(project, args, &mode, &|| cancelled.is_cancelled())
        })()
        .unwrap_or_else(|error| error.body(project));
        let body = envelope(body, &mode);
        let is_error = body["error"].is_object() || body["state"] == "failed";
        (body.to_string(), is_error)
    }

    fn command(
        &mut self,
        project: &Project,
        args: &Map<String, Value>,
        mode: &str,
        cancelled: &dyn Fn() -> bool,
    ) -> Reply<Value> {
        match mode {
            "help" | "detailed_schema" => {
                validate_keys(args, &[])?;
                return Ok(json!({"documentation":if mode == "help" {HELP} else {SCHEMA}}));
            }
            "status" | "upgrade" => validate_keys(args, &[PLAN, SCOPE])?,
            "releases" => validate_keys(args, &[&["currentVersion", "includeReleases"]])?,
            "prepare" => validate_keys(args, &[RESUME, SCOPE, &["targetVersion"]])?,
            "results" => validate_keys(args, &[RESUME, SCOPE, &["runId", "offset", "limit"]])?,
            "cancel" => validate_keys(args, &[RESUME, SCOPE, &["runId"]])?,
            "analyze" => validate_keys(args, &[PLAN, SCOPE])?,
            _ => {
                return Err(Failure::invalid(
                    "mode",
                    "Unknown compatibility mode. Use detailed_schema.",
                ));
            }
        }

        let settings = project.load().map_err(Failure::unavailable)?;
        let root = settings
            .magento_path
            .as_deref()
            .map(|path| discovery::resolve_root(&project.path, path))
            .transpose()
            .map_err(Failure::unavailable)?;
        let detected = root
            .as_deref()
            .and_then(|root| releases::detected_version(&project.path, root));
        let store = project.compatibility_store();
        let context = Context {
            project,
            root: root.as_deref(),
            enabled: settings.enabled,
            detected: detected.as_deref(),
            store: &store,
        };
        match mode {
            "releases" => {
                let current = optional_version(args, "currentVersion")?.or(context.detected);
                let full = boolean(args, "includeReleases", false)?;
                let mut releases = self.discover(current, full, cancelled)?;
                context.attach(&mut releases);
                if let Some(target) = releases["nextMinorRelease"]["version"].as_str() {
                    releases["nextCall"] = next_call(
                        project,
                        "status",
                        json!({"targetVersion":target,"currentVersion":current}),
                    );
                }
                Ok(releases)
            }
            "status" | "upgrade" => {
                let upgrade = mode == "upgrade";
                let purpose = if upgrade {
                    PlanPurpose::Upgrade
                } else {
                    PlanPurpose::Status
                };
                let active = self.preparation.active_run();
                let mut options = if let Some(run) = &active
                    && !upgrade
                    && context.enabled
                {
                    Plan::resume(project, &run.continuation, args, "targetVersion")?
                } else {
                    Plan::parse(
                        project,
                        args,
                        context.detected,
                        optional_version(args, "targetVersion")?,
                        purpose,
                    )?
                };
                if upgrade && options.current.is_none() {
                    return Err(Failure::invalid(
                        "currentVersion",
                        "Upgrade checks require a detected or explicit currentVersion.",
                    ));
                }
                let mut release_data = Value::Null;
                if upgrade && options.target.is_none() {
                    release_data = self.discover(options.current.as_deref(), false, cancelled)?;
                    options.target = release_data["nextMinorRelease"]["version"]
                        .as_str()
                        .map(str::to_owned);
                    if options.target.is_none() {
                        let mut reply = json!({
                            "outcome":"no_newer_release","currentVersion":options.current,
                            "releaseDiscovery":release_data,"nextAction":"No newer stable feature release was published."
                        });
                        context.attach(&mut reply);
                        return Ok(reply);
                    }
                }
                let run_id = active.as_ref().and_then(|run| run.id.as_deref());
                let mut status = Self::status(&context, &options, run_id)?;
                status["activeRunIds"] = json!(
                    run_id
                        .into_iter()
                        .chain(self.analysis.active_id().as_deref())
                        .collect::<Vec<_>>()
                );
                if upgrade {
                    status["releaseDiscovery"] = release_data;
                }
                Ok(status)
            }
            "prepare" => {
                ensure_enabled(context.enabled)?;
                let version = optional_version(args, "targetVersion")?.ok_or_else(|| {
                    Failure::invalid("targetVersion", "An exact targetVersion is required.")
                })?;
                let original = optional_version(args, "analysisTargetVersion")?.unwrap_or(version);
                let plan = Plan::parse(
                    project,
                    args,
                    None,
                    Some(original),
                    PlanPurpose::Preparation,
                )?;
                let run = self
                    .preparation
                    .start(&store, version.to_owned(), plan.arguments())
                    .map_err(Failure::unavailable)?;
                Ok(preparation_view(&context, &run))
            }
            "analyze" => {
                ensure_enabled(context.enabled)?;
                let target = optional_version(args, "targetVersion")?.ok_or_else(|| {
                    Failure::invalid("targetVersion", "An exact targetVersion is required.")
                })?;
                let plan = Plan::parse(
                    project,
                    args,
                    context.detected,
                    Some(target),
                    PlanPurpose::Analyze,
                )?;
                let request = analysis::request(&context, &plan)?;
                let target_snapshot = preparation::prepared(&store, target).ok().flatten();
                let baseline = plan.current.as_deref().filter(|current| *current != target);
                let current_snapshot = baseline
                    .and_then(|version| preparation::prepared(&store, version).ok().flatten());
                if target_snapshot.is_none() || (baseline.is_some() && current_snapshot.is_none()) {
                    let active = self.preparation.active_run();
                    let active_id = active.as_ref().and_then(|run| run.id.as_deref());
                    let mut status = Self::status(&context, &plan, active_id)?;
                    status["state"] = json!("blocked");
                    status["currentVersion"] = json!(plan.current);
                    status["targetVersion"] = json!(target);
                    status["coverage"] = json!({
                        "supportedVersions":status["supportedVersions"],
                        "missingVersions":status["readiness"]["missingVersions"],
                        "currentVersionCovered":status["currentVersionCovered"],
                        "targetVersionCovered":target_snapshot.is_some()
                    });
                    let (kind, message) = if target_snapshot.is_none() {
                        (
                            "unsupported_target_version",
                            "Prepare compatibility data for targetVersion before starting the scan.",
                        )
                    } else {
                        (
                            "unsupported_current_version",
                            "Prepare compatibility data for currentVersion before starting the scan.",
                        )
                    };
                    status["error"] = json!({"code":"coverage_required","kind":kind,"message":message,"recoverable":true});
                    return Ok(status);
                }
                let snapshots = (target_snapshot.expect("covered target"), current_snapshot);
                let run = self
                    .analysis
                    .start(&store, request, snapshots)
                    .map_err(Failure::unavailable)?;
                Ok(analysis::view(&context, &run, 0, 100))
            }
            "results" | "cancel" => {
                let id = optional_text(args, "runId")?
                    .ok_or_else(|| Failure::invalid("runId", "A runId is required."))?;
                if analysis::valid_id(id) {
                    let page_fields: &[&str] = if mode == "results" {
                        &["runId", "offset", "limit"]
                    } else {
                        &["runId"]
                    };
                    validate_keys(args, &[page_fields])?;
                    let offset = page_number(args, "offset", 0, 0, i32::MAX as usize)?;
                    let limit = page_number(args, "limit", 100, 1, 500)?;
                    let run = self
                        .analysis
                        .results(&store, id, mode == "cancel")
                        .map_err(Failure::unavailable)?
                        .ok_or_else(|| {
                            Failure::invalid("runId", "No retained analysis report has this runId.")
                        })?;
                    return Ok(analysis::view(&context, &run, offset, limit));
                }
                if !preparation::valid_id(id) {
                    return Err(Failure::invalid("runId", "Invalid runId."));
                }
                validate_keys(args, &[RESUME, SCOPE, &["runId"]])?;
                let Some(mut found) = self
                    .preparation
                    .results(&store, id, false)
                    .map_err(Failure::unavailable)?
                else {
                    return Err(Failure::invalid(
                        "runId",
                        "No retained preparation report has this runId.",
                    ));
                };
                let continuation = if RESUME
                    .iter()
                    .chain(SCOPE)
                    .any(|&key| args.contains_key(key))
                {
                    Plan::resume(project, &found.continuation, args, "analysisTargetVersion")?
                        .arguments()
                } else {
                    found.continuation.clone()
                };
                if mode == "cancel" {
                    found = self
                        .preparation
                        .results(&store, id, true)
                        .map_err(Failure::unavailable)?
                        .ok_or_else(|| {
                            Failure::invalid(
                                "runId",
                                "No retained preparation report has this runId.",
                            )
                        })?;
                }
                found.continuation = continuation;
                Ok(preparation_view(&context, &found))
            }
            _ => unreachable!("validated compatibility mode"),
        }
    }

    fn discover(
        &mut self,
        current: Option<&str>,
        full: bool,
        cancelled: &dyn Fn() -> bool,
    ) -> Reply<Value> {
        self.published
            .discover(current, full, cancelled)
            .map_err(Failure::unavailable)
    }

    fn status(context: &Context<'_>, plan: &Plan, active: Option<&str>) -> Reply<Value> {
        let (supported, warnings) =
            preparation::catalog(context.store).map_err(Failure::unavailable)?;
        let missing: Vec<_> = plan
            .target
            .iter()
            .flat_map(|target| {
                plan.current
                    .iter()
                    .filter(move |current| *current != target)
                    .chain(std::iter::once(target))
            })
            .filter(|version| !supported.contains(version))
            .collect();
        let mut next = Value::Null;
        if context.enabled {
            if let Some(id) = active {
                let mut args = format_preparation_args(plan.arguments());
                args["runId"] = json!(id);
                next = next_call(context.project, "results", args);
            } else if let Some(version) = missing.first() {
                let mut args = format_preparation_args(plan.arguments());
                args["targetVersion"] = json!(version);
                next = next_call(context.project, "prepare", args);
            } else if plan.target.is_some() && !plan.scope.is_empty() {
                next = next_call(context.project, "analyze", json!(plan.arguments()));
            }
        }
        let release_data_ready = plan.target.is_some() && missing.is_empty();
        let ready = context.enabled && release_data_ready && active.is_none();
        let scoped = !plan.scope.is_empty();
        let next_action = if !context.enabled {
            "Enable Magento support with configure_magento_project."
        } else if active.is_some() {
            "Follow nextCall to poll release preparation."
        } else if plan.target.is_none() {
            "Select a targetVersion or use releases to discover published targets."
        } else if !missing.is_empty() {
            "Follow nextCall to prepare the missing release data."
        } else {
            if scoped {
                "Follow nextCall to analyze the selected scope."
            } else {
                "Call analyze with a path or moduleName and these version options."
            }
        };
        let mut status = json!({
            "analysisAvailable":context.enabled, "analysisIdentity":null,
            "detectedMagentoVersion":context.detected,
            "magentoVersionSource":context.detected.map(|_| "composer.lock"),
            "versionDetectionWarning":context.detected.is_none().then_some("Magento version could not be read from composer.lock. Provide currentVersion explicitly when needed."),
            "pluginEnabled":context.enabled, "uctEnabled":context.enabled, "indexing":false,
            "supportedVersions":supported, "latestSupportedVersion":supported.last(),
            "currentVersionCovered":plan.current.as_ref().is_some_and(|version| supported.contains(version)),
            "indexSource":"prepared", "preparedVersions":supported, "cacheWarnings":warnings,
            "coverage":"Prepared Magento Open Source source snapshots. Commerce extensions and third-party dependencies are outside snapshot coverage.",
            "releaseAvailabilityNote":"Status reports local release coverage. Prepare verifies that the exact official tag exists.",
            "activeRunIds":active.into_iter().collect::<Vec<_>>(),
            "readiness":{"targetVersion":plan.target,"ideReady":true,"releaseDataReady":release_data_ready,"ready":ready,"missingVersions":missing},
            "defaults":{"currentVersion":plan.current,"currentVersionSource":plan.current_source,"targetVersion":plan.target,
                "ignoreCurrentVersion":plan.ignore,"excludedPaths":plan.scope.get("excludedPaths").cloned().unwrap_or_else(||json!([])),
                "excludedPathsSource":if plan.scope.contains_key("excludedPaths") {"explicit"} else {"default"}},
            "nextCall":next,
            "retryAfterMs":active.is_some().then_some(500), "nextAction":next_action,
        });
        if release_data_ready && active.is_none() {
            status["outcome"] = json!("release_data_ready");
        }
        context.attach(&mut status);
        Ok(status)
    }
}

struct Context<'a> {
    project: &'a Project,
    root: Option<&'a Path>,
    enabled: bool,
    detected: Option<&'a str>,
    store: &'a Path,
}

impl Context<'_> {
    fn attach(&self, body: &mut Value) {
        body["projectPath"] = json!(self.project.path);
        body["pathBase"] = json!(self.project.path);
        body["magentoRoot"] = json!(self.root);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PlanPurpose {
    Status,
    Upgrade,
    Preparation,
    Analyze,
}

struct Plan {
    current: Option<String>,
    current_source: Option<&'static str>,
    target: Option<String>,
    ignore: bool,
    scope: Map<String, Value>,
}

impl Plan {
    fn parse(
        project: &Project,
        args: &Map<String, Value>,
        detected: Option<&str>,
        target: Option<&str>,
        purpose: PlanPurpose,
    ) -> Reply<Self> {
        let upgrade = purpose == PlanPurpose::Upgrade;
        let explicit = optional_version(args, "currentVersion")?;
        let ignore = boolean(args, "ignoreCurrentVersion", upgrade)?;
        let explain = boolean(args, "explainSuppressed", upgrade && ignore)?;
        let scoped = SCOPE.iter().any(|&key| args.contains_key(key));
        let detected = detected.filter(|installed| {
            // An unscoped status request can check historical coverage independently.
            upgrade
                || ignore
                || scoped
                || purpose == PlanPurpose::Analyze
                || target.is_none_or(|target| Version::parse(installed) <= Version::parse(target))
        });
        let current = explicit.or(detected);
        let current_source = if explicit.is_some() {
            Some("explicit")
        } else {
            detected.map(|_| "composer.lock")
        };
        if let (Some(current), Some(target)) = (current, target)
            && Version::parse(current) > Version::parse(target)
        {
            return Err(Failure::invalid(
                "currentVersion",
                "currentVersion must not exceed the target version.",
            ));
        }
        if ignore && current.is_none() && purpose != PlanPurpose::Preparation {
            return Err(Failure::invalid(
                "currentVersion",
                "A detected or explicit currentVersion is required to suppress baseline issues.",
            ));
        }
        if explain && !ignore {
            return Err(Failure::invalid(
                "explainSuppressed",
                "explainSuppressed requires ignoreCurrentVersion=true.",
            ));
        }
        let path = optional_text(args, "path")?;
        let module = optional_text(args, "moduleName")?;
        if (matches!(purpose, PlanPurpose::Upgrade | PlanPurpose::Analyze) || scoped)
            && path.is_some() == module.is_some()
        {
            return Err(Failure::invalid(
                "path",
                "Provide exactly one of path or moduleName.",
            ));
        }
        let severity = optional_text(args, "minimumSeverity")?.unwrap_or("warning");
        if !matches!(severity, "warning" | "error" | "critical") {
            return Err(Failure::invalid(
                "minimumSeverity",
                "Use warning, error, or critical.",
            ));
        }
        let mut scope = Map::new();
        if let Some(path) = path {
            validate_path(project, path, "path")?;
            scope.insert("path".into(), json!(path));
        }
        if let Some(module) = module {
            if !module.split_once('_').is_some_and(|(vendor, name)| {
                let valid = |part: &str, underscores| {
                    let mut bytes = part.bytes();
                    bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
                        && bytes.all(|b| b.is_ascii_alphanumeric() || (underscores && b == b'_'))
                };
                valid(vendor, false) && valid(name, true)
            }) {
                return Err(Failure::invalid(
                    "moduleName",
                    "Use the Vendor_Module format.",
                ));
            }
            scope.insert("moduleName".into(), json!(module));
        }
        if !scope.is_empty() {
            scope.insert("minimumSeverity".into(), json!(severity));
            scope.insert("explainSuppressed".into(), json!(explain));
        }
        if let Some(paths) = args.get("excludedPaths") {
            let paths = paths
                .as_array()
                .filter(|paths| paths.len() <= 1000)
                .ok_or_else(|| {
                    Failure::invalid(
                        "excludedPaths",
                        "Provide an array of up to 1000 project paths.",
                    )
                })?;
            let mut exclusions = Vec::new();
            for entry in paths {
                let path = entry
                    .as_str()
                    .map(str::trim)
                    .filter(|path| !path.is_empty())
                    .ok_or_else(|| {
                        Failure::invalid(
                            "excludedPaths",
                            "Every excluded path must be a non-empty string.",
                        )
                    })?;
                validate_path(project, path, "excludedPaths")?;
                exclusions.push(path);
            }
            scope.insert("excludedPaths".into(), json!(exclusions));
        }
        Ok(Self {
            current: current.map(str::to_owned),
            current_source,
            target: target.map(str::to_owned),
            ignore,
            scope,
        })
    }

    fn resume(
        project: &Project,
        saved: &Map<String, Value>,
        overrides: &Map<String, Value>,
        target_field: &str,
    ) -> Reply<Self> {
        let mut merged = saved.clone();
        for &key in PLAN.iter().chain(SCOPE) {
            let input_key = if key == "targetVersion" {
                target_field
            } else {
                key
            };
            if let Some(value) = overrides.get(input_key) {
                merged.insert(key.into(), value.clone());
            }
        }
        // Scope selectors are exclusive. An explicit replacement takes precedence over the saved scope.
        if overrides.contains_key("path") && !overrides.contains_key("moduleName") {
            merged.remove("moduleName");
        }
        if overrides.contains_key("moduleName") && !overrides.contains_key("path") {
            merged.remove("path");
        }
        if overrides.get("ignoreCurrentVersion") == Some(&Value::Bool(false))
            && !overrides.contains_key("explainSuppressed")
        {
            merged.remove("explainSuppressed");
        }
        let target = optional_version(&merged, "targetVersion")?;
        Self::parse(project, &merged, None, target, PlanPurpose::Preparation)
    }

    fn arguments(&self) -> Map<String, Value> {
        let mut args = self.scope.clone();
        if let Some(current) = &self.current {
            args.insert("currentVersion".into(), json!(current));
        }
        if let Some(target) = &self.target {
            args.insert("targetVersion".into(), json!(target));
        }
        args.insert("ignoreCurrentVersion".into(), json!(self.ignore));
        args
    }
}

fn validate_path(project: &Project, input: &str, field: &str) -> Reply<()> {
    let path = Path::new(input);
    let absolute = project.path.join(path);
    let invalid = || {
        Failure::invalid(
            field,
            "Use a path inside the connected project without parent traversal.",
        )
    };
    if input.len() > 4096
        || input.chars().any(char::is_control)
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir))
        || !absolute.starts_with(&project.path)
        || discovery::prospective_target(&project.path, &absolute, |_, _| {}).is_none()
    {
        return Err(invalid());
    }
    Ok(())
}

fn ensure_enabled(enabled: bool) -> Reply<()> {
    if enabled {
        Ok(())
    } else {
        Err(Failure::unavailable(anyhow::anyhow!(
            "Magento support is disabled. Use configure_magento_project to enable it."
        )))
    }
}

fn validate_keys(args: &Map<String, Value>, groups: &[&[&str]]) -> Reply<()> {
    let unknown: Vec<_> = args
        .keys()
        .filter(|key| {
            !matches!(key.as_str(), "mode" | "projectPath")
                && !groups.iter().any(|group| group.contains(&key.as_str()))
        })
        .collect();
    if unknown.is_empty() {
        Ok(())
    } else {
        let mut error = Failure::invalid(
            unknown[0],
            "Unknown parameter for this mode. Use detailed_schema.",
        );
        error.details.insert("parameters".into(), json!(unknown));
        Err(error)
    }
}

fn optional_text<'a>(args: &'a Map<String, Value>, key: &str) -> Reply<Option<&'a str>> {
    args.get(key)
        .map(|value| {
            value
                .as_str()
                .map(str::trim)
                .filter(|value| !value.is_empty() && value.len() <= 4096)
                .ok_or_else(|| Failure::invalid(key, format!("{key} must be a non-empty string.")))
        })
        .transpose()
}

fn optional_version<'a>(args: &'a Map<String, Value>, key: &str) -> Reply<Option<&'a str>> {
    let version = optional_text(args, key)?;
    if version.is_some_and(|version| Version::parse(version).is_none()) {
        return Err(Failure::invalid(
            key,
            "Use an exact Magento release version such as 2.4.8-p5.",
        ));
    }
    Ok(version)
}

fn boolean(args: &Map<String, Value>, key: &str, default: bool) -> Reply<bool> {
    args.get(key).map_or(Ok(default), |value| {
        value
            .as_bool()
            .ok_or_else(|| Failure::invalid(key, format!("{key} must be a boolean.")))
    })
}

fn page_number(
    args: &Map<String, Value>,
    key: &str,
    default: usize,
    min: usize,
    max: usize,
) -> Reply<usize> {
    let Some(value) = args.get(key) else {
        return Ok(default);
    };
    value
        .as_u64()
        .and_then(|value| usize::try_from(value).ok())
        .or_else(|| value.as_str().and_then(|value| value.trim().parse().ok()))
        .filter(|value| (min..=max).contains(value))
        .ok_or_else(|| Failure::invalid(key, format!("Provide an integer from {min} to {max}.")))
}

fn next_call(project: &Project, mode: &str, mut args: Value) -> Value {
    args["mode"] = json!(mode);
    args["projectPath"] = json!(project.path);
    json!({"tool":NAME,"arguments":args})
}

fn format_preparation_args(mut plan: Map<String, Value>) -> Value {
    if let Some(target) = plan.remove("targetVersion") {
        plan.insert("analysisTargetVersion".into(), target);
    }
    Value::Object(plan)
}

fn preparation_view(context: &Context<'_>, run: &Run) -> Value {
    let next = match run.state {
        State::Running => {
            let mut args = format_preparation_args(run.continuation.clone());
            args["runId"] = json!(run.id);
            next_call(context.project, "results", args)
        }
        State::Completed => next_call(context.project, "status", json!(run.continuation)),
        State::Cancelled | State::Failed => Value::Null,
    };
    let mut body = json!({
        "operation":"prepare","runId":run.id,"targetVersion":run.version,"state":run.state,
        "releaseDataReady":run.release_data_ready(),"sourceUrl":Version::archive_url(&run.version),
        "sourceScope":"Magento Open Source core",
        "summary":run.summary,
        "report":run.id.as_deref().filter(|_| run.state != State::Running).map(|id| preparation::report_info(context.store,id)),
        "error":run.error.as_deref().map(|message| json!({"code":"preparation_failed","message":message,"recoverable":false})),
        "nextCall":next,"retryAfterMs":(run.state==State::Running).then_some(500),
    });
    let progress = serde_json::to_value(&run.progress).expect("serializable preparation progress");
    for (name, value) in progress.as_object().expect("progress object") {
        body[name] = value.clone();
    }
    context.attach(&mut body);
    body
}

fn envelope(mut body: Value, requested: &str) -> Value {
    let next_mode = body["nextCall"]["arguments"]["mode"].as_str();
    let state = match body["state"].as_str() {
        Some("failed") => "failed",
        Some("blocked") => "blocked",
        Some("cancelled") => "cancelled",
        Some("running") => "running",
        _ if matches!(requested, "status" | "upgrade") && next_mode == Some("results") => "running",
        _ => "completed",
    };
    let polling = state == "running";
    let next_step = if next_mode.is_some() {
        if polling { "poll" } else { "call" }
    } else if state == "failed" {
        "resolve_error"
    } else if matches!(requested, "status" | "upgrade") && body["pluginEnabled"] == false {
        "enable_support"
    } else if matches!(requested, "status" | "upgrade")
        && body["readiness"].is_object()
        && body["readiness"]["targetVersion"].is_null()
    {
        "select_target"
    } else if matches!(requested, "status" | "upgrade") && body["readiness"]["ready"] == true {
        "analyze"
    } else {
        "done"
    };
    let success = state == "completed" && !body["error"].is_object();
    let fields = body.as_object_mut().expect("compatibility response");
    fields
        .entry("operation")
        .or_insert_with(|| json!(requested));
    for field in ["nextCall", "error", "retryAfterMs"] {
        fields.entry(field).or_insert(Value::Null);
    }
    fields.extend([
        ("schemaVersion".into(), json!(1)),
        ("state".into(), json!(state)),
        ("terminal".into(), json!(!polling && state != "blocked")),
        ("successful".into(), json!(success)),
        ("complete".into(), json!(success)),
        ("pollRequired".into(), json!(polling)),
        ("nextStep".into(), json!(next_step)),
    ]);
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        sync::mpsc,
        thread,
        time::{Duration, Instant},
    };

    fn request(service: &mut Service, project: &Project, args: Value, expect_error: bool) -> Value {
        let (body, is_error) = service.execute(project, &args, &Cancellation::default());
        assert_eq!(is_error, expect_error, "{body}");
        serde_json::from_str(&body).unwrap()
    }

    #[test]
    fn release_preparation_continuations_keep_the_original_upgrade_plan() {
        let root = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let mut project = Project::open(root.path(), state.path()).unwrap();
        assert_eq!(
            project.configure(&json!({"action":"configure","magentoPath":".","enabled":true}))["status"],
            "ok"
        );
        let store = project.compatibility_store();
        let mut service = Service::default();
        let original = json!({
            "currentVersion":"2.4.8-p5","targetVersion":"2.4.9","moduleName":"Acme_Example",
            "minimumSeverity":"critical","ignoreCurrentVersion":true,"explainSuppressed":true,"excludedPaths":[]
        });
        let (release, gate) = mpsc::channel();
        let started = service
            .preparation
            .start_with(
                &store,
                "2.4.8-p5".into(),
                original.as_object().unwrap().clone(),
                move |version, _, stop, progress| {
                    gate.recv_timeout(Duration::from_secs(3))?;
                    archive::fixture(version, &[], stop, progress)
                },
            )
            .unwrap();
        let mut waiting = Value::Null;
        for args in [json!({}), json!({"mode":"status","targetVersion":"2.4.9"})] {
            let status = request(&mut service, &project, args, false);
            assert_eq!(status["state"], "running");
            assert_eq!(status["nextStep"], "poll");
            assert_eq!(status["nextCall"]["arguments"]["runId"], json!(started.id));
            waiting = request(
                &mut service,
                &project,
                status["nextCall"]["arguments"].clone(),
                false,
            );
        }
        let poll = waiting["nextCall"]["arguments"].clone();
        assert_eq!(poll["analysisTargetVersion"], "2.4.9");
        assert_eq!(poll["explainSuppressed"], true);
        assert_eq!(poll["excludedPaths"], json!([]));
        assert_eq!(poll["moduleName"], "Acme_Example");
        let revised = request(
            &mut service,
            &project,
            json!({
                "mode":"results","runId":started.id,"ignoreCurrentVersion":false
            }),
            false,
        );
        assert_eq!(
            revised["nextCall"]["arguments"]["ignoreCurrentVersion"],
            false
        );
        assert_eq!(revised["nextCall"]["arguments"]["explainSuppressed"], false);

        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let archived = loop {
            let result = request(&mut service, &project, poll.clone(), false);
            if result["state"] == "completed" {
                break result;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(archived["report"]["retentionDays"], 30);
        assert_eq!(archived["summary"]["processedFiles"], 2);
        let report_file = Path::new(archived["report"]["path"].as_str().unwrap());
        assert!(report_file.is_file());

        let mut reopened = Service::default();
        let archived = request(&mut reopened, &project, poll, false);
        let status = request(
            &mut reopened,
            &project,
            archived["nextCall"]["arguments"].clone(),
            false,
        );
        assert_eq!(status["readiness"]["missingVersions"], json!(["2.4.9"]));
        let snapshot = archive::fixture("2.4.9", &[], &|| false, &mut |_| {}).unwrap();
        fs::write(
            store.join("releases/2.4.9.json"),
            serde_json::to_vec(&snapshot).unwrap(),
        )
        .unwrap();
        let cached = request(
            &mut reopened,
            &project,
            status["nextCall"]["arguments"].clone(),
            false,
        );
        assert_eq!(cached["runId"], Value::Null);
        assert_eq!(cached["state"], "completed");
        let ready = request(
            &mut reopened,
            &project,
            cached["nextCall"]["arguments"].clone(),
            false,
        );
        assert_eq!(ready["outcome"], "release_data_ready");
        assert_eq!(ready["readiness"]["releaseDataReady"], true);
        assert_eq!(ready["readiness"]["ready"], true);
        assert_eq!(ready["nextStep"], "call");
        assert_eq!(ready["nextCall"]["arguments"]["mode"], "analyze");
    }

    #[test]
    fn status_keeps_an_explicit_new_target_and_inherits_omitted_comparison_options() {
        let root = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let mut project = Project::open(root.path(), state.path()).unwrap();
        assert_eq!(
            project.configure(&json!({"action":"configure","magentoPath":".","enabled":true}))["status"],
            "ok"
        );
        let store = project.compatibility_store();
        let mut service = Service::default();
        let original = json!({
            "currentVersion":"2.4.8","targetVersion":"2.4.8","moduleName":"Acme_Example",
            "minimumSeverity":"critical","ignoreCurrentVersion":true,"explainSuppressed":true
        });
        let (release, gate) = mpsc::channel();
        let started = service
            .preparation
            .start_with(
                &store,
                "2.4.8".into(),
                original.as_object().unwrap().clone(),
                move |version, _, stop, progress| {
                    gate.recv_timeout(Duration::from_secs(3))?;
                    archive::fixture(version, &[], stop, progress)
                },
            )
            .unwrap();

        let status = request(
            &mut service,
            &project,
            json!({
                "mode":"status","targetVersion":"2.4.9"
            }),
            false,
        );
        assert_eq!(status["readiness"]["targetVersion"], "2.4.9");
        let waiting = request(
            &mut service,
            &project,
            status["nextCall"]["arguments"].clone(),
            false,
        );
        let poll = waiting["nextCall"]["arguments"].clone();
        assert_eq!(poll["runId"], json!(started.id));
        assert_eq!(poll["analysisTargetVersion"], "2.4.9", "{waiting}");
        assert_eq!(poll["currentVersion"], "2.4.8");
        assert_eq!(poll["moduleName"], "Acme_Example");
        assert_eq!(poll["minimumSeverity"], "critical");
        assert_eq!(poll["ignoreCurrentVersion"], true);
        assert_eq!(poll["explainSuppressed"], true);

        let revised = request(
            &mut service,
            &project,
            json!({
                "mode":"status","targetVersion":"2.4.10","currentVersion":"2.4.8-p1",
                "ignoreCurrentVersion":false,"minimumSeverity":"error"
            }),
            false,
        );
        let overridden = request(
            &mut service,
            &project,
            revised["nextCall"]["arguments"].clone(),
            false,
        );
        let args = &overridden["nextCall"]["arguments"];
        assert_eq!(args["analysisTargetVersion"], "2.4.10");
        assert_eq!(args["currentVersion"], "2.4.8-p1");
        assert_eq!(args["ignoreCurrentVersion"], false);
        assert_eq!(args["explainSuppressed"], false);
        assert_eq!(args["moduleName"], "Acme_Example");
        assert_eq!(args["minimumSeverity"], "error");

        let saved = request(
            &mut service,
            &project,
            json!({
                "mode":"results","runId":started.id
            }),
            false,
        );
        assert_eq!(
            saved["nextCall"]["arguments"]["analysisTargetVersion"],
            "2.4.8"
        );
        assert_eq!(saved["nextCall"]["arguments"]["ignoreCurrentVersion"], true);
        let invalid = request(
            &mut service,
            &project,
            json!({
                "mode":"status","targetVersion":"2.4.7"
            }),
            true,
        );
        assert_eq!(invalid["error"]["parameter"], "currentVersion");
        assert_eq!(invalid["nextCall"], Value::Null);

        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let archived = loop {
            let result = request(&mut service, &project, poll.clone(), false);
            if result["state"] == "completed" {
                break result;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        };
        let resumed = request(
            &mut service,
            &project,
            archived["nextCall"]["arguments"].clone(),
            false,
        );
        assert_eq!(resumed["readiness"]["missingVersions"], json!(["2.4.9"]));
        assert_eq!(resumed["nextCall"]["arguments"]["mode"], "prepare");
        assert_eq!(resumed["nextCall"]["arguments"]["targetVersion"], "2.4.9");
        assert_eq!(
            resumed["nextCall"]["arguments"]["moduleName"],
            "Acme_Example"
        );
    }

    #[test]
    fn standalone_preparation_reuses_a_release_older_than_the_installed_version() {
        let root = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("src")).unwrap();
        fs::write(
            root.path().join("src/composer.lock"),
            r#"{"packages":[{"name":"magento/product-community-edition","version":"2.4.8"}]}"#,
        )
        .unwrap();
        let mut project = Project::open(root.path(), state.path()).unwrap();
        assert_eq!(
            project.configure(&json!({"action":"configure","magentoPath":"src","enabled":true}))["status"],
            "ok"
        );
        let store = project.compatibility_store().join("releases");
        fs::create_dir_all(&store).unwrap();
        let snapshot = archive::fixture("2.4.7", &[], &|| false, &mut |_| {}).unwrap();
        fs::write(
            store.join("2.4.7.json"),
            serde_json::to_vec(&snapshot).unwrap(),
        )
        .unwrap();

        let mut service = Service::default();
        let prepared = request(
            &mut service,
            &project,
            json!({
                "mode":"prepare","targetVersion":"2.4.7"
            }),
            false,
        );
        assert_eq!(prepared["runId"], Value::Null);
        assert_eq!(prepared["state"], "completed");
        let followup = prepared["nextCall"]["arguments"].clone();
        assert_eq!(followup["targetVersion"], "2.4.7");
        assert!(followup.get("currentVersion").is_none());
        let status = request(&mut service, &project, followup, false);
        assert_eq!(status["detectedMagentoVersion"], "2.4.8");
        assert_eq!(status["readiness"]["releaseDataReady"], true);

        let invalid = request(
            &mut service,
            &project,
            json!({
                "mode":"prepare","targetVersion":"2.4.7","currentVersion":"2.4.8"
            }),
            true,
        );
        assert_eq!(invalid["error"]["parameter"], "currentVersion");
        let baseline = request(
            &mut service,
            &project,
            json!({
                "mode":"prepare","targetVersion":"2.4.7","analysisTargetVersion":"2.4.9",
                "currentVersion":"2.4.8","moduleName":"Acme_Example"
            }),
            false,
        );
        assert_eq!(baseline["runId"], Value::Null);
        assert_eq!(baseline["nextCall"]["arguments"]["targetVersion"], "2.4.9");
        assert_eq!(baseline["nextCall"]["arguments"]["currentVersion"], "2.4.8");
    }

    #[test]
    fn cancelled_preparations_have_no_success_or_followup_and_validate_run_ids() {
        let root = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let project = Project::open(root.path(), state.path()).unwrap();
        let store = project.compatibility_store();
        let mut service = Service::default();
        let started = service
            .preparation
            .start_with(
                &store,
                "2.4.9".into(),
                json!({"targetVersion":"2.4.9"})
                    .as_object()
                    .unwrap()
                    .clone(),
                |_, _, stop, _| {
                    let deadline = Instant::now() + Duration::from_secs(3);
                    while !stop() && Instant::now() < deadline {
                        thread::sleep(Duration::from_millis(5));
                    }
                    anyhow::bail!("Preparation did not publish data.")
                },
            )
            .unwrap();
        for input in [
            json!({"mode":"cancel"}),
            json!({"mode":"results","runId":"../outside"}),
        ] {
            let error = request(&mut service, &project, input, true);
            assert_eq!(error["error"]["parameter"], "runId");
        }
        let cancel = request(
            &mut service,
            &project,
            json!({"mode":"cancel","runId":started.id}),
            false,
        );
        assert_eq!(cancel["state"], "cancelled");
        assert_eq!(cancel["successful"], false);
        assert_eq!(cancel["nextCall"], Value::Null);
        assert_eq!(cancel["terminal"], true);
        let result = request(
            &mut service,
            &project,
            json!({"mode":"results","runId":started.id}),
            false,
        );
        assert_eq!(result["state"], "cancelled");
    }
}
