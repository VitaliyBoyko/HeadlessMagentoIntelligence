use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, Read},
    ops::Range,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use roxmltree::{Document, ParsingOptions};
use serde_json::Value;

use crate::exclusions::Scope;

pub(crate) const MAX_SOURCE_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Debug)]
pub(crate) struct Source {
    pub file: PathBuf,
    pub root: String,
    pub etc: String,
    pub view: Option<String>,
    pub editable: bool,
}

pub(crate) fn read_limited(file: &Path, max: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(file)?.take(max + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file exceeds size limit",
        ));
    }
    Ok(bytes)
}

pub(crate) fn relative(project: &Path, path: &Path) -> Result<String> {
    let path = path.strip_prefix(project)?;
    if path.as_os_str().is_empty() {
        return Ok(".".into());
    }
    Ok(path.to_str().context("Source path is not UTF-8")?.into())
}

pub(crate) fn resolve_root(project: &Path, path: &Path) -> Result<PathBuf> {
    let absolute = project.join(path);
    let canonical = absolute
        .canonicalize()
        .context("Magento root must be an existing directory inside this project.")?;
    ensure!(
        canonical.is_dir() && canonical.starts_with(project),
        "Magento root must be an existing directory inside this project."
    );
    Ok(canonical)
}

fn confined_target(project: &Path, path: &Path) -> io::Result<Option<PathBuf>> {
    let target = match path.canonicalize() {
        Ok(target) => target,
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                || error.raw_os_error() == Some(libc::ELOOP) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    Ok((target.starts_with(project) && path.starts_with(project)).then_some(target))
}

/// Resolve an alias inside the project even when its target is absent.
/// Report the in-project links that affect the result.
pub(crate) fn prospective_target(
    project: &Path,
    path: &Path,
    mut on_link: impl FnMut(&Path, &Path),
) -> Option<PathBuf> {
    let relative = path.strip_prefix(project).ok()?;
    let mut pending = reversed_components(relative);
    let mut current = project.to_owned();
    let mut links = 0;
    while let Some(part) = pending.pop() {
        if part == ".." {
            // A relative target can leave and reenter the same checkout.
            current.pop();
            continue;
        }
        current.push(part);
        if let Ok(target) = current.read_link() {
            if current.starts_with(project) {
                on_link(&current, &target);
            }
            links += 1;
            if links > 40 {
                return None;
            }
            if target.is_absolute() {
                if let Ok(relative) = target.strip_prefix(project) {
                    current = project.to_owned();
                    pending.extend(reversed_components(relative));
                } else {
                    // Absolute aliases can spell an in-project path through a
                    // symlink above the checkout, such as /var on macOS.
                    let (base, canonical) = target.ancestors().find_map(|base| {
                        base.canonicalize()
                            .ok()
                            .filter(|path| path.starts_with(project))
                            .map(|canonical| (base, canonical))
                    })?;
                    current = canonical;
                    pending.extend(reversed_components(target.strip_prefix(base).ok()?));
                }
            } else {
                current.pop();
                pending.extend(reversed_components(&target));
            }
        }
    }
    current.starts_with(project).then_some(current)
}

fn reversed_components(path: &Path) -> Vec<std::ffi::OsString> {
    path.components()
        .rev()
        .filter(|component| matches!(component, Component::Normal(_) | Component::ParentDir))
        .map(|component| component.as_os_str().to_owned())
        .collect()
}

pub(crate) fn composer_manifest(project: &Path, magento: &Path) -> io::Result<Option<PathBuf>> {
    // Layout metadata can live in an excluded directory through a project symlink.
    Ok(confined_target(project, &magento.join("composer.json"))?.filter(|path| path.is_file()))
}

pub(crate) const MODULE_ORDER_PATH: &str = "app/etc/config.php";
pub(crate) const PRIMARY_DI_PATH: &str = "app/etc/di.xml";

pub(crate) fn module_order_file(project: &Path, magento: &Path) -> io::Result<Option<PathBuf>> {
    Ok(confined_target(project, &magento.join(MODULE_ORDER_PATH))?.filter(|path| path.is_file()))
}

pub(crate) fn source_target(
    project: &Path,
    magento: &Path,
    path: &Path,
    scope: &Scope,
) -> io::Result<Option<PathBuf>> {
    scoped_target(project, magento, path, scope, false)
}

pub(crate) fn view_target(
    project: &Path,
    magento: &Path,
    path: &Path,
    scope: &Scope,
) -> io::Result<Option<PathBuf>> {
    scoped_target(
        project,
        magento,
        path,
        scope,
        path.starts_with(magento.join("app/design")),
    )
}

fn scoped_target(
    project: &Path,
    magento: &Path,
    path: &Path,
    scope: &Scope,
    theme: bool,
) -> io::Result<Option<PathBuf>> {
    let Some(target) = confined_target(project, path)? else {
        return Ok(None);
    };
    if scope.excludes(magento, path, &target) {
        return Ok(None);
    }
    let under =
        |dir| target.starts_with(magento.join(dir)) || target.starts_with(project.join(dir));
    let excluded = ["generated", "pub/static", "var", ".git"];
    if excluded.into_iter().any(under)
        || (!theme && under("app/design"))
        || (under("app/etc") && path != magento.join(PRIMARY_DI_PATH))
    {
        return Ok(None);
    }
    Ok(Some(target))
}

pub(crate) fn is_area_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic())
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

