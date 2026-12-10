use std::{
    fs::{self, File},
    io::ErrorKind,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    discovery,
    exclusions::{self, Policy},
    index::{INITIAL_REFRESH_TIMEOUT, Index, acquire_lock},
};

const MAX_SETTINGS_BYTES: u64 = 8 * 1024 * 1024;
const SETTINGS_VERSION: u32 = 1;
const MAX_LEGACY_SETTINGS_BYTES: u64 = 65_536;
const LEGACY_SETTINGS_VERSION: u32 = 1;
const MAX_CLI_CANDIDATE_LENGTH: usize = 1024;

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

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacySettings {
    schema_version: u32,
    project_path: PathBuf,
    enabled: bool,
    magento_path: Option<PathBuf>,
    cli_tool_candidates: Vec<String>,
    revision: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CliCandidateValidation {
    New,
    Saved,
}

impl CliCandidateValidation {
    fn fits_length_limit(self, path: &str) -> bool {
        let length = match self {
            Self::New => path.len(),
            Self::Saved => path.encode_utf16().count(),
        };
        length <= MAX_CLI_CANDIDATE_LENGTH
    }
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
        self.settings_file_in(&self.state)
    }

    fn settings_file_in(&self, workspace: &Path) -> PathBuf {
        workspace
            .join("settings")
            .join(format!("{}.json", self.identity))
    }

    fn default_settings(&self) -> Settings {
        Settings {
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
        }
    }

    /// Copy the selected checkout's HCE settings into an unused native settings store.
    pub fn import_legacy_settings(&self, workspace: &Path) -> Result<PathBuf> {
        let source = self.settings_file_in(workspace);
        let source_context = || {
            format!(
                "Cannot read legacy Magento settings at {}",
                source.display()
            )
        };
        ensure!(
            source.metadata().with_context(source_context)?.is_file(),
            "Legacy Magento settings must be a regular file: {}",
            source.display()
        );
        let bytes = discovery::read_limited(&source, MAX_LEGACY_SETTINGS_BYTES)
            .with_context(source_context)?;
        let legacy: LegacySettings = serde_json::from_slice(&bytes)
            .with_context(|| format!("Invalid legacy Magento settings at {}", source.display()))?;
        ensure!(
            legacy.schema_version == LEGACY_SETTINGS_VERSION,
            "Unsupported legacy Magento settings schema version: {}",
            legacy.schema_version
        );
        ensure!(
            legacy.project_path.as_os_str() == self.path.as_os_str(),
            "Legacy Magento settings project identity does not match {}",
            self.path.display()
        );
        ensure!(
            legacy.revision < i64::MAX as u64,
            "Invalid legacy settings revision"
        );
        ensure!(
            !legacy.enabled || legacy.magento_path.is_some(),
            "magentoPath is required when Magento integration is enabled."
        );
        let root = legacy
            .magento_path
            .as_deref()
            .map(|path| {
                ensure!(path.is_absolute(), "Legacy magentoPath must be absolute.");
                if legacy.enabled {
                    return discovery::resolve_root(&self.path, path);
                }
                // A disabled checkout can retain a removed root. Enabling checks it again.
                ensure!(
                    !path.as_os_str().as_encoded_bytes().contains(&0)
                        && !path.components().any(|part| part == Component::ParentDir)
                        && discovery::prospective_target(&self.path, path, |_, _| {}).is_some(),
                    "Legacy magentoPath must stay inside this project."
                );
                Ok(path.to_owned())
            })
            .transpose()?;
        let settings = Settings {
            enabled: legacy.enabled,
            magento_path: root,
            cli_tool_candidates: self.validate_cli_candidates(
                &legacy.cli_tool_candidates,
                &[],
                CliCandidateValidation::Saved,
            )?,
            revision: legacy.revision,
            ..self.default_settings()
        };

        let _lock = self.settings_lock()?;
        let destination = self.settings_file();
        write_settings(&destination, &settings, false)?;
        Ok(destination)
    }

    /// Verify a module declaration before emitting a separate native MCP preview entry.
    pub fn preview_configuration(&mut self, module: &str, executable: &Path) -> Result<Value> {
        ensure!(!module.is_empty(), "--check-module requires a module name.");
        let executable = executable
            .to_str()
            .context("The executable path must be UTF-8 for MCP configuration.")?;
        let _lock = self.settings_lock()?;
        let settings = self.load()?;
        ensure!(
            settings.enabled,
            "Magento integration is disabled. Import settings or use configure_magento_project first."
        );
        let configured_root = settings
            .magento_path
            .as_deref()
            .context("Magento root is not configured.")?;
        let root = discovery::resolve_root(&self.path, configured_root)?;
        let index = self.index(&root, exclusions::policy(&settings))?;
        ensure!(
            index.refresh(INITIAL_REFRESH_TIMEOUT)?,
            "Magento index did not finish refreshing within {} seconds.",
            INITIAL_REFRESH_TIMEOUT.as_secs()
        );
        ensure!(
            index
                .query(module, None)?
                .iter()
                .any(|record| record.name == module),
            "No exact module declaration for {module} in {}.",
            root.display()
        );
        let state = self
            .state
            .to_str()
            .context("The state directory path must be UTF-8 for MCP configuration.")?;
        Ok(json!({"mcpServers": {"magento-hce-preview": {
            "command": executable,
            "args": ["serve", "--project", self.path, "--state-dir", state]
        }}}))
    }

    pub(crate) fn load(&self) -> Result<Settings> {
        let bytes = match discovery::read_limited(&self.settings_file(), MAX_SETTINGS_BYTES) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(self.default_settings()),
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
        write_settings(&self.settings_file(), settings, true)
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
        if args["cliToolCandidates"].is_array() {
            let candidates: Vec<String> = serde_json::from_value(args["cliToolCandidates"].clone())
                .context("CLI wrapper candidates must be strings.")?;
            after.cli_tool_candidates = self.validate_cli_candidates(
                &candidates,
                &before.cli_tool_candidates,
                CliCandidateValidation::New,
            )?;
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

    fn validate_cli_candidates(
        &self,
        candidates: &[String],
        previous: &[String],
        default_validation: CliCandidateValidation,
    ) -> Result<Vec<String>> {
        ensure!(
            candidates.len() <= 100,
            "At most 100 CLI wrapper candidates are supported."
        );
        let mut validated = Vec::new();
        for candidate in candidates {
            let normalized;
            let (value, validation) = if previous.contains(candidate) {
                (candidate.as_str(), CliCandidateValidation::Saved)
            } else {
                normalized = candidate.trim().replace('\\', "/");
                (
                    normalized.strip_prefix("./").unwrap_or(&normalized),
                    default_validation,
                )
            };
            let path = Path::new(value);
            ensure!(
                !value.is_empty()
                    && validation.fits_length_limit(value)
                    && !value.chars().any(char::is_control)
                    && !path.is_absolute()
                    && !value.as_bytes().get(1).is_some_and(|byte| *byte == b':')
                    && !value.split('/').any(|segment| segment == ".."),
                "CLI wrapper candidates must be project-relative paths without parent traversal."
            );
            let target = self.path.join(path);
            let target = match validation {
                // Inspect the link itself even if the stored value ends in a slash.
                CliCandidateValidation::Saved => target.components().collect(),
                CliCandidateValidation::New => target,
            };
            for path in target.ancestors() {
                match fs::symlink_metadata(path) {
                    Ok(_) => {
                        let resolved = match path.canonicalize() {
                            Ok(path) => Some(path),
                            Err(error)
                                if validation == CliCandidateValidation::Saved
                                    && error.kind() == ErrorKind::NotFound =>
                            {
                                discovery::prospective_target(&self.path, &target, |_, _| {})
                            }
                            Err(error) => return Err(error.into()),
                        };
                        ensure!(
                            resolved.is_some_and(|path| path.starts_with(&self.path)),
                            "CLI wrapper candidates must stay inside the project."
                        );
                        break;
                    }
                    Err(error) if error.kind() == ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
            if !validated.iter().any(|candidate| candidate == value) {
                validated.push(value.into());
            }
        }
        Ok(validated)
    }
}

fn write_settings(path: &Path, settings: &Settings, replace_existing: bool) -> Result<()> {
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
    if replace_existing {
        temporary.persist(path)?;
    } else if let Err(error) = temporary.persist_noclobber(path) {
        if error.error.kind() == ErrorKind::AlreadyExists {
            anyhow::bail!(
                "Native Magento settings already exist at {}",
                path.display()
            );
        }
        return Err(error.into());
    }
    Ok(())
}

pub(crate) fn failure(status: &str, message: &str) -> Value {
    json!({"status":status,"successful":false,"message":message,"configurationWritten":false})
}

#[cfg(test)]
mod tests {
    use super::CliCandidateValidation;

    #[test]
    fn legacy_cli_candidate_length_counts_utf16_code_units() {
        let boundary = format!("{}/php", "𐐀".repeat(510));
        assert!(CliCandidateValidation::Saved.fits_length_limit(&boundary));
        assert!(!CliCandidateValidation::Saved.fits_length_limit(&format!("{boundary}x")));
    }
}
