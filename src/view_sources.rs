use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::Result;
use serde_json::Value;

use crate::{
    discovery::{read_limited, relative, view_target},
    exclusions::Scope,
};

mod registration;
pub(crate) mod templates;

const AREAS: [&str; 3] = ["base", "frontend", "adminhtml"];
const LAYOUT_DIRS: [&str; 2] = ["layout", "page_layout"];

#[derive(Clone, Default)]
pub(crate) struct Location {
    pub area: Option<&'static str>,
    pub module_file: Option<String>,
    pub module_hint: Option<String>,
    pub theme: Option<String>,
    pub override_origin: Option<String>,
}

pub(crate) struct Source {
    pub path: String,
    pub area: Option<String>,
    pub module: Option<String>,
}

pub(crate) struct File {
    pub target: Option<PathBuf>,
    pub name: Option<String>,
    pub location: Location,
}

#[derive(Default)]
pub(crate) struct Inventory {
    pub layouts: BTreeMap<String, File>,
    pub components: BTreeMap<String, File>,
    pub templates: templates::Inventory,
}

#[derive(Clone, Copy)]
enum Kind {
    Layout,
    Component,
}

pub(crate) fn discover(
    project: &Path,
    magento: &Path,
    scope: &Scope,
    roots: &BTreeMap<PathBuf, bool>,
    vendor: &Path,
    started: Instant,
    timeout: Duration,
) -> Result<Option<Inventory>> {
    let mut scan = Scan {
        project,
        magento,
        scope,
        started,
        timeout,
        inventory: Inventory::default(),
    };
    let app_code = magento.join("app/code");
    for root in roots.keys() {
        if scan.expired() {
            return Ok(None);
        }
        let location = Location {
            module_file: Some(relative(project, &root.join("etc/module.xml"))?),
            ..Location::default()
        };
        let fallback = if let Ok(path) = root.strip_prefix(&app_code) {
            path.to_str().map(|path| format!("app/code/{path}"))
        } else {
            root.strip_prefix(vendor)
                .ok()
                .and_then(Path::to_str)
                .map(|path| format!("vendor/{path}"))
        };
        for directory in scan.entries(&root.join("view"), &location, true, None)? {
            if let Some(area) = AREAS.into_iter().find(|area| directory.ends_with(area)) {
                let location = Location {
                    area: Some(area),
                    ..location.clone()
                };
                scan.views(&directory, &location, fallback.as_deref())?;
            }
        }
        if root.starts_with(vendor) {
            let inferred = package_area(root);
            if inferred.is_some() || scan.is_theme_package(root) {
                let area = scan.registered_area(root).or(inferred);
                scan.theme(root, area)?;
            }
        }
    }
    for area in AREAS {
        let design = magento.join("app/design").join(area);
        let location = Location {
            area: Some(area),
            ..Location::default()
        };
        for vendor in scan.entries(&design, &location, true, None)? {
            for theme in scan.entries(&vendor, &location, true, None)? {
                scan.theme(&theme, Some(area))?;
            }
        }
    }
    scan.web_templates(&magento.join("lib/web"), &Location::default(), None)?;
    Ok((!scan.expired()).then_some(scan.inventory))
}

struct Scan<'a> {
    project: &'a Path,
    magento: &'a Path,
    scope: &'a Scope,
    started: Instant,
    timeout: Duration,
    inventory: Inventory,
}