pub(crate) fn config_areas(
    project: &Path,
    magento: &Path,
    etc: &Path,
    scope: &Scope,
) -> io::Result<Option<impl Iterator<Item = io::Result<String>>>> {
    let Some(target) = source_target(project, magento, etc, scope)?.filter(|path| path.is_dir())
    else {
        return Ok(None);
    };
    Ok(Some(fs::read_dir(target)?.filter_map(|entry| {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => return Some(Err(error)),
        };
        if matches!(entry.file_type(), Ok(kind) if !kind.is_dir() && !kind.is_symlink()) {
            return None;
        }
        entry
            .file_name()
            .into_string()
            .ok()
            .filter(|name| is_area_name(name))
            .map(Ok)
    })))
}

fn packages(project: &Path, magento: &Path, root: &Path, scope: &Scope) -> Result<Vec<PathBuf>> {
    fn directories(
        project: &Path,
        magento: &Path,
        path: &Path,
        scope: &Scope,
    ) -> io::Result<Vec<PathBuf>> {
        let Some(target) = source_target(project, magento, path, scope)? else {
            return Ok(Vec::new());
        };
        if !target.is_dir() {
            return Ok(Vec::new());
        }
        let mut paths = Vec::new();
        for entry in fs::read_dir(target)? {
            let child = path.join(entry?.file_name());
            if source_target(project, magento, &child, scope)?.is_some_and(|target| target.is_dir())
            {
                paths.push(child);
            }
        }
        Ok(paths)
    }

    let mut modules = Vec::new();
    for vendor in directories(project, magento, root, scope)? {
        modules.extend(directories(project, magento, &vendor, scope)?);
    }
    Ok(modules)
}

pub(crate) fn composer_vendor_dir(magento: &Path, manifest: Option<&Path>) -> Result<PathBuf> {
    let composer = match manifest {
        Some(target) => {
            let bytes = read_limited(target, MAX_SOURCE_BYTES)?;
            serde_json::from_slice::<Value>(&bytes).ok()
        }
        _ => None,
    };
    let vendor = composer
        .as_ref()
        .and_then(|value| value.pointer("/config/vendor-dir"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("vendor");
    let vendor = Path::new(vendor);
    ensure!(
        vendor
            .components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
            && vendor
                .components()
                .any(|part| matches!(part, Component::Normal(_))),
        "Composer vendor-dir must point to a source directory inside the Magento root."
    );

    Ok(magento.join(vendor))
}

pub(crate) fn module_roots(
    project: &Path,
    magento: &Path,
    scope: &Scope,
    vendor_dir: &Path,
) -> Result<BTreeMap<PathBuf, bool>> {
    let mut roots = BTreeMap::from([(magento.to_owned(), magento == project)]);
    for root in packages(project, magento, vendor_dir, scope)? {
        roots.insert(root, false);
    }
    for root in packages(project, magento, &magento.join("app/code"), scope)? {
        roots.insert(root, true);
    }
    Ok(roots)
}

pub(crate) fn modules(
    project: &Path,
    magento: &Path,
    scope: &Scope,
    roots: &BTreeMap<PathBuf, bool>,
) -> Result<BTreeMap<String, Source>> {
    let mut files = BTreeMap::new();
    for (root, editable) in roots {
        let etc = root.join("etc");
        let file = etc.join("module.xml");
        let Some(target) = source_target(project, magento, &file, scope)? else {
            continue;
        };
        if !target.is_file() {
            continue;
        }
        let view = root.join("view");
        let view = source_target(project, magento, &view, scope)?
            .filter(|path| path.is_dir())
            .map(|_| relative(project, &view))
            .transpose()?;
        files.insert(
            relative(project, &file)?,
            Source {
                file: target,
                root: relative(project, root)?,
                etc: relative(project, &etc)?,
                view,
                editable: *editable,
            },
        );
    }
    Ok(files)
}

pub(crate) fn parse_xml(xml: &str) -> Result<Document<'_>, roxmltree::Error> {
    Document::parse_with_options(
        xml,
        ParsingOptions {
            allow_dtd: false,
            nodes_limit: 50_000,
            ..ParsingOptions::default()
        },
    )
}

pub(crate) struct XmlLines(Vec<usize>);

impl XmlLines {
    pub(crate) fn new(bytes: &[u8]) -> Self {
        Self(
            bytes
                .iter()
                .enumerate()
                .filter(|&(offset, byte)| {
                    *byte == b'\n' || (*byte == b'\r' && bytes.get(offset + 1) != Some(&b'\n'))
                })
                .map(|(offset, _)| offset)
                .collect(),
        )
    }

    pub(crate) fn line_at(&self, offset: usize) -> usize {
        self.0.partition_point(|&line_break| line_break < offset) + 1
    }

    pub(crate) fn position_at(&self, source: &str, offset: usize) -> (usize, usize) {
        let line = self.line_at(offset);
        let start = if line == 1 { 0 } else { self.0[line - 2] + 1 };
        (line, source[start..offset].chars().count() + 1)
    }
}

pub(crate) fn declarations(bytes: &[u8]) -> Result<Vec<(String, Range<usize>)>> {
    let document = parse_xml(std::str::from_utf8(bytes)?)?;
    let root = document.root_element();
    let mut declarations = Vec::new();
    let mut seen = BTreeSet::new();
    if root.tag_name().name() == "config" && root.tag_name().namespace().is_none() {
        for node in root
            .children()
            .filter(|child| child.has_tag_name("module") && child.tag_name().namespace().is_none())
        {
            if let Some(name) = node
                .attribute("name")
                .filter(|name| !name.trim().is_empty() && seen.insert(*name))
            {
                declarations.push((name.to_owned(), node.range()));
            }
        }
    }
    // Entity-expanded attributes are owned by the parsed document.
    Ok(declarations)
}
