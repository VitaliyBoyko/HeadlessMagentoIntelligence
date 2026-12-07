use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{
    discovery::{self, MAX_SOURCE_BYTES, read_limited},
    exclusions::Scope as DiscoveryScope,
};

use super::{Context, Plan, Reply, Request};
use crate::compatibility::Failure;

const MAX_FILES: usize = 10_000;
const MAX_DEPENDENCY_FILES: usize = 250_000;

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct DependencyCoverage {
    skipped_count: usize,
    skipped_paths: BTreeSet<String>,
}

impl DependencyCoverage {
    fn skip(&mut self, project: &Path, path: &Path) {
        self.skipped_count += 1;
        if let Ok(relative) = discovery::relative(project, path) {
            self.skipped_paths.insert(relative);
            if self.skipped_paths.len() > 20 {
                self.skipped_paths.pop_last();
            }
        }
    }

    pub(super) fn describe(&self) -> serde_json::Value {
        serde_json::json!({
            "complete":self.skipped_count == 0,
            "skippedCount":self.skipped_count,
            "skippedPaths":self.skipped_paths,
        })
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Scope {
    project: PathBuf,
    magento: Option<PathBuf>,
    path: PathBuf,
    pub relative_path: String,
    exclusions: Vec<PathBuf>,
    pub relative_exclusions: Vec<String>,
}

pub(in crate::compatibility) fn request(context: &Context<'_>, plan: &Plan) -> Reply<Request> {
    let project = &context.project.path;
    let magento = context.root;
    let path = if let Some(module) = plan
        .scope
        .get("moduleName")
        .and_then(|value| value.as_str())
    {
        let missing = || {
            Failure::invalid(
                "moduleName",
                format!("Magento module `{module}` was not found."),
            )
        };
        let root = magento.ok_or_else(missing)?;
        let installed = components(project, root).map_err(Failure::unavailable)?;
        let mut candidates = BTreeMap::new();
        for (path, component) in installed {
            if component.modules.contains(module) {
                candidates
                    .entry(
                        path.canonicalize()
                            .map_err(|error| Failure::unavailable(error.into()))?,
                    )
                    .or_insert(path);
            }
        }
        let mut paths = candidates.into_values();
        let path = paths.next().ok_or_else(missing)?;
        if paths.next().is_some() {
            return Err(Failure::invalid(
                "moduleName",
                format!(
                    "More than one installed module is named `{module}`. Use path to select one."
                ),
            ));
        }
        path
    } else {
        project.join(plan.scope["path"].as_str().expect("required path"))
    };
    let invalid = |message| Failure::invalid("path", message);
    let canonical = path.canonicalize().map_err(|_| {
        let suggestion = magento
            .and_then(|root| {
                root.join(plan.scope.get("path")?.as_str()?)
                    .canonicalize()
                    .ok()
            })
            .and_then(|path| discovery::relative(project, &path).ok());
        let message = if let Some(suggestion) = suggestion {
            format!(
                "Analysis path does not exist: {}. Retry with path={suggestion}.",
                path.display()
            )
        } else {
            format!("Analysis path does not exist: {}.", path.display())
        };
        let mut error = invalid(message);
        error
            .details
            .insert("pathBase".into(), serde_json::json!(project));
        error
    })?;
    if !canonical.starts_with(project)
        || !(canonical.is_dir() || (canonical.is_file() && file_type(&path).is_some()))
    {
        return Err(invalid(
            "Select an in-project directory or a PHP, PHTML, XML, or HTML file.".into(),
        ));
    }
    let relative_path = discovery::relative(project, &path).map_err(Failure::unavailable)?;
    let mut exclusions = BTreeSet::new();
    let mut relative_exclusions = BTreeSet::new();
    for entry in plan
        .scope
        .get("excludedPaths")
        .and_then(|value| value.as_array())
        .into_iter()
        .flatten()
    {
        let absolute = project.join(entry.as_str().expect("validated exclusion"));
        if let Some(target) = discovery::prospective_target(project, &absolute, |_, _| {}) {
            exclusions.extend([absolute.clone(), target]);
            relative_exclusions
                .insert(discovery::relative(project, &absolute).map_err(Failure::unavailable)?);
        }
    }
    if exclusions
        .iter()
        .any(|excluded| path.starts_with(excluded) || canonical.starts_with(excluded))
    {
        return Err(invalid("The requested analysis path is excluded.".into()));
    }
    Ok(Request::new(
        Scope {
            project: project.clone(),
            magento: magento.map(Path::to_owned),
            path,
            relative_path,
            exclusions: exclusions.into_iter().collect(),
            relative_exclusions: relative_exclusions.into_iter().collect(),
        },
        plan,
    ))
}

#[derive(Default)]
struct Component {
    modules: BTreeSet<String>,
    theme: bool,
}

impl Component {
    fn bundled(&self, theme_path: &Path) -> bool {
        let bundled = |vendor: &str| {
            matches!(
                vendor.to_ascii_lowercase().as_str(),
                "magento"
                    | "amazon"
                    | "paypal"
                    | "dotdigitalgroup"
                    | "klarna"
                    | "vertex"
                    | "yotpo"
                    | "fastly"
            )
        };
        self.modules.iter().any(|name| {
            name.split_once('_')
                .is_some_and(|(vendor, _)| bundled(vendor))
        }) || (self.theme
            && theme_path
                .parent()
                .and_then(Path::file_name)
                .and_then(|part| part.to_str())
                .is_some_and(bundled))
    }
}

fn components(project: &Path, magento: &Path) -> Result<BTreeMap<PathBuf, Component>> {
    let scope = DiscoveryScope::default();
    let manifest = discovery::composer_manifest(project, magento)?;
    let vendor = discovery::composer_vendor_dir(magento, manifest.as_deref())?;
    let roots = discovery::module_roots(project, magento, &scope, &vendor)?;
    let mut components = BTreeMap::<_, Component>::new();
    for file in discovery::modules(project, magento, &scope, &roots)?.into_values() {
        if let Ok(modules) = read_limited(&file.file, MAX_SOURCE_BYTES)
            .map_err(anyhow::Error::from)
            .and_then(|bytes| discovery::declarations(&bytes))
            && !modules.is_empty()
        {
            components
                .entry(project.join(&file.root))
                .or_default()
                .modules
                .extend(modules.into_iter().map(|(name, _)| name));
        }
    }
    let themes = magento.join("app/design");
    let mut theme_roots = roots.into_keys().collect::<Vec<_>>();
    for area in directories(project, &themes)? {
        for vendor in directories(project, &area)? {
            theme_roots.extend(directories(project, &vendor)?);
        }
    }
    for root in theme_roots {
        if discovery::view_target(project, magento, &root.join("theme.xml"), &scope)?
            .is_some_and(|file| file.is_file())
        {
            components.entry(root).or_default().theme = true;
        }
    }
    Ok(components)
}

fn directories(project: &Path, path: &Path) -> Result<Vec<PathBuf>> {
    let Some(target) = confined(project, path).filter(|target| target.is_dir()) else {
        return Ok(Vec::new());
    };
    let mut dirs = Vec::new();
    for entry in fs::read_dir(target)? {
        let child = path.join(entry?.file_name());
        if confined(project, &child).is_some_and(|target| target.is_dir()) {
            ensure!(
                dirs.len() < MAX_FILES,
                "Scan exceeds {MAX_FILES} directories. Choose a narrower scope."
            );
            dirs.push(child);
        }
    }
    Ok(dirs)
}

pub(super) struct Files {
    pub paths: BTreeMap<String, PathBuf>,
    pub modules: usize,
    pub themes: usize,
}

impl Scope {
    pub(super) fn files(&self, cancelled: &dyn Fn() -> bool) -> Result<Files> {
        let target = confined(&self.project, &self.path)
            .context("The requested source is no longer available inside the project.")?;
        let mut files = Files {
            paths: BTreeMap::new(),
            modules: 0,
            themes: 0,
        };
        if target.is_file() {
            files.paths.insert(self.relative_path.clone(), target);
            return Ok(files);
        }

        let mut roots = BTreeMap::new();
        if let Some(magento) = &self.magento {
            let installed = components(&self.project, magento)?;
            for (path, component) in installed {
                ensure!(!cancelled(), "Analysis cancelled.");
                let Some(canonical) = confined(&self.project, &path) else {
                    continue;
                };
                if path == self.path || canonical == target {
                    roots
                        .entry(canonical)
                        .or_insert((self.path.clone(), Some(component)));
                } else if (path.starts_with(&self.path) || canonical.starts_with(&target))
                    && !component.bundled(&path)
                {
                    roots.entry(canonical).or_insert((path, Some(component)));
                } else if self.path.starts_with(&path) || target.starts_with(&canonical) {
                    roots
                        .entry(target.clone())
                        .or_insert((self.path.clone(), Some(component)));
                }
            }
        }
        if roots.is_empty()
            && !self
                .magento
                .as_ref()
                .is_some_and(|root| root.starts_with(&target))
        {
            roots.insert(target, (self.path.clone(), None));
        }

        let mut pending = Vec::new();
        for (canonical, (path, component)) in roots {
            if !self.excluded(&path, &canonical) {
                if let Some(component) = component {
                    files.modules += usize::from(!component.modules.is_empty());
                    files.themes += usize::from(component.theme);
                }
                pending.push((path, canonical));
            }
        }
        files.paths = self.walk(pending, cancelled, |path| file_type(path).is_some())?;
        ensure!(
            !files.paths.is_empty(),
            "No supported PHP, PHTML, XML, or HTML files found in the requested scope."
        );
        Ok(files)
    }

    pub(super) fn symbol_sources(
        &self,
        cancelled: &dyn Fn() -> bool,
        coverage: &mut DependencyCoverage,
    ) -> Result<BTreeSet<PathBuf>> {
        // Scan exclusions govern finding locations. Declarations outside those paths
        // can still determine which member a selected file uses.
        let mut sources = BTreeSet::new();
        let mut visited = BTreeSet::new();
        let mut pending = vec![self.project.clone()];
        let ignored: BTreeSet<_> = self
            .magento
            .iter()
            .chain(std::iter::once(&self.project))
            .flat_map(|root| {
                ["generated", "var", "pub/static", "pub/media"].map(|dir| root.join(dir))
            })
            .collect();
        while let Some(dir) = pending.pop() {
            ensure!(!cancelled(), "Analysis cancelled.");
            if !visited.insert(dir.clone()) || ignored.iter().any(|prefix| dir.starts_with(prefix))
            {
                continue;
            }
            let Ok(entries) = fs::read_dir(&dir) else {
                coverage.skip(&self.project, &dir);
                continue;
            };
            for entry in entries {
                ensure!(!cancelled(), "Analysis cancelled.");
                let Ok(entry) = entry else {
                    coverage.skip(&self.project, &dir);
                    continue;
                };
                let Ok(kind) = entry.file_type() else {
                    coverage.skip(&self.project, &entry.path());
                    continue;
                };
                if matches!(entry.file_name().to_str(), Some(".git" | "node_modules")) {
                    continue;
                }
                let path = entry.path();
                let target = if kind.is_symlink() {
                    let Some(target) = confined(&self.project, &path) else {
                        continue;
                    };
                    target
                } else {
                    path.clone()
                };
                if kind.is_dir() || (kind.is_symlink() && target.is_dir()) {
                    pending.push(target);
                } else if matches!(file_type(&path), Some("php" | "phtml" | "html"))
                    && (kind.is_file() || (kind.is_symlink() && target.is_file()))
                {
                    sources.insert(target);
                    ensure!(
                        sources.len() <= MAX_DEPENDENCY_FILES,
                        "Project exceeds {MAX_DEPENDENCY_FILES} PHP and template dependency sources."
                    );
                }
            }
        }
        Ok(sources)
    }

    pub(super) fn skip_dependency(&self, path: &Path, coverage: &mut DependencyCoverage) {
        coverage.skip(&self.project, path);
    }

    fn walk(
        &self,
        mut pending: Vec<(PathBuf, PathBuf)>,
        cancelled: &dyn Fn() -> bool,
        accepts: impl Fn(&Path) -> bool,
    ) -> Result<BTreeMap<String, PathBuf>> {
        let mut files = BTreeMap::new();
        let mut visited = BTreeSet::new();
        let mut entries = 0;
        while let Some((path, canonical)) = pending.pop() {
            if self.excluded(&path, &canonical) || !visited.insert(canonical.clone()) {
                continue;
            }
            for entry in fs::read_dir(canonical)? {
                ensure!(!cancelled(), "Analysis cancelled.");
                let entry = entry?;
                let kind = entry.file_type()?;
                let logical = path.join(entry.file_name());
                let target = entry.path();
                if self.excluded(&logical, &target) {
                    continue;
                }
                entries += 1;
                ensure!(
                    entries <= MAX_FILES,
                    "Scan exceeds {MAX_FILES} files or directories. Choose a narrower scope."
                );
                // Follow selected component roots. Ignore descendant symlinks to keep scans scoped.
                if kind.is_dir()
                    && !matches!(entry.file_name().to_str(), Some(".git" | "node_modules"))
                {
                    pending.push((logical, target));
                } else if kind.is_file() && accepts(&logical) {
                    files.insert(discovery::relative(&self.project, &logical)?, target);
                }
            }
        }
        Ok(files)
    }

    fn excluded(&self, logical: &Path, canonical: &Path) -> bool {
        self.exclusions
            .iter()
            .any(|prefix| logical.starts_with(prefix) || canonical.starts_with(prefix))
    }

    pub(super) fn source(&self, path: &Path) -> Result<Vec<u8>> {
        let path = confined(&self.project, path)
            .filter(|target| target.is_file())
            .context("Source is no longer a file inside the project.")?;
        Ok(read_limited(&path, MAX_SOURCE_BYTES)?)
    }
}

fn confined(project: &Path, path: &Path) -> Option<PathBuf> {
    path.canonicalize()
        .ok()
        .filter(|target| target.starts_with(project))
}

pub(super) fn file_type(path: &Path) -> Option<&'static str> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "php" => Some("php"),
        "phtml" => Some("phtml"),
        "xml" => Some("xml"),
        "html" => Some("html"),
        _ => None,
    }
}
