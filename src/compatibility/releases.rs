use std::{collections::BTreeMap, path::Path, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use ureq::{Agent, http::Uri};

use crate::discovery;

pub(super) const OFFICIAL_CATALOG: &str = "https://api.github.com/repos/magento/magento2/releases";
const CATALOG_ENV: &str = "MAGENTO_COMPATIBILITY_RELEASES_URL";
const PAGE_SIZE: usize = 100;
const MAX_PAGES: usize = 10;
const MAX_PAGE_BYTES: usize = 8 * 1024 * 1024;
const CACHE_TTL: Duration = Duration::from_secs(3600);

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Version([u32; 3], Stage);

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Stage {
    Alpha(u32),
    Beta(u32),
    Candidate(u32),
    Stable,
    Patch(u32),
}

impl Version {
    pub(super) fn parse(text: &str) -> Option<Self> {
        if text.len() > 64 {
            return None;
        }
        let (digits, suffix) = text.split_once('-').unwrap_or((text, ""));
        let mut digits = digits.split('.');
        let parts = [
            decimal(digits.next()?)?,
            decimal(digits.next()?)?,
            decimal(digits.next()?)?,
        ];
        if digits.next().is_some() {
            return None;
        }
        let stage = if suffix.is_empty() && !text.ends_with('-') {
            Stage::Stable
        } else if let Some(number) = suffix.strip_prefix("alpha") {
            Stage::Alpha(decimal(number)?)
        } else if let Some(number) = suffix.strip_prefix("beta") {
            Stage::Beta(decimal(number)?)
        } else if let Some(number) = suffix.strip_prefix("rc") {
            Stage::Candidate(decimal(number)?)
        } else {
            Stage::Patch(decimal(suffix.strip_prefix('p')?)?)
        };
        Some(Self(parts, stage))
    }

    pub(super) fn archive_url(version: &str) -> String {
        debug_assert!(Self::parse(version).is_some());
        format!("https://codeload.github.com/magento/magento2/zip/refs/tags/{version}")
    }
}

fn decimal(text: &str) -> Option<u32> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

pub(super) fn detected_version(project: &Path, root: &Path) -> Option<String> {
    #[derive(Deserialize)]
    struct Lock {
        packages: Vec<Package>,
    }
    #[derive(Deserialize)]
    struct Package {
        name: String,
        version: String,
    }
    let file = root.join("composer.lock").canonicalize().ok()?;
    if !file.starts_with(project) || !file.is_file() {
        return None;
    }
    let bytes = discovery::read_limited(&file, 16 * 1024 * 1024).ok()?;
    let lock: Lock = serde_json::from_slice(&bytes).ok()?;
    for name in [
        "magento/product-enterprise-edition",
        "magento/product-community-edition",
        "magento/magento2-base",
    ] {
        if let Some(package) = lock.packages.iter().find(|package| package.name == name) {
            let version = package
                .version
                .strip_prefix('v')
                .unwrap_or(&package.version);
            return Version::parse(version).map(|_| version.to_owned());
        }
    }
    None
}

#[derive(Default)]
pub(super) struct Catalog {
    cached: Option<Published>,
}

struct Published {
    source: String,
    fetched_at: Timestamp,
    expires_at: Timestamp,
    releases: Vec<(Version, Release)>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Release {
    version: String,
    published_at: String,
    url: String,
}

#[derive(Deserialize)]
struct GitHubRelease {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    published_at: Option<String>,
    html_url: String,
}

impl Catalog {
    pub(super) fn discover(
        &mut self,
        current: Option<&str>,
        full: bool,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Value> {
        let source = match std::env::var(CATALOG_ENV) {
            Ok(value) if !value.trim().is_empty() => value.trim().to_owned(),
            Ok(_) | Err(std::env::VarError::NotPresent) => OFFICIAL_CATALOG.to_owned(),
            Err(error) => return Err(error.into()),
        };
        let agent = agent(Duration::from_secs(10), false);
        self.discover_from(&source, Timestamp::now(), current, full, |uri| {
            ensure!(!cancelled(), "Release discovery was cancelled.");
            let mut response = agent
                .get(uri)
                .header("Accept", "application/vnd.github+json")
                .call()
                .context("Could not read the configured published release catalog")?;
            let mut bytes = Vec::new();
            use std::io::Read;
            response
                .body_mut()
                .as_reader()
                .take(MAX_PAGE_BYTES as u64 + 1)
                .read_to_end(&mut bytes)?;
            ensure!(!cancelled(), "Release discovery was cancelled.");
            Ok(bytes)
        })
    }

    fn discover_from(
        &mut self,
        source: &str,
        now: Timestamp,
        current: Option<&str>,
        full: bool,
        fetch: impl FnMut(&str) -> Result<Vec<u8>>,
    ) -> Result<Value> {
        let uri = http_uri(source).context("The published release catalog must be an absolute HTTP or HTTPS URL without credentials or a fragment")?;
        let cache_hit = self
            .cached
            .as_ref()
            .is_some_and(|cache| cache.source == source && now < cache.expires_at);
        if !cache_hit {
            self.cached = Some(Published {
                source: source.into(),
                fetched_at: now,
                expires_at: now.checked_add(CACHE_TTL)?,
                releases: load_catalog(&uri, now, fetch)?,
            });
        }
        let cache = self.cached.as_ref().expect("loaded release catalog");
        let next = current.and_then(Version::parse).and_then(|current| {
            cache
                .releases
                .iter()
                .find(|(version, _)| version.1 == Stage::Stable && version.0 > current.0)
                .map(|(_, release)| release)
        });
        let mut result = json!({
            "edition":"Magento Open Source","sourceUrl":cache.source,
            "fetchedAt":cache.fetched_at.to_string(),"expiresAt":cache.expires_at.to_string(),
            "cacheHit":cache_hit,"currentVersion":current,"releaseCount":cache.releases.len(),
            "includesReleases":full,"nextMinorRelease":next,
            "selectionRule":"Select the next stable x.y.z feature release after the current release line.",
            "coverageNote":"Published releases and prepared compatibility data are tracked independently."
        });
        if full {
            result["releases"] = json!(
                cache
                    .releases
                    .iter()
                    .map(|(_, release)| release)
                    .collect::<Vec<_>>()
            );
        }
        Ok(result)
    }
}

fn http_uri(value: &str) -> Result<Uri> {
    ensure!(value.len() <= 4096 && !value.contains('#'), "Invalid URL.");
    let uri: Uri = value.parse()?;
    ensure!(
        matches!(uri.scheme_str(), Some("https" | "http"))
            && uri.host().is_some_and(|host| !host.is_empty())
            && uri
                .authority()
                .is_some_and(|authority| !authority.as_str().contains('@')),
        "Invalid HTTP or HTTPS URL."
    );
    Ok(uri)
}

pub(super) fn agent(timeout: Duration, https_only: bool) -> Agent {
    Agent::new_with_config(
        Agent::config_builder()
            .https_only(https_only)
            .user_agent("magento-intelligence")
            .timeout_connect(Some(Duration::from_secs(5)))
            .timeout_per_read(Some(Duration::from_secs(5)))
            .timeout_global(Some(timeout))
            .build(),
    )
}

fn load_catalog(
    uri: &Uri,
    now: Timestamp,
    mut fetch: impl FnMut(&str) -> Result<Vec<u8>>,
) -> Result<Vec<(Version, Release)>> {
    let source = uri.to_string();
    let separator = if source.ends_with(['?', '&']) {
        ""
    } else if uri.query().is_some() {
        "&"
    } else {
        "?"
    };
    let mut releases = BTreeMap::new();
    for page in 1..=MAX_PAGES {
        let bytes = fetch(&format!(
            "{source}{separator}per_page={PAGE_SIZE}&page={page}"
        ))?;
        ensure!(
            bytes.len() <= MAX_PAGE_BYTES,
            "The published release page exceeds the byte limit."
        );
        let entries: Vec<GitHubRelease> =
            serde_json::from_slice(&bytes).context("Invalid published release response")?;
        ensure!(
            entries.len() <= PAGE_SIZE,
            "The published release page exceeds the item limit."
        );
        let done = entries.len() < PAGE_SIZE;
        for entry in entries {
            if entry.draft || entry.prerelease {
                continue;
            }
            let Some(version) = Version::parse(&entry.tag_name)
                .filter(|v| matches!(v.1, Stage::Stable | Stage::Patch(_)))
            else {
                continue;
            };
            let published_at = entry.published_at.context("Missing publication date")?;
            if published_at
                .parse::<Timestamp>()
                .context("Invalid publication date")?
                > now
            {
                continue;
            }
            http_uri(&entry.html_url).context("Invalid published release link")?;
            releases
                .entry((version, entry.tag_name.clone()))
                .or_insert(Release {
                    version: entry.tag_name,
                    published_at,
                    url: entry.html_url,
                });
        }
        if done {
            ensure!(
                !releases.is_empty(),
                "No stable Magento Open Source releases returned by the configured catalog."
            );
            return Ok(releases
                .into_iter()
                .map(|((version, _), release)| (version, release))
                .collect());
        }
    }
    bail!("The published release catalog exceeded {MAX_PAGES} pages.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn release(tag: &str, date: &str, draft: bool, prerelease: bool) -> Value {
        json!({"tag_name":tag,"published_at":date,"draft":draft,"prerelease":prerelease,
            "html_url":format!("https://example.test/magento/releases/{tag}")})
    }

    #[test]
    fn paged_feed_picks_numeric_stable_targets_and_caches_by_source_and_time() {
        let now: Timestamp = "2026-10-10T00:00:00Z".parse().unwrap();
        let past = "2026-05-12T00:00:00Z";
        let entries = [
            release("2.4.10", past, false, false),
            release("2.4.8-p5", past, false, false),
            release("2.4.9", past, false, false),
            release("2.4.9-p1", past, false, false),
            release("2.5.0", "2027-01-01T00:00:00Z", false, false),
            release("2.4.11", past, true, false),
            release("2.4.12", past, false, true),
            release("2.4.10-beta1", past, false, false),
        ];
        let first = serde_json::to_vec(&vec![entries[0].clone(); PAGE_SIZE]).unwrap();
        let second = serde_json::to_vec(&entries[1..]).unwrap();
        let source = "https://example.test/catalog?channel=stable";
        let mut catalog = Catalog::default();
        let pages = Cell::new(0);
        let mut fetch = |url: &str| {
            let page = pages.get() + 1;
            pages.set(page);
            assert_eq!(url, format!("{source}&per_page=100&page={page}"));
            Ok(if page == 1 {
                first.clone()
            } else {
                second.clone()
            })
        };
        let result = catalog
            .discover_from(source, now, Some("2.4.8-p5"), false, &mut fetch)
            .unwrap();
        assert_eq!(result["nextMinorRelease"]["version"], "2.4.9");
        assert_eq!(result["releaseCount"], 4);
        assert!(result.get("releases").is_none());
        assert_eq!(result["cacheHit"], false);
        assert_eq!(pages.get(), 2);
        let full = catalog
            .discover_from(source, now, Some("2.4.9-rc1"), true, |_| {
                panic!("cache must avoid another download")
            })
            .unwrap();
        assert_eq!(full["nextMinorRelease"]["version"], "2.4.10");
        assert_eq!(full["cacheHit"], true);
        assert_eq!(
            full["releases"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item["version"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["2.4.8-p5", "2.4.9", "2.4.9-p1", "2.4.10"]
        );
        let other = "https://example.test/other";
        let later = catalog
            .discover_from(other, now, Some("2.4.8"), false, |url| {
                assert_eq!(url, "https://example.test/other?per_page=100&page=1");
                Ok(serde_json::to_vec(&[entries[0].clone()]).unwrap())
            })
            .unwrap();
        assert_eq!(later["sourceUrl"], other);
        assert_eq!(later["cacheHit"], false);
        let expired = catalog
            .discover_from(
                other,
                now.checked_add(CACHE_TTL).unwrap(),
                Some("2.4.10"),
                false,
                |_| Ok(serde_json::to_vec(&[entries[0].clone()]).unwrap()),
            )
            .unwrap();
        assert_eq!(expired["cacheHit"], false);
        assert!(expired["nextMinorRelease"].is_null());
    }

    #[test]
    fn rejected_feed_pages_never_replace_a_complete_catalog() {
        let now: Timestamp = "2026-10-10T00:00:00Z".parse().unwrap();
        let source = "https://example.test/catalog";
        let mut catalog = Catalog::default();
        let row = release("2.4.9", "2026-01-01T00:00:00Z", false, false);
        let bad = release("2.4.9", "not-a-date", false, false);
        let full = serde_json::to_vec(&vec![row.clone(); PAGE_SIZE]).unwrap();
        assert!(
            catalog
                .discover_from(source, now, None, false, |_| Ok(full.clone()))
                .is_err()
        );
        assert!(catalog.cached.is_none());
        let malformed = serde_json::to_vec(std::slice::from_ref(&bad)).unwrap();
        assert!(
            catalog
                .discover_from(source, now, None, false, |_| Ok(malformed.clone()))
                .is_err()
        );
        assert!(catalog.cached.is_none());
        for url in [
            "file:///tmp/catalog",
            "https://example.test/catalog#fragment",
            "https://a:b@example.test/catalog",
        ] {
            assert!(
                catalog
                    .discover_from(url, now, None, false, |_| panic!("unsafe source was used"))
                    .is_err()
            );
        }
        let good = catalog
            .discover_from(source, now, Some("2.4.8"), true, |_| {
                Ok(serde_json::to_vec(std::slice::from_ref(&row)).unwrap())
            })
            .unwrap();
        assert_eq!(good["nextMinorRelease"]["version"], "2.4.9");
    }
}
