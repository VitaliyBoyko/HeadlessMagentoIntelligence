use super::*;
use sha2::{Digest, Sha256};

const MODULE: &str = "src/app/code/Acme/Example";
const CURRENT: &str = "2.4.8";
const TARGET: &str = "2.4.9";

fn snapshot(state: &Path, root: &Path, version: &str) {
    snapshot_with_removed_fields(state, root, version, false);
}

fn snapshot_with_removed_fields(state: &Path, root: &Path, version: &str, remove_fields: bool) {
    let identity = Sha256::digest(root.canonicalize().unwrap().to_string_lossy().as_bytes());
    let path = state.join(format!(
        "compatibility-v1/{identity:x}/releases/{version}.json"
    ));
    let core = [
        r"\Magento\Framework\AppInterface",
        r"\Magento\Demo\Base",
        r"\Magento\Demo\Base::OLD",
        r"\Magento\Demo\Base::$field",
        r"\Magento\Demo\Base::run()",
        r"\Magento\Demo\Internal",
        r"\Magento\Demo\Contract",
        r"\Magento\Demo\Implementation",
        r"\Magento\Demo\Implementation::extra()",
        r"\Magento\Demo\Unusual",
    ];
    let removed = [
        r"\Magento\Demo\Gone",
        r"\Magento\Demo\Base::removed()",
        r"\Magento\Demo\Contract::OLD",
    ];
    let mut existence = core.to_vec();
    let mut api = vec![core[0], core[1], core[6], core[9]];
    let mut deprecation = Vec::new();
    if version == CURRENT {
        existence.extend(removed);
        api.extend([
            core[2], core[3], core[4], removed[0], removed[1], removed[2],
        ]);
    } else {
        deprecation.extend([core[2], core[3], core[4]]);
    }
    if remove_fields && version == TARGET {
        existence.retain(|name| ![core[2], core[3]].contains(name));
        deprecation.retain(|name| ![core[2], core[3]].contains(name));
    }
    let mut types = serde_json::Map::new();
    for &name in &existence {
        if !name.contains("::") {
            types.insert(
                name.into(),
                json!({"interface":name == core[0] || name == core[6] || name == core[9],
                "parent":null,"traits":[],"interfaces":if name == core[7] { vec![core[6]] } else { Vec::new() }}),
            );
        }
    }
    write_file(
        path.parent().unwrap(),
        path.file_name().unwrap().to_str().unwrap(),
        json!({
            "schemaVersion":4,"version":version,"sourceUrl":format!("https://codeload.github.com/magento/magento2/zip/refs/tags/{version}"),
            "summary":{"archiveSha256":"a".repeat(64),"processedFiles":10,
                "symbolCounts":{"existence":existence.len(),"api":api.len(),"deprecation":deprecation.len()}},
            "existence":existence,"api":api,"deprecation":deprecation,
            "types":types
        }).to_string(),
    );
}

fn setup() -> (TempDir, TempDir, Mcp) {
    let root = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    write_module(root.path(), MODULE, "Acme_Example");
    write_file(
        root.path(),
        "src/composer.lock",
        r#"{"packages":[{"name":"magento/product-community-edition","version":"2.4.8"}]}"#,
    );
    let mut server = Mcp::start(root.path(), state.path());
    server.initialize();
    assert_eq!(server.configure()["status"], "ok");
    (root, state, server)
}

