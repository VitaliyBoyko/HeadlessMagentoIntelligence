use std::{
    fs::{self, File},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    discovery,
    exclusions::{self, Policy},
    index::{Index, acquire_lock},
};

const MAX_SETTINGS_BYTES: u64 = 8 * 1024 * 1024;
const SETTINGS_VERSION: u32 = 1;

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Settings {
    schema_version: u32,
    project_path: PathBuf,
    pub enabled: bool,
    pub magento_path: Option<PathBuf>,
    pub(crate) cli_tool_candidates: Vec<String>,
    pub(crate) revision: u64,
    #[serde(default = "default_exclusion_setting")]
    pub(crate) exclude_generated_files: bool,
    #[serde(default)]
    pub(crate) additional_excluded_paths: Vec<String>,
    #[serde(default)]
    pub(crate) exclusions_reset: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) managed_exclusion_paths: Vec<PathBuf>,
}

fn default_exclusion_setting() -> bool {
    true
}

impl Settings {
    pub(crate) fn advance_revision(&mut self) -> Result<()> {
        self.revision += 1;
        ensure!(
            self.revision < i64::MAX as u64,
            "Settings revision is out of range."
        );
        Ok(())
    }
}

pub struct Project {
    pub(crate) path: PathBuf,
    state: PathBuf,
    identity: String,
    pub(crate) index: Option<Index>,
}

impl Project {
    pub fn open(path: &Path, state: &Path) -> Result<Self> {
        let path = path
            .canonicalize()
            .context("Project must be an existing directory")?;
        ensure!(path.is_dir(), "Project must be an existing directory");
        let text = path.to_str().context("Project path must be UTF-8")?;
        let identity = format!("{:x}", Sha256::digest(text));
        let state = std::env::current_dir()?.join(state);
        Ok(Self {
            path,
            state,
            identity,
            index: None,
        })
    }

    fn settings_file(&self) -> PathBuf {
        self.state
            .join("settings")
            .join(format!("{}.json", self.identity))
    }

