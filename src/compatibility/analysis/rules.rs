use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    discovery,
    php::symbols::{Symbol, TraitUse},
};

use super::{
    Request, php,
    scope::{DependencyCoverage, file_type},
};
use crate::compatibility::{archive::Snapshot, surface};

const MAX_FINDINGS: usize = 50_000;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Severity {
    Warning,
    Error,
    Critical,
}

impl Severity {
    fn as_str(self) -> &'static str {
        match self {
            Self::Warning => "warning",
            Self::Error => "error",
            Self::Critical => "critical",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Kind {
    Import,
    Extend,
    Implement,
    Inherit,
    Type,
    Method,
    Constant,
    Property,
    OverrideConstant,
    OverrideProperty,
    ConfigType,
    ConfigConstant,
    ConfigMethod,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Reference {
    pub offset: usize,
    pub symbol: String,
    pub kind: Kind,
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub(super) struct Progress {
    pub processed: usize,
    pub total: usize,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Finding {
    file_path: String,
    line: usize,
    column: usize,
    code: u16,
    message: String,
    severity: Severity,
}

#[derive(Clone, Default, Deserialize, Serialize)]
struct Suppressed {
    total: usize,
    rules: BTreeMap<u16, usize>,
    severities: BTreeMap<String, usize>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Analysis {
    pub findings: Vec<Finding>,
    pub identity: Value,
    file_type_counts: BTreeMap<String, usize>,
    test_files: usize,
    modules: usize,
    themes: usize,
    suppressed: Option<Suppressed>,
    #[serde(default)]
    dependency_resolution: Option<DependencyCoverage>,
}

impl Analysis {
    pub(super) fn scope(&self) -> Value {
        json!({"fileTypeCounts":self.file_type_counts,"testFiles":self.test_files,
            "testFileClassification":"Case-insensitive Test/Tests/Fixture/Fixtures/_files path segments relative to pathBase.",
            "includesTests":true,
            "dependencyResolution":self.dependency_resolution.as_ref().map(DependencyCoverage::describe)})
    }

    pub(super) fn summary(&self) -> Value {
        let count = |severity| {
            self.findings
                .iter()
                .filter(|finding| finding.severity == severity)
                .count()
        };
        json!({"displayedFindings":self.findings.len(),"totalIssues":self.findings.len(),
            "modules":self.modules,"themes":self.themes,"warning":count(Severity::Warning),
            "error":count(Severity::Error),"critical":count(Severity::Critical)})
    }

    pub(super) fn suppression(&self) -> Option<Value> {
        self.suppressed.as_ref().map(|counts| json!({
            "reason":"already_present_in_current_version","suppressedDiagnostics":counts.total,"total":counts.total,
            "byRule":counts.rules,"bySeverity":counts.severities,
            "counting":"Distinct rule diagnostics before per-location severity filtering."
        }))
    }
}

pub(super) fn scan(
    request: &Request,
    target: &Snapshot,
    current: Option<&Snapshot>,
    cancelled: &dyn Fn() -> bool,
    update: &mut dyn FnMut(Progress),
) -> Result<Analysis> {
    let files = request.scope.files(cancelled)?;
    let mut php = surface::parser()?;
    let mut local = LocalSymbols::default();
    let mut dependency_resolution = None;
    if files
        .paths
        .keys()
        .any(|name| file_type(Path::new(name)) != Some("xml"))
    {
        let mut coverage = DependencyCoverage::default();
        for path in request.scope.symbol_sources(cancelled, &mut coverage)? {
            ensure!(!cancelled(), "Analysis cancelled.");
            let Ok(bytes) = request.scope.source(&path) else {
                request.scope.skip_dependency(&path, &mut coverage);
                continue;
            };
            if !bytes.windows(2).any(|pair| pair == b"<?") {
                continue;
            }
            if let Some(symbols) = php::declarations(&mut php, &bytes, cancelled) {
                local.add(
                    symbols
                        .into_iter()
                        .filter(|symbol| !core_type(&symbol.name)),
                );
            } else {
                request.scope.skip_dependency(&path, &mut coverage);
            }
        }
        ensure!(!cancelled(), "Analysis cancelled.");
        dependency_resolution = Some(coverage);
    }
    let target_index = Index::new(target, &local);
    let current_index = current.map(|snapshot| Index::new(snapshot, &local));
    let baseline = current_index.as_ref().or_else(|| {
        (request.current_version.as_deref() == Some(&target.version)).then_some(&target_index)
    });
    let mut progress = Progress {
        processed: 0,
        total: files.paths.len(),
    };
    let mut output = Analysis {
        identity: identity(
            target,
            baseline.map(|index| index.snapshot),
            request.ignore_current_version,
        ),
        modules: files.modules,
        themes: files.themes,
        suppressed: request.explain_suppressed.then(Suppressed::default),
        dependency_resolution,
        ..Default::default()
    };
    update(progress.clone());
    for (relative, path) in files.paths {
        ensure!(!cancelled(), "Analysis cancelled.");
        let source = request
            .scope
            .source(&path)
            .with_context(|| format!("Cannot read {relative}"))?;
        let source = std::str::from_utf8(&source)
            .with_context(|| format!("Source is not UTF-8: {relative}"))?;
        let path = Path::new(&relative);
        let kind = file_type(path).expect("supported file type");
        let references = match kind {
            "xml" if config_file(path) => config_references(source, cancelled),
            "xml" => Ok(Vec::new()),
            _ => php::references(&mut php, source, cancelled),
        }
        .with_context(|| format!("Cannot analyze {relative}"))?;
        let mut displayed = BTreeMap::<usize, BTreeSet<Diagnostic>>::new();
        let mut suppressed = BTreeSet::new();
        for reference in references {
            ensure!(!cancelled(), "Analysis cancelled.");
            let existing = if request.ignore_current_version {
                baseline
                    .map(|release| diagnostics(&reference, release, None))
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            for issue in diagnostics(&reference, &target_index, baseline) {
                if issue.severity < request.minimum_severity {
                    continue;
                }
                if request.ignore_current_version && existing.contains(&issue) {
                    if request.explain_suppressed {
                        suppressed.insert((reference.offset, issue));
                    }
                } else {
                    displayed.entry(reference.offset).or_default().insert(issue);
                }
            }
        }
        if let Some(counts) = &mut output.suppressed {
            counts.total += suppressed.len();
            ensure!(
                counts.total <= MAX_FINDINGS,
                "Scan exceeds {MAX_FINDINGS} suppressed findings. Choose a narrower scope."
            );
            for (_, issue) in suppressed {
                *counts.rules.entry(issue.code).or_default() += 1;
                *counts
                    .severities
                    .entry(issue.severity.as_str().into())
                    .or_default() += 1;
            }
        }
        let lines = discovery::XmlLines::new(source.as_bytes());
        for (offset, issues) in displayed {
            let max = issues
                .iter()
                .map(|issue| issue.severity)
                .max()
                .expect("non-empty diagnostics");
            let (line, column) = lines.position_at(source, offset);
            for issue in issues.into_iter().filter(|issue| issue.severity == max) {
                output.findings.push(Finding {
                    file_path: relative.clone(),
                    line,
                    column,
                    code: issue.code,
                    severity: issue.severity,
                    message: issue.message(&target.version),
                });
                ensure!(
                    output.findings.len() <= MAX_FINDINGS,
                    "Scan exceeds {MAX_FINDINGS} findings. Choose a narrower scope."
                );
            }
        }
        *output.file_type_counts.entry(kind.into()).or_default() += 1;
        if path.iter().any(|segment| {
            matches!(
                segment.to_string_lossy().to_ascii_lowercase().as_str(),
                "test" | "tests" | "fixture" | "fixtures" | "_files"
            )
        }) {
            output.test_files += 1;
        }
        progress.processed += 1;
        update(progress.clone());
    }
    output.findings.sort();
    Ok(output)
}

fn identity(target: &Snapshot, current: Option<&Snapshot>, ignore: bool) -> Value {
    const ENGINE: &str = "headless-3";
    let digest = |snapshot: &Snapshot| -> String {
        let mut hash = Sha256::new();
        for names in [
            &snapshot.symbols.existence,
            &snapshot.symbols.api,
            &snapshot.symbols.deprecation,
        ] {
            for name in names {
                hash.update(name);
                hash.update([0]);
            }
            hash.update([0]);
        }
        hash.update(
            serde_json::to_vec(&snapshot.symbols.types).expect("serializable type metadata"),
        );
        format!("{:x}", hash.finalize())
    };
    let current_hash = current.map(digest);
    let target_hash = digest(target);
    let comparison_hash = current_hash.as_ref().map_or_else(
        || target_hash.clone(),
        |current_hash| {
            format!(
                "{:x}",
                Sha256::digest(format!("{target_hash}:{current_hash}"))
            )
        },
    );
    let release = |snapshot: &Snapshot, release_hash: &str, comparison_hash: &str| {
        json!({
            "version":snapshot.version,"kind":"prepared","archiveSha256":snapshot.summary.archive_sha256,
            "typeHierarchy":!snapshot.symbols.types.is_empty(),
            "releaseSnapshotSha256":release_hash,"comparisonSnapshotSha256":comparison_hash,
            "snapshotHashScope":"comparison_state","snapshotSha256":comparison_hash,
        })
    };
    json!({
        "inspectionEngineVersion":ENGINE,
        "indexRevision":format!("{:x}", Sha256::digest(format!("{ENGINE}:{}:{ignore}:{comparison_hash}", target.version))),
        "current":current.zip(current_hash.as_ref()).map(|(snapshot, hash)| release(snapshot, hash, hash)),
        "target":release(target, &target_hash, &comparison_hash),
    })
}

#[derive(Default)]
struct LocalSymbols(BTreeMap<String, Option<Symbol>>);

impl LocalSymbols {
    fn add(&mut self, symbols: impl IntoIterator<Item = Symbol>) {
        for symbol in symbols {
            self.0
                .entry(key(&symbol.name))
                .and_modify(|entry| *entry = None)
                .or_insert_with(|| (!symbol.conditional).then_some(symbol));
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Facts<'a> {
    name: &'a str,
    api: bool,
    deprecated: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Resolution<'a> {
    Core(Facts<'a>),
    Local,
    Absent,
    Unknown,
}

impl<'a> Resolution<'a> {
    fn facts(self) -> Option<Facts<'a>> {
        match self {
            Self::Core(facts) => Some(facts),
            _ => None,
        }
    }

    fn combine(self, other: Self) -> Self {
        match (self, other) {
            (Self::Absent, match_) | (match_, Self::Absent) => match_,
            (left, right) if left == right => left,
            _ => Self::Unknown,
        }
    }
}

struct Inheritance<'a> {
    interface: bool,
    parent: Option<&'a str>,
    interfaces: &'a [String],
    traits: &'a [TraitUse],
}

type MemberQuery = (String, String, bool);

#[derive(Default)]
struct MemberSearch<'a> {
    pending: BTreeSet<MemberQuery>,
    completed: BTreeMap<MemberQuery, Resolution<'a>>,
}

struct Index<'a> {
    snapshot: &'a Snapshot,
    local: &'a LocalSymbols,
    facts: BTreeMap<String, Facts<'a>>,
    types: BTreeMap<String, &'a surface::Type>,
    descendants: BTreeMap<String, Vec<&'a str>>,
}

impl<'a> Index<'a> {
    fn new(snapshot: &'a Snapshot, local: &'a LocalSymbols) -> Self {
        let symbols = &snapshot.symbols;
        let facts = symbols
            .existence
            .iter()
            .map(|name| {
                (
                    key(name),
                    Facts {
                        name,
                        api: symbols.api.contains(name),
                        deprecated: symbols.deprecation.contains(name),
                    },
                )
            })
            .collect();
        let types = symbols
            .types
            .iter()
            .map(|(name, ty)| (key(name), ty))
            .collect();
        let mut descendants = BTreeMap::<_, Vec<_>>::new();
        let links = symbols
            .types
            .iter()
            .map(|(name, ty)| (name, ty.parent.as_ref(), &ty.interfaces))
            .chain(local.0.values().filter_map(|ty| {
                let ty = ty.as_ref()?;
                Some((&ty.name, ty.base.as_ref(), &ty.interfaces))
            }));
        for (name, parent, interfaces) in links {
            for ancestor in parent.into_iter().chain(interfaces) {
                descendants
                    .entry(key(ancestor))
                    .or_default()
                    .push(name.as_str());
            }
        }
        Self {
            snapshot,
            local,
            facts,
            types,
            descendants,
        }
    }

    fn hierarchy(&self, name: &str) -> Vec<String> {
        let mut visited = BTreeSet::new();
        let mut pending = VecDeque::from([key(name)]);
        let mut names = Vec::new();
        while let Some(name) = pending.pop_front() {
            if visited.insert(name.clone()) {
                if let Some(ty) = self.types.get(&name) {
                    pending.extend(
                        ty.parent
                            .iter()
                            .chain(&ty.interfaces)
                            .map(|parent| key(parent)),
                    );
                }
                names.push(name);
            }
        }
        names
    }

    fn lookup(&self, name: &str) -> Option<Facts<'a>> {
        self.resolve(name).facts()
    }

    fn resolve(&self, name: &str) -> Resolution<'a> {
        let normalized = key(name);
        let Some((owner, member)) = normalized.split_once("::") else {
            return self
                .facts
                .get(&normalized)
                .copied()
                .map_or(Resolution::Absent, Resolution::Core);
        };
        self.member(owner, member, false, &mut MemberSearch::default())
    }

    fn member(
        &self,
        owner: &str,
        member: &str,
        from_trait: bool,
        search: &mut MemberSearch<'a>,
    ) -> Resolution<'a> {
        let owner = key(owner);
        let query = (owner.clone(), member.to_owned(), from_trait);
        if let Some(resolved) = search.completed.get(&query) {
            return *resolved;
        }
        if search.pending.len() >= 128 || search.pending.contains(&query) {
            return Resolution::Unknown;
        }
        let inheritance = if core_type(&owner) {
            let Some(ty) = self.types.get(&owner) else {
                return Resolution::Absent;
            };
            if let Some(facts) = self.facts.get(&format!("{owner}::{member}"))
                && !(from_trait && ty.abstract_methods.contains(member))
            {
                return Resolution::Core(*facts);
            }
            Inheritance {
                interface: ty.interface,
                parent: ty.parent.as_deref(),
                interfaces: &ty.interfaces,
                traits: &ty.traits,
            }
        } else {
            let Some(Some(ty)) = self.local.0.get(&owner) else {
                return Resolution::Unknown;
            };
            let own = if let Some(method) = member.strip_suffix("()") {
                ty.methods.iter().any(|declaration| {
                    declaration.name.eq_ignore_ascii_case(method)
                        && !(from_trait && declaration.abstract_method)
                })
            } else {
                ty.fields.contains(member)
            };
            if own {
                return Resolution::Local;
            }
            Inheritance {
                interface: ty.kind == crate::php::symbols::Kind::Interface,
                parent: ty.base.as_deref(),
                interfaces: &ty.interfaces,
                traits: &ty.traits,
            }
        };
        search.pending.insert(query.clone());
        let result = self.inherited_member(inheritance, member, search);
        search.pending.remove(&query);
        search.completed.insert(query, result);
        result
    }

    fn inherited_member(
        &self,
        ty: Inheritance<'_>,
        member: &str,
        search: &mut MemberSearch<'a>,
    ) -> Resolution<'a> {
        let mut composed = Resolution::Absent;
        for usage in ty.traits {
            for name in &usage.names {
                let excluded = |method: &str| {
                    usage
                        .exclusions
                        .iter()
                        .any(|rule| rule.method == method && rule.owner.eq_ignore_ascii_case(name))
                };
                if !excluded(member) {
                    composed = composed.combine(self.member(name, member, true, search));
                }
                for alias in usage.aliases.iter().filter(|alias| alias.alias == member) {
                    let source_matches = alias.owner.as_ref().map_or_else(
                        || !excluded(&alias.method),
                        |owner| owner.eq_ignore_ascii_case(name),
                    );
                    if source_matches {
                        composed = composed.combine(self.member(name, &alias.method, true, search));
                    }
                }
            }
        }
        if composed != Resolution::Absent {
            return composed;
        }
        if let Some(parent) = ty.parent {
            let inherited = self.member(parent, member, false, search);
            if inherited != Resolution::Absent {
                return inherited;
            }
        }
        // A class cannot inherit an implementation from an interface contract.
        if !ty.interface && (member.ends_with("()") || member.starts_with('$')) {
            return Resolution::Absent;
        }
        ty.interfaces
            .iter()
            .map(|name| self.member(name, member, false, search))
            .fold(Resolution::Absent, Resolution::combine)
    }

    fn is_interface(&self, name: &str) -> bool {
        self.types
            .get(&key(name))
            .map_or_else(|| name.ends_with("Interface"), |ty| ty.interface)
    }

    fn is_implementation_detail(&self, name: &str) -> bool {
        self.hierarchy(name).into_iter().skip(1).any(|ancestor| {
            self.is_interface(&ancestor) && self.lookup(&ancestor).is_some_and(|facts| facts.api)
        })
    }

    fn interface_metadata(&self, name: &str) -> Option<(&[String], &BTreeSet<String>)> {
        let name = key(name);
        if core_type(&name) {
            let ty = self.types.get(&name)?;
            ty.interface
                .then_some((&ty.interfaces, &ty.documented_methods))
        } else {
            let ty = self.local.0.get(&name)?.as_ref()?;
            (ty.kind == crate::php::symbols::Kind::Interface)
                .then_some((&ty.interfaces, &ty.documented_methods))
        }
    }

    fn interface_has_implementation_method(&self, name: &str) -> bool {
        let Some((owner, method)) = name.split_once("::") else {
            return false;
        };
        let method_name = method.trim_end_matches("()").to_ascii_lowercase();
        let mut covered = false;
        let mut visited = BTreeSet::new();
        let mut pending = VecDeque::from([key(owner)]);
        while let Some(contract) = pending.pop_front() {
            if visited.insert(contract.clone())
                && let Some((parents, documented)) = self.interface_metadata(&contract)
            {
                if documented.contains(&method_name) {
                    return false;
                }
                covered |= core_type(&contract);
                pending.extend(parents.iter().map(|name| key(name)));
            }
        }
        if !covered {
            return false;
        }

        // Implementation evidence must belong to this contract. Implementing its
        // parent interface alone does not make a class an implementation of it.
        visited.clear();
        pending.push_back(key(owner));
        while let Some(receiver) = pending.pop_front() {
            if visited.insert(receiver.clone())
                && let Some(descendants) = self.descendants.get(&receiver)
            {
                for descendant in descendants {
                    if self.interface_metadata(descendant).is_none()
                        && matches!(
                            self.resolve(&format!("{descendant}::{method}")),
                            Resolution::Core(_) | Resolution::Local
                        )
                    {
                        return true;
                    }
                    pending.push_back(key(descendant));
                }
            }
        }
        false
    }
}

fn key(name: &str) -> String {
    let name = name.trim_start_matches('\\');
    if let Some((owner, member)) = name.split_once("::") {
        let member = if member.ends_with("()") {
            member.to_ascii_lowercase()
        } else {
            member.to_owned()
        };
        format!("\\{}::{member}", owner.to_ascii_lowercase())
    } else {
        format!("\\{}", name.to_ascii_lowercase())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Reason {
    Removed,
    Internal,
    Deprecated,
    Implementation,
    Contract,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Diagnostic {
    code: u16,
    severity: Severity,
    reason: Reason,
    symbol: String,
}

impl Diagnostic {
    fn message(&self, target: &str) -> String {
        let symbol = &self.symbol;
        match self.reason {
            Reason::Removed => {
                format!("{symbol} is absent from the Magento {target} release snapshot.")
            }
            Reason::Internal => format!("{symbol} is outside the public Magento API in {target}."),
            Reason::Deprecated => format!("{symbol} is deprecated in Magento {target}."),
            Reason::Implementation => format!(
                "{symbol} depends on Magento implementation details through a concrete type."
            ),
            Reason::Contract => format!(
                "{symbol} is supplied by an implementation and is absent from the interface contract."
            ),
        }
    }
}

fn diagnostics(
    reference: &Reference,
    release: &Index<'_>,
    baseline: Option<&Index<'_>>,
) -> Vec<Diagnostic> {
    use Kind::*;
    use Severity::{Critical, Error, Warning};
    let name = &reference.symbol;
    let active = release.resolve(name);
    let previous = baseline.and_then(|baseline| baseline.lookup(name));
    let interface = active
        .facts()
        .map(|_| release.is_interface(name))
        .or_else(|| previous.map(|_| baseline.is_some_and(|index| index.is_interface(name))))
        .unwrap_or(false);
    let (missing, internal, deprecated) = match reference.kind {
        Import if interface => (1312, 1322, 1332),
        Import => (1112, 1122, 1132),
        Extend => (1111, 1121, 1131),
        Implement => (1318, 1328, 1338),
        Inherit => (1317, 1327, 1337),
        Type => (1110, 1124, if interface { 1334 } else { 1134 }),
        Method => (1410, 1429, 1439),
        Constant => (1214, 1224, 1234),
        Property => (1514, 1524, 1534),
        OverrideConstant => (1215, 1225, 1235),
        OverrideProperty => (1515, 1525, 1535),
        ConfigType => (1110, 0, 1134),
        ConfigConstant => (1214, 0, 1234),
        ConfigMethod => (1410, 0, 1439),
    };
    let mut issues = Vec::new();
    let mut add = |code, severity, reason, name: &str| {
        issues.push(Diagnostic {
            code,
            severity,
            reason,
            symbol: name.into(),
        })
    };
    if let Some(facts) = active.facts() {
        if facts.deprecated {
            add(deprecated, Warning, Reason::Deprecated, facts.name);
        }
        if !facts.api && internal != 0 {
            add(internal, Error, Reason::Internal, facts.name);
            if reference.kind == Type && release.is_implementation_detail(name) {
                add(1428, Error, Reason::Implementation, facts.name);
            }
        }
    } else if active == Resolution::Absent {
        if let Some(facts) = previous {
            let severity = if matches!(reference.kind, ConfigConstant | ConfigMethod) {
                Warning
            } else {
                Critical
            };
            add(missing, severity, Reason::Removed, facts.name);
        } else if reference.kind == Method && release.interface_has_implementation_method(name) {
            add(1449, Error, Reason::Contract, name);
        }
    }
    issues
}

fn config_file(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|part| part.to_str()),
        Some(
            "di.xml"
                | "system.xml"
                | "events.xml"
                | "extension_attributes.xml"
                | "webapi.xml"
                | "communication.xml"
                | "queue_consumer.xml"
                | "crontab.xml"
                | "indexer.xml"
                | "mview.xml"
                | "product_types.xml"
                | "widget.xml"
                | "queue.xml"
                | "product_options.xml"
                | "export.xml"
                | "import.xml"
                | "analytics.xml"
                | "reports.xml"
                | "pdf.xml"
                | "cache.xml"
                | "validation.xml"
        )
    ) || path.parent().is_some_and(|parent| {
        parent
            .iter()
            .any(|part| matches!(part.to_str(), Some("layout" | "ui_component")))
    })
}

fn config_references(source: &str, cancelled: &dyn Fn() -> bool) -> Result<Vec<Reference>> {
    let doc = discovery::parse_xml(source)?;
    let mut references = Vec::new();
    let mut add = |text: &str, offset| {
        let name = text.trim();
        let (owner, member) = name
            .split_once("::")
            .map_or((name, None), |(owner, member)| (owner, Some(member)));
        if !core_type(owner) {
            return;
        }
        let kind = match member {
            Some(method) if method.strip_suffix("()").is_some_and(identifier) => Kind::ConfigMethod,
            Some(constant) if identifier(constant) => Kind::ConfigConstant,
            Some(_) => return,
            None => Kind::ConfigType,
        };
        references.push(Reference {
            offset: offset + (text.len() - text.trim_start().len()),
            symbol: name.into(),
            kind,
        });
    };
    for node in doc.descendants() {
        ensure!(!cancelled(), "Analysis cancelled.");
        for attribute in node.attributes() {
            let position = attribute.range_value().start;
            let source_value = &source[attribute.range_value()];
            add(
                attribute.value().trim(),
                position + source_value.len() - source_value.trim_start().len(),
            );
        }
        if node.is_text()
            && let Some(text) = node.text()
        {
            let position = node.range().start;
            let raw = &source[node.range()];
            add(text.trim(), position + raw.len() - raw.trim_start().len());
        }
    }
    Ok(references)
}

pub(super) fn core_type(name: &str) -> bool {
    if name.len() > 1024 {
        return false;
    }
    let Some((vendor, rest)) = name.trim_start_matches('\\').split_once('\\') else {
        return false;
    };
    vendor.eq_ignore_ascii_case("Magento") && rest.split('\\').all(identifier)
}

pub(super) fn identifier(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compatibility::archive;

    #[test]
    fn release_lookup_prefers_trait_implementation_over_parent() {
        let snapshot = archive::fixture(
            "2.4.9",
            &[(
                "app/code/Magento/Demo/Types.php",
                r"<?php
namespace Magento\Demo;
/** @api */
class ParentChanged { /** @deprecated */ public function run() {} }
/** @api */
class ParentUnchanged { public function run() {} }
/** @api */
trait Unchanged { public function run() {} }
/** @api */
trait Changed { /** @deprecated */ public function run() {} }
trait Nested { use Changed; }
class FromUnchanged extends ParentChanged { use Unchanged; }
class FromChanged extends ParentUnchanged { use Nested; }
/** @api */
class Own extends ParentChanged { use Changed; public function run() {} }
/** @api */
interface Contract { public function run(); }
abstract class AbstractReceiver implements Contract {}
trait Requirement { abstract public function run(); }
class FromParent extends ParentChanged { use Requirement; }
class Adapted extends ParentChanged {
    use Unchanged, Changed { Unchanged::run insteadof Changed; Changed::run as alias; }
}
",
            )],
            &|| false,
            &mut |_| {},
        )
        .unwrap();
        let local = LocalSymbols::default();
        let release = Index::new(&snapshot, &local);
        for (name, deprecated, declaration) in [
            ("FromUnchanged", false, "Unchanged"),
            ("FromChanged", true, "Changed"),
            ("Own", false, "Own"),
            ("FromParent", true, "ParentChanged"),
        ] {
            let facts = release
                .lookup(&format!(r"\Magento\Demo\{name}::run()"))
                .unwrap();
            assert_eq!(facts.name, format!(r"\Magento\Demo\{declaration}::run()"));
            assert_eq!(facts.deprecated, deprecated);
        }
        let member = |method| {
            release
                .lookup(&format!(r"\Magento\Demo\Adapted::{method}()"))
                .unwrap()
        };
        assert_eq!(member("run").name, r"\Magento\Demo\Unchanged::run()");
        assert!(!member("run").deprecated);
        assert_eq!(member("alias").name, r"\Magento\Demo\Changed::run()");
        assert!(member("alias").deprecated);
        assert!(
            release
                .lookup(r"\Magento\Demo\AbstractReceiver::run()")
                .is_none()
        );
        assert!(release.lookup(r"\Magento\Demo\Contract::run()").is_some());
    }

    #[test]
    fn compares_rule_codes_against_parsed_release_surfaces() {
        let path = "app/code/Magento/Demo/Types.php";
        let current = archive::fixture(
            "2.4.8",
            &[(
                path,
                r"<?php
namespace Magento\Demo;
class Previous {
    const FIELD = 1;
    public $property;
    public function call() {}
}
interface Earlier {}
",
            )],
            &|| false,
            &mut |_| {},
        )
        .unwrap();
        let target = archive::fixture(
            "2.4.9",
            &[(
                path,
                r"<?php
namespace Magento\Demo;
/** @api */
interface Contract {}
/**
 * @api
 * @method virtual()
 */
interface Magic extends Contract {}
/** @deprecated */
class Concrete implements Magic {
    /** @deprecated */ const FIELD = 1;
    /** @deprecated */ public $property;
    /** @deprecated */ public function call() {}
    public function virtual() {}
    public function extra() {}
}
class Child extends Concrete {}
/** @deprecated */
interface OldContract {}
",
            )],
            &|| false,
            &mut |_| {},
        )
        .unwrap();
        let local = LocalSymbols::default();
        let baseline = Index::new(&current, &local);
        let release = Index::new(&target, &local);
        let check = |kind, name: &str, expected: &[u16]| {
            let symbol = format!("\\Magento\\Demo\\{name}");
            let actual: Vec<_> = diagnostics(
                &Reference {
                    offset: 0,
                    symbol,
                    kind,
                },
                &release,
                Some(&baseline),
            )
            .into_iter()
            .map(|issue| issue.code)
            .collect();
            assert_eq!(actual, expected, "{name}");
        };
        use Kind::*;
        check(Import, "Earlier", &[1312]);
        check(Inherit, "Earlier", &[1317]);
        check(Implement, "Earlier", &[1318]);
        check(Extend, "Previous", &[1111]);
        check(OverrideConstant, "Previous::FIELD", &[1215]);
        check(OverrideProperty, "Previous::$property", &[1515]);
        check(Property, "Previous::$property", &[1514]);
        check(Constant, "Previous::FIELD", &[1214]);
        check(Method, "Previous::call()", &[1410]);
        check(Type, "Concrete", &[1134, 1124, 1428]);
        check(Extend, "Concrete", &[1131, 1121]);
        check(Import, "Concrete", &[1132, 1122]);
        check(Import, "OldContract", &[1332, 1322]);
        check(Type, "OldContract", &[1334, 1124]);
        check(Inherit, "OldContract", &[1337, 1327]);
        check(Implement, "OldContract", &[1338, 1328]);
        check(OverrideConstant, "Child::FIELD", &[1235, 1225]);
        check(OverrideProperty, "Child::$property", &[1535, 1525]);
        check(Property, "Child::$property", &[1534, 1524]);
        check(Constant, "Child::FIELD", &[1234, 1224]);
        check(Method, "Child::CALL()", &[1439, 1429]);
        check(ConfigMethod, "Child::call()", &[1439]);
        check(Method, "Contract::extra()", &[1449]);
        check(Method, "Magic::virtual()", &[]);
        check(Method, "Contract::unobserved()", &[]);
        check(Constant, "Concrete::field", &[]);
    }
}