impl Scan<'_> {
    fn expired(&self) -> bool {
        self.started.elapsed() >= self.timeout
    }

    fn target(&self, path: &Path) -> io::Result<Option<PathBuf>> {
        view_target(self.project, self.magento, path, self.scope)
    }

    fn is_theme_package(&self, path: &Path) -> bool {
        if self
            .target(&path.join("theme.xml"))
            .ok()
            .flatten()
            .is_some_and(|target| target.is_file())
        {
            return true;
        }
        self.target(&path.join("composer.json"))
            .ok()
            .flatten()
            .filter(|target| target.is_file())
            .and_then(|target| read_limited(&target, 256 * 1024).ok())
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .is_some_and(|manifest| manifest["type"] == "magento2-theme")
    }

    fn registered_area(&self, path: &Path) -> Option<&'static str> {
        let target = self.target(&path.join("registration.php")).ok()??;
        if !target.is_file() {
            return None;
        }
        let source = read_limited(&target, 64 * 1024).ok()?;
        registration::area(&source)
    }

    fn theme(&mut self, root: &Path, area: Option<&'static str>) -> Result<()> {
        let location = Location {
            area,
            theme: Some(relative(self.project, root)?),
            ..Location::default()
        };
        self.views(root, &location, None)?;
        for module in self.entries(root, &location, true, None)? {
            if let Some(name) = module
                .file_name()
                .and_then(|s| s.to_str())
                .filter(|name| module_folder(name))
            {
                let location = Location {
                    module_hint: Some(name.to_owned()),
                    ..location.clone()
                };
                self.views(&module, &location, None)?;
            }
        }
        Ok(())
    }

    fn views(
        &mut self,
        root: &Path,
        location: &Location,
        fallback_root: Option<&str>,
    ) -> Result<()> {
        self.web_templates(&root.join("web"), location, fallback_root)?;
        self.files(&root.join("ui_component"), location, Kind::Component)?;
        for dir in LAYOUT_DIRS {
            let dir = root.join(dir);
            self.files(&dir, location, Kind::Layout)?;
            if location.theme.is_some() {
                let overrides = dir.join("override");
                let base = Location {
                    override_origin: Some("base".into()),
                    ..location.clone()
                };
                self.files(&overrides.join("base"), &base, Kind::Layout)?;
                let parents = overrides.join("theme");
                for vendor in self.entries(&parents, location, true, Some(Kind::Layout))? {
                    for theme in self.entries(&vendor, location, true, Some(Kind::Layout))? {
                        let origin = relative(&parents, &theme)?;
                        let parent = Location {
                            override_origin: Some(format!("theme/{origin}")),
                            ..location.clone()
                        };
                        self.files(&theme, &parent, Kind::Layout)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn entries(
        &mut self,
        directory: &Path,
        location: &Location,
        directories: bool,
        kind: Option<Kind>,
    ) -> Result<Vec<PathBuf>> {
        let mut paths = Vec::new();
        if self.expired() {
            return Ok(paths);
        }
        let entries = match self.target(directory) {
            Ok(Some(target)) if target.is_dir() => fs::read_dir(target),
            Ok(_) => return Ok(paths),
            Err(error) => Err(error),
        };
        match entries {
            Ok(entries) => {
                for entry in entries {
                    if self.expired() {
                        break;
                    }
                    match entry {
                        Ok(entry) => {
                            let name = entry.file_name();
                            if name.to_str().is_some()
                                && (!directories
                                    || !matches!(entry.file_type(), Ok(kind) if !kind.is_dir() && !kind.is_symlink()))
                            {
                                paths.push(directory.join(name));
                            }
                        }
                        Err(_) => self.unreadable_directory(directory, location, kind)?,
                    }
                }
            }
            Err(_) => self.unreadable_directory(directory, location, kind)?,
        }
        Ok(paths)
    }

    fn files(&mut self, directory: &Path, location: &Location, kind: Kind) -> Result<()> {
        for path in self.entries(directory, location, false, Some(kind))? {
            if self.expired() {
                break;
            }
            if !path
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("xml"))
            {
                continue;
            }
            let name = path
                .file_stem()
                .and_then(|name| name.to_str())
                .map(str::to_owned);
            match self.target(&path) {
                Ok(Some(target)) if target.is_file() => {
                    self.record(kind, &path, Some(target), name, location)?
                }
                Ok(_) => {}
                Err(_) => self.record(kind, &path, None, name, location)?,
            }
        }
        Ok(())
    }

    fn record(
        &mut self,
        kind: Kind,
        path: &Path,
        target: Option<PathBuf>,
        name: Option<String>,
        location: &Location,
    ) -> Result<()> {
        let path = relative(self.project, path)?;
        let files = match kind {
            Kind::Layout => &mut self.inventory.layouts,
            Kind::Component => &mut self.inventory.components,
        };
        files.insert(
            path,
            File {
                target,
                name,
                location: location.clone(),
            },
        );
        Ok(())
    }

    fn unreadable_directory(
        &mut self,
        directory: &Path,
        location: &Location,
        kind: Option<Kind>,
    ) -> Result<()> {
        match kind {
            Some(kind) => self.record(kind, directory, None, None, location),
            None => {
                self.inventory
                    .templates
                    .incomplete
                    .insert(relative(self.project, directory)?);
                self.record(Kind::Layout, directory, None, None, location)?;
                self.record(Kind::Component, directory, None, None, location)
            }
        }
    }
}

fn package_area(path: &Path) -> Option<&'static str> {
    let name = path.file_name()?.to_str()?;
    ["frontend", "adminhtml"].into_iter().find(|area| {
        name.strip_prefix("theme-")
            .and_then(|rest| rest.strip_prefix(area))
            .and_then(|rest| rest.strip_prefix('-'))
            .is_some_and(|name| !name.is_empty())
    })
}

fn module_folder(name: &str) -> bool {
    let Some((vendor, module)) = name.split_once('_') else {
        return false;
    };
    let component = |name: &str| {
        name.as_bytes().first().is_some_and(u8::is_ascii_uppercase)
            && name.bytes().all(|byte| byte.is_ascii_alphanumeric())
    };
    component(vendor) && component(module)
}