fn finish(server: &mut Mcp, mut response: Value, limit: u64) -> Value {
    for _ in 0..500 {
        if response["state"] != "running" {
            return response;
        }
        let mut next = response["nextCall"]["arguments"].clone();
        next["limit"] = json!(limit);
        response = call(server, next, false);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("analysis did not finish: {response}");
}

fn finish_failed(server: &mut Mcp, first: &Value) -> Value {
    let args = &first["nextCall"]["arguments"];
    assert_eq!(args["mode"], "results");
    for _ in 0..500 {
        let reply = server.request("tools/call", json!({"name":TOOL,"arguments":args}));
        let body: Value =
            serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        if body["state"] != "running" {
            assert_eq!(body["state"], "failed", "{body}");
            assert_eq!(body["error"]["code"], "analysis_failed");
            assert_eq!(reply["result"]["isError"], true);
            return body;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("analysis did not report the expected failure");
}

#[test]
fn guided_analysis_requires_coverage_and_preserves_its_scope() {
    let (root, state, mut server) = setup();
    let mut request = json!({"mode":"analyze","targetVersion":TARGET,"moduleName":"Acme_Example",
        "ignoreCurrentVersion":true,"explainSuppressed":true,"minimumSeverity":"critical","excludedPaths":[]});
    let blocked = call(&mut server, request.clone(), true);
    assert_eq!(blocked["state"], "blocked");
    assert_eq!(blocked["error"]["code"], "coverage_required");
    assert_eq!(
        blocked["readiness"]["missingVersions"],
        json!([CURRENT, TARGET])
    );
    let next = &blocked["nextCall"]["arguments"];
    assert_eq!(next["mode"], "prepare");
    assert_eq!(next["targetVersion"], CURRENT);
    assert_eq!(next["analysisTargetVersion"], TARGET);
    assert_eq!(next["moduleName"], "Acme_Example");
    assert_eq!(next["explainSuppressed"], true);

    for version in [CURRENT, TARGET] {
        snapshot(state.path(), root.path(), version);
    }
    request["mode"] = json!("upgrade");
    let ready = call(&mut server, request, false);
    assert_eq!(ready["readiness"]["ready"], true);
    let next = &ready["nextCall"]["arguments"];
    assert_eq!(next["mode"], "analyze");
    assert_eq!(next["currentVersion"], CURRENT);
    assert_eq!(next["targetVersion"], TARGET);
    assert_eq!(next["minimumSeverity"], "critical");
}

#[test]
fn analysis_emits_legacy_rules_for_saved_source_and_counts_suppression() {
    let (root, state, mut server) = setup();
    for version in [CURRENT, TARGET] {
        snapshot(state.path(), root.path(), version);
    }
    write_file(
        root.path(),
        &format!("{MODULE}/Model.php"),
        r#"<?php
namespace Acme\Example;
use Magento\Demo\{Base as ParentType, Gone, Unusual, Internal};
class Model extends ParentType implements Unusual {
    const OLD = 2;
    public $field;
    public function demo(ParentType $service, Gone $legacy, \Magento\Demo\Contract $contract) {
        $service->removed();
        $service->run();
        $contract->extra();
        return new Internal();
    }
}
"#,
    );
    write_file(
        root.path(),
        &format!("{MODULE}/etc/di.xml"),
        r#"<config>
    <type name="Magento\Demo\Gone"/>
    <argument>Magento\Demo\Base::OLD</argument>
    <method>Magento\Demo\Base::removed()</method>
</config>"#,
    );
    write_file(
        root.path(),
        &format!("{MODULE}/view/frontend/templates/page.phtml"),
        r#"<div><?= \Magento\Demo\Base::removed() ?></div>"#,
    );
    write_file(
        root.path(),
        &format!("{MODULE}/Test/page.html"),
        r#"<div><?= \Magento\Demo\Base::OLD ?></div>"#,
    );
    let params = json!({"mode":"analyze","targetVersion":TARGET,"moduleName":"Acme_Example","excludedPaths":[]});
    let first = call(&mut server, params.clone(), false);
    let all = finish(&mut server, first, 500);
    assert_eq!(all["state"], "completed", "{all}");
    assert_eq!(all["paths"], json!([MODULE]));
    assert_eq!(
        all["scope"]["fileTypeCounts"],
        json!({"php":1,"xml":2,"phtml":1,"html":1})
    );
    assert_eq!(all["scope"]["testFiles"], 1);
    assert_eq!(all["summary"]["modules"], 1);
    assert_eq!(all["analysisIdentity"]["target"]["version"], TARGET);
    let findings = all["findings"].as_array().unwrap();
    for (suffix, line, code) in [
        ("Model.php", 3, 1112),
        ("Model.php", 5, 1225),
        ("Model.php", 6, 1525),
        ("Model.php", 8, 1410),
        ("Model.php", 9, 1429),
        ("Model.php", 10, 1449),
        ("Model.php", 11, 1124),
        ("di.xml", 2, 1110),
        ("di.xml", 3, 1234),
        ("di.xml", 4, 1410),
        ("page.phtml", 1, 1410),
        ("page.html", 1, 1224),
    ] {
        assert!(
            findings
                .iter()
                .any(|f| f["filePath"].as_str().unwrap().ends_with(suffix)
                    && f["line"] == line
                    && f["column"].as_u64().unwrap() > 0
                    && f["code"] == code),
            "missing {suffix}:{line} / {code}: {findings:?}"
        );
    }
    let mut delta = params;
    delta["ignoreCurrentVersion"] = json!(true);
    delta["explainSuppressed"] = json!(true);
    delta["excludedPaths"] = json!([format!("{MODULE}/Test")]);
    let first = call(&mut server, delta, false);
    let changes = finish(&mut server, first, 500);
    assert_eq!(changes["findingsScope"], "upgrade_changes");
    assert_eq!(changes["scope"]["testFiles"], 0);
    assert_eq!(changes["suppression"]["byRule"]["1122"], 1);
    assert_eq!(changes["suppression"]["byRule"]["1124"], 1);
    assert_eq!(changes["suppression"]["byRule"]["1449"], 1);
    assert_eq!(changes["suppression"]["bySeverity"]["error"], 3);
    assert!(
        changes["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["code"] == 1410)
    );
}

#[test]
fn finished_pages_survive_restart_and_validate_pagination() {
    let (root, state, mut server) = setup();
    for version in [CURRENT, TARGET] {
        snapshot(state.path(), root.path(), version);
    }
    write_file(
        root.path(),
        &format!("{MODULE}/Removed.php"),
        r"<?php
use Magento\Demo\Gone;
new Gone();
",
    );
    let first = call(
        &mut server,
        json!({"mode":"analyze","targetVersion":TARGET,
        "path":format!("{MODULE}/Removed.php"),"minimumSeverity":"critical"}),
        false,
    );
    let result = finish(&mut server, first, 1);
    assert_eq!(result["state"], "completed");
    let run = &result["runId"];
    let page = call(
        &mut server,
        json!({"mode":"results","runId":run,"limit":"1"}),
        false,
    );
    assert_eq!(page["hasMore"], true);
    assert_eq!(page["nextOffset"], 1);
    assert_eq!(page["summary"]["totalIssues"], 2);
    assert_eq!(page["findings"][0]["code"], 1112);
    assert!(page["report"].is_object());
    let next = page["nextCall"]["arguments"].clone();
    drop(server);
    let mut server = Mcp::start(root.path(), state.path());
    server.initialize();
    let page2 = call(&mut server, next, false);
    assert_eq!(page2["analysisIdentity"], page["analysisIdentity"]);
    assert_eq!(page2["findings"][0]["code"], 1110);
    assert_eq!(page2["hasMore"], false);
    assert_eq!(page2["nextCall"], Value::Null);
    for (key, value) in [("limit", json!(501)), ("offset", json!(-1))] {
        let mut args = json!({"mode":"results","runId":run});
        args[key] = value;
        assert_eq!(call(&mut server, args, true)["error"]["parameter"], key);
    }
}

#[test]
fn analysis_validates_path_scope_and_reports_parse_errors() {
    let (root, state, mut server) = setup();
    for version in [CURRENT, TARGET] {
        snapshot(state.path(), root.path(), version);
    }
    write_file(root.path(), &format!("{MODULE}/bad.txt"), "unsupported");
    write_file(
        root.path(),
        &format!("{MODULE}/etc/di.xml"),
        "<config><type",
    );
    for (scope, key) in [
        (json!({}), "path"),
        (json!({"moduleName":"Acme_Example","path":MODULE}), "path"),
        (json!({"moduleName":"Unknown_Foo"}), "moduleName"),
        (json!({"path":format!("{MODULE}/bad.txt")}), "path"),
        (json!({"path":"../outside"}), "path"),
    ] {
        let mut params = scope;
        params["mode"] = json!("analyze");
        params["targetVersion"] = json!(TARGET);
        assert_eq!(call(&mut server, params, true)["error"]["parameter"], key);
    }
    let first = call(
        &mut server,
        json!({"mode":"analyze","targetVersion":TARGET,
        "path":format!("{MODULE}/etc/di.xml")}),
        false,
    );
    let failure = finish_failed(&mut server, &first);
    assert!(
        failure["error"]["message"]
            .as_str()
            .unwrap()
            .contains("di.xml")
    );
}

#[test]
fn template_receivers_follow_local_inheritance_and_explicit_contracts() {
    let (root, state, mut server) = setup();
    for version in [CURRENT, TARGET] {
        snapshot(state.path(), root.path(), version);
    }
    write_file(
        root.path(),
        &format!("{MODULE}/ParentType.php"),
        r"<?php
namespace Acme\Example;
class ParentType extends \Magento\Demo\Base {}
class Child extends ParentType {}
class Override extends ParentType { public function removed() {} }
",
    );
    write_file(
        root.path(),
        &format!("{MODULE}/view/frontend/templates/card.phtml"),
        r"<?php
/** @var \Acme\Example\Child<\Magento\Demo\Unusual> $service */
/** @var \Acme\Example\Override $overridden */
?>
<?= $service->removed() ?>
<?= $overridden->removed() ?>
<?= $service->$dynamic() ?>
",
    );
    let first = call(
        &mut server,
        json!({"mode":"analyze","targetVersion":TARGET,
        "path":format!("{MODULE}/view/frontend/templates/card.phtml")}),
        false,
    );
    let result = finish(&mut server, first, 500);
    let findings = result["findings"].as_array().unwrap();
    assert_eq!(findings.len(), 1, "{result}");
    assert_eq!(findings[0]["line"], 5);
    assert_eq!(findings[0]["code"], 1410);
    assert!(
        findings[0]["message"]
            .as_str()
            .unwrap()
            .contains(r"\Magento\Demo\Base::removed()")
    );
    assert_eq!(result["processedFiles"], 1);
}

#[test]
fn project_scope_checks_custom_components_and_an_explicit_bundled_module() {
    let (root, state, mut server) = setup();
    for version in [CURRENT, TARGET] {
        snapshot(state.path(), root.path(), version);
    }
    let bundled = "src/vendor/magento/module-bundled";
    write_module(root.path(), bundled, "Magento_Bundled");
    write_file(
        root.path(),
        &format!("{bundled}/etc/di.xml"),
        r#"<config><type name="Magento\Demo\Gone"/></config>"#,
    );
    let theme = "src/app/design/frontend/Custom/Shop";
    write_file(
        root.path(),
        &format!("{theme}/theme.xml"),
        "<theme><title>Shop</title></theme>",
    );
    write_file(
        root.path(),
        &format!("{theme}/Magento_Catalog/layout/default.xml"),
        r#"<page><block class="Magento\Demo\Gone"/></page>"#,
    );
    let first = call(
        &mut server,
        json!({"mode":"analyze","targetVersion":TARGET,"path":"."}),
        false,
    );
    let broad = finish(&mut server, first, 500);
    assert_eq!(broad["summary"]["modules"], 1, "{broad}");
    assert_eq!(broad["summary"]["themes"], 1);
    assert_eq!(broad["summary"]["totalIssues"], 1);
    assert_eq!(
        broad["findings"][0]["filePath"],
        format!("{theme}/Magento_Catalog/layout/default.xml")
    );
    let first = call(
        &mut server,
        json!({"mode":"analyze","targetVersion":TARGET,"moduleName":"Magento_Bundled"}),
        false,
    );
    let direct = finish(&mut server, first, 500);
    assert_eq!(direct["summary"]["totalIssues"], 1);
    assert_eq!(
        direct["findings"][0]["filePath"],
        format!("{bundled}/etc/di.xml")
    );
}

#[test]
fn php_receivers_keep_types_in_closures_and_drop_uncertain_assignments() {
    let (root, state, mut server) = setup();
    for version in [CURRENT, TARGET] {
        snapshot(state.path(), root.path(), version);
    }
    write_file(
        root.path(),
        &format!("{MODULE}/Types.php"),
        r#"<?php
namespace Acme\Example {
    use Magento\Demo\Base;
    use Magento\Demo\Contract;
    use Magento\Demo\Unusual;
    interface CustomContract extends Contract, Unusual {}
    class Example extends Base {
        /** @var Base */
        private $documented;
        public function __construct(readonly Base $service) {}
        public function test(?Base $argument) {
            $this->service->removed();
            $this->documented->removed();
            $this->removed();
            $argument?->removed();
            $value = new Base();
            $lambda = fn() => $value->removed();
            $closure = function () use ($value) { $value->removed(); };
            (new Base())->removed();
            $value = clone $this;
            $value->removed();
            $value = new Base();
            if ($argument instanceof Base) { $value = new \stdClass(); }
            $value->removed();
            try { throw new \RuntimeException(); } catch (Base $failure) { $failure->removed(); }
            $this->field;
            Base::$field;
            Base::class;
        }
    }
    /** @param Base<Contract|Unusual> $service */
    function documented($service) { $service->removed(); }
}
"#,
    );
    let first = call(
        &mut server,
        json!({"mode":"analyze","targetVersion":TARGET,
        "path":format!("{MODULE}/Types.php")}),
        false,
    );
    let result = finish(&mut server, first, 500);
    assert_eq!(result["state"], "completed", "{result}");
    let findings = result["findings"].as_array().unwrap();
    let lines: Vec<_> = findings
        .iter()
        .filter(|f| f["code"] == 1410)
        .map(|f| f["line"].as_u64().unwrap())
        .collect();
    assert_eq!(lines, vec![12, 13, 14, 15, 17, 18, 19, 25, 32], "{result}");
    assert!(
        findings
            .iter()
            .any(|f| f["line"] == 26 && f["code"] == 1524)
    );
    assert!(
        findings
            .iter()
            .any(|f| f["line"] == 27 && f["code"] == 1524)
    );
}

#[cfg(unix)]
#[test]
fn analysis_exclusions_cover_an_alias_and_its_target() {
    let (root, state, mut server) = setup();
    for version in [CURRENT, TARGET] {
        snapshot(state.path(), root.path(), version);
    }
    let file = format!("{MODULE}/etc/di.xml");
    write_file(
        root.path(),
        &file,
        "<config>\r  <type name=\"Magento\\Demo\\Gone\"/>\r</config>",
    );
    let alias = "linked-configuration";
    std::os::unix::fs::symlink(
        root.path().join(format!("{MODULE}/etc")),
        root.path().join(alias),
    )
    .unwrap();
    let first = call(
        &mut server,
        json!({"mode":"analyze","targetVersion":TARGET,"path":file}),
        false,
    );
    let direct = finish(&mut server, first, 500);
    assert_eq!(direct["findings"][0]["line"], 2);
    assert_eq!(direct["findings"][0]["column"], 15);
    let first = call(
        &mut server,
        json!({"mode":"analyze","targetVersion":TARGET,
        "moduleName":"Acme_Example","excludedPaths":[alias]}),
        false,
    );
    let empty = finish_failed(&mut server, &first);
    assert!(
        empty["error"]["message"]
            .as_str()
            .unwrap()
            .contains("No supported")
    );
    let excluded = call(
        &mut server,
        json!({"mode":"analyze","targetVersion":TARGET,
        "path":file,"excludedPaths":[alias]}),
        true,
    );
    assert_eq!(excluded["error"]["parameter"], "path");
}

#[test]
fn dependency_resolution_is_the_same_for_file_directory_module_and_project() {
    let (root, state, mut server) = setup();
    for version in [CURRENT, TARGET] {
        snapshot(state.path(), root.path(), version);
    }
    let dependency = "src/app/code/Acme/Dependency";
    write_module(root.path(), dependency, "Acme_Dependency");
    write_file(
        root.path(),
        &format!("{dependency}/Ancestor.php"),
        r"<?php
namespace Acme\Dependency;
class Ancestor extends \Magento\Demo\Base {}
",
    );
    write_file(
        root.path(),
        &format!("{MODULE}/Block.php"),
        r"<?php
namespace Acme\Example;
class Block extends \Acme\Dependency\Ancestor {}
",
    );
    let templates = format!("{MODULE}/view/frontend/templates");
    let template = format!("{templates}/card.phtml");
    write_file(
        root.path(),
        &template,
        r"<?php /** @var \Acme\Example\Block $block */ ?>
<?= $block->removed() ?>
",
    );
    for selection in [
        json!({"path":template}),
        json!({"path":templates}),
        json!({"moduleName":"Acme_Example"}),
        json!({"path":"."}),
        json!({"moduleName":"Acme_Example","excludedPaths":[dependency,format!("{MODULE}/Block.php")]}),
    ] {
        let mut arguments = selection.clone();
        arguments["mode"] = json!("analyze");
        arguments["targetVersion"] = json!(TARGET);
        let first = call(&mut server, arguments, false);
        let result = finish(&mut server, first, 500);
        let findings = result["findings"].as_array().unwrap();
        assert_eq!(findings.len(), 1, "{selection}: {result}");
        assert_eq!(findings[0]["filePath"], template);
        assert_eq!(findings[0]["code"], 1410);
    }
}

#[test]
fn resolves_custom_inherited_fields_and_preserves_local_overrides() {
    let (root, state, mut server) = setup();
    for version in [CURRENT, TARGET] {
        snapshot_with_removed_fields(state.path(), root.path(), version, true);
    }
    write_file(
        root.path(),
        &format!("{MODULE}/Fields.php"),
        r"<?php
class Example extends \Magento\Demo\Base {}
class Shadow extends Example { public $field; const OLD = 2; }
class Checked extends Example { public $field; const OLD = 3; }
function check(Example $example, Shadow $shadow) {
    $example->field;
    Example::OLD;
    $shadow->field;
    Shadow::OLD;
}
",
    );
    let first = call(
        &mut server,
        json!({"mode":"analyze","targetVersion":TARGET,
        "path":format!("{MODULE}/Fields.php")}),
        false,
    );
    let result = finish(&mut server, first, 500);
    let findings = result["findings"].as_array().unwrap();
    let rows: Vec<_> = findings
        .iter()
        .map(|f| (f["line"].as_u64().unwrap(), f["code"].as_u64().unwrap()))
        .collect();
    assert_eq!(
        rows,
        vec![
            (3, 1515),
            (3, 1215),
            (4, 1515),
            (4, 1215),
            (6, 1514),
            (7, 1214)
        ],
        "{result}"
    );
}

#[test]
fn resolves_nested_traits_and_falls_back_to_parent_for_other_members() {
    let (root, state, mut server) = setup();
    for version in [CURRENT, TARGET] {
        snapshot(state.path(), root.path(), version);
    }
    write_file(
        root.path(),
        &format!("{MODULE}/Traits.php"),
        r"<?php
trait Implementation { public function removed() {} }
trait Replacement { use Implementation; }
trait Helper { public function help() {} }
trait Requirement { abstract public function removed(); }
class Replaced extends \Magento\Demo\Base {
    use Replacement;
    public function check() {
        $this->removed();
        self::removed();
        parent::removed();
    }
}
class Inherited extends \Magento\Demo\Base {
    use Helper, Requirement;
    public function check() { $this->removed(); }
}
function check(Replaced $replaced, Inherited $inherited) {
    $replaced->removed();
    $inherited->removed();
}
",
    );
    let first = call(
        &mut server,
        json!({"mode":"analyze","targetVersion":TARGET,
        "path":format!("{MODULE}/Traits.php")}),
        false,
    );
    let result = finish(&mut server, first, 500);
    let lines: Vec<_> = result["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["code"] == 1410)
        .map(|f| f["line"].as_u64().unwrap())
        .collect();
    assert_eq!(lines, vec![11, 16, 20], "{result}");
}

#[test]
fn foreach_bindings_invalidate_previous_receiver_types() {
    let (root, state, mut server) = setup();
    for version in [CURRENT, TARGET] {
        snapshot(state.path(), root.path(), version);
    }
    write_file(
        root.path(),
        &format!("{MODULE}/Loop.php"),
        r"<?php
class Replacement { public function removed() {} }
$item = new \Magento\Demo\Base();
$key = new \Magento\Demo\Base();
$other = new \Magento\Demo\Base();
foreach ([new Replacement()] as $item) { $item->removed(); }
$item->removed();
foreach ([[new Replacement()]] as $key => [$item]) {
    $key->removed();
    $item->removed();
    $other->removed();
}
",
    );
    let first = call(
        &mut server,
        json!({"mode":"analyze","targetVersion":TARGET,
        "path":format!("{MODULE}/Loop.php")}),
        false,
    );
    let result = finish(&mut server, first, 500);
    let lines: Vec<_> = result["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["code"] == 1410)
        .map(|f| f["line"].as_u64().unwrap())
        .collect();
    assert_eq!(lines, vec![11], "{result}");
}

#[cfg(unix)]
#[test]
fn inaccessible_dependency_directory_preserves_direct_core_findings() {
    use std::{fs, os::unix::fs::PermissionsExt};

    let (root, state, mut server) = setup();
    for version in [CURRENT, TARGET] {
        snapshot(state.path(), root.path(), version);
    }
    let file = format!("{MODULE}/Direct.php");
    write_file(
        root.path(),
        &file,
        r"<?php
function check(\Magento\Demo\Base $base) { $base->removed(); }
",
    );
    let volume = root.path().join(".docker/mysql");
    fs::create_dir_all(&volume).unwrap();
    let permissions = fs::metadata(&volume).unwrap().permissions();
    fs::set_permissions(&volume, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read_dir(&volume).is_ok() {
        fs::set_permissions(&volume, permissions).unwrap();
        return;
    }
    for exclusions in [json!([]), json!([".docker/mysql"])] {
        let run = call(
            &mut server,
            json!({"mode":"analyze","targetVersion":TARGET,
            "path":file,"excludedPaths":exclusions}),
            false,
        );
        let result = finish(&mut server, run, 500);
        assert_eq!(result["state"], "completed", "{result}");
        assert_eq!(result["processedFiles"], 1);
        assert_eq!(result["findings"][0]["code"], 1410);
        assert_eq!(result["scope"]["dependencyResolution"]["complete"], false);
        assert_eq!(
            result["scope"]["dependencyResolution"]["skippedPaths"],
            json!([".docker/mysql"])
        );
    }
    fs::set_permissions(&volume, permissions).unwrap();
    let run = call(
        &mut server,
        json!({"mode":"analyze","targetVersion":TARGET,"path":file}),
        false,
    );
    let result = finish(&mut server, run, 500);
    assert_eq!(result["scope"]["dependencyResolution"]["complete"], true);
    assert_eq!(result["findings"][0]["code"], 1410);
}

#[test]
fn enum_members_resolve_interface_constants_and_trait_methods() {
    let (root, state, mut server) = setup();
    for version in [CURRENT, TARGET] {
        snapshot(state.path(), root.path(), version);
    }
    let file = format!("{MODULE}/Choices.php");
    write_file(
        root.path(),
        &file,
        r"<?php
namespace Acme\Example;
trait ChoiceMethods {
    public function check() { return self::OLD; }
}
enum Choice implements \Magento\Demo\Contract {
    use ChoiceMethods;
    case First;
    const LOCAL = true;
    public function read() { return self::First; }
    public function inherited() { return self::OLD; }
}
function check(Choice $choice) {
    $choice->check();
    Choice::OLD;
    Choice::LOCAL;
    Choice::First;
}
",
    );
    let run = call(
        &mut server,
        json!({"mode":"analyze","targetVersion":TARGET,"path":file}),
        false,
    );
    let result = finish(&mut server, run, 500);
    let matches: Vec<_> = result["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|finding| {
            (
                finding["line"].as_u64().unwrap(),
                finding["code"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(matches, vec![(11, 1214), (15, 1214)], "{result}");
}

#[test]
fn custom_interface_contract_checks_observed_implementations() {
    let (root, state, mut server) = setup();
    for version in [CURRENT, TARGET] {
        snapshot(state.path(), root.path(), version);
    }
    let file = format!("{MODULE}/Contracts.php");
    write_file(
        root.path(),
        &file,
        r"<?php
namespace Acme\Example;
interface Intermediate extends \Magento\Demo\Contract {}
interface CustomContract extends Intermediate {}
class CustomImplementation extends \Magento\Demo\Implementation implements CustomContract {}
/** @method void extra() */
interface Documented extends Intermediate {}
class DocumentedImplementation extends \Magento\Demo\Implementation implements Documented {}
interface Unused extends Intermediate {}
interface Declared extends Intermediate { public function extra(); }
class DeclaredImplementation extends \Magento\Demo\Implementation implements Declared {}
function custom(CustomContract $contract) { $contract->extra(); }
function direct(\Magento\Demo\Contract $contract) { $contract->extra(); }
function documented(Documented $contract) { $contract->extra(); }
function unused(Unused $contract) { $contract->extra(); }
function declared(Declared $contract) { $contract->extra(); }
",
    );
    let run = call(
        &mut server,
        json!({"mode":"analyze","targetVersion":TARGET,"path":file}),
        false,
    );
    let result = finish(&mut server, run, 500);
    let contracts: Vec<_> = result["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|finding| finding["code"] == 1449)
        .map(|finding| finding["line"].as_u64().unwrap())
        .collect();
    assert_eq!(contracts, vec![12, 13], "{result}");
    assert!(
        result["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|finding| finding["code"] == 1449
                && finding["message"]
                    .as_str()
                    .unwrap()
                    .contains(r"\Acme\Example\CustomContract"))
    );
}
