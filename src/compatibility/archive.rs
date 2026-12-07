use std::{
    io::{Read, Seek, Write},
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zip::ZipArchive;

use super::{
    releases::{Version, agent},
    surface::{self, Surface},
};

const MAX_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_FILES: usize = 50_000;
pub(super) const MAX_SNAPSHOT_BYTES: u64 = 128 * 1024 * 1024;
pub(super) const SNAPSHOT_VERSION: u32 = 4;

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Summary {
    pub archive_sha256: String,
    pub symbol_counts: Counts,
    pub processed_files: usize,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub(super) struct Counts {
    existence: usize,
    api: usize,
    deprecation: usize,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Snapshot {
    schema_version: u32,
    pub version: String,
    pub source_url: String,
    pub summary: Summary,
    #[serde(flatten)]
    pub symbols: Surface,
}

impl Snapshot {
    pub(super) fn validate(&self, requested: &str) -> Result<()> {
        ensure!(
            self.schema_version == SNAPSHOT_VERSION,
            "The prepared snapshot uses an older schema. Prepare this release again."
        );
        ensure!(
            self.version == requested
                && Version::parse(requested).is_some()
                && self.source_url == Version::archive_url(requested),
            "Prepared data does not match the requested release."
        );
        let checksum = self.summary.archive_sha256.as_bytes();
        ensure!(
            checksum.len() == 64
                && checksum
                    .iter()
                    .all(|&b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "Invalid release archive checksum."
        );
        ensure!(
            (1..=MAX_FILES).contains(&self.summary.processed_files),
            "Invalid release file count."
        );
        ensure!(
            self.summary.symbol_counts == counts(&self.symbols),
            "The prepared symbol counts do not match."
        );
        ensure!(
            self.symbols.existence.len() <= 1_000_000
                && self
                    .symbols
                    .existence
                    .contains("\\Magento\\Framework\\AppInterface")
                && self
                    .symbols
                    .existence
                    .iter()
                    .all(|symbol| symbol.starts_with("\\Magento\\"))
                && self.symbols.types.len()
                    == self
                        .symbols
                        .existence
                        .iter()
                        .filter(|name| !name.contains("::"))
                        .count()
                && self.symbols.types.iter().all(|(name, ty)| {
                    !name.contains("::")
                        && self.symbols.existence.contains(name)
                        && ty.interfaces.len() <= 256
                        && ty
                            .traits
                            .iter()
                            .map(|usage| usage.names.len())
                            .sum::<usize>()
                            <= 256
                        && ty
                            .parent
                            .iter()
                            .chain(&ty.interfaces)
                            .all(|name| qualified_type(name) && name.starts_with('\\'))
                        && ty.traits.iter().all(|usage| {
                            usage.names.iter().all(|name| qualified_type(name))
                                && usage
                                    .aliases
                                    .iter()
                                    .filter_map(|alias| alias.owner.as_deref())
                                    .all(qualified_type)
                                && usage
                                    .exclusions
                                    .iter()
                                    .all(|excluded| qualified_type(&excluded.owner))
                        })
                })
                && !self.symbols.api.is_empty()
                && self.symbols.api.is_subset(&self.symbols.existence)
                && self.symbols.deprecation.is_subset(&self.symbols.existence),
            "Invalid Magento core symbol coverage."
        );
        Ok(())
    }
}

fn qualified_type(name: &str) -> bool {
    !name.is_empty() && name.len() <= 1024 && !name.contains("::")
}

fn counts(symbols: &Surface) -> Counts {
    Counts {
        existence: symbols.existence.len(),
        api: symbols.api.len(),
        deprecation: symbols.deprecation.len(),
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Progress {
    pub phase: String,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub processed_files: usize,
    pub total_files: usize,
}

impl Progress {
    pub(super) fn downloading() -> Self {
        Self {
            phase: "downloading".into(),
            downloaded_bytes: 0,
            total_bytes: None,
            processed_files: 0,
            total_files: 0,
        }
    }
}

pub(super) fn download(
    version: &str,
    temporary: &Path,
    cancelled: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(Progress),
) -> Result<Snapshot> {
    ensure!(
        Version::parse(version).is_some(),
        "Invalid Magento release."
    );
    ensure!(!cancelled(), "Release preparation was cancelled.");
    let mut response = agent(Duration::from_secs(180), true)
        .get(&Version::archive_url(version))
        .call()
        .context("Could not download the requested official Magento Open Source tag")?;
    let total = response
        .headers()
        .get("content-length")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    let mut file = tempfile::tempfile_in(temporary)?;
    let (size, checksum) = transfer(
        &mut response.body_mut().as_reader(),
        &mut file,
        total,
        cancelled,
        progress,
    )?;
    file.rewind()?;
    index(version, file, size, checksum, cancelled, progress)
}

fn transfer(
    reader: &mut impl Read,
    mut output: impl Write,
    total: Option<u64>,
    cancelled: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(Progress),
) -> Result<(u64, String)> {
    ensure!(
        total.is_none_or(|length| length <= MAX_ARCHIVE_BYTES),
        "Release archive exceeds 512 MiB."
    );
    let mut current = Progress {
        total_bytes: total,
        ..Progress::downloading()
    };
    progress(current.clone());
    let mut digest = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    loop {
        ensure!(!cancelled(), "Release preparation was cancelled.");
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        current.downloaded_bytes += count as u64;
        ensure!(
            current.downloaded_bytes <= MAX_ARCHIVE_BYTES,
            "Release archive exceeds 512 MiB."
        );
        let bytes = &buffer[..count];
        output.write_all(bytes)?;
        digest.update(bytes);
        progress(current.clone());
    }
    ensure!(
        total.is_none_or(|length| length == current.downloaded_bytes),
        "Truncated release archive."
    );
    Ok((current.downloaded_bytes, format!("{:x}", digest.finalize())))
}

fn index(
    version: &str,
    archive: impl Read + Seek,
    size: u64,
    checksum: String,
    cancelled: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(Progress),
) -> Result<Snapshot> {
    let mut zip = ZipArchive::new(archive).context("Invalid Magento release ZIP")?;
    ensure!(zip.len() <= 200_000, "Too many release archive entries.");
    let prefix = format!("magento2-{version}/");
    let mut runtime = Vec::new();
    let mut names = std::collections::BTreeSet::new();
    for i in 0..zip.len() {
        ensure!(!cancelled(), "Release preparation was cancelled.");
        let entry = zip.by_index_raw(i)?;
        let name = entry.name();
        let relative = name
            .strip_prefix(&prefix)
            .context("Unexpected release archive layout")?;
        ensure!(
            entry.enclosed_name().is_some()
                && !relative.contains('\\')
                && !relative.split('/').any(|part| matches!(part, "." | "..")),
            "Unexpected release archive path."
        );
        ensure!(
            names.insert(name.to_owned()),
            "Duplicate path in release archive."
        );
        if entry.is_file() && runtime_php(relative) {
            runtime.push(i);
        }
    }
    let metadata = {
        let composer = zip
            .by_name(&format!("{prefix}composer.json"))
            .context("Release archive has no composer.json")?;
        ensure!(composer.is_file(), "Invalid release composer.json.");
        serde_json::from_slice::<serde_json::Value>(&read_entry(composer)?)?
    };
    ensure!(
        metadata["name"] == "magento/magento2ce" && metadata["version"] == version,
        "Release metadata does not match the requested Magento Open Source version {version}."
    );
    ensure!(
        zip.by_name(&format!("{prefix}app/code/Magento/Catalog/etc/module.xml"))
            .is_ok_and(|entry| entry.is_file()),
        "Release archive does not contain Magento core modules."
    );
    ensure!(
        (1..=MAX_FILES).contains(&runtime.len()),
        "Invalid release PHP file count."
    );

    let mut current = Progress {
        phase: "indexing_release".into(),
        downloaded_bytes: size,
        total_bytes: Some(size),
        processed_files: 0,
        total_files: runtime.len(),
    };
    progress(current.clone());
    let mut symbols = Surface::default();
    let mut parser = surface::parser()?;
    let mut expanded = 0u64;
    for i in runtime {
        ensure!(!cancelled(), "Release preparation was cancelled.");
        let entry = zip.by_index(i)?;
        let path = entry.name().to_owned();
        expanded = expanded.saturating_add(entry.size());
        ensure!(
            expanded <= MAX_ARCHIVE_BYTES,
            "Release PHP content exceeds 512 MiB."
        );
        let bytes =
            read_entry(entry).with_context(|| format!("Cannot read release PHP file {path}"))?;
        surface::extend(&mut symbols, &mut parser, &bytes, cancelled)
            .with_context(|| format!("Cannot parse release PHP file {path}"))?;
        ensure!(
            symbols.existence.len() <= 1_000_000,
            "Release symbol count exceeds the limit."
        );
        current.processed_files += 1;
        progress(current.clone());
    }
    symbols.resolve_deprecations(cancelled)?;
    let snapshot = Snapshot {
        schema_version: SNAPSHOT_VERSION,
        version: version.into(),
        source_url: Version::archive_url(version),
        summary: Summary {
            archive_sha256: checksum,
            symbol_counts: counts(&symbols),
            processed_files: current.processed_files,
        },
        symbols,
    };
    snapshot.validate(version)?;
    Ok(snapshot)
}

fn runtime_php(path: &str) -> bool {
    path.ends_with(".php")
        && [
            "app/code/Magento/",
            "lib/internal/Magento/",
            "setup/src/Magento/",
        ]
        .iter()
        .any(|root| path.starts_with(root))
        && !path
            .split('/')
            .any(|part| part.eq_ignore_ascii_case("test") || part.eq_ignore_ascii_case("tests"))
}

fn read_entry(entry: zip::read::ZipFile<'_, impl Read>) -> Result<Vec<u8>> {
    let size = entry.size();
    ensure!(
        (1..=MAX_FILE_BYTES).contains(&size),
        "Invalid release entry size."
    );
    let mut bytes = Vec::new();
    entry.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 == size,
        "Release entry size does not match the archive."
    );
    Ok(bytes)
}

#[cfg(test)]
pub(super) fn fixture(
    version: &str,
    overrides: &[(&str, &str)],
    cancelled: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(Progress),
) -> Result<Snapshot> {
    use std::{collections::BTreeMap, io::Cursor};
    use zip::write::SimpleFileOptions;
    let metadata = format!(r#"{{"name":"magento/magento2ce","version":"{version}"}}"#);
    let mut files = BTreeMap::from([
        ("composer.json", metadata.as_str()),
        ("app/code/Magento/Catalog/etc/module.xml", "<config/>"),
        (
            "lib/internal/Magento/Framework/AppInterface.php",
            r#"<?php
namespace Magento\Framework;
/** @api */
interface AppInterface { public function launch(); }
"#,
        ),
        (
            "app/code/Magento/Catalog/Model/Sample.php",
            r#"<?php
namespace Magento\Catalog\Model;
/** @api */
class Sample {
    public const EXAMPLE = 1, ANOTHER = 2;
    private const HIDDEN = 3;
    protected $property;
    /** @deprecated */ public function oldMethod() {}
    public function __construct() {}
    private function secret() {}
}
"#,
        ),
        ("app/code/Magento/Catalog/Test/Invalid.php", "<?php class {"),
        ("vendor/example/Invalid.php", "<?php class {"),
    ]);
    files.extend(overrides.iter().copied());
    let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, value) in files {
        archive.start_file(
            format!("magento2-{version}/{name}"),
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated),
        )?;
        archive.write_all(value.as_bytes())?;
    }
    let bytes = archive.finish()?.into_inner();
    let mut copied = Vec::new();
    let (size, checksum) = transfer(
        &mut bytes.as_slice(),
        &mut copied,
        Some(bytes.len() as u64),
        cancelled,
        progress,
    )?;
    index(
        version,
        Cursor::new(copied),
        size,
        checksum,
        cancelled,
        progress,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexes_only_runtime_core_php_and_validates_the_prepared_surface() {
        let mut last = Progress::downloading();
        let snapshot = fixture("2.4.9", &[], &|| false, &mut |p| last = p).unwrap();
        assert_eq!(snapshot.summary.processed_files, 2);
        assert_eq!(last.phase, "indexing_release");
        assert_eq!(last.total_files, last.processed_files);
        assert!(last.downloaded_bytes > 0);
        for symbol in [
            r"\Magento\Framework\AppInterface",
            r"\Magento\Framework\AppInterface::launch()",
            r"\Magento\Catalog\Model\Sample::EXAMPLE",
            r"\Magento\Catalog\Model\Sample::ANOTHER",
            r"\Magento\Catalog\Model\Sample::$property",
            r"\Magento\Catalog\Model\Sample::oldMethod()",
        ] {
            assert!(
                snapshot.symbols.api.contains(symbol),
                "{symbol}: {:?}",
                snapshot.symbols.api
            );
        }
        assert!(
            snapshot
                .symbols
                .deprecation
                .contains(r"\Magento\Catalog\Model\Sample::oldMethod()")
        );
        assert!(
            !snapshot
                .symbols
                .existence
                .iter()
                .any(|name| name.contains("HIDDEN")
                    || name.contains("__construct")
                    || name.contains("secret"))
        );
        let serialized = serde_json::to_vec(&snapshot).unwrap();
        let reloaded: Snapshot = serde_json::from_slice(&serialized).unwrap();
        reloaded.validate("2.4.9").unwrap();
        assert!(reloaded.validate("2.4.8").is_err());
        let mut legacy: serde_json::Value = serde_json::from_slice(&serialized).unwrap();
        legacy["schemaVersion"] = serde_json::json!(3);
        let legacy: Snapshot = serde_json::from_value(legacy).unwrap();
        assert!(
            legacy
                .validate("2.4.9")
                .unwrap_err()
                .to_string()
                .contains("Prepare this release again")
        );
    }

    #[test]
    fn the_prepared_snapshot_resolves_inherited_deprecations_in_release_sources() {
        let files = [
            (
                "app/code/Magento/Catalog/Model/Manager.php",
                r#"<?php
namespace Magento\Fixture\Model;
use Magento\Fixture\Contract\{ManagerInterface as Contract};
class Manager extends Base implements Contract {
    /** {@inheritDoc} */ public function addWarning() {}
    /** @inheritdoc */ public function addSuccess() {}
    public function unmarked() {}
    /** Concrete documentation. */ public function documented() {}
}
class Child extends Manager {
    /** @inheritDoc */ public function addWarning() {}
}
class Base {
    public function addWarning() {}
    /** The replacement is supported. */ public function addSuccess() {}
}
"#,
            ),
            (
                "lib/internal/Magento/Fixture/ManagerInterface.php",
                r#"<?php
namespace Magento\Fixture\Contract;
interface ParentInterface {
    /** @deprecated */ public function addWarning();
}
interface ManagerInterface extends ParentInterface {
    /** @deprecated */ public function addSuccess();
    /** @deprecated */ public function unmarked();
    /** @deprecated */ public function documented();
}
"#,
            ),
        ];
        let snapshot = fixture("2.4.9", &files, &|| false, &mut |_| {}).unwrap();
        assert!(
            snapshot
                .symbols
                .deprecation
                .contains(r"\Magento\Fixture\Contract\ParentInterface::addWarning()")
        );
        for method in [
            r"\Magento\Fixture\Model\Manager::addWarning()",
            r"\Magento\Fixture\Model\Child::addWarning()",
        ] {
            assert!(snapshot.symbols.existence.contains(method));
            assert!(snapshot.symbols.deprecation.contains(method), "{method}");
        }
        for method in ["addSuccess", "unmarked", "documented"] {
            let key = format!(r"\Magento\Fixture\Model\Manager::{method}()");
            assert!(snapshot.symbols.existence.contains(&key));
            assert!(!snapshot.symbols.deprecation.contains(&key), "{key}");
        }
    }

    #[test]
    fn rejects_wrong_release_malformed_php_and_unsafe_archive_members() {
        for (files, message) in [
            (
                vec![(
                    "composer.json",
                    r#"{"name":"magento/magento2ce","version":"2.4.8"}"#,
                )],
                "metadata does not match",
            ),
            (
                vec![("app/code/Magento/Catalog/Corrupt.php", "<?php class {")],
                "Cannot parse release PHP file",
            ),
            (
                vec![("../outside.php", "<?php echo 1;")],
                "Unexpected release archive path",
            ),
        ] {
            let error = fixture("2.4.9", &files, &|| false, &mut |_| {})
                .err()
                .unwrap();
            assert!(format!("{error:#}").contains(message), "{error:#}");
        }
        assert!(fixture("2.4.9", &[], &|| true, &mut |_| {}).is_err());
        let oversized = transfer(
            &mut &b""[..],
            Vec::new(),
            Some(MAX_ARCHIVE_BYTES + 1),
            &|| false,
            &mut |_| {},
        );
        assert!(oversized.is_err());
    }
}