    pub(crate) fn load(&self) -> Result<Settings> {
        let bytes = match discovery::read_limited(&self.settings_file(), MAX_SETTINGS_BYTES) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Settings {
                    schema_version: SETTINGS_VERSION,
                    project_path: self.path.clone(),
                    enabled: false,
                    magento_path: None,
                    cli_tool_candidates: [
                        "bin/magento",
                        "bin/n98-magerun2",
                        "bin/n98-magerun",
                        "bin/magerun",
                        "bin/cli",
                        "bin/console",
                        "bin/composer",
                        "bin/php",
                    ]
                    .map(str::to_owned)
                    .to_vec(),
                    revision: 0,
                    exclude_generated_files: default_exclusion_setting(),
                    additional_excluded_paths: Vec::new(),
                    exclusions_reset: false,
                    managed_exclusion_paths: Vec::new(),
                });
            }
            result => result?,
        };
        let settings: Settings =
            serde_json::from_slice(&bytes).context("Invalid stored settings")?;
        ensure!(
            settings.schema_version == SETTINGS_VERSION
                && settings.project_path == self.path
                && settings.revision < i64::MAX as u64
                && settings.cli_tool_candidates.len() <= 100
                && settings.additional_excluded_paths.len() <= exclusions::MAX_PATHS
                && settings.managed_exclusion_paths.len() <= exclusions::MAX_MANAGED_PATHS
                && settings
                    .managed_exclusion_paths
                    .iter()
                    .all(|path| path.starts_with(&self.path))
                && settings
                    .magento_path
                    .as_ref()
                    .is_none_or(|root| root.is_absolute() && root.starts_with(&self.path)),
            "Invalid or incompatible stored Magento settings"
        );
        Ok(settings)
    }

    pub(crate) fn compatibility_store(&self) -> PathBuf {
        self.state.join("compatibility-v1").join(&self.identity)
    }

    pub(crate) fn index_database(&self, root: &Path) -> Result<PathBuf> {
        let root_key = format!(
            "{:x}",
            Sha256::digest(root.to_str().context("Magento root must be UTF-8")?)
        );
        Ok(self
            .state
            .join("index-v1")
            .join(&self.identity)
            .join(format!("{root_key}.sqlite3")))
    }

    pub(crate) fn index(&mut self, root: &Path, policy: Policy) -> Result<&mut Index> {
        if self.index.as_ref().is_none_or(|index| index.root() != root) {
            self.index = None;
            let database = self.index_database(root)?;
            let directory = database.parent().expect("index database has a parent");
            fs::create_dir_all(directory)?;
            // Hold one checkout lock even when two sessions select different Magento roots.
            let lock = acquire_lock(&directory.join("checkout.lock"))?;
            self.index = Some(Index::open_with_writer(&self.path, root, &database, lock)?);
        }
        let index = self.index.as_mut().expect("index opened above");
        index.set_exclusion_policy(policy)?;
        Ok(index)
    }

    pub(crate) fn root(&self) -> Value {
        let settings = match self.load() {
            Ok(settings) => settings,
            Err(error) => return failure("invalid_configuration", &error.to_string()),
        };
        let Some(root) = settings.magento_path else {
            return failure("unconfigured", "Configure the Magento root first.");
        };
        json!({"status":"ok", "successful":true, "projectPath":self.path, "magentoPath":root,
              "enabled":settings.enabled, "configurationWritten":false})
    }

    pub(crate) fn configure(&mut self, args: &Value) -> Value {
        let action = args["action"].as_str().unwrap_or("status");
        match action {
            "help" => {
                json!({"status":"ok", "successful":true, "actions":["help","status","configure"],
                "settings":["magentoPath","enabled","cliToolCandidates","excludeGeneratedFiles"]})
            }
            "status" => match self.load() {
                Ok(settings) => self.status(&settings),
                Err(error) => failure("invalid_configuration", &error.to_string()),
            },
            "configure" => self.update(args),
            _ => failure(
                "invalid_request",
                "action must be help, status, or configure.",
            ),
        }
    }

    fn status(&self, settings: &Settings) -> Value {
        json!({"status":"ok","successful":true,"projectPath":self.path,"settings":settings,
               "settingsFile":self.settings_file(),"configurationWritten":false,"persistence":"host_file",
               "indexingExclusionsSupported":true})
    }

    pub(crate) fn settings_lock(&self) -> Result<File> {
        let path = self.settings_file();
        fs::create_dir_all(path.parent().expect("settings has a parent"))?;
        acquire_lock(&path.with_extension("lock"))
    }

    pub(crate) fn store_settings(&self, settings: &Settings) -> Result<()> {
        write_settings(&self.settings_file(), settings)
    }

    fn update(&mut self, args: &Value) -> Value {
        let _lock = match self.settings_lock() {
            Ok(lock) => lock,
            Err(error) => return failure("storage_error", &error.to_string()),
        };
        let before = match self.load() {
            Ok(settings) => settings,
            Err(error) => return failure("invalid_configuration", &error.to_string()),
        };
        let after = match self.apply(&before, args) {
            Ok(settings) => settings,
            Err(error) => return failure("invalid_request", &error.to_string()),
        };
        if let Err(error) = self.store_settings(&after) {
            return failure("storage_error", &error.to_string());
        }
        if before.magento_path != after.magento_path || !after.enabled {
            self.index = None;
        }
        let mut status = self.status(&after);
        status["configurationWritten"] = json!(true);
        status["before"] = json!(before);
        status
    }

    fn apply(&self, before: &Settings, args: &Value) -> Result<Settings> {
        let mut after = before.clone();
        if let Some(value) = args["magentoPath"]
            .as_str()
            .filter(|value| !value.trim().is_empty())
        {
            after.magento_path = Some(discovery::resolve_root(&self.path, Path::new(value))?);
        }
        if let Some(enabled) = args["enabled"].as_bool() {
            after.enabled = enabled;
        }
        if after.enabled {
            let root = after
                .magento_path
                .as_ref()
                .context("magentoPath is required when enabling Magento integration.")?;
            after.magento_path = Some(discovery::resolve_root(&self.path, root)?);
        }
        if let Some(candidates) = args["cliToolCandidates"].as_array() {
            ensure!(
                candidates.len() <= 100,
                "At most 100 CLI wrapper candidates are supported."
            );
            after.cli_tool_candidates.clear();
            for candidate in candidates {
                let value = candidate
                    .as_str()
                    .context("CLI wrapper candidates must be strings.")?;
                let value = value.trim().replace('\\', "/");
                let value = value.strip_prefix("./").unwrap_or(&value);
                let path = Path::new(value);
                ensure!(
                    !value.is_empty()
                        && value.len() <= 1024
                        && !value.chars().any(char::is_control)
                        && !path.is_absolute()
                        && !value.as_bytes().get(1).is_some_and(|byte| *byte == b':')
                        && !value.split('/').any(|segment| segment == ".."),
                    "CLI wrapper candidates must be project-relative paths without parent traversal."
                );
                let target = self.path.join(value);
                let mut ancestor = Some(target.as_path());
                while let Some(path) = ancestor {
                    match fs::symlink_metadata(path) {
                        Ok(_) => {
                            ensure!(
                                path.canonicalize()?.starts_with(&self.path),
                                "CLI wrapper candidates must stay inside the project."
                            );
                            break;
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                            ancestor = path.parent()
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
                if !after
                    .cli_tool_candidates
                    .iter()
                    .any(|candidate| candidate == value)
                {
                    after.cli_tool_candidates.push(value.into());
                }
            }
        }
        if let Some(exclude) = args["excludeGeneratedFiles"].as_bool() {
            after.exclude_generated_files = exclude;
            after.exclusions_reset = false;
        }
        if after.magento_path != before.magento_path
            || (!after.enabled || !after.exclude_generated_files || after.exclusions_reset)
        {
            after.managed_exclusion_paths.clear();
        }
        after.advance_revision()?;
        Ok(after)
    }
}

fn write_settings(path: &Path, settings: &Settings) -> Result<()> {
    use std::io::Write;
    let bytes = serde_json::to_vec_pretty(settings)?;
    ensure!(
        bytes.len() < MAX_SETTINGS_BYTES as usize,
        "Magento settings exceed the size limit."
    );
    let mut temporary =
        tempfile::NamedTempFile::new_in(path.parent().expect("settings has a parent"))?;
    temporary.write_all(&bytes)?;
    temporary.write_all(b"\n")?;
    temporary.as_file().sync_all()?;
    temporary.persist(path)?;
    Ok(())
}

pub(crate) fn failure(status: &str, message: &str) -> Value {
    json!({"status":status,"successful":false,"message":message,"configurationWritten":false})
}
