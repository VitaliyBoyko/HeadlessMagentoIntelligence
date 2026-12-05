use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::Result;

use crate::discovery::relative;

use super::{Location, Scan};

#[derive(Default)]
pub(crate) struct Inventory {
    pub files: BTreeMap<String, File>,
    pub incomplete: BTreeSet<String>,
}

pub(crate) struct File {
    pub web_path: String,
    pub location: Location,
    pub fallback_root: Option<String>,
}

enum Visit {
    Enter(PathBuf),
    Leave(PathBuf),
}

impl Scan<'_> {
    pub(super) fn web_templates(
        &mut self,
        root: &Path,
        location: &Location,
        fallback_root: Option<&str>,
    ) -> Result<()> {
        let mut pending = vec![Visit::Enter(root.to_owned())];
        let mut ancestors = BTreeSet::new();
        while let Some(visit) = pending.pop() {
            if self.expired() {
                break;
            }
            let path = match visit {
                Visit::Enter(path) => path,
                Visit::Leave(target) => {
                    ancestors.remove(&target);
                    continue;
                }
            };
            let target = match self.target(&path) {
                Ok(Some(target)) => target,
                Ok(None) => continue,
                Err(_) => {
                    self.inventory
                        .templates
                        .incomplete
                        .insert(relative(self.project, &path)?);
                    continue;
                }
            };
            if target.is_dir() {
                // Check the current ancestry. Separate in-project aliases may expose
                // distinct logical paths to the same template directory.
                if !ancestors.insert(target.clone()) {
                    continue;
                }
                let entries = fs::read_dir(&target);
                pending.push(Visit::Leave(target));
                let entries = match entries {
                    Ok(entries) => entries,
                    Err(_) => {
                        self.inventory
                            .templates
                            .incomplete
                            .insert(relative(self.project, &path)?);
                        continue;
                    }
                };
                for entry in entries {
                    if self.expired() {
                        return Ok(());
                    }
                    match entry {
                        Ok(entry) => {
                            let name = entry.file_name();
                            if name.to_str().is_some()
                                && (is_html(Path::new(&name))
                                    || !matches!(entry.file_type(), Ok(kind) if !kind.is_dir() && !kind.is_symlink()))
                            {
                                pending.push(Visit::Enter(path.join(name)));
                            }
                        }
                        Err(_) => {
                            self.inventory
                                .templates
                                .incomplete
                                .insert(relative(self.project, &path)?);
                        }
                    }
                }
            } else if path != root && is_html(&path) && target.is_file() {
                self.inventory.templates.files.insert(
                    relative(self.project, &path)?,
                    File {
                        web_path: relative(root, &path)?,
                        location: location.clone(),
                        fallback_root: fallback_root.map(str::to_owned),
                    },
                );
            }
        }
        Ok(())
    }
}

fn is_html(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension == "html")
}
