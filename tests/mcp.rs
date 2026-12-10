use std::{
    ffi::OsStr,
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use tempfile::TempDir;

const SKILL_BUNDLES: [(&str, &[u8]); 3] = [
    (
        "magento-inspect",
        include_bytes!("../skills/magento-inspect/SKILL.md"),
    ),
    (
        "magento-scaffold",
        include_bytes!("../skills/magento-scaffold/SKILL.md"),
    ),
    (
        "magento-magerun",
        include_bytes!("../skills/magento-magerun/SKILL.md"),
    ),
];

const CACHE_RULE: &str = "CacheableFalseInDefaultLayoutInspection";
const MODULE_RULE: &str = "ModuleDeclarationInModuleXmlInspection";
const LAYOUT_PATH: &str = "src/app/code/Acme/Catalog/view/frontend/layout/default.xml";
const MODULE_PATH: &str = "src/app/code/Acme/Catalog/etc/module.xml";

struct Mcp {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
    id: u64,
}

impl Mcp {
    fn start(project: &Path, state: &Path) -> Self {
        Self::start_with_path(project, state, None)
    }

    fn start_with_path(project: &Path, state: &Path, path: Option<&OsStr>) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_magento-intelligence"));
        command
            .arg("serve")
            .arg("--project")
            .arg(project)
            .arg("--state-dir")
            .arg(state);
        if let Some(path) = path {
            command.env("PATH", path);
        }
        Self::spawn(command)
    }

    fn spawn(mut command: Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            input: Some(input),
            output,
            id: 100,
        }
    }

    fn send(&mut self, data: &str) {
        let input = self.input.as_mut().unwrap();
        writeln!(input, "{data}").unwrap();
        input.flush().unwrap();
    }

    fn receive(&mut self) -> Value {
        let mut line = String::new();
        assert!(
            self.output.read_line(&mut line).unwrap() > 0,
            "server closed stdout"
        );
        serde_json::from_str(&line).unwrap()
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        self.send(
            &json!({"jsonrpc":"2.0", "id":self.id,"method":method,"params":params}).to_string(),
        );
        let value = self.receive();
        assert_eq!(value["id"], self.id);
        value
    }

    fn initialize(&mut self) {
        let reply = self.request("initialize", json!({"protocolVersion":"unknown"}));
        assert_eq!(reply["result"]["protocolVersion"], "2025-11-25");
        self.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    }

    fn call(&mut self, name: &str, args: Value) -> String {
        text(&self.request("tools/call", json!({"name":name,"arguments":args}))).to_owned()
    }

    fn json(&mut self, name: &str, args: Value) -> Value {
        serde_json::from_str(&self.call(name, args)).unwrap()
    }

    fn module(&mut self, name: &str) -> Value {
        self.inspect(json!({"moduleName":name,"format":"json"}))
    }

    fn inspect(&mut self, parameters: Value) -> Value {
        self.json(
            "magento_inspect",
            json!({"mode":"query","queryType":"module","parametersJson":parameters.to_string()}),
        )
    }

    fn configure(&mut self) -> Value {
        self.json(
            "configure_magento_project",
            json!({"action":"configure","magentoPath":"src","enabled":true}),
        )
    }

    fn diagnostics(&mut self, path: &str) -> Value {
        self.json(
            "magento_diagnostics",
            json!({"mode":"check","filePath":path}),
        )
    }

    fn cli_environment(&mut self) -> Value {
        self.json("describe_magento_cli_environment", json!({}))
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        drop(self.input.take());
        // Let the server exit on EOF so instrumented binaries can flush coverage.
        let deadline = Instant::now() + Duration::from_secs(1);
        while let Ok(None) = self.child.try_wait() {
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.wait();
    }
}

fn text(reply: &Value) -> &str {
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    assert_eq!(reply["result"]["content"][0]["type"], "text");
    reply["result"]["content"][0]["text"].as_str().unwrap()
}

fn write_module(project: &Path, path: &str, name: &str) -> PathBuf {
    let path = project.join(path).join("etc/module.xml");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, format!("<config><module name='{name}'/></config>")).unwrap();
    path
}

fn write_file(project: &Path, path: &str, contents: impl AsRef<[u8]>) -> PathBuf {
    let path = project.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, contents).unwrap();
    path
}

#[cfg(unix)]
fn write_executable(project: &Path, path: &str, contents: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = write_file(project, path, contents);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn ddev_description(reply: &Value) -> Value {
    let description = reply["description"].as_str().unwrap();
    let (_, ddev) = description
        .split_once("\nDDEV configuration: ")
        .expect(description);
    let (_, json) = ddev.split_once('\n').unwrap();
    serde_json::Deserializer::from_str(json)
        .into_iter()
        .next()
        .unwrap()
        .unwrap()
}

fn await_reply(mut query: impl FnMut() -> Value, mut matches: impl FnMut(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let reply = query();
        if matches(&reply) {
            return reply;
        };
        assert!(Instant::now() < deadline, "last reply: {reply}");
        thread::sleep(Duration::from_millis(40));
    }
}

#[test]
fn stdio_replays_pinned_hce_module_contract() {
    let samples: Value =
        serde_json::from_str(include_str!("fixtures/hce-release-contract.json")).unwrap();
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    for (package, name) in [
        ("module-catalog", "Magento_Catalog"),
        ("module-catalog-graph-ql", "Magento_CatalogGraphQl"),
        (
            "module-catalog-rule-configurable",
            "Magento_CatalogRuleConfigurable",
        ),
    ] {
        write_module(
            project.path(),
            &format!("src/vendor/magento/{package}"),
            name,
        );
    }
    fs::create_dir_all(
        project
            .path()
            .join("src/vendor/magento/module-catalog/view"),
    )
    .unwrap();

    let mut server = Mcp::start(project.path(), state.path());
    for name in ["initialize", "invalid_tool_arguments"] {
        server.send(&samples[name]["request"].to_string());
        assert_eq!(server.receive(), samples[name]["reply"]);
    }
    let advertised = server.request("tools/list", json!({}));
    let advertised = advertised["result"]["tools"].as_array().unwrap();
    let legacy_tools = samples["tools_list"]["reply"]["result"]["tools"]
        .as_array()
        .unwrap();
    assert_eq!(advertised.len(), 12);
    for tool in advertised {
        if matches!(
            tool["name"].as_str(),
            Some(
                "get_magento_indexing_exclusions"
                    | "configure_magento_indexing_exclusions"
                    | "magento_compatibility"
            )
        ) {
            continue;
        }
        let legacy = legacy_tools
            .iter()
            .find(|legacy| legacy["name"] == tool["name"])
            .unwrap();
        assert_eq!(tool["inputSchema"], legacy["inputSchema"]);
    }
    let catalog = server.call("magento_intelligence", json!({}));
    for line in text(&samples["intelligence_catalog"]["reply"])
        .lines()
        .take(2)
    {
        assert!(catalog.contains(line), "{catalog}");
    }
    assert!(catalog.contains("- magento_inspect (direct):"));
    assert!(catalog.contains("- magento_diagnostics (direct):"));
    let schema = server.call("magento_intelligence", json!({"tool":"magento_inspect"}));
    assert!(schema.contains("Call directly as magento_inspect."));
    let help = server.call("magento_inspect", json!({"mode":"help"}));
    assert!(help.contains("- `module`:"));
    assert!(help.contains("- `module_dependencies`:"));
    assert!(!state.path().join("index-v1").exists());
    assert_eq!(server.configure()["status"], "ok");
    assert!(!state.path().join("index-v1").exists());

    for name in [
        "vendor_module_text",
        "module_path_filter",
        "module_no_matches",
        "module_invalid_filter",
        "module_prefix_page",
    ] {
        server.send(&samples[name]["request"].to_string());
        let reply = server.receive();
        let expected = &samples[name]["reply"];
        assert_eq!(reply["id"], expected["id"]);
        if name == "vendor_module_text" {
            assert_eq!(text(&reply), text(expected));
            continue;
        }
        let mut actual: Value = serde_json::from_str(text(&reply)).unwrap();
        let mut baseline: Value = serde_json::from_str(text(expected)).unwrap();
        if name == "module_prefix_page" {
            let legacy_cursor = baseline["nextCursor"].take();
            let cursor = actual["nextCursor"].take();
            assert!(cursor.is_string());
            let next = server.inspect(
                json!({"moduleName":"Magento_Catalog","format":"json","limit":1,"cursor":cursor}),
            );
            assert_eq!(next["offset"], 1);
            assert_eq!(next["records"][0]["name"], "Magento_CatalogGraphQl");
            let stale = server.inspect(
                json!({"moduleName":"Magento_Catalog","format":"json","cursor":legacy_cursor}),
            );
            assert_eq!(stale["status"], "stale_cursor");
        }
        assert_eq!(actual, baseline, "{name}");
    }
}

#[test]
fn stdio_advertises_read_only_cli_discovery_and_checks_project_settings() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let root = project.path().canonicalize().unwrap();
    fs::create_dir(root.join("src")).unwrap();
    let mut server = Mcp::start(project.path(), state.path());
    server.initialize();
    let tools = server.request("tools/list", json!({}));
    let tool = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "describe_magento_cli_environment")
        .expect("CLI environment tool listed");
    assert_eq!(tool["annotations"]["readOnlyHint"], true);
    assert_eq!(tool["inputSchema"]["properties"], json!({}));
    assert!(
        server
            .call("magento_intelligence", json!({}))
            .contains("- describe_magento_cli_environment (direct):")
    );
    assert_eq!(server.cli_environment()["status"], "disabled");
    let configured = server.configure();
    let settings = PathBuf::from(configured["settingsFile"].as_str().unwrap());
    let before = fs::read(&settings).unwrap();
    let result = server.cli_environment();
    assert_eq!(result["status"], "ok");
    assert_eq!(result["successful"], true);
    assert_eq!(result["projectPath"], json!(root));
    assert_eq!(result["magentoPath"], json!(root.join("src")));
    assert_eq!(result["configurationRevision"], 1);
    assert_eq!(result["configurationWritten"], false);
    assert_eq!(result["runtimeProbed"], false);
    assert!(
        result["description"]
            .as_str()
            .unwrap()
            .contains("No project-local CLI wrappers")
    );
    assert_eq!(fs::read(&settings).unwrap(), before);
    assert!(!state.path().join("index-v1").exists());
    let mut unconfigured: Value = serde_json::from_slice(&before).unwrap();
    unconfigured["magentoPath"] = Value::Null;
    fs::write(&settings, serde_json::to_vec(&unconfigured).unwrap()).unwrap();
    assert_eq!(server.cli_environment()["status"], "unconfigured");
    fs::write(&settings, &before).unwrap();
    fs::rename(root.join("src"), root.join("renamed")).unwrap();
    assert_eq!(server.cli_environment()["status"], "invalid_configuration");
    fs::write(settings, b"{").unwrap();
    assert_eq!(server.cli_environment()["status"], "invalid_configuration");
}

#[cfg(unix)]
#[test]
fn stdio_prefers_nearest_compose_wrappers_and_reports_their_own_cwd() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let root = project.path().canonicalize().unwrap();
    let marker = root.join("executed");
    let script = format!("#!/bin/sh\n: > '{}'\n", marker.display());
    write_file(&root, "compose.yaml", "services: {}\n");
    let compose = write_file(&root, "apps/shop/docker-compose.yml", "services: {}\n");
    for path in [
        "bin/magento",
        "apps/shop/bin/magento",
        "apps/shop/tools/grunt",
        "apps/shop/src/bin/magento",
        "apps/shop/src/bin/cli",
        "apps/shop/src/bin/restart",
        "apps/shop/src/bin/z-custom",
        "apps/shop/src/with space/php",
        "apps/shop/src/bin/.private",
    ] {
        write_executable(&root, path, &script);
    }
    write_file(&root, "apps/shop/src/bin/composer", &script);
    write_file(&root, "apps/shop/src/vendor/bin/magerun2.phar", &script);
    for name in ["n98-magerun2", "n98-magerun2.phar", "magerun"] {
        write_file(&root, &format!("apps/shop/src/bin/{name}"), &script);
    }
    let mut server = Mcp::start(project.path(), state.path());
    server.initialize();
    let configured = server.json(
        "configure_magento_project",
        json!({
            "action":"configure","enabled":true,"magentoPath":"apps/shop/src",
            "cliToolCandidates":["bin/magento","with space/php","apps/shop/tools/grunt","apps/shop/src/bin/cli"]
        }),
    );
    assert_eq!(configured["status"], "ok");
    let reply = server.cli_environment();
    let description = reply["description"].as_str().unwrap();
    assert!(
        description.contains("Search roots: apps/shop, apps/shop/src"),
        "{reply}"
    );
    assert!(
        description.contains(
            "./apps/shop/bin/magento\n  type: Magento CLI wrapper\n  selection: preferred"
        ),
        "{reply}"
    );
    assert!(
        description.contains("fallback for ./apps/shop/bin/magento"),
        "{reply}"
    );
    assert!(description.contains(&format!(
        "working directory: {}",
        root.join("apps/shop/src").display()
    )));
    assert!(
        description.contains("example: './with space/php' -v"),
        "{reply}"
    );
    assert!(
        description.contains("./apps/shop/src/vendor/bin/magerun2.phar"),
        "{reply}"
    );
    assert!(!description.contains("\n./bin/magento\n"));
    assert!(description.contains("fallback for ./apps/shop/src/bin/n98-magerun2"));
    for example in [
        "example: ./tools/grunt less:THEMENAME",
        "example: ./bin/cli list",
        "example: ./bin/restart",
        "type: project wrapper",
        "may be Magento 1",
    ] {
        assert!(description.contains(example), "{example}\n{description}");
    }
    assert!(!description.contains("\n./apps/shop/src/bin/composer\n"));
    assert!(!description.contains(".private"));
    assert_eq!(reply["runtimeProbed"], false);
    assert!(!marker.exists());

    fs::remove_file(compose).unwrap();
    fs::remove_file(root.join("compose.yaml")).unwrap();
    write_executable(&root, "apps/shop/src/bin/composer", &script);
    let reply = server.cli_environment();
    let description = reply["description"].as_str().unwrap();
    assert!(
        description.contains("Search roots: apps/shop/src"),
        "{reply}"
    );
    assert!(!description.contains("fallback for ./apps/shop/bin/magento"));
    assert!(description.contains("example: ./bin/composer install"));
}

#[cfg(unix)]
#[test]
fn stdio_reports_the_cli_wrapper_limit() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    for index in 0..102 {
        write_executable(
            project.path(),
            &format!("src/bin/wrapper-{index:03}"),
            "#!/bin/sh\n",
        );
    }
    let mut server = Mcp::start(project.path(), state.path());
    server.initialize();
    assert_eq!(server.configure()["status"], "ok");
    let reply = server.cli_environment();
    let description = reply["description"].as_str().unwrap();
    assert_eq!(
        description
            .lines()
            .filter(|line| line.starts_with("./src/bin/wrapper-"))
            .count(),
        100
    );
    assert!(description.contains("2 additional scripts omitted."));
}

#[cfg(unix)]
#[test]
fn stdio_cli_discovery_stays_within_the_project_boundary() {
    use std::os::unix::fs::symlink;
    let sandbox = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let base = sandbox.path().canonicalize().unwrap();
    let project = base.join("project");
    fs::create_dir_all(project.join("src/bin")).unwrap();
    let outside = write_executable(&base, "outside/bin/magento", "#!/bin/sh\nexit 0");
    let compose = write_file(&base, "compose.yaml", "services: {}");
    write_file(&base, ".ddev/config.yaml", "name: outside");
    symlink(outside, project.join("src/bin/magento")).unwrap();
    symlink(compose, project.join("compose.yaml")).unwrap();
    let inside_config = write_file(&project, "src/config.yaml", "name: inside\n");
    let outside_ddev = base.join("outside/.ddev");
    fs::create_dir(&outside_ddev).unwrap();
    symlink(inside_config, outside_ddev.join("config.yaml")).unwrap();
    symlink(outside_ddev, project.join(".ddev")).unwrap();
    let mut server = Mcp::start(&project, state.path());
    server.initialize();
    assert_eq!(server.configure()["status"], "ok");
    let reply = server.cli_environment();
    let description = reply["description"].as_str().unwrap();
    assert!(description.contains("Search roots: src"), "{reply}");
    assert!(
        description.contains("No project-local CLI wrappers"),
        "{reply}"
    );
    assert!(!description.contains("DDEV configuration"));
}

#[cfg(unix)]
#[test]
fn stdio_reports_ddev_overrides_invocation_and_sources_without_probing() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let root = project.path().canonicalize().unwrap();
    fs::create_dir(root.join("src")).unwrap();
    let marker = root.join("ddev-executed");
    let launch = write_executable(
        &root,
        "local tools/ddev",
        &format!("#!/bin/sh\n: > '{}'\n", marker.display()),
    );
    let base = write_file(
        &root,
        ".ddev/config.yaml",
        "name: base\ntype: magento2\ndocroot: src/pub\ncomposer_root: src\nphp_version: 8.3\nnodejs_version: 20\nworking_dir: {web: /old, db: /db}\ndatabase: {type: mariadb, version: '10.11'}\nweb_environment: [PRIVATE_TOKEN=never-export]\n",
    );
    let local = write_file(
        &root,
        ".ddev/config.10-local.yml",
        "name: shop-local\nworking_dir: {web: '/var/www/html/src with spaces'}\nno_project_mount: false\n",
    );
    let last = write_file(
        &root,
        ".ddev/config.20-team.yaml",
        "working_dir: {db: null}\nwebserver_type: nginx-fpm\n",
    );
    let path = launch.parent().unwrap();
    let mut server = Mcp::start_with_path(project.path(), state.path(), Some(path.as_os_str()));
    server.initialize();
    assert_eq!(server.configure()["status"], "ok");

    let reply = server.cli_environment();
    let ddev = ddev_description(&reply);
    assert_eq!(ddev["status"], "configured");
    assert_eq!(ddev["cwd"], json!(root.join("src")));
    assert_eq!(ddev["projectRoot"], json!(root));
    assert_eq!(ddev["configuration"]["files"], json!([base, local, last]));
    assert_eq!(
        ddev["configuration"]["sources"]["working_dir.web"],
        json!(local)
    );
    let settings = &ddev["configuration"]["settings"];
    assert_eq!(settings["php_version"], "8.3");
    assert_eq!(settings["nodejs_version"], "20");
    assert_eq!(settings["database.version"], "10.11");
    assert_eq!(settings["composer_root"], "src");
    assert_eq!(settings["no_project_mount"], false);
    assert!(settings.get("working_dir.db").is_none());
    assert_eq!(
        ddev["execPrefix"],
        json!([
            launch,
            "exec",
            "--raw",
            "--service=web",
            "--project=shop-local",
            "--dir=/var/www/html/src with spaces",
            "--"
        ])
    );
    assert!(
        ddev["terminalGuidance"]["command"]
            .as_str()
            .unwrap()
            .contains("'--dir=/var/www/html/src with spaces'")
    );
    assert_eq!(ddev["runtimeProbed"], false);
    assert!(!reply.to_string().contains("never-export"));
    assert!(!marker.exists());

    fs::write(&local, "name: changed-project\nworking_dir: null\n").unwrap();
    let changed = ddev_description(&server.cli_environment());
    assert_eq!(
        changed["configuration"]["settings"]["name"],
        "changed-project"
    );
    assert_eq!(
        changed["execPrefix"],
        json!([
            launch,
            "exec",
            "--raw",
            "--service=web",
            "--project=changed-project",
            "--"
        ])
    );
    write_file(&root, "src/.ddev/config.yaml", "name: nearest\n");
    let nearest = ddev_description(&server.cli_environment());
    assert_eq!(nearest["projectRoot"], json!(root.join("src")));
    assert_eq!(nearest["configuration"]["settings"]["name"], "nearest");
}

#[test]
fn stdio_preserves_quoted_ddev_scalar_tags() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let root = project.path().canonicalize().unwrap();
    fs::create_dir(root.join("src")).unwrap();
    write_file(
        &root,
        ".ddev/config.yaml",
        "name: shop\nno_project_mount: true\nworking_dir: {web: /old, db: /db}\n",
    );
    let file = write_file(&root, ".ddev/config.local.yaml", "");
    let mut server = Mcp::start_with_path(&root, state.path(), Some(OsStr::new("")));
    server.initialize();
    assert_eq!(server.configure()["status"], "ok");

    fs::write(&file, "no_project_mount: !!bool \"false\"\n").unwrap();
    let boolean = ddev_description(&server.cli_environment());
    fs::write(
        &file,
        "working_dir: {web: !!null \"null\", db: !!str \"null\"}\n",
    )
    .unwrap();
    let null = ddev_description(&server.cli_environment());
    assert_eq!(
        (boolean["status"].as_str(), null["execPrefix"].clone()),
        (
            Some("missing_launcher"),
            json!([
                "ddev",
                "exec",
                "--raw",
                "--service=web",
                "--project=shop",
                "--"
            ])
        )
    );
    assert_eq!(
        boolean["configuration"]["settings"]["no_project_mount"],
        false
    );
    assert_eq!(
        boolean["configuration"]["sources"]["no_project_mount"],
        json!(file)
    );
    assert_eq!(null["configuration"]["settings"]["working_dir.db"], "null");
    for key in ["settings", "sources"] {
        assert!(null["configuration"][key].get("working_dir.web").is_none());
    }

    fs::write(
        &file,
        "php_version: !!float \"8.3\"\nnodejs_version: !!int \"0x14\"\n",
    )
    .unwrap();
    let versions = ddev_description(&server.cli_environment());
    assert_eq!(versions["configuration"]["settings"]["php_version"], "8.3");
    assert_eq!(
        versions["configuration"]["settings"]["nodejs_version"],
        "20"
    );
}

#[test]
fn stdio_reports_invalid_ddev_configuration_without_leaking_values() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    fs::create_dir(project.path().join("src")).unwrap();
    write_file(project.path(), ".ddev/config.yaml", "name: base\n");
    let override_file = write_file(project.path(), ".ddev/config.local.yaml", "");
    let mut server = Mcp::start_with_path(project.path(), state.path(), Some(OsStr::new("")));
    server.initialize();
    assert_eq!(server.configure()["status"], "ok");
    let configured = ddev_description(&server.cli_environment());
    assert_eq!(configured["status"], "missing_launcher");
    assert_eq!(configured["execPrefix"][0], "ddev");
    for invalid in [
        "name: [malformed-private-value",
        "- malformed-private-value",
        "name: one\nname: malformed-private-value",
        "name: !malformed-private-value hello",
        "base: &options {name: malformed-private-value}\n<<: *options",
        "<<: {name: malformed-private-value}",
        "working_dir: {<<: {web: malformed-private-value}}",
        "working_dir: true",
        "name: false",
        "no_project_mount: 'false'",
        "no_project_mount: !!bool \"malformed-private-value\"",
        "working_dir: {web: !!null \"malformed-private-value\"}",
        "nodejs_version: !!int \"malformed-private-value\"",
        "php_version: !!float \"malformed-private-value\"",
        "working_dir: !!map \"malformed-private-value\"",
        "working_dir: !!seq {web: malformed-private-value}",
        "name: one\n---\nname: malformed-private-value",
        "name: \"malformed-private-value\\nnew-line\"",
    ] {
        fs::write(&override_file, invalid).unwrap();
        let reply = server.cli_environment();
        let ddev = ddev_description(&reply);
        assert_eq!(reply["status"], "ok");
        assert_eq!(ddev["status"], "invalid_configuration", "{invalid}");
        assert_eq!(ddev["configuration"]["status"], "invalid_configuration");
        assert!(ddev.get("execPrefix").is_none());
        assert!(!reply.to_string().contains("malformed-private-value"));
    }
    for yaml in [
        format!(
            "name: base\nignored: {}null{}\n",
            "[".repeat(65),
            "]".repeat(65)
        ),
        format!("name: base\nignored: [{}]\n", "0,".repeat(33_000)),
    ] {
        fs::write(&override_file, yaml).unwrap();
        assert_eq!(
            ddev_description(&server.cli_environment())["status"],
            "invalid_configuration"
        );
    }
    fs::write(override_file, "name: !!str 123\n").unwrap();
    assert_eq!(
        ddev_description(&server.cli_environment())["configuration"]["settings"]["name"],
        "123"
    );
}

#[test]
fn stdio_reports_project_ddev_commands_and_registration_order() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let root = project.path();
    fs::create_dir(root.join("src")).unwrap();
    write_file(root, ".ddev/config.yaml", "name: shop\ntype: magento2\n");
    for (path, body) in [
        (
            "host/a-audit",
            "## Description: audit the project\n## Usage: audit [args]\n",
        ),
        (
            "web/a-integration",
            "## Usage: run <suite>\n## Description: first\n## Description: 'Run integration tests'\n## Example: ddev run 'a b'\\nddev run smoke\n## Aliases: tests, t\n## OSTypes: linux,darwin\n## HostBinaryExists: php\n## DBTypes: mysql\ntouch executed\n",
        ),
        ("web/b-duplicate", "## Usage: -j run [args]\n"),
        ("web/c-other", "## Aliases: tests, other, --long\n"),
        ("web/d-drupal", "## ProjectTypes: drupal11\n"),
        ("web/e-crlf", "## Description: skipped\r\n"),
        ("web/f-usage-flag", "## Usage: -x value unused\n"),
        ("web/g-empty", "## Usage: \n"),
        ("web/h-double-dash", "## Usage: -- ignored\n"),
        ("web/.hidden", ""),
        ("web/README.txt", ""),
        ("web/example.example", ""),
        ("worker/a-integration", "## Description: shadowed\n"),
    ] {
        write_file(root, &format!(".ddev/commands/{path}"), body);
    }
    fs::create_dir_all(root.join(".ddev/commands/web/subdirectory")).unwrap();
    fs::create_dir_all(root.join(".ddev/commands/.hidden-service")).unwrap();
    write_file(root, ".ddev/commands/not-a-service", "");
    let mut server = Mcp::start_with_path(project.path(), state.path(), Some(OsStr::new("")));
    server.initialize();
    assert_eq!(server.configure()["status"], "ok");
    let reply = server.cli_environment();
    let ddev = ddev_description(&reply);
    let report = &ddev["projectCommands"];
    let commands = report["commands"].as_array().unwrap();
    assert_eq!(
        commands
            .iter()
            .map(|cmd| cmd["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["a-audit", "a-integration", "c-other"]
    );
    assert_eq!(commands[0]["runsOn"], "host");
    assert_eq!(commands[1]["service"], "web");
    assert_eq!(commands[1]["runsOn"], "container");
    assert_eq!(commands[1]["path"], ".ddev/commands/web/a-integration");
    assert_eq!(commands[1]["description"], "Run integration tests");
    assert_eq!(commands[1]["invocation"], "ddev run");
    assert_eq!(commands[1]["usage"], "run <suite>");
    assert_eq!(commands[1]["aliases"], json!(["tests", "t"]));
    assert_eq!(commands[1]["example"], "ddev run 'a b'\nddev run smoke");
    assert_eq!(
        commands[1]["unevaluatedConditions"],
        json!({"OSTypes":"linux,darwin","HostBinaryExists":"php","DBTypes":"mysql"})
    );
    assert_eq!(commands[2]["aliases"], json!(["other"]));
    assert_eq!(report["truncated"], false);
    for skipped in [
        "b-duplicate",
        "CRLF",
        "alias 'tests'",
        "starts with '-'",
        "g-empty",
        "h-double-dash",
    ] {
        assert!(report["skipped"].to_string().contains(skipped), "{report}");
    }
    assert!(!root.join("src/executed").exists());
}

#[cfg(unix)]
#[test]
fn stdio_rejects_outside_ddev_overrides_and_command_paths() {
    use std::os::unix::fs::symlink;
    let project = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let root = project.path();
    fs::create_dir(root.join("src")).unwrap();
    write_file(root, ".ddev/config.yaml", "name: shop\n");
    let protected = write_file(outside.path(), "config.yaml", "name: not-in-project\n");
    let override_path = root.join(".ddev/config.external.yaml");
    symlink(protected, &override_path).unwrap();
    let mut server = Mcp::start_with_path(project.path(), state.path(), Some(OsStr::new("")));
    server.initialize();
    assert_eq!(server.configure()["status"], "ok");
    let reply = server.cli_environment();
    assert_eq!(ddev_description(&reply)["status"], "invalid_configuration");
    assert!(!reply.to_string().contains("not-in-project"));
    fs::remove_file(override_path).unwrap();

    fs::create_dir_all(root.join(".ddev/commands/web")).unwrap();
    let protected = write_file(
        outside.path(),
        "command",
        "## Description: private-command\n",
    );
    symlink(protected, root.join(".ddev/commands/web/outside")).unwrap();
    symlink(outside.path(), root.join(".ddev/commands/outside")).unwrap();
    let reply = server.cli_environment();
    let commands = &ddev_description(&reply)["projectCommands"];
    assert_eq!(commands["commands"], json!([]));
    assert_eq!(commands["skipped"].as_array().unwrap().len(), 2);
    assert!(!reply.to_string().contains("private-command"));
}

#[test]
fn stdio_respects_ddev_command_byte_budgets_and_directive_line_limits() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let root = project.path();
    fs::create_dir(root.join("src")).unwrap();
    write_file(root, ".ddev/config.yaml", "name: shop\n");
    for index in 1..=3 {
        write_file(
            root,
            &format!(".ddev/commands/web/a-oversized-{index}"),
            "#".repeat(262_145),
        );
    }
    write_file(
        root,
        ".ddev/commands/web/b-duplicate",
        "## Usage: a-oversized-1\n",
    );
    let long_line = "#".repeat(65_536);
    write_file(
        root,
        ".ddev/commands/web/c-long",
        format!("## Usage: discarded\n{long_line}\n"),
    );
    write_file(
        root,
        ".ddev/commands/web/d-over-budget",
        "#".repeat(262_145),
    );
    let mut server = Mcp::start_with_path(project.path(), state.path(), Some(OsStr::new("")));
    server.initialize();
    assert_eq!(server.configure()["status"], "ok");
    let ddev = ddev_description(&server.cli_environment());
    let report = &ddev["projectCommands"];
    assert_eq!(report["truncated"], true);
    let commands = report["commands"].as_array().unwrap();
    assert_eq!(commands.len(), 1);
    assert_eq!(commands[0]["invocation"], "ddev c-long");
    assert!(report["skipped"].to_string().contains("a-oversized-1"));
    assert!(report["skipped"].to_string().contains("b-duplicate"));
}

#[test]
fn stdio_bounds_ddev_files_and_reports_incomplete_command_discovery() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let root = project.path();
    fs::create_dir(root.join("src")).unwrap();
    write_file(root, ".ddev/config.yaml", "name: shop\n");
    for index in 0..101 {
        write_file(
            root,
            &format!(".ddev/commands/web/command-{index:03}"),
            "#!/bin/sh\n",
        );
    }
    let mut server = Mcp::start_with_path(project.path(), state.path(), Some(OsStr::new("")));
    server.initialize();
    assert_eq!(server.configure()["status"], "ok");
    let ddev = ddev_description(&server.cli_environment());
    assert_eq!(ddev["projectCommands"]["truncated"], true);
    assert_eq!(
        ddev["projectCommands"]["commands"]
            .as_array()
            .unwrap()
            .len(),
        100
    );
    let oversized = write_file(root, ".ddev/config.large.yaml", "#".repeat(262_145));
    let ddev = ddev_description(&server.cli_environment());
    assert_eq!(ddev["status"], "invalid_configuration");
    assert!(
        ddev["configuration"]["message"]
            .as_str()
            .unwrap()
            .contains("size")
    );
    fs::remove_file(oversized).unwrap();
    for index in 0..32 {
        write_file(
            root,
            &format!(".ddev/config.{index:02}.yaml"),
            "# override\n",
        );
    }
    let ddev = ddev_description(&server.cli_environment());
    assert_eq!(ddev["status"], "invalid_configuration");
    assert!(
        ddev["configuration"]["message"]
            .as_str()
            .unwrap()
            .contains("file limit")
    );
}

#[test]
fn stdio_advertises_read_only_diagnostics_help_without_project_setup() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let mut server = Mcp::start(project.path(), state.path());
    server.initialize();
    let tools = server.request("tools/list", json!({}));
    let tool = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "magento_diagnostics")
        .unwrap();
    assert_eq!(tool["annotations"]["readOnlyHint"], true);
    let help = server.json("magento_diagnostics", json!({}));
    assert_eq!(help["tool"], "magento_diagnostics");
    assert_eq!(help["modes"], json!(["help", "check"]));
    assert_eq!(help["rules"][0]["ruleId"], MODULE_RULE);
    assert_eq!(help["rules"][1]["ruleId"], CACHE_RULE);
    assert_eq!(help["limits"]["fileBytes"], 1_048_576);
    assert_eq!(help["limits"]["xmlNodes"], 50_000);
    assert_eq!(help["limits"]["collectedFindings"], 1_000);
    assert_eq!(server.diagnostics(LAYOUT_PATH)["status"], "disabled");
    assert!(!state.path().join("settings").exists());
    assert!(!state.path().join("index-v1").exists());
}

#[test]
fn stdio_replays_vendor_diagnostic_replies_without_opening_an_index() {
    let samples: Value =
        serde_json::from_str(include_str!("fixtures/hce-release-contract.json")).unwrap();
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let mut server = Mcp::start(project.path(), state.path());
    server.initialize();
    for (sample, xml) in [
        (
            "vendor_diagnostics",
            "<page><body><block name=\"example\" cacheable=\"false\"/></body></page>",
        ),
        (
            "vendor_module_diagnostics",
            "<config><module name=\"Wrong_Module\"/></config>",
        ),
    ] {
        let captured = &samples[sample];
        let args = &captured["request"]["params"]["arguments"];
        let file = write_file(project.path(), args["filePath"].as_str().unwrap(), xml);
        assert_eq!(server.configure()["status"], "ok");
        server.send(&captured["request"].to_string());
        let mut actual: Value = serde_json::from_str(text(&server.receive())).unwrap();
        let mut expected: Value = serde_json::from_str(text(&captured["reply"])).unwrap();
        assert!(actual["processedElements"].as_u64().unwrap() > 0);
        actual.as_object_mut().unwrap().remove("processedElements");
        expected
            .as_object_mut()
            .unwrap()
            .remove("processedElements");
        assert_eq!(actual, expected, "{sample}");
        assert_eq!(fs::read_to_string(file).unwrap(), xml);
    }
    assert!(!state.path().join("index-v1").exists());
}

#[test]
fn stdio_reports_only_editable_module_declarations_at_the_quoted_value() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let xml = "<config>\n  <module name='Wrong_Name' setup_version='2.0'><sequence><module name='Other_Dependency'/></sequence></module>\n</config>";
    let file = write_file(project.path(), MODULE_PATH, xml);
    let root_file = write_file(project.path(), "src/etc/module.xml", xml);
    let mut server = Mcp::start(project.path(), state.path());
    server.initialize();
    assert_eq!(server.configure()["status"], "ok");

    let reply = server.diagnostics(MODULE_PATH);
    assert_eq!(server.diagnostics(&format!("./{MODULE_PATH}")), reply);
    let records = reply["diagnostics"].as_array().unwrap();
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record["ruleId"], MODULE_RULE);
    assert_eq!(record["severity"], "error");
    assert_eq!(record["path"], MODULE_PATH);
    assert_eq!(
        record["message"],
        "Provided module name \"Wrong_Name\" does not match expected \"Acme_Catalog\""
    );
    let start = xml.find("'Wrong_Name'").unwrap();
    assert_eq!(
        record["range"]["start"],
        json!({"offset":start,"line":2,"column":16})
    );
    assert_eq!(
        record["range"]["end"]["offset"],
        start + "'Wrong_Name'".len()
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), xml);
    assert_eq!(
        server.diagnostics("src/etc/module.xml")["diagnostics"],
        json!([])
    );
    assert_eq!(fs::read_to_string(root_file).unwrap(), xml);

    for name in ["Acme_Catalog", "  "] {
        fs::write(&file, xml.replace("Wrong_Name", name)).unwrap();
        assert_eq!(server.diagnostics(MODULE_PATH)["diagnostics"], json!([]));
    }
}

#[test]
fn stdio_reports_layout_ranges_in_utf16_and_reads_saved_edits() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let xml = "<page>\n  <body>\n    <referenceBlock name='🛒' cacheable = 'false'/>\n    <container cacheable='false'/>\n    <block cacheable='true'/>\n  </body>\n</page>";
    let file = write_file(project.path(), LAYOUT_PATH, xml.replace('\n', "\r\n"));
    let mut server = Mcp::start(project.path(), state.path());
    server.initialize();
    assert_eq!(server.configure()["status"], "ok");

    let reply = server.diagnostics(LAYOUT_PATH);
    let records = reply["diagnostics"].as_array().unwrap();
    assert_eq!(records.len(), 1);
    let attr = "cacheable = 'false'";
    let prefix = &xml[..xml.find(attr).unwrap()];
    let start = prefix.encode_utf16().count();
    let column = prefix.rsplit('\n').next().unwrap().encode_utf16().count() + 1;
    assert_eq!(
        records[0]["range"],
        json!({
            "start":{"offset":start,"line":3,"column":column},
            "end":{"offset":start+attr.len(),"line":3,"column":column+attr.len()},
        })
    );
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        xml.replace('\n', "\r\n")
    );
    fs::write(&file, xml.replace(attr, "cacheable='true'")).unwrap();
    assert_eq!(server.diagnostics(LAYOUT_PATH)["diagnostics"], json!([]));
    fs::write(&file, "<page><body></page>").unwrap();
    let malformed = server.diagnostics(LAYOUT_PATH);
    assert_eq!(malformed["status"], "invalid_xml");
    assert_eq!(malformed["complete"], false);
    assert_eq!(malformed["diagnostics"], json!([]));
}

#[test]
fn stdio_applies_xml_suppressions_and_keeps_rule_selection_distinct() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let xml = format!(
        "<page><body><!--suppress Unrelated,{CACHE_RULE} --><referenceBlock cacheable='false'/>\n\
         <!-- suppress ALL --><referenceContainer><block cacheable='false'/></referenceContainer>\n\
         <!--suppress Unrelated --><block name='reported' cacheable='false'/></body></page>"
    );
    write_file(project.path(), LAYOUT_PATH, &xml);
    write_file(
        project.path(),
        "src/other.xml",
        "<page><block cacheable='false'/></page>",
    );
    let mut server = Mcp::start(project.path(), state.path());
    server.initialize();
    assert_eq!(server.configure()["status"], "ok");

    let reply = server.diagnostics(LAYOUT_PATH);
    assert_eq!(reply["collectedFindings"], 1);
    assert_eq!(
        reply["diagnostics"][0]["range"]["start"]["offset"],
        xml.rfind("cacheable='false'").unwrap()
    );
    assert_eq!(reply["ruleIds"], json!([CACHE_RULE]));
    assert_eq!(
        reply["skippedRules"],
        json!([{"ruleId":MODULE_RULE,"reason":"not_applicable"}])
    );
    let selected = server.json(
        "magento_diagnostics",
        json!({"mode":"check","filePath":LAYOUT_PATH,"ruleIds":[MODULE_RULE,MODULE_RULE]}),
    );
    assert_eq!(selected["status"], "ok");
    assert_eq!(selected["diagnostics"], json!([]));
    assert_eq!(selected["ruleIds"], json!([]));
    assert_eq!(selected["skippedRules"], reply["skippedRules"]);
    assert_eq!(
        server.diagnostics("src/other.xml")["skippedRules"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn stdio_diagnostic_limits_report_incomplete_results() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let file = write_file(project.path(), LAYOUT_PATH, "<page/>");
    let mut server = Mcp::start(project.path(), state.path());
    server.initialize();
    assert_eq!(server.configure()["status"], "ok");

    fs::write(
        &file,
        format!("<page>{}</page>", "<block cacheable='false'/>".repeat(26)),
    )
    .unwrap();
    let default_limit = server.diagnostics(LAYOUT_PATH);
    assert_eq!(default_limit["status"], "partial");
    assert_eq!(default_limit["complete"], false);
    assert_eq!(default_limit["successful"], false);
    assert_eq!(default_limit["truncated"], true);
    assert_eq!(default_limit["collectedFindings"], 26);
    assert_eq!(default_limit["diagnostics"].as_array().unwrap().len(), 25);

    fs::write(
        &file,
        format!(
            "<page>{}</page>",
            "<block cacheable='false'/>".repeat(1_002)
        ),
    )
    .unwrap();
    let findings = server.json(
        "magento_diagnostics",
        json!({"mode":"check","filePath":LAYOUT_PATH,"limit":100}),
    );
    assert_eq!(findings["status"], "partial");
    assert_eq!(findings["collectedFindings"], 1_000);
    assert_eq!(findings["diagnostics"].as_array().unwrap().len(), 100);

    fs::write(&file, format!("<page>{}</page>", "<item/>".repeat(50_001))).unwrap();
    let nodes = server.diagnostics(LAYOUT_PATH);
    assert_eq!(nodes["status"], "partial");
    assert_eq!(nodes["truncated"], true);
    assert_eq!(nodes["complete"], false);

    fs::write(&file, format!("<page>{}</page>", " ".repeat(1_048_576))).unwrap();
    assert_eq!(server.diagnostics(LAYOUT_PATH)["status"], "file_too_large");
}

#[test]
fn stdio_rejects_invalid_diagnostic_inputs_and_unavailable_files() {
    let project = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let layout = write_file(project.path(), LAYOUT_PATH, "<page/>");
    write_file(project.path(), "src/README.txt", "<page/>");
    write_file(project.path(), "src/invalid.xml", [0xff]);
    let mut server = Mcp::start(project.path(), state.path());
    server.initialize();
    let configured = server.configure();
    assert_eq!(configured["status"], "ok");
    for args in [
        json!({"mode":"replace","filePath":LAYOUT_PATH}),
        json!({"mode":"check"}),
        json!({"mode":"check","filePath":"src/../file.xml"}),
        json!({"mode":"check","filePath":layout}),
        json!({"mode":"check","filePath":"src/absent.xml"}),
        json!({"mode":"check","filePath":"src"}),
        json!({"mode":"check","filePath":LAYOUT_PATH,"limit":0}),
        json!({"mode":"check","filePath":LAYOUT_PATH,"limit":101}),
        json!({"mode":"check","filePath":LAYOUT_PATH,"limit":u64::MAX}),
        json!({"mode":"check","filePath":LAYOUT_PATH,"ruleIds":["UnknownRule"]}),
    ] {
        let reply = server.json("magento_diagnostics", args.clone());
        assert_eq!(reply["status"], "invalid_request", "{args}");
        assert_eq!(reply["complete"], false);
    }
    for args in [
        json!({"mode":"check","filePath":LAYOUT_PATH,"limit":1.5}),
        json!({"mode":"check","filePath":LAYOUT_PATH,"ruleIds":[17]}),
    ] {
        let reply = server.request(
            "tools/call",
            json!({"name":"magento_diagnostics","arguments":args}),
        );
        assert_eq!(reply["result"]["isError"], true, "{reply}");
    }
    assert_eq!(
        server.diagnostics("src/README.txt")["status"],
        "unsupported_file"
    );
    assert_eq!(
        server.diagnostics("src/invalid.xml")["status"],
        "invalid_xml"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let other = write_file(outside.path(), "outside.xml", "<page/>");
        std::os::unix::fs::symlink(other, project.path().join("src/escape.xml")).unwrap();
        assert_eq!(
            server.diagnostics("src/escape.xml")["status"],
            "invalid_request"
        );
        if unsafe { libc::geteuid() } != 0 {
            let original = fs::metadata(&layout).unwrap().permissions();
            fs::set_permissions(&layout, fs::Permissions::from_mode(0o000)).unwrap();
            let unavailable = server.diagnostics(LAYOUT_PATH);
            fs::set_permissions(&layout, original).unwrap();
            assert_eq!(unavailable["status"], "file_unavailable");
            assert_eq!(unavailable["complete"], false);
        }
    }
    fs::rename(project.path().join("src"), project.path().join("relocated")).unwrap();
    assert_eq!(
        server.diagnostics(LAYOUT_PATH)["status"],
        "invalid_configuration"
    );
    fs::write(configured["settingsFile"].as_str().unwrap(), b"{").unwrap();
    let invalid_settings = server.diagnostics(LAYOUT_PATH);
    assert_eq!(invalid_settings["status"], "invalid_configuration");
    assert!(
        invalid_settings["message"]
            .as_str()
            .unwrap()
            .contains("Invalid stored settings")
    );
}

#[test]
fn stdio_discovers_skills_and_keeps_help_and_status_read_only() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let mut server = Mcp::start(project.path(), state.path());
    server.initialize();

    let samples: Value =
        serde_json::from_str(include_str!("fixtures/hce-release-contract.json")).unwrap();
    let legacy = &samples["tools_list"]["reply"]["result"]["tools"];
    let definition = |tools: &Value| {
        tools
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "magento_skills")
            .cloned()
    };
    let tools = server.request("tools/list", json!({}));
    assert_eq!(
        definition(&tools["result"]["tools"]).expect("Rust skills definition")["inputSchema"],
        definition(legacy).expect("captured skills definition")["inputSchema"],
    );
    let catalog = server.call("magento_intelligence", json!({}));
    assert!(catalog.contains("- magento_skills (direct):"), "{catalog}");
    let help = server.call(
        "magento_skills",
        json!({"mode":"help","agentTarget":"unused"}),
    );
    assert!(help.contains("mode=install"), "{help}");
    assert!(help.contains("AGENTS.md"), "{help}");
    let status = server.call("magento_skills", json!({}));
    assert!(status.starts_with("Magento agent skills status (read-only)\n"));
    for (name, _) in SKILL_BUNDLES {
        assert!(status.contains(&format!("{name}: missing")), "{status}");
    }
    assert_eq!(
        server.call(
            "magento_skills",
            json!({"mode":"status","skills":["magento-inspect"],"overwrite":true}),
        ),
        status,
    );
    assert_eq!(fs::read_dir(project.path()).unwrap().count(), 0);
    assert_eq!(fs::read_dir(state.path()).unwrap().count(), 0);
}

#[test]
fn stdio_skill_guidance_uses_rust_capability_discovery() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let mut server = Mcp::start(project.path(), state.path());
    server.initialize();

    let tools = server.request("tools/list", json!({}));
    let description = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "magento_skills")
        .unwrap()["description"]
        .as_str()
        .unwrap();
    let help = server.call("magento_skills", json!({"mode":"help"}));
    let installed = server.call(
        "magento_skills",
        json!({"mode":"install","skills":["magento-inspect","magento-magerun","magento-scaffold"]}),
    );
    assert!(installed.contains("Skill installation result: success"));
    let inspect =
        fs::read_to_string(project.path().join("skills/magento-inspect/SKILL.md")).unwrap();
    assert!(inspect.contains("When the server advertises `magento_maintenance`"));
    let mut guidance = vec![description.to_owned(), help, installed];
    for (name, _) in SKILL_BUNDLES {
        let guide = project.path().join("skills").join(name).join("SKILL.md");
        guidance.push(fs::read_to_string(guide).unwrap());
    }

    for text in guidance {
        let lower = text.to_ascii_lowercase();
        for legacy in [
            "hce",
            "intellij",
            "webstorm",
            "phpstorm",
            "jetbrains",
            "execute_tool",
            "wait-for-highwatermark",
        ] {
            assert!(!lower.contains(legacy), "Unexpected {legacy} in {text}");
        }
    }
}

#[test]
fn stdio_installs_exact_skill_bundles_into_each_target() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let canonical_project = project.path().canonicalize().unwrap();
    let rules = b"# Local project instructions\r\nKeep this file.\r\n";
    fs::write(project.path().join("AGENTS.md"), rules).unwrap();
    fs::create_dir(project.path().join("src")).unwrap();
    let mut server = Mcp::start(project.path(), state.path());
    server.initialize();
    let configured = server.configure();
    assert_eq!(configured["status"], "ok");
    let settings = PathBuf::from(configured["settingsFile"].as_str().unwrap());
    let original_settings = fs::read(&settings).unwrap();

    for (target, folder) in [
        ("project", "skills"),
        ("agents", ".agents/skills"),
        ("codex", ".codex/skills"),
        ("claude", ".claude/skills"),
    ] {
        let args = json!({
            "mode":"install",
            "skills":["magento-inspect","magento-magerun","magento-scaffold","magento-inspect"],
            "agentTarget":target,
        });
        let installed = server.call("magento_skills", args.clone());
        assert!(
            installed.contains("Skill installation result: success"),
            "{installed}"
        );
        let timestamp = std::time::UNIX_EPOCH + Duration::from_secs(60);
        for (name, contents) in SKILL_BUNDLES {
            let relative = format!("{folder}/{name}/SKILL.md");
            let path = canonical_project.join(&relative);
            assert_eq!(fs::read(&path).unwrap(), contents);
            let row = format!("{name}: installed — {}", path.display());
            assert_eq!(installed.lines().filter(|line| *line == row).count(), 1);
            assert!(
                installed.contains(&format!("[{name}]({relative})")),
                "{installed}"
            );
            fs::File::open(&path)
                .unwrap()
                .set_modified(timestamp)
                .unwrap();
        }
        let unchanged = server.call("magento_skills", args);
        let status = server.call("magento_skills", json!({"agentTarget":target}));
        for (name, _) in SKILL_BUNDLES {
            let path = canonical_project.join(folder).join(name).join("SKILL.md");
            assert!(
                unchanged.contains(&format!("{name}: unchanged")),
                "{unchanged}"
            );
            assert!(status.contains(&format!("{name}: identical")), "{status}");
            assert_eq!(fs::metadata(path).unwrap().modified().unwrap(), timestamp);
        }
    }
    assert_eq!(fs::read(project.path().join("AGENTS.md")).unwrap(), rules);
    assert_eq!(fs::read(settings).unwrap(), original_settings);
    assert_eq!(fs::read_dir(project.path().join("src")).unwrap().count(), 0);
    assert!(!state.path().join("index-v1").exists());
}

#[test]
fn stdio_preserves_custom_skills_until_explicit_overwrite() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let custom = project.path().join("skills/magento-magerun/SKILL.md");
    fs::create_dir_all(custom.parent().unwrap()).unwrap();
    fs::write(&custom, b"Team-specific instructions").unwrap();
    let mut server = Mcp::start(project.path(), state.path());
    server.initialize();

    let status = server.call("magento_skills", json!({}));
    assert!(status.contains("magento-magerun: different"), "{status}");
    let mut customized = SKILL_BUNDLES[2].1.to_vec();
    customized[0] = b'#';
    fs::write(&custom, &customized).unwrap();
    let mut args = json!({"mode":"install","skills":["magento-inspect","magento-magerun"]});
    let blocked = server.call("magento_skills", args.clone());
    assert!(blocked.contains("Customized skill preserved"), "{blocked}");
    assert_eq!(fs::read(&custom).unwrap(), customized);
    assert!(!project.path().join("skills/magento-inspect").exists());

    args["overwrite"] = json!(true);
    let replaced = server.call("magento_skills", args);
    assert!(replaced.contains("magento-magerun: updated"), "{replaced}");
    assert!(
        replaced.contains("magento-inspect: installed"),
        "{replaced}"
    );
    assert_eq!(fs::read(custom).unwrap(), SKILL_BUNDLES[2].1);
    assert!(!project.path().join("AGENTS.md").exists());
    assert_eq!(fs::read_dir(state.path()).unwrap().count(), 0);
}

#[test]
fn stdio_concurrent_skill_installs_leave_one_intact_bundle() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let mut first = Mcp::start(project.path(), state.path());
    let mut second = Mcp::start(project.path(), state.path());
    first.initialize();
    second.initialize();
    let start = std::sync::Barrier::new(2);
    let install = |mut server: Mcp| {
        start.wait();
        server.call(
            "magento_skills",
            json!({"mode":"install","skills":["magento-inspect"]}),
        )
    };
    let (a, b) = thread::scope(|scope| {
        let a = scope.spawn(|| install(first));
        let b = scope.spawn(|| install(second));
        (a.join().unwrap(), b.join().unwrap())
    });
    for reply in [&a, &b] {
        assert!(
            reply.contains("Skill installation result: success"),
            "{reply}"
        );
    }
    let installed = [&a, &b]
        .into_iter()
        .filter(|reply| reply.contains("magento-inspect: installed"))
        .count();
    let unchanged = [&a, &b]
        .into_iter()
        .filter(|reply| reply.contains("magento-inspect: unchanged"))
        .count();
    assert_eq!((installed, unchanged), (1, 1), "{a}\n{b}");
    let folder = project.path().join("skills/magento-inspect");
    let contents = fs::read(folder.join("SKILL.md")).unwrap();
    assert_eq!(contents, SKILL_BUNDLES[0].1);
    assert_eq!(fs::read_dir(folder).unwrap().count(), 1);
}

#[test]
fn stdio_rejects_invalid_skill_requests_before_installation() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let mut server = Mcp::start(project.path(), state.path());
    server.initialize();
    for (args, expected) in [
        (json!({"mode":"preview"}), "Unknown mode 'preview'"),
        (json!({"mode":"install"}), "non-empty skills array"),
        (
            json!({"mode":"install","skills":[]}),
            "non-empty skills array",
        ),
        (
            json!({"mode":"install","skills":["magento-inspect","../../outside"]}),
            "Unknown skill '../../outside'",
        ),
        (
            json!({"mode":"install","skills":["magento-inspect"],"agentTarget":"../outside"}),
            "Unknown agentTarget '../outside'",
        ),
    ] {
        let response = server.call("magento_skills", args);
        assert!(response.starts_with("Result: error\n"), "{response}");
        assert!(response.contains(expected), "{response}");
    }
    for args in [
        json!({"mode":"install","skills":"magento-inspect"}),
        json!({"mode":"install","skills":["magento-inspect",1]}),
        json!({"mode":"install","skills":["magento-inspect"],"overwrite":null}),
    ] {
        let response = server.request(
            "tools/call",
            json!({"name":"magento_skills","arguments":args}),
        );
        assert_eq!(response["result"]["isError"], true, "{response}");
    }
    let unexpected = server.request(
        "tools/call",
        json!({"name":"magento_skills","arguments":{"projectPath":"another-project"}}),
    );
    assert_eq!(unexpected["error"]["code"], -32602);
    assert_eq!(fs::read_dir(project.path()).unwrap().count(), 0);
    assert_eq!(fs::read_dir(state.path()).unwrap().count(), 0);
}

#[test]
fn stdio_checks_every_skill_destination_before_writing() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let blocked = project.path().join("skills/magento-magerun");
    fs::create_dir_all(blocked.parent().unwrap()).unwrap();
    fs::write(&blocked, b"an existing file").unwrap();
    let mut server = Mcp::start(project.path(), state.path());
    server.initialize();
    let args = json!({"mode":"install","skills":["magento-inspect","magento-magerun"]});
    let response = server.call("magento_skills", args.clone());
    assert!(response.contains("parent is not a directory"), "{response}");
    assert!(!project.path().join("skills/magento-inspect").exists());

    fs::remove_file(&blocked).unwrap();
    fs::create_dir_all(blocked.join("SKILL.md")).unwrap();
    let response = server.call("magento_skills", args);
    assert!(
        response.contains("destination is not a regular file"),
        "{response}"
    );
    assert!(!project.path().join("skills/magento-inspect").exists());
}

#[cfg(unix)]
#[test]
fn stdio_rejects_symlinked_skill_destinations_even_with_overwrite() {
    use std::os::unix::fs::symlink;

    let project = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let mut server = Mcp::start(project.path(), state.path());
    server.initialize();
    let mut args = json!({"mode":"install","skills":["magento-inspect"],"agentTarget":"agents","overwrite":true});
    symlink(outside.path(), project.path().join(".agents")).unwrap();
    let response = server.call("magento_skills", args.clone());
    assert!(response.contains("symbolic links"), "{response}");

    let outside_file = outside.path().join("outside.md");
    fs::write(&outside_file, b"outside instructions").unwrap();
    let path = project
        .path()
        .join(".codex/skills/magento-inspect/SKILL.md");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    symlink(&outside_file, &path).unwrap();
    args["agentTarget"] = json!("codex");
    let response = server.call("magento_skills", args);
    assert!(response.contains("symbolic links"), "{response}");
    assert_eq!(fs::read(outside_file).unwrap(), b"outside instructions");
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 1);
}

#[cfg(unix)]
#[test]
fn stdio_reports_partial_skill_install_and_retains_successful_writes() {
    use std::os::unix::fs::PermissionsExt;

    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let unwritable = project.path().join("skills/magento-magerun");
    fs::create_dir_all(&unwritable).unwrap();
    let mut server = Mcp::start(project.path(), state.path());
    server.initialize();
    let args = json!({"mode":"install","skills":["magento-inspect","magento-magerun"]});

    fs::set_permissions(&unwritable, fs::Permissions::from_mode(0o500)).unwrap();
    let response = server.call("magento_skills", args.clone());
    fs::set_permissions(&unwritable, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        response.contains("magento-inspect: installed"),
        "{response}"
    );
    assert!(response.contains("magento-magerun: error"), "{response}");
    assert!(
        response.contains("incomplete; successful writes above were retained"),
        "{response}"
    );
    assert!(
        project
            .path()
            .join("skills/magento-inspect/SKILL.md")
            .is_file()
    );
    assert_eq!(fs::read_dir(&unwritable).unwrap().count(), 0);

    let retried = server.call("magento_skills", args);
    assert!(retried.contains("magento-inspect: unchanged"), "{retried}");
    assert!(retried.contains("magento-magerun: installed"), "{retried}");
    assert!(
        retried.contains("Skill installation result: success"),
        "{retried}"
    );
}

#[test]
fn stdio_configures_nested_checkout_and_observes_saved_changes() {
    let project = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let alpha = write_module(project.path(), "src/app/code/Case/Alpha", "Case_Alpha");
    write_module(project.path(), "src/app/code/Case/Beta", "Case_Beta");
    let mut server = Mcp::start(project.path(), state.path());
    server.initialize();

    assert_eq!(server.module("Case_")["status"], "unavailable");
    assert_eq!(
        server.json("get_magento_root_path", json!({}))["status"],
        "unconfigured"
    );
    let configured = server.json(
        "configure_magento_project",
        json!({
            "action":"configure","magentoPath":"src","enabled":true,
            "cliToolCandidates":["./bin/magento","bin/magento",r"tools\wrapper"]
        }),
    );
    assert_eq!(configured["settings"]["revision"], 1);
    assert_eq!(
        configured["settings"]["cliToolCandidates"],
        json!(["bin/magento", "tools/wrapper"])
    );
    let settings = PathBuf::from(configured["settingsFile"].as_str().unwrap());
    let before = fs::read(&settings).unwrap();
    let bad_root = server.json(
        "configure_magento_project",
        json!({"action":"configure",
        "magentoPath":outside.path(), "enabled":true}),
    );
    assert_eq!(bad_root["status"], "invalid_request");
    assert_eq!(fs::read(&settings).unwrap(), before);

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside.path(), project.path().join("escape")).unwrap();
        let bad_root = server.json(
            "configure_magento_project",
            json!({"action":"configure","magentoPath":"escape","enabled":true}),
        );
        assert_eq!(bad_root["status"], "invalid_request");
        assert_eq!(fs::read(&settings).unwrap(), before);
    }

    let opt_out = server.json(
        "configure_magento_project",
        json!({"action":"configure","excludeGeneratedFiles":false}),
    );
    assert_eq!(opt_out["status"], "ok");
    assert_eq!(opt_out["settings"]["excludeGeneratedFiles"], false);
    assert_eq!(opt_out["indexingExclusionsSupported"], true);
    let active_root = server.json("get_magento_root_path", json!({}));
    assert_eq!(
        active_root["magentoPath"],
        configured["settings"]["magentoPath"]
    );
    let missing_plugin_parameters = server.json(
        "magento_inspect",
        json!({
            "mode":"query","queryType":"plugins_for_method","parametersJson":"{\"format\":\"json\"}"
        }),
    );
    assert_eq!(missing_plugin_parameters["status"], "invalid_request");

    let first = server.inspect(json!({"moduleName":"Case_", "format":"json","limit":1}));
    assert_eq!(first["total"], 2);
    let cursor = first["nextCursor"].clone();
    assert!(cursor.is_string());

    fs::write(&alpha, "<config><module name='Case_Renamed'/></config>").unwrap();
    let changed = await_reply(
        || server.module("Case_Renamed"),
        |reply| reply["total"] == 1,
    );
    assert_eq!(changed["records"][0]["path"], "src/app/code/Case/Alpha");
    assert_eq!(server.module("Case_Alpha")["status"], "no_matches");
    let stale = server.inspect(json!({"moduleName":"Case_","format":"json","cursor":cursor}));
    assert_eq!(stale["status"], "stale_cursor");

    fs::write(&alpha, "<config><module name='Case_Renamed'></config>").unwrap();
    let partial = await_reply(
        || server.module("Case_Renamed"),
        |reply| reply["status"] == "partial",
    );
    assert_eq!(partial["total"], 0);
    assert_eq!(partial["complete"], false);
    assert_eq!(
        partial["incompleteSources"],
        json!(["src/app/code/Case/Alpha/etc/module.xml"])
    );
    assert_eq!(
        server.inspect(
            json!({"moduleName":"Case_Beta","format":"json","path":"src/app/code/Case/Beta"})
        )["status"],
        "ok"
    );

    drop(server);
    write_module(project.path(), "src/app/code/Case/Alpha", "Case_Recovered");
    let mut restarted = Mcp::start(project.path(), state.path());
    restarted.initialize();
    assert_eq!(
        restarted.json("configure_magento_project", json!({}))["settings"],
        opt_out["settings"]
    );
    assert_eq!(restarted.module("Case_Recovered")["total"], 1);
    assert_eq!(restarted.module("Case_Renamed")["status"], "no_matches");

    let mut isolated = Mcp::start(outside.path(), state.path());
    isolated.initialize();
    assert_eq!(isolated.module("Case_Recovered")["status"], "unavailable");
}

#[test]
fn stdio_handles_notifications_and_invalid_frames() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let mut server = Mcp::start(project.path(), state.path());
    server.send("{");
    assert_eq!(server.receive()["error"]["code"], -32700);
    assert_eq!(
        server.request("tools/list", json!({}))["error"]["code"],
        -32600
    );
    server.initialize();
    assert_eq!(server.request("ping", json!({}))["result"], json!({}));
    assert_eq!(
        server.request("initialize", json!({}))["error"]["code"],
        -32600
    );
    assert_eq!(
        server.request("unknown", json!({}))["error"]["code"],
        -32601
    );
    server.send(&"a".repeat(1024 * 1024));
    assert_eq!(server.receive()["error"]["code"], -32700);
    assert_eq!(server.request("ping", json!({}))["result"], json!({}));
}

mod legacy_settings {
    use super::*;
    use sha2::{Digest, Sha256};

    fn write_legacy_settings(workspace: &Path, project: &Path, settings: &Value) -> PathBuf {
        // HCE hashes the UTF-8 canonical project path, independently of the payload identity.
        let key = format!("{:x}", Sha256::digest(project.to_str().unwrap()));
        write_file(
            workspace,
            &format!("settings/{key}.json"),
            settings.to_string(),
        )
    }

    fn import(project: &Path, workspace: &Path, state: &Path) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_magento-intelligence"))
            .arg("import-legacy-settings")
            .arg("--project")
            .arg(project)
            .arg("--legacy-workspace")
            .arg(workspace)
            .arg("--state-dir")
            .arg(state)
            .output()
            .unwrap()
    }

    fn setup_preview(directory: &Path, project: &Path, state: &Path, module: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_magento-intelligence"));
        command
            .current_dir(directory)
            .arg("setup-preview")
            .arg("--project")
            .arg(project)
            .arg("--state-dir")
            .arg(state)
            .arg("--check-module")
            .arg(module);
        command
    }

    #[test]
    fn setup_preview_verifies_imported_settings_and_emits_a_working_stdio_entry() {
        let fixture = TempDir::new().unwrap();
        let directory = fixture.path().canonicalize().unwrap();
        let project = directory.join("project with spaces");
        let workspace = directory.join("legacy workspace");
        let state = directory.join("rust state");
        write_module(&project, "src/app/code/Acme/Example", "Acme_Example");
        let client_config = r#"{"mcpServers":{"magento-hce":{"command":"legacy-launcher"}}}"#;
        let client = write_file(&project, ".mcp.json", client_config);
        let legacy = write_legacy_settings(
            &workspace,
            &project,
            &json!({
                "schemaVersion":1, "projectPath":project, "enabled":true,
                "magentoPath":project.join("src"), "cliToolCandidates":["tools/php"],
                "revision":7
            }),
        );
        let original = fs::read(&legacy).unwrap();
        assert!(import(&project, &workspace, &state).status.success());
        let native = state.join("settings").join(legacy.file_name().unwrap());
        let imported = fs::read(&native).unwrap();
        assert!(!state.join("index-v1").exists());
        let output = setup_preview(
            &directory,
            Path::new("project with spaces"),
            Path::new("rust state"),
            "Acme_Example",
        )
        .output()
        .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(state.join("index-v1").is_dir());
        assert_eq!(fs::read(&legacy).unwrap(), original);
        assert_eq!(fs::read(&native).unwrap(), imported);
        assert_eq!(fs::read_to_string(client).unwrap(), client_config);
        assert!(!project.join(".codex").exists());
        assert!(!project.join(".idea").exists());

        let configuration: Value = serde_json::from_slice(&output.stdout).unwrap();
        let servers = configuration["mcpServers"].as_object().unwrap();
        assert_eq!(servers.len(), 1);
        let entry = &servers["magento-hce-preview"];
        assert_eq!(
            entry["args"],
            json!(["serve", "--project", project, "--state-dir", state])
        );
        let executable = Path::new(entry["command"].as_str().unwrap());
        assert!(executable.is_absolute());
        let args = entry["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap());
        let mut command = Command::new(executable);
        command.current_dir(&workspace).args(args);
        let mut preview = Mcp::spawn(command);
        preview.initialize();
        let result = preview.module("Acme_Example");
        assert_eq!(result["total"], 1);
        assert_eq!(result["records"][0]["path"], "src/app/code/Acme/Example");
    }

    #[test]
    fn setup_preview_requires_an_exact_current_module_declaration() {
        let checkout = TempDir::new().unwrap();
        let project = checkout.path();
        let state = TempDir::new().unwrap();
        let module = write_module(project, "src/app/code/Acme/Example", "Acme_Example");
        let mut server = Mcp::start(project, state.path());
        server.initialize();
        assert_eq!(server.configure()["successful"], true);
        assert_eq!(server.module("Acme_Example")["total"], 1);
        drop(server);
        fs::write(
            &module,
            "<config><module name='Acme_ExampleExtra'/></config>",
        )
        .unwrap();

        let output = setup_preview(project, project, state.path(), "Acme_Example")
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains("No exact module declaration"), "{error}");
        assert!(error.contains("Acme_Example"), "{error}");

        let retry = setup_preview(project, project, state.path(), "Acme_ExampleExtra")
            .output()
            .unwrap();
        assert!(
            retry.status.success(),
            "{}",
            String::from_utf8_lossy(&retry.stderr)
        );
        assert!(serde_json::from_slice::<Value>(&retry.stdout).is_ok());
    }

    #[test]
    fn setup_preview_rejects_disabled_or_unavailable_roots() {
        let checkout = TempDir::new().unwrap();
        let project = checkout.path();
        let state = TempDir::new().unwrap();
        write_module(project, "src/app/code/Acme/Example", "Acme_Example");

        let check_failure = |message: &str| {
            let output = setup_preview(project, project, state.path(), "Acme_Example")
                .output()
                .unwrap();
            assert!(!output.status.success());
            assert!(output.stdout.is_empty());
            let error = String::from_utf8_lossy(&output.stderr);
            assert!(error.contains(message), "{error}");
            assert!(!state.path().join("index-v1").exists());
        };
        check_failure("Magento integration is disabled");

        let mut server = Mcp::start(project, state.path());
        server.initialize();
        assert_eq!(server.configure()["successful"], true);
        drop(server);
        fs::remove_dir_all(project.join("src")).unwrap();
        check_failure("Magento root must be an existing directory inside this project");
    }

    #[test]
    fn imports_nested_settings_and_reopens_them_over_stdio() {
        let checkout = TempDir::new().unwrap();
        let project = checkout.path().canonicalize().unwrap();
        let workspace = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        write_module(&project, "src/app/code/Acme/Example", "Acme_Example");
        let legacy = json!({
            "schemaVersion":1, "projectPath":project, "enabled":true,
            "magentoPath":project.join("src"), "cliToolCandidates":["bin/magento","tools/php"],
            "revision":7
        });
        let source = write_legacy_settings(workspace.path(), &project, &legacy);
        let original = fs::read(&source).unwrap();

        let mut server = Mcp::start(&project, state.path());
        server.initialize();
        let before = server.json("configure_magento_project", json!({}));
        let destination = PathBuf::from(before["settingsFile"].as_str().unwrap());
        assert_eq!(before["settings"]["enabled"], false);
        assert!(!destination.exists());

        let output = import(&project, workspace.path(), state.path());
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(fs::read(&source).unwrap(), original);
        assert!(!state.path().join("index-v1").exists());
        drop(server);

        let mut restarted = Mcp::start(&project, state.path());
        restarted.initialize();
        let status = restarted.json("configure_magento_project", json!({}));
        for (key, value) in legacy.as_object().unwrap() {
            assert_eq!(status["settings"][key], *value, "{key}");
        }
        assert_eq!(status["configurationWritten"], false);
        assert_eq!(status["settings"]["excludeGeneratedFiles"], true);
        let root = restarted.json("get_magento_root_path", json!({}));
        assert_eq!(root["magentoPath"], legacy["magentoPath"]);
        assert_eq!(root["enabled"], true);
        assert_eq!(restarted.module("Acme_Example")["total"], 1);

        let updated = restarted.json(
            "configure_magento_project",
            json!({
                "action":"configure", "enabled":false, "cliToolCandidates":["bin/php"]
            }),
        );
        assert_eq!(updated["settings"]["revision"], 8);
        let native = fs::read(&destination).unwrap();
        let retry = import(&project, workspace.path(), state.path());
        assert!(!retry.status.success());
        assert!(String::from_utf8_lossy(&retry.stderr).contains("already exist"));
        assert_eq!(fs::read(&destination).unwrap(), native);
    }

    #[test]
    fn imports_disabled_settings_without_a_magento_root() {
        let checkout = TempDir::new().unwrap();
        let project = checkout.path().canonicalize().unwrap();
        let workspace = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        write_legacy_settings(
            workspace.path(),
            &project,
            &json!({
                "schemaVersion":1, "projectPath":project, "enabled":false,
                "magentoPath":null, "cliToolCandidates":[], "revision":3
            }),
        );

        let output = import(&project, workspace.path(), state.path());
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut server = Mcp::start(&project, state.path());
        server.initialize();
        let status = server.json("configure_magento_project", json!({}));
        assert_eq!(status["settings"]["enabled"], false);
        assert_eq!(status["settings"]["magentoPath"], Value::Null);
        assert_eq!(status["settings"]["cliToolCandidates"], json!([]));
        assert_eq!(status["settings"]["revision"], 3);
    }

    #[test]
    fn preserves_a_missing_disabled_root_until_reenabled() {
        let checkout = TempDir::new().unwrap();
        let project = checkout.path().canonicalize().unwrap();
        let workspace = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.join("apps/shop/src");
        write_module(&root, "app/code/Acme/Example", "Acme_Example");
        write_legacy_settings(
            workspace.path(),
            &project,
            &json!({
                "schemaVersion":1, "projectPath":project, "enabled":false,
                "magentoPath":root, "cliToolCandidates":["tools/php"], "revision":4
            }),
        );
        let moved = project.join("renamed-apps");
        fs::rename(project.join("apps"), &moved).unwrap();

        let output = import(&project, workspace.path(), state.path());
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut server = Mcp::start(&project, state.path());
        server.initialize();
        let status = server.json("configure_magento_project", json!({}));
        assert_eq!(status["settings"]["enabled"], false);
        assert_eq!(status["settings"]["magentoPath"], json!(root));
        assert_eq!(
            status["settings"]["cliToolCandidates"],
            json!(["tools/php"])
        );
        let enable = json!({"action":"configure","enabled":true});
        let rejected = server.json("configure_magento_project", enable.clone());
        assert_eq!(rejected["status"], "invalid_request");
        assert!(
            rejected["message"]
                .as_str()
                .unwrap()
                .contains("existing directory")
        );
        assert_eq!(server.json("configure_magento_project", json!({})), status);

        fs::rename(&moved, project.join("apps")).unwrap();
        let enabled = server.json("configure_magento_project", enable);
        assert_eq!(enabled["settings"]["enabled"], true);
        assert_eq!(enabled["settings"]["magentoPath"], json!(root));
        assert_eq!(server.module("Acme_Example")["total"], 1);
    }

    #[test]
    fn rejects_disabled_roots_that_leave_the_checkout() {
        let checkout = TempDir::new().unwrap();
        let project = checkout.path().canonicalize().unwrap();
        let outside = TempDir::new().unwrap();
        let workspace = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path().join("gone"), project.join("escape")).unwrap();
        for root in [
            outside.path().join("src"),
            project.join("../gone/src"),
            #[cfg(unix)]
            project.join("escape/src"),
        ] {
            write_legacy_settings(
                workspace.path(),
                &project,
                &json!({
                    "schemaVersion":1, "projectPath":project, "enabled":false,
                    "magentoPath":root, "cliToolCandidates":["tools/php"], "revision":4
                }),
            );
            let output = import(&project, workspace.path(), state.path());
            assert!(!output.status.success(), "{}", root.display());
            assert!(String::from_utf8_lossy(&output.stderr).contains("inside this project"));
            assert!(!state.path().join("settings").exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn preserves_legacy_wrappers_with_missing_in_project_targets() {
        use std::os::unix::fs::symlink;

        let checkout = TempDir::new().unwrap();
        let project = checkout.path().canonicalize().unwrap();
        let workspace = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        write_module(&project, "src/app/code/Acme/Example", "Acme_Example");
        let php = write_file(&project, "tools/php", "");
        fs::create_dir(project.join("bin")).unwrap();
        symlink("../tools/php", project.join("bin/php")).unwrap();
        symlink("missing-tools", project.join("wrappers")).unwrap();
        let legacy = json!({
            "schemaVersion":1, "projectPath":project, "enabled":true,
            "magentoPath":project.join("src"),
            "cliToolCandidates":["bin/php","wrappers/composer","bin/magento"], "revision":4
        });
        write_legacy_settings(workspace.path(), &project, &legacy);
        fs::remove_file(php).unwrap();

        let output = import(&project, workspace.path(), state.path());
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut server = Mcp::start(&project, state.path());
        server.initialize();
        let status = server.json("configure_magento_project", json!({}));
        assert_eq!(
            status["settings"]["cliToolCandidates"],
            legacy["cliToolCandidates"]
        );
        assert_eq!(status["settings"]["magentoPath"], legacy["magentoPath"]);
        assert_eq!(server.module("Acme_Example")["total"], 1);

        let mut candidates = status["settings"]["cliToolCandidates"]
            .as_array()
            .unwrap()
            .clone();
        candidates.push(json!("bin/composer"));
        let edited = server.json(
            "configure_magento_project",
            json!({
                "action":"configure", "cliToolCandidates":candidates
            }),
        );
        assert_eq!(edited["status"], "ok", "{edited}");
        assert_eq!(edited["settings"]["cliToolCandidates"], json!(candidates));

        let outside = TempDir::new().unwrap();
        let wrapper = project.join("bin/php");
        fs::remove_file(&wrapper).unwrap();
        symlink(outside.path().join("missing/php"), &wrapper).unwrap();
        candidates.push(json!("bin/console"));
        let rejected = server.json(
            "configure_magento_project",
            json!({
                "action":"configure", "cliToolCandidates":candidates
            }),
        );
        assert_eq!(rejected["status"], "invalid_request", "{rejected}");
        assert!(
            rejected["message"]
                .as_str()
                .unwrap()
                .contains("inside the project")
        );
        let current = server.json("configure_magento_project", json!({}));
        assert_eq!(current["settings"], edited["settings"]);
    }

    #[cfg(unix)]
    #[test]
    fn imports_unicode_wrapper_paths_over_1024_bytes_when_supported() {
        let checkout = TempDir::new().unwrap();
        let project = checkout.path().canonicalize().unwrap();
        let workspace = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let wrapper = format!("{}/php", vec!["界".repeat(36); 10].join("/"));
        assert!(wrapper.len() > 1024);
        let path = project.join(&wrapper);
        let created =
            fs::create_dir_all(path.parent().unwrap()).and_then(|()| fs::write(&path, ""));
        match created {
            Err(error) if error.raw_os_error() == Some(libc::ENAMETOOLONG) => {
                eprintln!(
                    "Skipping the long wrapper fixture because the filesystem rejected its path length"
                );
                return;
            }
            result => result.unwrap(),
        }

        let legacy = json!({
            "schemaVersion":1, "projectPath":project, "enabled":true,
            "magentoPath":project, "cliToolCandidates":[wrapper], "revision":4
        });
        write_legacy_settings(workspace.path(), &project, &legacy);
        let output = import(&project, workspace.path(), state.path());
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut server = Mcp::start(&project, state.path());
        server.initialize();
        let status = server.json("configure_magento_project", json!({}));
        assert_eq!(
            status["settings"]["cliToolCandidates"],
            legacy["cliToolCandidates"]
        );
        let mut candidates = status["settings"]["cliToolCandidates"]
            .as_array()
            .unwrap()
            .clone();
        candidates.push(json!("bin/composer"));
        let edited = server.json(
            "configure_magento_project",
            json!({
                "action":"configure", "cliToolCandidates":candidates
            }),
        );
        assert_eq!(edited["status"], "ok", "{edited}");
        assert_eq!(edited["settings"]["cliToolCandidates"], json!(candidates));

        candidates.push(json!(format!("{wrapper}-new")));
        let rejected = server.json(
            "configure_magento_project",
            json!({
                "action":"configure", "cliToolCandidates":candidates
            }),
        );
        assert_eq!(rejected["status"], "invalid_request", "{rejected}");
        let current = server.json("configure_magento_project", json!({}));
        assert_eq!(current["settings"], edited["settings"]);
    }

    #[test]
    fn rejects_invalid_legacy_settings_before_writing_native_state() {
        let checkout = TempDir::new().unwrap();
        let project = checkout.path().canonicalize().unwrap();
        let outside = TempDir::new().unwrap();
        let workspace = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let valid = json!({
            "schemaVersion":1, "projectPath":project, "enabled":true,
            "magentoPath":project, "cliToolCandidates":["bin/magento"], "revision":7
        });
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(outside.path(), project.join("escape")).unwrap();
            symlink(
                outside.path().join("missing"),
                project.join("escape-missing"),
            )
            .unwrap();
        }
        let cases = [
            ("schemaVersion", json!(2), "schema version"),
            ("projectPath", json!(outside.path()), "project identity"),
            ("revision", json!(i64::MAX), "revision"),
            ("magentoPath", Value::Null, "magentoPath is required"),
            (
                "magentoPath",
                json!(project.join("missing")),
                "existing directory",
            ),
            #[cfg(unix)]
            (
                "magentoPath",
                json!(project.join("escape")),
                "inside this project",
            ),
            (
                "cliToolCandidates",
                json!(["../outside/php"]),
                "parent traversal",
            ),
            #[cfg(unix)]
            (
                "cliToolCandidates",
                json!(["escape/php"]),
                "inside the project",
            ),
            #[cfg(unix)]
            (
                "cliToolCandidates",
                json!(["escape-missing"]),
                "inside the project",
            ),
            #[cfg(unix)]
            (
                "cliToolCandidates",
                json!(["escape-missing/php"]),
                "inside the project",
            ),
            #[cfg(unix)]
            (
                "cliToolCandidates",
                json!(["escape-missing/"]),
                "inside the project",
            ),
        ];
        for (key, value, message) in cases {
            let mut invalid = valid.clone();
            invalid[key] = value;
            write_legacy_settings(workspace.path(), &project, &invalid);
            let output = import(&project, workspace.path(), state.path());
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{key}: {invalid}");
            assert!(stderr.contains(message), "{key}: {stderr}");
            assert!(!state.path().join("settings").exists());
        }
    }
}

#[cfg(unix)]
mod magerun {
    use super::*;

    const TOOL: &str = "magento_magerun";
    const CATALOGUE: &str = r#"{"application":{"name":"n98-magerun2","version":"9.1.0"},"commands":[{"name":"sys:info","description":"System information","usage":["info","sys:info","info","with arguments"]},{"name":"cache:list","description":"List caches"},{"name":"_complete","hidden":true},{"name":"mcp:server:start"}]}"#;
    const LAUNCHER: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> probes
case "$1/$3" in
  test/bin/n98-magerun2.phar) exit 0 ;;
  php/--version) printf 'n98-magerun2 9.1.0\n' ;;
  php/list) printf '%s\n' 'CATALOGUE' ;;
  php/help) printf '{"name":"%s","definition":{"options":{"include":{},"--exclude":{}}}}\n' "$4" ;;
  *) exit 99 ;;
esac
"#;

    fn start(project: &TempDir, state: &TempDir, path: Option<&Path>) -> Mcp {
        fs::create_dir_all(project.path().join("src")).unwrap();
        let mut server =
            Mcp::start_with_path(project.path(), state.path(), path.map(Path::as_os_str));
        server.initialize();
        assert_eq!(server.configure()["status"], "ok");
        server
    }

    fn docker(project: &Path) {
        write_file(project, "compose.yaml", "services: {}\n");
        write_executable(
            project,
            "bin/magerun2",
            "#!/bin/sh\nexec bin/cli php bin/n98-magerun2.phar \"$@\"\n",
        );
        write_file(project, "src/bin/n98-magerun2", "<?php");
        write_executable(
            project,
            "bin/clinotty",
            &LAUNCHER.replace("CATALOGUE", CATALOGUE),
        );
    }

    #[test]
    fn metadata_pagination_aliases_and_config_share_verified_runtime() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        docker(project.path());
        let mut server = start(&project, &state, None);
        let help = server.json(TOOL, json!({"mode":"help"}));
        assert!(help.to_string().contains("command_help"));
        let status = server.json(TOOL, json!({}));
        assert_eq!(status["status"], "detected");
        assert_eq!(status["invocation"]["runtime"], "docker_wrapper");
        assert_eq!(status["searchRoots"], json!([".", "src"]));
        assert_eq!(status["selected"]["identityVerified"], false);
        assert!(
            status["alternatives"][0]["path"]
                .as_str()
                .unwrap()
                .ends_with("src/bin/n98-magerun2")
        );
        let log = project.path().join("probes");
        assert!(!log.exists());
        let invalid = server.json(TOOL, json!({"mode":"command_help","command":"sys:info; x"}));
        assert_eq!(invalid["status"], "invalid_request");
        assert!(!log.exists());

        let page = server.json(TOOL, json!({"mode":"commands","limit":1,"offset":1}));
        assert_eq!(page["status"], "ok", "{page}");
        assert_eq!(page["total"], 3);
        assert_eq!(page["nextOffset"], 2);
        assert_eq!(page["commands"][0]["name"], "mcp:server:start");
        assert_eq!(page["selected"]["identityVerified"], true);
        assert_eq!(page["metadata"]["expiresAfterSeconds"], 300);
        let filtered = server.json(TOOL, json!({"mode":"commands","search":"INFO"}));
        assert_eq!(filtered["cached"], true);
        assert_eq!(
            filtered["commands"],
            json!([{"name":"sys:info","description":"System information","aliases":["info"]}])
        );
        let command = server.json(TOOL, json!({"mode":"command_help","command":"info"}));
        assert_eq!(command["command"]["name"], "sys:info");
        let known = server.json(TOOL, json!({"mode":"command_help","command":"sys:info"}));
        assert_eq!(known["command"], command["command"]);
        let unknown = server.json(TOOL, json!({"mode":"command_help","command":"missing"}));
        assert_eq!(unknown["status"], "unknown_command");
        let config = server.json(
            TOOL,
            json!({"mode":"mcp_config","include":"sys:* @readonly","exclude":"cache:*"}),
        );
        assert_eq!(config["serverStarted"], false);
        assert_eq!(config["configurationWritten"], false);
        let entry = &config["configuration"]["mcpServers"]["magento-magerun2"];
        assert_eq!(
            entry["args"],
            json!([
                "php",
                "bin/n98-magerun2.phar",
                "mcp:server:start",
                "--no-ansi",
                "--no-interaction",
                "--include=sys:* @readonly",
                "--exclude=cache:*"
            ])
        );
        assert_eq!(
            entry["cwd"],
            project.path().canonicalize().unwrap().to_str().unwrap()
        );
        assert_eq!(entry["env"], json!({"NO_COLOR":"1"}));
        let inferred = server.json(TOOL, json!({"mode":"mcp_config"}));
        assert_eq!(
            inferred
                .pointer("/configuration/mcpServers/magento-magerun2/args/5")
                .unwrap(),
            "--include=sys:info cache:list"
        );
        let probes = fs::read_to_string(&log).unwrap();
        assert_eq!(
            probes.lines().collect::<Vec<_>>(),
            [
                "test -f bin/n98-magerun2.phar",
                "php bin/n98-magerun2.phar --version --no-ansi --no-interaction",
                "php bin/n98-magerun2.phar list --format=json --no-ansi --no-interaction",
                "php bin/n98-magerun2.phar help sys:info --format=json --no-ansi --no-interaction",
                "php bin/n98-magerun2.phar help mcp:server:start --format=json --no-ansi --no-interaction",
            ]
        );
        assert_eq!(server.json(TOOL, json!({}))["status"], "cached");
        write_file(project.path(), "src/composer.lock", "{}");
        assert_eq!(server.json(TOOL, json!({}))["status"], "detected");
        assert_eq!(fs::read_to_string(&log).unwrap(), probes);
        assert_eq!(
            server.json(TOOL, json!({"mode":"commands"}))["cached"],
            false
        );
        assert_eq!(
            server.json(TOOL, json!({"refresh":true}))["status"],
            "detected"
        );
        assert_eq!(
            server.json(TOOL, json!({"mode":"commands","refresh":true}))["cached"],
            false
        );
    }

    #[test]
    fn ddev_probes_only_running_projects_using_discovered_cwd() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let path = TempDir::new().unwrap();
        write_file(
            project.path(),
            ".ddev/config.yaml",
            "name: shop\nworking_dir: {web: /var/www/store}\n",
        );
        write_file(project.path(), "runtime", "stopped");
        write_executable(
            path.path(),
            "ddev",
            &r#"#!/bin/sh
case "$1" in
  describe)
    printf '%s\n' "$*" >> preflight
    read -r status < runtime
    printf 'notice\n{"raw":{"status":"%s","password":"PRIVATE"}}\n' "$status"
    ;;
  exec)
    printf '%s\n' "$*" >> exec_log
    case "$8" in
      --version) printf 'n98-magerun2 Dev\n' ;;
      list) printf '%s\n' 'CATALOGUE' ;;
      *) exit 99 ;;
    esac
    ;;
  *) exit 99 ;;
esac
"#
            .replace("CATALOGUE", CATALOGUE),
        );
        let mut server = start(&project, &state, Some(path.path()));
        let status = server.json(TOOL, json!({}));
        assert_eq!(status["status"], "detected");
        assert_eq!(
            &status["invocation"]["argv"].as_array().unwrap()[1..],
            json!([
                "exec",
                "--raw",
                "--service=web",
                "--project=shop",
                "--dir=/var/www/store",
                "--",
                "magerun2"
            ])
            .as_array()
            .unwrap()
        );
        assert!(!project.path().join("preflight").exists());
        let stopped = server.json(TOOL, json!({"mode":"commands"}));
        assert_eq!(stopped["status"], "environment_not_running");
        assert!(!stopped.to_string().contains("PRIVATE"));
        assert!(!project.path().join("src/exec_log").exists());
        write_file(project.path(), "runtime", "running");
        let running = server.json(TOOL, json!({"mode":"commands"}));
        assert_eq!(running["status"], "ok", "{running}");
        assert_eq!(
            fs::read_to_string(project.path().join("preflight"))
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            ["describe --skip-hooks --json-output shop"; 2]
        );
        assert_eq!(
            fs::read_to_string(project.path().join("src/exec_log"))
                .unwrap()
                .lines()
                .count(),
            2
        );
    }

    #[test]
    fn ddev_describe_failure_and_missing_installation_stay_on_selected_runtime() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let path = TempDir::new().unwrap();
        write_file(project.path(), ".ddev/config.yaml", "name: shop\n");
        let mut server = start(&project, &state, Some(path.path()));
        let requests = json!({"mode":"commands"});
        write_executable(
            path.path(),
            "ddev",
            "#!/bin/sh\ncase \"$1\" in\n  describe) printf 'unknown flag: --skip-hooks' >&2; exit 1 ;;\n  *) printf unexpected > unexpected ;;\nesac\n",
        );
        assert_eq!(
            server.json(TOOL, requests.clone())["status"],
            "runtime_unavailable"
        );
        assert!(!project.path().join("src/unexpected").exists());
        write_executable(
            path.path(),
            "ddev",
            r#"#!/bin/sh
case "$1" in
  describe) printf '{"raw":{"status":"running"}}\n' ;;
  exec) exit 127 ;;
esac
"#,
        );
        assert_eq!(
            server.json(TOOL, requests)["status"],
            "missing_installation"
        );
    }

    #[test]
    fn unsupported_wrapper_wins_over_ddev_and_is_never_run() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        write_executable(
            project.path(),
            "src/bin/magerun2",
            "#!/bin/sh\nprintf bad > executed\n",
        );
        write_file(project.path(), ".ddev/config.yaml", "name: shop\n");
        let mut server = start(&project, &state, Some(state.path()));
        let unsupported = server.json(TOOL, json!({"mode":"commands"}));
        assert_eq!(unsupported["status"], "unsupported_wrapper");
        assert_eq!(unsupported["alternatives"][0]["runtime"], "ddev");
        assert!(!project.path().join("src/executed").exists());
        fs::remove_file(project.path().join("src/bin/magerun2")).unwrap();
        assert_eq!(
            server.json(TOOL, json!({"mode":"status"}))["status"],
            "missing_launcher"
        );
    }

    #[test]
    fn local_forwarding_probes_use_php_and_validate_metadata() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let path = TempDir::new().unwrap();
        write_file(
            project.path(),
            "src/bin/magerun",
            "#!/bin/sh\nexec php vendor/bin/magerun \"$@\"\n",
        );
        let target = write_file(project.path(), "src/vendor/bin/magerun", "<?php");
        let script = r#"#!/bin/sh
printf '%s\n' "$*" >> probes
case "$3" in
  --version) printf '%s\n' 'VERSION' ;;
  list) printf '%s\n' 'CATALOGUE' ;;
  help) printf '%s\n' 'DEFINITION' ;;
  *) exit 99 ;;
esac
"#;
        let install = |version, catalogue, definition| {
            write_executable(
                path.path(),
                "php",
                &script
                    .replace("VERSION", version)
                    .replace("CATALOGUE", catalogue)
                    .replace("DEFINITION", definition),
            );
        };
        install("n98-magerun 1.0", CATALOGUE, "{}");
        let mut server = start(&project, &state, Some(path.path()));
        let status = server.json(TOOL, json!({}));
        assert_eq!(status["selected"]["family"], "unverified_alias");
        assert_eq!(status["invocation"]["argv"][0], "php");
        assert_eq!(
            status["invocation"]["argv"][1],
            target.canonicalize().unwrap().to_str().unwrap()
        );
        let log = project.path().join("src/probes");
        let commands = json!({"mode":"commands"});
        assert_eq!(
            server.json(TOOL, commands.clone())["status"],
            "incompatible_tool"
        );
        assert_eq!(fs::read_to_string(&log).unwrap().lines().count(), 1);
        for bad in [
            r#"noise {"commands":[{"name":"sys:info"}]}"#,
            r#"{"commands":[{"name":"--version"}]}"#,
            r#"{"commands":[]}"#,
            r#"{"commands":[{"name":5}]}"#,
        ] {
            install("n98-magerun2-dev", bad, "{}");
            assert_eq!(
                server.json(TOOL, commands.clone())["status"],
                "invalid_output"
            );
            assert_eq!(server.json(TOOL, json!({}))["status"], "detected");
        }
        let no_native = r#"{"commands":[{"name":"sys:info"}]}"#;
        install("n98-magerun2-dev", no_native, "misleading");
        assert_eq!(
            server.json(TOOL, json!({"mode":"mcp_config"}))["status"],
            "native_mcp_unavailable"
        );
        assert_eq!(
            server.json(TOOL, json!({"mode":"command_help","command":"sys:info"}))["status"],
            "invalid_output"
        );
        assert_eq!(server.json(TOOL, json!({}))["status"], "detected");
        install(
            "n98-magerun2",
            CATALOGUE,
            r#"{"name":"mcp:server:start","definition":{"options":{"include":{}}}}"#,
        );
        assert_eq!(
            server.json(TOOL, json!({"mode":"mcp_config","exclude":"cache:*"}))["status"],
            "native_mcp_filtering_unavailable"
        );
        fs::remove_file(path.path().join("php")).unwrap();
        assert_eq!(server.json(TOOL, commands)["status"], "missing_launcher");
    }

    #[test]
    fn docker_preflight_failures_do_not_fall_back_to_nested_magerun() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        docker(project.path());
        let launcher = "bin/clinotty";
        let arguments = json!({"mode":"commands"});
        let mut server = start(&project, &state, None);
        for (script, status) in [
            ("exit 1", "missing_installation"),
            ("printf unavailable >&2; exit 1", "runtime_unavailable"),
        ] {
            write_executable(
                project.path(),
                launcher,
                &format!(
                    "#!/bin/sh\n[ \"$1\" = test ] || printf unexpected > unexpected\n{script}\n"
                ),
            );
            assert_eq!(server.json(TOOL, arguments.clone())["status"], status);
            assert!(!project.path().join("unexpected").exists());
        }
        fs::remove_file(project.path().join(launcher)).unwrap();
        assert_eq!(server.json(TOOL, arguments)["status"], "missing_launcher");
    }

    #[test]
    fn validates_request_and_handles_absent_or_invalid_environment() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let mut server = Mcp::start(project.path(), state.path());
        server.initialize();
        assert_eq!(server.json(TOOL, json!({"mode":"help"}))["tool"], TOOL);
        assert_eq!(server.json(TOOL, json!({}))["status"], "disabled");
        fs::create_dir(project.path().join("src")).unwrap();
        assert_eq!(server.configure()["status"], "ok");
        for args in [
            json!({"mode":"x"}),
            json!({"offset":-1}),
            json!({"limit":101}),
            json!({"search":"x".repeat(201)}),
            json!({"exclude":"sys:*; pwd"}),
        ] {
            assert_eq!(server.json(TOOL, args)["status"], "invalid_request");
        }
        let absent = server.json(TOOL, json!({}));
        assert_eq!(absent["status"], "not_found");
        assert!(absent["selected"].is_null());
        write_file(
            project.path(),
            ".ddev/config.yaml",
            "working_dir: {web: true}",
        );
        assert_eq!(
            server.json(TOOL, json!({}))["status"],
            "invalid_configuration"
        );
    }

    #[test]
    fn cancelling_a_probe_keeps_the_stdio_session_alive() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let (mut server, pid) = start_slow_probe(&project, &state);
        cancel_probe(&mut server);
        assert_probe_cancelled(&mut server, project.path(), pid);
        assert_eq!(server.json(TOOL, json!({}))["status"], "detected");
    }

    #[test]
    fn cancellation_reaches_the_active_probe_when_the_request_queue_is_full() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let (mut server, pid) = start_slow_probe(&project, &state);
        for id in 1..=17 {
            server.send(&json!({"jsonrpc":"2.0","id":id,"method":"ping"}).to_string());
        }
        cancel_probe(&mut server);
        assert_probe_cancelled(&mut server, project.path(), pid);
        for id in 1..=16 {
            let response = server.receive();
            assert_eq!(response["id"], id);
            assert_eq!(response["result"], json!({}));
        }
        let rejected = server.receive();
        assert_eq!(rejected["id"], 17);
        assert_eq!(rejected["error"]["code"], -32000);
        assert_eq!(server.json(TOOL, json!({}))["status"], "detected");
    }

    #[test]
    fn stdin_eof_cancels_the_active_probe_and_discards_queued_requests() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let (mut server, pid) = start_slow_probe(&project, &state);
        for id in 1..=17 {
            server.send(&json!({"jsonrpc":"2.0","id":id,"method":"ping"}).to_string());
        }
        drop(server.input.take());
        assert_probe_cancelled(&mut server, project.path(), pid);
        let mut line = String::new();
        assert_eq!(server.output.read_line(&mut line).unwrap(), 0, "{line}");
        assert!(server.child.wait().unwrap().success());
    }

    #[test]
    fn exhausting_the_overload_reply_buffer_stops_the_session_and_reaps_the_probe() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let (mut server, pid) = start_slow_probe(&project, &state);
        for id in 1..=33 {
            server.send(&json!({"jsonrpc":"2.0","id":id,"method":"ping"}).to_string());
        }
        assert_probe_cancelled(&mut server, project.path(), pid);
        let mut line = String::new();
        assert_eq!(server.output.read_line(&mut line).unwrap(), 0, "{line}");
        assert!(!server.child.wait().unwrap().success());
    }

    fn start_slow_probe(project: &TempDir, state: &TempDir) -> (Mcp, libc::pid_t) {
        docker(project.path());
        write_executable(
            project.path(),
            "bin/clinotty",
            &r#"#!/bin/sh
case "$1/$3" in
  test/bin/n98-magerun2.phar) exit 0 ;;
  php/--version)
    printf '%s\n' "$$" > started
    /bin/sleep 5
    printf 'n98-magerun2 9.1.0\n'
    ;;
  php/list)
    printf 'list\n' > next-probe
    printf '%s\n' 'CATALOGUE'
    ;;
  *) exit 99 ;;
esac
"#
            .replace("CATALOGUE", CATALOGUE),
        );
        let mut server = start(project, state, None);
        server.send(&json!({"jsonrpc":"2.0","id":"probe","method":"tools/call","params":{"name":TOOL,"arguments":{"mode":"commands"}}}).to_string());
        let deadline = Instant::now() + Duration::from_secs(3);
        let pid = loop {
            if let Some(pid) = fs::read_to_string(project.path().join("started"))
                .ok()
                .and_then(|text| text.trim().parse::<libc::pid_t>().ok())
            {
                break pid;
            }
            assert!(Instant::now() < deadline, "probe never started");
            thread::sleep(Duration::from_millis(10));
        };
        (server, pid)
    }

    fn cancel_probe(server: &mut Mcp) {
        server.send(r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"probe"}}"#);
    }

    fn assert_probe_cancelled(server: &mut Mcp, project: &Path, pid: libc::pid_t) {
        let reply = server.receive();
        assert_eq!(reply["id"], "probe");
        assert_eq!(
            serde_json::from_str::<Value>(text(&reply)).unwrap()["status"],
            "cancelled"
        );
        assert!(!project.join("next-probe").exists());
        // A signal of zero only checks whether the launcher still exists.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }
}

#[cfg(unix)]
mod maintenance {
    use super::*;

    const TOOL: &str = "magento_maintenance";

    fn setup(project: &TempDir, state: &TempDir, path: Option<&Path>) -> Mcp {
        fs::create_dir_all(project.path().join("src")).unwrap();
        let mut server =
            Mcp::start_with_path(project.path(), state.path(), path.map(Path::as_os_str));
        server.initialize();
        assert_eq!(server.configure()["status"], "ok");
        server
    }

    #[test]
    fn replays_the_maintenance_contract_with_the_selected_container() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let mut server = setup(&project, &state, None);
        write_file(project.path(), "compose.yaml", "services: {}\n");
        write_executable(
            project.path(),
            "bin/magento",
            "#!/bin/sh\nbin/cli bin/magento \"$@\"\n",
        );
        write_executable(
            project.path(),
            "bin/clinotty",
            include_str!("fixtures/maintenance/launcher.py"),
        );
        write_file(
            project.path(),
            "src/composer.lock",
            r#"{"packages":[],"packages-dev":[]}"#,
        );
        let cases: Vec<Value> =
            serde_json::from_str(include_str!("fixtures/maintenance/cases.json")).unwrap();
        for case in cases {
            if let Some(files) = case["files"].as_object() {
                for (file, contents) in files {
                    write_file(
                        &project.path().join("src"),
                        file,
                        contents.as_str().unwrap(),
                    );
                }
            }
            write_file(
                project.path(),
                "observation.json",
                case["observation"].to_string(),
            );
            let log = write_file(project.path(), "probe-log", "");
            let reply = server.json(TOOL, case["args"].clone());
            let name = &case["name"];
            assert_eq!(reply["status"], "ok", "{name}: {reply}");
            assert!(
                reply["environment"]
                    .as_str()
                    .unwrap()
                    .starts_with("project_wrapper @")
            );
            let mut actual = reply["findings"]
                .as_array()
                .unwrap()
                .iter()
                .collect::<Vec<_>>();
            for expected in case["expected"].as_array().unwrap() {
                let position = actual
                    .iter()
                    .position(|finding| {
                        expected
                            .as_object()
                            .unwrap()
                            .iter()
                            .filter(|(key, _)| *key != "argvTail")
                            .all(|(key, value)| &finding[key] == value)
                    })
                    .unwrap_or_else(|| panic!("{name}: expected {expected} in {reply}"));
                let finding = actual.remove(position);
                for key in [
                    "checkId",
                    "environment",
                    "complete",
                    "evidence",
                    "nextAction",
                    "item",
                ] {
                    assert!(finding.get(key).is_some(), "{name}: {finding}");
                }
                if let Some(tail) = expected["argvTail"].as_array() {
                    let argv = finding["suggestedCommand"]["argv"].as_array().unwrap();
                    assert!(argv.ends_with(tail), "{name}: {argv:?}");
                }
                if matches!(finding["status"].as_str(), Some("unknown" | "clear")) {
                    assert!(
                        finding.get("suggestedCommand").is_none(),
                        "{name}: {finding}"
                    );
                }
            }
            assert!(actual.is_empty(), "{name}: {actual:?}");
            let probes = fs::read_to_string(log).unwrap();
            assert!(
                !probes.contains("\"install\"")
                    && !probes.contains("\"apply\"")
                    && !probes.contains("\"setup:upgrade\"")
                    && !probes.contains("\"cache:clean\"")
            );
            if case["args"]["mode"] == "check" {
                assert!(probes.is_empty(), "{name}: {probes}");
            }
        }
        assert!(!state.path().join("index-v1").exists());
    }

    #[test]
    fn default_check_accepts_deletions_and_never_uses_an_unrecognized_wrapper() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let mut server = setup(&project, &state, Some(state.path()));
        write_executable(
            project.path(),
            "src/bin/magento",
            "#!/bin/sh\nprintf unexpected > unexpected\n",
        );
        let read = server.json(
            TOOL,
            json!({"changedFiles":["app/code/Acme/News/view/frontend/layout/deleted.xml"]}),
        );
        assert_eq!(read["scope"], "file_evidence");
        assert_eq!(read["mode"], "check");
        let rows = read["findings"].as_array().unwrap();
        for cache in ["layout", "full_page"] {
            assert!(
                rows.iter()
                    .any(|row| row["item"] == cache && row["reasonId"] == "source_cache_type")
            );
        }
        let verify = server.json(TOOL, json!({"mode":"verify","checkIds":["cache_clean"]}));
        assert_eq!(verify["findings"][0]["reasonId"], "runtime_unavailable");
        assert!(!project.path().join("src/unexpected").exists());
        for args in [
            json!({"changedFiles":["../composer.json"]}),
            json!({"changedFiles":["C:/src/composer.lock"]}),
            json!({"newlyEnabledModules":["../invalid"]}),
            json!({"devMode":"off"}),
            json!({"checkIds":["cache:clean"]}),
        ] {
            assert_eq!(server.json(TOOL, args)["status"], "invalid_request");
        }
    }

    #[test]
    fn ddev_verification_uses_the_shared_working_directory_and_requires_running_state() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let path = TempDir::new().unwrap();
        write_file(
            project.path(),
            ".ddev/config.yaml",
            "name: shop\nworking_dir: {web: /var/www/store}\n",
        );
        write_file(project.path(), "ddev-state", "stopped\n");
        write_executable(
            path.path(),
            "ddev",
            r#"#!/bin/sh
case "$1" in
  describe)
    printf '%s\n' "$*" >> describe-log
    read -r status < ddev-state
    printf '{"raw":{"status":"%s"}}\n' "$status"
    ;;
  exec)
    printf '%s\n' "$*" >> metadata-log
    [ "$8" = setup:db:status ] || exit 99
    printf 'All modules are up to date.\n'
    ;;
  *) exit 99 ;;
esac
"#,
        );
        let mut server = setup(&project, &state, Some(path.path()));
        let read = server.json(TOOL, json!({"checkIds":["setup_upgrade"]}));
        assert_eq!(read["findings"][0]["reasonId"], "no_file_signal");
        assert!(!project.path().join("describe-log").exists());
        let args = json!({"mode":"verify","checkIds":["setup_upgrade"]});
        let stopped = server.json(TOOL, args.clone());
        assert_eq!(
            stopped["findings"][0]["reasonId"],
            "environment_not_running"
        );
        assert!(!project.path().join("src/metadata-log").exists());
        write_file(project.path(), "ddev-state", "running\n");
        let ready = server.json(TOOL, args);
        assert_eq!(
            ready["findings"][0]["reasonId"], "validators_current",
            "{ready}"
        );
        assert_eq!(
            fs::read_to_string(project.path().join("describe-log")).unwrap(),
            "describe --skip-hooks --json-output shop\ndescribe --skip-hooks --json-output shop\n"
        );
        assert_eq!(
            fs::read_to_string(project.path().join("src/metadata-log")).unwrap(),
            "exec --raw --service=web --project=shop --dir=/var/www/store -- bin/magento setup:db:status --no-ansi --no-interaction\n"
        );
    }

    #[test]
    fn local_verification_reports_incomplete_output_and_never_falls_back_from_compose() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let path = TempDir::new().unwrap();
        write_file(project.path(), "src/bin/magento", "<?php");
        write_file(project.path(), "src/composer.lock", "{}");
        write_executable(
            path.path(),
            "composer",
            "#!/bin/sh\ncase \"$5\" in\n  validate) exit 0 ;;\n  config) printf 'relative path\\n' ;;\nesac\n",
        );
        write_executable(
            path.path(),
            "php",
            r#"#!/bin/sh
printf '%s\n' "$*" >> local-probes
case "$2" in
  setup:db:status)
    printf 'Data patches are not up to date\nAcme_Test schema: 3.2 -> 2.1\n'
    exit 2
    ;;
  *) printf 'invalid JSON\n' ;;
esac
"#,
        );
        let mut server = setup(&project, &state, Some(path.path()));
        let setup_args = json!({"mode":"verify","checkIds":["setup_upgrade"]});
        let local = server.json(TOOL, setup_args.clone());
        assert_eq!(
            local["findings"][0]["reasonId"], "pending_data_patch",
            "{local}"
        );
        assert_eq!(local["findings"][0]["status"], "advisory");
        assert!(local["findings"][0].get("suggestedCommand").is_none());
        assert_eq!(local["findings"][1]["reasonId"], "database_ahead");
        let malformed = server.json(TOOL, json!({"mode":"verify","checkIds":["cache_clean"]}));
        assert_eq!(malformed["findings"][0]["reasonId"], "invalid_probe_output");
        let composer = server.json(
            TOOL,
            json!({"mode":"verify","checkIds":["composer_install"]}),
        );
        assert_eq!(composer["findings"][0]["reasonId"], "composer_path_unknown");
        let log = project.path().join("src/local-probes");
        let prior = fs::read_to_string(&log).unwrap();
        write_file(project.path(), "compose.yaml", "services: {}\n");
        assert_eq!(
            server.json(TOOL, setup_args)["findings"][0]["reasonId"],
            "runtime_unavailable"
        );
        assert_eq!(fs::read_to_string(log).unwrap(), prior);
    }

    #[test]
    fn cancelling_maintenance_verification_reaps_the_selected_launcher() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let mut server = setup(&project, &state, None);
        write_executable(
            project.path(),
            "bin/magento",
            "#!/bin/sh\nbin/cli bin/magento \"$@\"\n",
        );
        write_file(project.path(), "compose.yaml", "services: {}\n");
        write_executable(
            project.path(),
            "bin/clinotty",
            r#"#!/bin/sh
printf '%s\n' "$$" > maintenance-started
exec /bin/sleep 10
"#,
        );
        server.send(
            &json!({"jsonrpc":"2.0","id":"verify","method":"tools/call","params":{"name":TOOL,
            "arguments":{"mode":"verify","checkIds":["setup_upgrade"]}}})
            .to_string(),
        );
        let marker = project.path().join("maintenance-started");
        let deadline = Instant::now() + Duration::from_secs(3);
        let pid = loop {
            if let Some(pid) = fs::read_to_string(&marker)
                .ok()
                .and_then(|text| text.trim().parse::<libc::pid_t>().ok())
            {
                break pid;
            }
            assert!(Instant::now() < deadline, "probe never started");
            thread::sleep(Duration::from_millis(10));
        };
        server.send(r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"verify"}}"#);
        let reply = server.receive();
        assert_eq!(reply["id"], "verify");
        assert_eq!(
            serde_json::from_str::<Value>(text(&reply)).unwrap()["status"],
            "cancelled"
        );
        // A signal of zero only checks whether the launcher still exists.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
        assert_eq!(server.request("ping", json!({}))["result"], json!({}));
    }

    #[test]
    fn file_evidence_distinguishes_legacy_setup_cache_types_and_missing_lock() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let mut unconfigured = Mcp::start(project.path(), state.path());
        unconfigured.initialize();
        assert_eq!(
            unconfigured.json(TOOL, json!({}))["status"],
            "invalid_configuration"
        );
        drop(unconfigured);
        let mut server = setup(&project, &state, Some(state.path()));
        let root = project.path().join("src");
        let modern = "app/code/Acme/Modern/etc/module.xml";
        let legacy = "vendor/acme/legacy/etc/module.xml";
        write_file(
            &root,
            modern,
            "<config><module name=\"Acme_Modern\"/></config>",
        );
        write_file(
            &root,
            legacy,
            "<config><module name=\"Acme_Legacy\" setup_version=\"1.0\"/></config>",
        );
        write_file(
            &root,
            "app/etc/config.php",
            r#"<?php return ["modules" => ["Acme_Modern" => getenv('FLAG')]];"#,
        );
        let changed = json!([
            modern,
            legacy,
            "app/etc/config.php",
            "composer.json",
            "m2-hotfixes/support.patch",
            "app/code/Acme/Modern/etc/config.xml",
            "app/i18n/acme/de_DE/de_DE.csv"
        ]);
        let report = server.json(TOOL, json!({"changedFiles":changed}));
        let findings = report["findings"].as_array().unwrap();
        for (reason, item) in [
            ("lock_missing", "composer.lock"),
            ("maintenance_source_changed", "m2-hotfixes/support.patch"),
            ("setup_source_changed", "acme/legacy"),
            ("module_list_changed", "app/etc/config.php"),
            ("source_cache_type", "config"),
            ("source_cache_type", "translate"),
        ] {
            assert!(
                findings
                    .iter()
                    .any(|row| row["reasonId"] == reason && row["item"] == item),
                "{report}"
            );
        }
        assert_eq!(findings.len(), 6);
        assert_eq!(
            server.json(
                TOOL,
                json!({"mode":"verify","checkIds":["composer_install"]})
            )["findings"][0]["reasonId"],
            "lock_missing"
        );
        write_file(&root, "composer.lock", "{}");
        assert_eq!(
            server.json(
                TOOL,
                json!({"changedFiles":["composer.lock"],"checkIds":["composer_install"]})
            )["findings"][0]["reasonId"],
            "maintenance_source_changed"
        );
        write_file(&root, modern, [0xff]);
        assert_eq!(
            server.json(
                TOOL,
                json!({"changedFiles":[modern],"checkIds":["setup_upgrade"]})
            )["findings"][0]["reasonId"],
            "file_unreadable"
        );
        let deleted = (0..256)
            .map(|id| format!("app/code/Acme/Modern/view/base/layout/page_{id}.xml"))
            .collect::<Vec<_>>();
        let bounded = server.json(
            TOOL,
            json!({"checkIds":["cache_clean"],"changedFiles":deleted}),
        );
        assert_eq!(bounded["complete"], false);
        assert_eq!(bounded["findings"].as_array().unwrap().len(), 501);
        assert_eq!(bounded["findings"][500]["reasonId"], "findings_truncated");
    }

    #[test]
    fn composer_accepts_empty_references_and_runs_later_checks() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let mut server = setup(&project, &state, None);
        write_file(project.path(), "compose.yaml", "services: {}\n");
        write_executable(
            project.path(),
            "bin/magento",
            "#!/bin/sh\nbin/cli bin/magento \"$@\"\n",
        );
        write_executable(
            project.path(),
            "bin/clinotty",
            include_str!("fixtures/maintenance/launcher.py"),
        );
        write_file(project.path(), "src/composer.lock", "{}");

        let package = |reference: &Value| {
            json!({"name":"acme/custom-zip","version":"1.0.0",
                "source":{"reference":reference},"dist":{"reference":reference}})
        };
        for reference in [json!(""), Value::Null, json!("abc123")] {
            let package = package(&reference);
            let observation = json!({
                "inventory":{"locked":[package],"lockedDev":[],"installed":[package]},
                "expected":{"available":false,"cloud":false,"items":[]},
                "setup":"All modules are up to date.","exit":0,"cache":[]
            });
            write_file(project.path(), "observation.json", observation.to_string());
            let reply = server.json(TOOL, json!({"mode":"verify"}));
            let findings = reply["findings"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row["reasonId"].as_str().unwrap())
                .collect::<Vec<_>>();
            assert_eq!(
                findings,
                [
                    "packages_match",
                    "no_cloud_patches",
                    "validators_current",
                    "no_invalidations"
                ],
                "{reference}: {reply}"
            );
            assert_eq!(reply["complete"], true);
        }
        let installed = package(&Value::Null);
        let mut locked = installed.clone();
        locked["dist"]["reference"] = json!("");
        write_file(
            project.path(),
            "observation.json",
            json!({
                "inventory":{"locked":[locked],"lockedDev":[],"installed":[installed]}
            })
            .to_string(),
        );
        let reply = server.json(
            TOOL,
            json!({"mode":"verify","checkIds":["composer_install"]}),
        );
        assert_eq!(reply["findings"][0]["reasonId"], "package_mismatch");
    }

    #[test]
    fn unknown_package_patch_and_cache_observations_do_not_emit_corrective_commands() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let mut server = setup(&project, &state, None);
        write_file(project.path(), "compose.yaml", "services: {}\n");
        write_executable(
            project.path(),
            "bin/magento",
            "#!/bin/sh\nbin/cli bin/magento \"$@\"\n",
        );
        write_executable(
            project.path(),
            "bin/clinotty",
            include_str!("fixtures/maintenance/launcher.py"),
        );
        write_file(project.path(), "src/composer.lock", "{}");
        let package = json!({"name":"acme/pkg","version":"1.0","dist":{"reference":"1234"}});
        for (check, observation, reason) in [
            (
                "composer_install",
                json!({"validationExit":1}),
                "lock_validation_failed",
            ),
            (
                "composer_install",
                json!({"inventory":{"locked":[package,package],"lockedDev":[],"installed":[]}}),
                "inventory_ambiguous",
            ),
            (
                "composer_install",
                json!({"inventory":{"locked":[{"name":"","version":"1.0"}],"lockedDev":[],"installed":[]}}),
                "invalid_probe_output",
            ),
            (
                "composer_install",
                json!({"inventory":{"locked":[{"name":"acme/pkg","version":""}],"lockedDev":[],"installed":[]}}),
                "invalid_probe_output",
            ),
            (
                "composer_install",
                json!({"inventory":{"locked":[{"name":"acme/pkg","version":"1.0","dist":{"reference":"a\nb"}}],"lockedDev":[],"installed":[]}}),
                "invalid_probe_output",
            ),
            (
                "composer_install",
                json!({"inventory":{"locked":[{"name":"acme/pkg","version":"1.0","source":{"reference":"a".repeat(257)}}],"lockedDev":[],"installed":[]}}),
                "invalid_probe_output",
            ),
            (
                "ece_patches",
                json!({"expected":{"available":false,"cloud":false,"items":[]}}),
                "no_cloud_patches",
            ),
            (
                "ece_patches",
                json!({"expected":{"available":false,"cloud":true,"environment":"production","items":["m2-hotfixes/file.patch"]}}),
                "patch_unknown",
            ),
            (
                "ece_patches",
                json!({"expected":{"available":true,"items":[]}}),
                "no_expected_patches",
            ),
            (
                "ece_patches",
                json!({"expected":{"available":true,"items":["Q-1"]},"rows":{"unexpected":true}}),
                "patch_unknown",
            ),
            (
                "cache_clean",
                json!({"cache":["--all"]}),
                "cache_ids_unknown",
            ),
            (
                "cache_clean",
                json!({"cache":(0..501).map(|id| format!("cache_{id}")).collect::<Vec<_>>()}),
                "probe_incomplete",
            ),
        ] {
            write_file(project.path(), "observation.json", observation.to_string());
            let reply = server.json(TOOL, json!({"mode":"verify","checkIds":[check]}));
            let findings = reply["findings"].as_array().unwrap();
            assert!(!findings.is_empty(), "{observation}: {reply}");
            assert!(
                findings.iter().all(|finding| finding["reasonId"] == reason
                    && finding.get("suggestedCommand").is_none()),
                "{observation}: {findings:?}"
            );
        }
    }
}

mod exclusions {
    use super::*;

    const STATUS: &str = "get_magento_indexing_exclusions";
    const CONFIGURE: &str = "configure_magento_indexing_exclusions";

    #[test]
    fn status_and_preview_are_read_only_and_resolve_nested_paths() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path().join("nested/src");
        fs::create_dir_all(root.join("var/cache")).unwrap();
        fs::create_dir_all(root.join("app/code/Acme/.cache")).unwrap();
        let mut server = Mcp::start(project.path(), state.path());
        server.initialize();
        let tools = server.request("tools/list", json!({}));
        let list = tools["result"]["tools"].as_array().unwrap();
        let status = list.iter().find(|schema| schema["name"] == STATUS).unwrap();
        assert_eq!(status["annotations"]["readOnlyHint"], true);
        let configure = list
            .iter()
            .find(|schema| schema["name"] == CONFIGURE)
            .unwrap();
        assert_eq!(
            configure["inputSchema"]["properties"]["additionalPaths"],
            json!({"type":"array","items":{"type":"string"}})
        );
        assert!(server.call(STATUS, json!({})).contains("not configured"));
        assert!(
            server
                .call(CONFIGURE, json!({"action":"preview"}))
                .contains("not configured or is invalid")
        );
        assert_eq!(fs::read_dir(state.path()).unwrap().count(), 0);

        let configured = server.json(
            "configure_magento_project",
            json!({"action":"configure","magentoPath":"nested/src","enabled":true}),
        );
        assert_eq!(configured["status"], "ok");
        let file = PathBuf::from(configured["settingsFile"].as_str().unwrap());
        let before = fs::read(&file).unwrap();
        let status = server.call(STATUS, json!({}));
        assert!(
            status.contains("Magento Indexing Exclusions Status"),
            "{status}"
        );
        assert!(status.contains("Magento integration enabled: yes"));
        assert!(status.contains("Exclusion setting enabled: yes"));
        assert!(status.contains(&format!(
            "Configured Magento path: {}",
            root.canonicalize().unwrap().display()
        )));
        assert!(
            status.contains("var/cache — Magento application cache [exists]"),
            "{status}"
        );
        assert!(
            status.contains(
                "generated/metadata — Compiled dependency injection metadata [absent (monitored)]"
            ),
            "{status}"
        );
        assert!(
            status.contains("app/code/Acme/.cache — Local tool cache [exists]"),
            "{status}"
        );
        assert!(status.contains("Pending index refresh:"));
        let args = json!({"action":"status","additionalPaths":["./.runtime/","nested","nested/src/app","nested/src/app/code/Acme","../escape"]});
        let preview = server.call(CONFIGURE, args);
        assert!(
            preview.starts_with("Magento Indexing Exclusions Preview (no changes applied)"),
            "{preview}"
        );
        assert!(
            preview.contains(
                ".runtime — User-configured project output directory [absent (monitored)]"
            ),
            "{preview}"
        );
        assert!(
            preview.contains("Cannot exclude parent of Magento root"),
            "{preview}"
        );
        assert!(
            preview.contains("Cannot exclude parent of protected directory"),
            "{preview}"
        );
        assert!(
            preview.contains("Matches protected source directory"),
            "{preview}"
        );
        assert!(preview.contains("../escape"), "{preview}");
        assert!(preview.contains("URLs to add: 1"), "{preview}");
        assert_eq!(fs::read(&file).unwrap(), before);
        assert!(!state.path().join("index-v1").exists());

        fs::rename(&root, project.path().join("moved")).unwrap();
        assert!(
            server
                .call(STATUS, json!({}))
                .contains("installation path is invalid")
        );
        let disabled = server.call(CONFIGURE, json!({"action":"update","enabled":false}));
        assert!(disabled.contains("Result: success"), "{disabled}");
        assert!(!state.path().join("index-v1").exists());
    }

    #[test]
    fn applying_and_resetting_exclusions_changes_committed_module_facts() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        write_file(
            project.path(),
            "src/composer.json",
            r#"{"config":{"vendor-dir":"components"}}"#,
        );
        write_module(project.path(), "src/components/acme/hidden", "Acme_Hidden");
        write_module(
            project.path(),
            "src/components/acme/visible",
            "Acme_Visible",
        );
        let mut server = Mcp::start(project.path(), state.path());
        server.initialize();
        assert_eq!(server.configure()["status"], "ok");
        assert_eq!(server.module("Acme_")["total"], 2);
        let params = json!({"action":"apply","additionalPaths":["src/components/acme/hidden","src/components/acme/hidden/"]});
        let apply = server.call(CONFIGURE, params.clone());
        assert!(apply.contains("Result: success"), "{apply}");
        assert!(apply.contains("Added exclusions (1):"), "{apply}");
        assert!(
            apply.contains("+ ") && apply.contains("/src/components/acme/hidden"),
            "{apply}"
        );
        assert!(apply.contains("Pending index refresh: no"), "{apply}");
        assert_eq!(server.module("Acme_Hidden")["status"], "no_matches");
        assert_eq!(server.module("Acme_Visible")["total"], 1);
        let status = server.call(STATUS, json!({}));
        assert!(
            status.contains("Additional project-relative paths: src/components/acme/hidden"),
            "{status}"
        );
        let before =
            server.json("configure_magento_project", json!({}))["settings"]["revision"].clone();
        let repeat = server.call(CONFIGURE, params);
        assert!(repeat.contains("Added exclusions (0):"), "{repeat}");
        assert_eq!(
            server.json("configure_magento_project", json!({}))["settings"]["revision"],
            before
        );
        drop(server);

        let mut reopened = Mcp::start(project.path(), state.path());
        reopened.initialize();
        assert_eq!(reopened.module("Acme_Hidden")["status"], "no_matches");
        let preview = reopened.call(CONFIGURE, json!({"action":"preview","additionalPaths":[]}));
        assert!(preview.contains("URLs to remove: 1"), "{preview}");
        assert_eq!(reopened.module("Acme_Hidden")["status"], "no_matches");
        let updated = reopened.call(CONFIGURE, json!({"action":"update","additionalPaths":[]}));
        assert!(updated.contains("Removed exclusions (1):"), "{updated}");
        assert_eq!(reopened.module("Acme_Hidden")["total"], 1);
        let reset = reopened.call(CONFIGURE, json!({"action":"reset"}));
        assert!(reset.contains("Removed managed exclusions: 9"), "{reset}");
        assert!(
            reopened
                .call(STATUS, json!({}))
                .contains("Effective Excluded Paths (0):")
        );
        assert_eq!(reopened.module("Acme_")["total"], 2);
    }

    #[test]
    fn project_opt_out_restores_cache_modules_and_opt_in_excludes_them_again() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        write_file(
            project.path(),
            "src/composer.json",
            r#"{"config":{"vendor-dir":"components"}}"#,
        );
        write_module(
            project.path(),
            "src/components/.cache/module",
            "Acme_Cached",
        );
        write_module(
            project.path(),
            "src/components/cache/module",
            "Acme_Ordinary",
        );
        let mut server = Mcp::start(project.path(), state.path());
        server.initialize();
        assert_eq!(server.configure()["status"], "ok");
        assert_eq!(server.module("Acme_Cached")["status"], "no_matches");
        assert_eq!(server.module("Acme_Ordinary")["total"], 1);

        let configure = |server: &mut Mcp, enabled| {
            server.json(
                "configure_magento_project",
                json!({"action":"configure","excludeGeneratedFiles":enabled}),
            )
        };
        assert_eq!(configure(&mut server, false)["status"], "ok");
        assert!(
            server
                .call(STATUS, json!({}))
                .contains("Exclusion setting enabled: no (opt-out)")
        );
        assert_eq!(server.module("Acme_Cached")["total"], 1);

        assert_eq!(configure(&mut server, true)["status"], "ok");
        assert_eq!(server.module("Acme_Cached")["status"], "no_matches");
        assert_eq!(server.module("Acme_Ordinary")["total"], 1);
    }

    #[test]
    fn pending_scope_refresh_is_reconciled_by_the_active_index_writer() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        write_file(
            project.path(),
            "src/composer.json",
            r#"{"config":{"vendor-dir":"components"}}"#,
        );
        write_module(project.path(), "src/components/acme/hidden", "Acme_Hidden");
        let mut writer = Mcp::start(project.path(), state.path());
        writer.initialize();
        assert_eq!(writer.configure()["status"], "ok");
        assert_eq!(writer.module("Acme_Hidden")["total"], 1);

        let mut editor = Mcp::start(project.path(), state.path());
        editor.initialize();
        let update = editor.call(
            CONFIGURE,
            json!({"action":"update","additionalPaths":["src/components/acme/hidden"]}),
        );
        assert!(update.contains("Result: success"), "{update}");
        assert!(update.contains("Pending index refresh: yes"), "{update}");
        assert!(
            writer
                .call(STATUS, json!({}))
                .contains("Pending index refresh: yes")
        );
        assert_eq!(writer.module("Acme_Hidden")["status"], "no_matches");
        assert!(
            writer
                .call(STATUS, json!({}))
                .contains("Pending index refresh: no")
        );
        assert!(
            editor
                .call(STATUS, json!({}))
                .contains("Pending index refresh: no")
        );
    }

    #[cfg(unix)]
    #[test]
    fn exclusions_validate_symlink_targets_and_the_existing_ancestor_of_absent_paths() {
        use std::os::unix::fs::symlink;
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        write_module(project.path(), "src/app/code/Acme/Module", "Acme_Module");
        symlink(outside.path(), project.path().join("escape")).unwrap();
        symlink(
            project.path().join("src/app/code"),
            project.path().join("linked-code"),
        )
        .unwrap();
        let mut server = Mcp::start(project.path(), state.path());
        server.initialize();
        assert_eq!(server.configure()["status"], "ok");
        let preview = server.call(
            CONFIGURE,
            json!({"action":"preview","additionalPaths":["escape/missing","linked-code"]}),
        );
        assert!(
            preview.contains("Symlink target is outside project scope"),
            "{preview}"
        );
        assert!(
            preview.contains("Symlink points to protected source directory: app/code"),
            "{preview}"
        );
        assert!(preview.contains("URLs to add: 0"), "{preview}");
        assert_eq!(server.module("Acme_Module")["total"], 1);
    }
    #[test]
    fn configuration_only_refresh_releases_its_writer() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        write_module(project.path(), "src/app/code/Acme/Module", "Acme_Module");
        let mut editor = Mcp::start(project.path(), state.path());
        editor.initialize();
        assert_eq!(editor.configure()["status"], "ok");
        let applied = editor.call(CONFIGURE, json!({"additionalPaths":[".runtime"]}));
        assert!(applied.contains("Pending index refresh: no"), "{applied}");
        assert!(
            editor
                .call(STATUS, json!({}))
                .contains("Pending index refresh: no")
        );
        let mut reader = Mcp::start(project.path(), state.path());
        reader.initialize();
        assert_eq!(reader.module("Acme_Module")["status"], "ok");
    }

    #[test]
    fn reset_remembers_managed_paths_after_the_magento_root_moves() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        fs::create_dir(project.path().join("src")).unwrap();
        let mut editor = Mcp::start(project.path(), state.path());
        editor.initialize();
        assert_eq!(editor.configure()["status"], "ok");
        let applied = editor.call(CONFIGURE, json!({"additionalPaths":[".runtime"]}));
        assert!(
            applied.contains("Resolved effective exclusions (10):"),
            "{applied}"
        );
        fs::rename(project.path().join("src"), project.path().join("moved")).unwrap();
        let reset = editor.call(CONFIGURE, json!({"action":"reset"}));
        assert!(reset.contains("Removed managed exclusions: 10"), "{reset}");
        assert!(reset.contains("/.runtime"), "{reset}");
        assert!(reset.contains("/src/var/cache"), "{reset}");
    }

    #[cfg(unix)]
    #[test]
    fn exclusion_aliases_protect_vendor_keep_composer_layout_and_report_linked_caches() {
        use std::os::unix::fs::symlink;
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        write_file(
            root,
            "configs/manifest.json",
            r#"{"config":{"vendor-dir":"components"}}"#,
        );
        write_module(root, "releases/one/components/acme/hidden", "Acme_Hidden");
        write_module(root, "releases/one/components/acme/visible", "Acme_Visible");
        write_module(root, "shared/packages/acme/stale", "Acme_Stale");
        write_module(root, "shared/packages/.cache/test", "Acme_Cached");
        symlink("releases/one", root.join("current")).unwrap();
        symlink(
            "../../configs/manifest.json",
            root.join("releases/one/composer.json"),
        )
        .unwrap();
        symlink("../../shared/packages", root.join("releases/one/vendor")).unwrap();
        let mut server = Mcp::start(root, state.path());
        server.initialize();
        let configured = server.json(
            "configure_magento_project",
            json!({"action":"configure","magentoPath":"current","enabled":true}),
        );
        assert_eq!(configured["status"], "ok");
        let before = server.module("Acme_");
        assert_eq!(before["total"], 2, "{before}");
        let update = server.call(
            CONFIGURE,
            json!({"action":"apply","additionalPaths":[
                "current/components/acme/hidden","configs","shared/packages"
            ]}),
        );
        assert!(
            update.contains("protected source directory: vendor")
                || update.contains("protected directory: vendor"),
            "{update}"
        );
        assert!(update.contains("Added exclusions (2):"), "{update}");
        let result = server.module("Acme_");
        assert_eq!(result["total"], 1, "{result}");
        assert_eq!(result["records"][0]["module"], "Acme_Visible", "{result}");
        let status = server.call(STATUS, json!({}));
        assert!(
            status.contains("vendor/.cache — Local tool cache [exists]"),
            "{status}"
        );

        // Restore the default vendor directory and verify both that the
        // protected alias still indexes and that its cache rule is effective.
        write_file(root, "configs/manifest.json", "{}");
        await_reply(
            || server.module("Acme_Stale"),
            |result| result["total"] == 1,
        );
        assert_eq!(server.module("Acme_Cached")["status"], "no_matches");
        server.call(CONFIGURE, json!({"action":"reset"}));
        assert_eq!(server.module("Acme_Cached")["total"], 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_named_cache_rule_cannot_hide_a_resolved_protected_root() {
        use std::os::unix::fs::symlink;
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        write_module(
            project.path(),
            "src/shared/.cache/acme/module",
            "Acme_Protected",
        );
        symlink("shared/.cache", project.path().join("src/vendor")).unwrap();
        let mut server = Mcp::start(project.path(), state.path());
        server.initialize();
        assert_eq!(server.configure()["status"], "ok");
        assert_eq!(server.module("Acme_Protected")["total"], 1);
        let status = server.call(STATUS, json!({}));
        assert!(
            status.contains("shared/.cache (Matches protected source directory: vendor)"),
            "{status}"
        );
    }

    #[test]
    fn reset_lists_a_managed_directory_that_was_replaced_by_a_file() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        fs::create_dir(project.path().join("src")).unwrap();
        fs::create_dir(project.path().join(".runtime")).unwrap();
        let mut editor = Mcp::start(project.path(), state.path());
        editor.initialize();
        assert_eq!(editor.configure()["status"], "ok");
        let applied = editor.call(CONFIGURE, json!({"additionalPaths":[".runtime"]}));
        assert!(
            applied.contains("Resolved effective exclusions (10):"),
            "{applied}"
        );
        fs::remove_dir(project.path().join(".runtime")).unwrap();
        write_file(project.path(), ".runtime", "now a file");
        let status = editor.call(STATUS, json!({}));
        assert!(status.contains("Effective Excluded Paths (9):"), "{status}");
        assert!(
            status.contains("Managed Exclusions: 10 folder URL(s)"),
            "{status}"
        );
        let reset = editor.call(CONFIGURE, json!({"action":"reset"}));
        assert!(reset.contains("Removed managed exclusions: 10"), "{reset}");
        assert!(reset.contains("/.runtime"), "{reset}");
    }

    #[cfg(unix)]
    #[test]
    fn retargeted_exclusion_is_pending_even_after_a_configuration_only_refresh() {
        use std::os::unix::fs::symlink;
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        write_file(
            root,
            "src/composer.json",
            r#"{"config":{"vendor-dir":"components"}}"#,
        );
        write_module(root, "src/components/acme/one", "Acme_One");
        write_module(root, "src/components/acme/two", "Acme_Two");
        let cache = root.join("src/var/cache");
        fs::create_dir_all(&cache).unwrap();
        symlink("route", cache.join("selected")).unwrap();
        symlink("../../components/acme/one", cache.join("route")).unwrap();

        let mut editor = Mcp::start(root, state.path());
        editor.initialize();
        assert_eq!(editor.configure()["status"], "ok");
        let applied = editor.call(
            CONFIGURE,
            json!({"additionalPaths":["src/var/cache/selected"]}),
        );
        assert!(applied.contains("Pending index refresh: no"), "{applied}");
        assert!(
            editor
                .call(STATUS, json!({}))
                .contains("Pending index refresh: no")
        );

        let retarget = |target| {
            symlink(target, cache.join("next")).unwrap();
            fs::rename(cache.join("next"), cache.join("route")).unwrap();
        };
        retarget("../../components/acme/two");
        let status = editor.call(STATUS, json!({}));
        assert!(status.contains("Pending index refresh: yes"), "{status}");
        let mut inspector = Mcp::start(root, state.path());
        inspector.initialize();
        assert_eq!(inspector.module("Acme_Two")["status"], "no_matches");
        assert_eq!(inspector.module("Acme_One")["total"], 1);
        assert!(
            editor
                .call(STATUS, json!({}))
                .contains("Pending index refresh: no")
        );

        retarget("../../components/acme/one");
        assert_eq!(inspector.module("Acme_Two")["total"], 1);
        assert_eq!(inspector.module("Acme_One")["status"], "no_matches");
    }

    #[cfg(unix)]
    #[test]
    fn read_only_status_leaves_closed_index_files_alone_and_reads_its_committed_state() {
        use std::{collections::BTreeSet, os::unix::fs::PermissionsExt};
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        write_module(project.path(), "src/app/code/Acme/Module", "Acme_Module");
        let mut writer = Mcp::start(project.path(), state.path());
        writer.initialize();
        assert_eq!(writer.configure()["status"], "ok");
        assert_eq!(writer.module("Acme_Module")["total"], 1);
        drop(writer);

        let directory = fs::read_dir(state.path().join("index-v1"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let files = || {
            fs::read_dir(&directory)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<BTreeSet<_>>()
        };
        let before = files();
        let mut reader = Mcp::start(project.path(), state.path());
        reader.initialize();
        let writable = reader.call(STATUS, json!({}));
        let after = files();
        let permissions = fs::metadata(&directory).unwrap().permissions();
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o555)).unwrap();
        let read_only = reader.call(STATUS, json!({}));
        fs::set_permissions(&directory, permissions).unwrap();
        assert!(writable.contains("Pending index refresh: no"), "{writable}");
        assert!(
            read_only.contains("Pending index refresh: no"),
            "{read_only}"
        );
        assert_eq!(after, before);
    }

    #[cfg(unix)]
    #[test]
    fn both_relative_spellings_protect_the_in_project_vendor_target() {
        use std::os::unix::fs::symlink;
        let fixture = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = fixture.path().join("shop");
        write_module(&root, "packages/acme/module", "Acme_Vendor");
        let mut server = Mcp::start(&root, state.path());
        server.initialize();
        let configured = server.json(
            "configure_magento_project",
            json!({"action":"configure","magentoPath":".","enabled":true}),
        );
        assert_eq!(configured["status"], "ok");
        for target in ["packages", "../shop/packages"] {
            symlink(target, root.join("vendor")).unwrap();
            let applied = server.call(CONFIGURE, json!({"additionalPaths":["packages"]}));
            assert!(
                applied.contains("Matches protected source directory: vendor"),
                "{target}: {applied}"
            );
            assert_eq!(server.module("Acme_Vendor")["total"], 1, "{target}");
            fs::remove_file(root.join("vendor")).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn status_and_lookup_exclude_the_same_cache_through_vendor_aliases() {
        use std::os::unix::fs::symlink;
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        write_module(root, "shared/packages/.cache/test", "Acme_Cached");
        fs::create_dir_all(root.join("shared/packages/acme")).unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        symlink("../shared/packages", root.join("src/vendor")).unwrap();
        symlink("../.cache/test", root.join("shared/packages/acme/linked")).unwrap();
        let mut server = Mcp::start(root, state.path());
        server.initialize();
        assert_eq!(server.configure()["status"], "ok");
        let status = server.call(STATUS, json!({}));
        assert!(
            status.contains("vendor/.cache — Local tool cache [exists]"),
            "{status}"
        );
        assert_eq!(server.module("Acme_Cached")["status"], "no_matches");
        server.call(CONFIGURE, json!({"action":"reset"}));
        assert_eq!(server.module("Acme_Cached")["total"], 2);
    }

    #[cfg(unix)]
    #[test]
    fn missing_linked_layout_and_vendor_targets_are_discovered_on_creation() {
        use std::os::unix::fs::symlink;
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        write_module(root, "src/deps/acme/direct", "Acme_Direct");
        symlink(
            "../config-output/layout.json",
            root.join("src/composer.json"),
        )
        .unwrap();
        symlink("../vendor-output/packages", root.join("src/vendor")).unwrap();
        let mut server = Mcp::start(root, state.path());
        server.initialize();
        assert_eq!(server.configure()["status"], "ok");
        let reply = server.call(
            CONFIGURE,
            json!({"additionalPaths":["config-output","vendor-output"]}),
        );
        assert!(reply.contains("config-output — User-configured project output directory"));
        assert_eq!(server.module("Acme_Direct")["status"], "no_matches");
        write_file(
            root,
            "config-output/layout.json",
            r#"{"config":{"vendor-dir":"deps"}}"#,
        );
        await_reply(|| server.module("Acme_Direct"), |reply| reply["total"] == 1);

        write_file(root, "config-output/layout.json", "{}");
        await_reply(
            || server.module("Acme_Direct"),
            |reply| reply["status"] == "no_matches",
        );
        write_module(root, "vendor-output/packages/acme/module", "Acme_Linked");
        await_reply(|| server.module("Acme_Linked"), |reply| reply["total"] == 1);
    }

    #[test]
    fn excluded_log_and_atomic_cache_writes_keep_warm_lookups_available() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let path = write_file(project.path(), "src/var/log/system.log", "");
        let cache = write_file(project.path(), "src/var/cache/test", "");
        for number in 0..800 {
            write_module(
                project.path(),
                &format!("src/app/code/Acme/Module{number}"),
                &format!("Acme_Module{number}"),
            );
        }
        let mut server = Mcp::start(project.path(), state.path());
        server.initialize();
        assert_eq!(server.configure()["status"], "ok");
        assert_eq!(server.module("Acme_Module700")["total"], 1);

        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let noisy = thread::spawn(move || {
            let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
            let deadline = Instant::now() + Duration::from_secs(8);
            let temp = cache.with_extension("tmp");
            while !flag.load(Ordering::Relaxed) && Instant::now() < deadline {
                writeln!(file, "log").unwrap();
                fs::write(&temp, "cache").unwrap();
                fs::rename(&temp, &cache).unwrap();
                thread::sleep(Duration::from_millis(1));
            }
        });
        thread::sleep(Duration::from_millis(1200));
        let lookup = server.module("Acme_Module700");
        write_module(
            project.path(),
            "src/app/code/Acme/Module700",
            "Acme_Renamed",
        );
        let updated = await_reply(
            || server.module("Acme_Renamed"),
            |reply| reply["total"] == 1,
        );
        stop.store(true, Ordering::Relaxed);
        noisy.join().unwrap();
        assert_eq!(updated["records"][0]["module"], "Acme_Renamed");
        assert_eq!(lookup["status"], "ok", "{lookup}");
    }
}

mod dependencies {
    use super::*;

    fn query(server: &mut Mcp, parameters: Value) -> Value {
        server.json("magento_inspect", json!({
            "mode":"query","queryType":"module_dependencies","parametersJson":parameters.to_string()
        }))
    }

    fn start(project: &TempDir, state: &TempDir) -> Mcp {
        let mut server = Mcp::start(project.path(), state.path());
        server.initialize();
        assert_eq!(server.configure()["status"], "ok");
        server
    }

    #[test]
    fn replays_module_dependency_contract_and_tracks_xml_and_manifest_edits() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let fixture: Value =
            serde_json::from_str(include_str!("fixtures/module-dependencies-query.json")).unwrap();
        let files = fixture["files"].as_object().unwrap();
        for (path, body) in files {
            write_file(project.path(), path, body.as_str().unwrap());
        }
        let mut server = start(&project, &state);
        assert!(
            server
                .call(
                    "magento_inspect",
                    json!({"mode":"detailed_schema","queryType":"module-dependencies"})
                )
                .contains("Required: moduleName")
        );
        assert!(!state.path().join("index-v1").exists());

        let feature = query(
            &mut server,
            json!({"moduleName":"Graph_Feature","direction":"dependencies"}),
        );
        assert_eq!(feature["status"], "ok", "{feature}");
        assert_eq!(feature["totalEdges"], 5);
        assert_eq!(feature["scan"]["moduleFiles"], 5);
        assert_eq!(feature["scan"]["composerFiles"], 4);
        let edges = feature["edges"].as_array().unwrap();
        assert_eq!(
            edges
                .iter()
                .map(|edge| edge["kind"].as_str().unwrap())
                .collect::<std::collections::BTreeSet<_>>(),
            ["composer_require", "composer_require_dev", "sequence_after"]
                .into_iter()
                .collect()
        );
        for edge in edges {
            let from = &edge["source"];
            let body = files[from["path"].as_str().unwrap()].as_str().unwrap();
            let start = from["startOffset"].as_u64().unwrap() as usize;
            let end = from["endOffset"].as_u64().unwrap() as usize;
            let target = edge["toPackage"]
                .as_str()
                .or_else(|| edge["toModule"].as_str())
                .unwrap();
            assert_eq!(&body[start..end], format!("\"{target}\""));
            assert_eq!(from["line"], body[..start].lines().count());
            if target == "graph/core" {
                assert_eq!(edge["targetModules"], json!(["Graph_Core"]));
            }
            if target == "php" {
                assert_eq!(edge["targetModules"], json!([]));
            }
        }
        let core = query(
            &mut server,
            json!({"moduleName":"Graph_Core","direction":"dependents"}),
        );
        assert_eq!(core["declarationCount"], 2);
        assert_eq!(core["totalEdges"], 3);
        let missing = query(&mut server, json!({"moduleName":"Graph_Missing"}));
        assert_eq!(missing["status"], "module_not_found");
        assert_eq!(missing["totalEdges"], 1);
        assert_eq!(
            query(&mut server, json!({"moduleName":"graph_core"}))["totalEdges"],
            0
        );
        assert_eq!(
            query(&mut server, json!({"moduleName":"Graph_Loose"}))["declarations"][0]["composerStatus"],
            "absent"
        );
        let truncated = query(&mut server, json!({"moduleName":"Graph_Feature","limit":1}));
        assert_eq!(truncated["status"], "partial");
        assert_eq!(truncated["truncated"], true);
        assert_eq!(truncated["returnedEdges"], 1);
        for limit in [json!(0), json!(101), json!(1.5), json!("2")] {
            assert_eq!(
                query(
                    &mut server,
                    json!({"moduleName":"Graph_Core","limit":limit})
                )["status"],
                "invalid_request"
            );
        }
        assert_eq!(
            query(
                &mut server,
                json!({"moduleName":"Graph_Core","direction":"sideways"})
            )["status"],
            "invalid_request"
        );

        let path = fixture["featureModule"].as_str().unwrap();
        write_file(
            project.path(),
            path,
            files[path]
                .as_str()
                .unwrap()
                .replace("Graph_Missing", "Graph_New"),
        );
        await_reply(
            || query(&mut server, json!({"moduleName":"Graph_New"})),
            |result| result["totalEdges"] == 1,
        );
        assert_eq!(
            query(&mut server, json!({"moduleName":"Graph_Missing"}))["totalEdges"],
            0
        );
        let composer = fixture["featureComposer"].as_str().unwrap();
        let mut manifest: Value = serde_json::from_str(files[composer].as_str().unwrap()).unwrap();
        manifest["require"]["graph/dev"] = json!("^2.0");
        write_file(project.path(), composer, manifest.to_string());
        await_reply(
            || query(&mut server, json!({"moduleName":"Graph_Feature"})),
            |result| result["totalEdges"] == 6,
        );

        let added = write_file(
            project.path(),
            "src/app/code/Graph/Added/etc/module.xml",
            r#"<config><module name="Graph_Added"><sequence><module name="Graph_Core"/></sequence></module></config>"#,
        );
        await_reply(
            || {
                query(
                    &mut server,
                    json!({"moduleName":"Graph_Core","direction":"dependents"}),
                )
            },
            |result| result["totalEdges"] == 4,
        );
        fs::remove_file(added).unwrap();
        await_reply(
            || {
                query(
                    &mut server,
                    json!({"moduleName":"Graph_Core","direction":"dependents"}),
                )
            },
            |result| result["totalEdges"] == 3,
        );
        write_file(project.path(), composer, "{broken");
        let broken = await_reply(
            || query(&mut server, json!({"moduleName":"Graph_Feature"})),
            |result| result["status"] == "partial",
        );
        assert_eq!(broken["totalEdges"], 2, "{broken}");
        assert_eq!(broken["problems"][0]["code"], "invalid_json");
        assert_eq!(broken["declarations"][0]["composerStatus"], "invalid");
        drop(server);

        let mut reopened = Mcp::start(project.path(), state.path());
        reopened.initialize();
        assert_eq!(
            query(&mut reopened, json!({"moduleName":"Graph_Feature"})),
            broken
        );
        assert_eq!(reopened.module("Graph_Feature")["total"], 1);
    }

    #[test]
    fn preserves_quoted_utf16_spans_and_rejects_ambiguous_metadata() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let xml = "src/app/code/Test/Feature/etc/module.xml";
        let composer = "src/app/code/Test/Feature/composer.json";
        let xml_body = "<config><!-- 🌱 -->\r\n<module name='Test_Feature'><sequence><module name='Test_&#84;arget'/><module/></sequence></module></config>";
        write_file(project.path(), xml, xml_body);
        write_module(project.path(), "src/app/code/Test/Target", "Test_Target");
        // Parent Composer metadata provides no package ownership for the target module.
        write_file(
            project.path(),
            "src/app/code/Test/composer.json",
            r#"{"name":"test/parent"}"#,
        );
        let composer_body = "{\"description\":\"🌱\",\r\n\"name\":\"test/feature\",\"require\":{\"test/parent\":\"^1.0 || ^2.0\"},\"require-dev\":{\"dup/pkg\":\"*\",\"dup/pkg\":\"^2.0\"}}";
        write_file(project.path(), composer, composer_body);
        let mut server = start(&project, &state);
        let result = query(&mut server, json!({"moduleName":"Test_Feature"}));
        assert_eq!(result["status"], "partial", "{result}");
        assert_eq!(result["totalEdges"], 2);
        assert_eq!(result["declarations"][0]["composerStatus"], "partial");
        assert!(
            result["problems"]
                .as_array()
                .unwrap()
                .iter()
                .any(|problem| problem["code"] == "invalid_requirements")
        );
        assert!(
            result["problems"]
                .as_array()
                .unwrap()
                .iter()
                .any(|problem| problem["code"] == "invalid_sequence")
        );
        let edges = result["edges"].as_array().unwrap();
        assert_eq!(edges[0]["versionConstraint"], "^1.0 || ^2.0");
        assert_eq!(edges[0]["targetModules"], json!([]));
        assert_eq!(edges[1]["toModule"], "Test_Target");
        assert_eq!(edges[1]["targetDeclared"], true);

        for (location, body, span) in [
            (&edges[0]["source"], composer_body, "\"test/parent\""),
            (
                &edges[0]["constraintSource"],
                composer_body,
                "\"^1.0 || ^2.0\"",
            ),
            (&edges[1]["source"], xml_body, "'Test_&#84;arget'"),
        ] {
            let body = body.replace("\r\n", "\n");
            let start = body.find(span).unwrap();
            assert_eq!(
                location["startOffset"],
                body[..start].encode_utf16().count()
            );
            assert_eq!(
                location["endOffset"],
                body[..start + span.len()].encode_utf16().count()
            );
            assert_eq!(location["line"], 2);
            assert_eq!(
                location["column"],
                body[..start]
                    .rsplit('\n')
                    .next()
                    .unwrap()
                    .encode_utf16()
                    .count()
                    + 1
            );
        }
        write_file(
            project.path(),
            composer,
            r#"{"name":"test/feature","name":"other/name","require":{"php":"*"} }"#,
        );
        let duplicate = await_reply(
            || query(&mut server, json!({"moduleName":"Test_Feature"})),
            |result| {
                result["problems"].as_array().is_some_and(|problems| {
                    problems
                        .iter()
                        .any(|problem| problem["code"] == "ambiguous_composer")
                })
            },
        );
        assert_eq!(duplicate["declarations"][0]["composerStatus"], "invalid");
        assert_eq!(duplicate["totalEdges"], 1);
    }
    #[test]
    fn resolves_ambiguous_package_candidates_and_marks_self_edges_both_ways() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        for (dir, name) in [("First", "Test_First"), ("Alias", "Test_Alias")] {
            write_module(root, &format!("src/app/code/Test/{dir}"), name);
            write_file(
                root,
                &format!("src/app/code/Test/{dir}/composer.json"),
                r#"{"name":"test/shared","require":{"test/shared":"*"}}"#,
            );
        }
        let mut server = start(&project, &state);
        let outgoing = query(
            &mut server,
            json!({"moduleName":"Test_First","direction":"dependencies"}),
        );
        assert_eq!(outgoing["totalEdges"], 1);
        assert_eq!(outgoing["edges"][0]["direction"], "both");
        assert_eq!(
            outgoing["edges"][0]["targetModules"],
            json!(["Test_Alias", "Test_First"])
        );
        let incoming = query(
            &mut server,
            json!({"moduleName":"Test_First","direction":"dependents"}),
        );
        assert_eq!(incoming["totalEdges"], 2);
        assert_eq!(incoming["edges"][0]["fromModule"], "Test_Alias");
        assert_eq!(incoming["edges"][0]["direction"], "dependent");
        assert_eq!(incoming["edges"][1]["direction"], "both");

        write_file(
            root,
            "src/app/code/Test/Alias/composer.json",
            r#"{"name":"test/other","require":{"test/shared":"*"}}"#,
        );
        let remapped = await_reply(
            || {
                query(
                    &mut server,
                    json!({"moduleName":"Test_First","direction":"dependencies"}),
                )
            },
            |result| result["edges"][0]["targetModules"] == json!(["Test_First"]),
        );
        assert_eq!(remapped["edges"][0]["direction"], "both");
        assert_eq!(
            query(
                &mut server,
                json!({"moduleName":"Test_Alias","direction":"dependents"})
            )["totalEdges"],
            0
        );
    }

    #[test]
    fn oversized_and_malformed_sources_report_partial_coverage() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        write_module(root, "src/app/code/Test/Valid", "Test_Valid");
        write_file(
            root,
            "src/app/code/Test/Valid/composer.json",
            r#"{"require":{"php":5,"ext-json":"*"},"require-dev":[1,2]}"#,
        );
        write_file(
            root,
            "src/app/code/Test/Broken/etc/module.xml",
            "<config><module name='Test_Broken'></config>",
        );
        write_file(
            root,
            "src/app/code/Test/Large/etc/module.xml",
            " ".repeat(262_145),
        );
        let mut server = start(&project, &state);
        let report = query(&mut server, json!({"moduleName":"Test_Valid"}));
        assert_eq!(report["status"], "partial", "{report}");
        assert_eq!(report["totalEdges"], 1);
        assert!(report["edges"][0]["fromPackage"].is_null());
        let codes = report["problems"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["code"].as_str().unwrap())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            codes,
            [
                "file_too_large",
                "invalid_requirement",
                "invalid_requirements",
                "invalid_xml",
                "missing_package_name"
            ]
            .into_iter()
            .collect()
        );
        write_file(
            root,
            "src/app/code/Test/Valid/composer.json",
            " ".repeat(262_145),
        );
        let report = await_reply(
            || query(&mut server, json!({"moduleName":"Test_Valid"})),
            |result| result["totalEdges"] == 0,
        );
        assert_eq!(report["declarations"][0]["composerStatus"], "invalid");
        assert!(
            report["problems"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["code"] == "file_too_large"
                    && row["path"] == "src/app/code/Test/Valid/composer.json")
        );
    }
}

mod observers {
    use super::*;

    const ORDER: &str = "src/app/etc/config.php";
    const BASE: &str = "src/vendor/inspect/base/etc/events.xml";
    const LATER: &str = "src/app/code/Inspect/Later/etc/events.xml";
    const ADMIN: &str = "src/app/code/Inspect/Later/etc/adminhtml/events.xml";
    const OTHER_AREA: &str = "src/app/code/Inspect/Later/etc/frontend/events.xml";

    fn tool(server: &mut Mcp, parameters: Value) -> String {
        server.call("magento_inspect", json!({
            "mode":"query","queryType":" event-observers ","parametersJson":parameters.to_string()
        }))
    }

    fn query(server: &mut Mcp, event: &str, options: Value) -> Value {
        let mut parameters = json!({"eventName":event, "format":"json"});
        parameters
            .as_object_mut()
            .unwrap()
            .extend(options.as_object().unwrap().clone());
        serde_json::from_str(&tool(server, parameters)).unwrap()
    }

    fn module(project: &Path, events: &str, name: &str) {
        let (root, _) = events.split_once("/etc/").unwrap();
        write_file(
            project,
            &format!("{root}/etc/module.xml"),
            format!(r#"<config><module name="{name}"/></config>"#),
        );
    }

    fn events(project: &Path, path: &str, declarations: &str) -> PathBuf {
        write_file(
            project,
            path,
            format!("<config>\r\n{declarations}\r\n</config>"),
        )
    }

    fn start(project: &TempDir, state: &TempDir) -> Mcp {
        let mut server = Mcp::start(project.path(), state.path());
        server.initialize();
        assert_eq!(server.configure()["status"], "ok");
        server
    }

    #[test]
    fn replays_captured_effective_observer_reply_with_source_filter() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let vendor = "src/vendor/magento/module-catalog/etc/events.xml";
        let admin = "src/app/code/Foo/Bar/etc/adminhtml/events.xml";
        module(project.path(), vendor, "Magento_Catalog");
        module(project.path(), admin, "Foo_Bar");
        write_file(
            project.path(),
            vendor,
            format!(
                "<config>\n{}    <event name=\"test_event_in_test_class\">\n        <observer name=\"test_observer\" instance=\"Magento\\Catalog\\Observer\\TestObserver\"/>\n    </event>\n</config>",
                "\n".repeat(8)
            ),
        );
        events(
            project.path(),
            admin,
            r#"<event name="test_event_in_test_class"><observer name="test_observer" disabled="true"/></event>"#,
        );
        write_file(
            project.path(),
            ORDER,
            "<?php return ['modules' => ['Magento_Catalog' => 1, 'Foo_Bar' => 1]];",
        );
        let mut server = start(&project, &state);
        assert!(
            server
                .call("magento_inspect", json!({"mode":"help"}))
                .contains("- `observers_for_event`:")
        );
        assert!(
            server
                .call(
                    "magento_inspect",
                    json!({"mode":"detailed_schema","queryType":"observers"})
                )
                .contains("Required: eventName")
        );
        assert!(!state.path().join("index-v1").exists());

        let captured: Value =
            serde_json::from_str(include_str!("fixtures/hce-release-contract.json")).unwrap();
        let sample = &captured["effective_observers"];
        let reply = server.request("tools/call", sample["request"]["params"].clone());
        assert_eq!(
            reply["result"]["isError"],
            sample["reply"]["result"]["isError"]
        );
        assert_eq!(
            serde_json::from_str::<Value>(text(&reply)).unwrap(),
            serde_json::from_str::<Value>(text(&sample["reply"])).unwrap()
        );
    }

    #[test]
    fn resolves_observers_in_scope_then_module_order_and_tracks_load_order_edits() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        module(root, BASE, "Inspect_Base");
        module(root, LATER, "Inspect_Later");
        let off = "src/app/code/Inspect/Off/etc/events.xml";
        module(root, off, "Inspect_Off");
        let omitted = "src/app/code/Inspect/Omitted/etc/events.xml";
        module(root, omitted, "Inspect_Omitted");
        let ownerless = "src/app/code/Inspect/Ownerless/etc/events.xml";
        events(
            root,
            BASE,
            r#"<event name="placed"><observer name="log" instance="\Base\Logger" disabled="true"/></event>"#,
        );
        events(
            root,
            LATER,
            r#"<event name="placed"><observer name="log" disabled="false"/></event>"#,
        );
        events(
            root,
            ADMIN,
            r#"<event name="placed"><observer name="log"/></event>"#,
        );
        events(
            root,
            OTHER_AREA,
            r#"<event name="placed"><observer name="log" instance="FrontendLogger"/></event>"#,
        );
        for path in [off, omitted, ownerless] {
            events(
                root,
                path,
                r#"<event name="placed"><observer name="log" instance="IgnoredLogger"/></event>"#,
            );
        }
        let order = write_file(
            root,
            ORDER,
            r#"<?php
            /* generated */ return array(
                'backend' => ['frontName' => 'admin', ['port' => 3306, 'value' => null]],
                "modules" => array("Inspect_Base" => 1, "Inspect_Later" => true, 'Inspect_Off' => false,),
            ); ?>"#,
        );
        let mut server = start(&project, &state);
        let filtered =
            json!({"effectiveArea":"ADMINHTML","area":"adminhtml","module":"Inspect_Later"});
        let effective = query(&mut server, "placed", filtered.clone());
        assert_eq!(effective["status"], "ok", "{effective}");
        assert_eq!(effective["total"], 1);
        assert_eq!(effective["scope"]["effectiveArea"], "adminhtml");
        assert_eq!(effective["records"][0]["status"], "applies");
        assert_eq!(effective["records"][0]["instanceFile"], BASE);
        assert_eq!(effective["records"][0]["instance"], "Base\\Logger");
        assert_eq!(effective["records"][0]["declaredDisabled"], Value::Null);
        let rows = query(&mut server, "placed", json!({"effectiveArea":"adminhtml"}));
        assert_eq!(rows["records"][0]["path"], ADMIN);
        for (path, status) in [
            (BASE, "overridden"),
            (LATER, "overridden"),
            (OTHER_AREA, "not_loaded"),
            (omitted, "not_loaded"),
            (ownerless, "not_loaded"),
            (off, "disabled_module"),
        ] {
            let row = rows["records"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["path"] == path)
                .unwrap();
            assert_eq!(row["status"], status, "{row}");
        }
        assert!(
            tool(
                &mut server,
                json!({"eventName":"placed","effectiveArea":"adminhtml","area":"adminhtml"})
            )
            .contains("status=applies")
        );

        // The global bucket now ends in true. An area with explicit false does not clear it.
        fs::write(
            &order,
            "<?php return ['modules'=>['Inspect_Later'=>1,'Inspect_Base'=>1]];",
        )
        .unwrap();
        let changed = await_reply(
            || query(&mut server, "placed", filtered.clone()),
            |reply| reply["records"][0]["status"] == "disabled",
        );
        assert_eq!(changed["records"][0]["decidedBy"], BASE);
        events(
            root,
            ADMIN,
            r#"<event name="placed"><observer name="log" disabled="false"/></event>"#,
        );
        let explicit = await_reply(
            || query(&mut server, "placed", filtered.clone()),
            |reply| reply["records"][0]["declaredDisabled"] == false,
        );
        assert_eq!(explicit["records"][0]["status"], "disabled");
        assert_eq!(explicit["records"][0]["disabled"], false);
        assert_eq!(explicit["records"][0]["instanceFile"], BASE);

        for source in [
            "<?php return ['modules' => getModules()];",
            "<?php return ['modules' => ['Inspect_Base'=>1, 'Inspect_Base'=>0]];",
            "<?php return ['modules' => ['Inspect_Base'=>2]];",
            "<?php return ['modules' => []]; exit;",
        ] {
            fs::write(&order, source).unwrap();
            let reply = await_reply(
                || query(&mut server, "placed", filtered.clone()),
                |reply| reply["mode"] == "candidates",
            );
            assert_eq!(reply["complete"], false);
            assert_eq!(reply["records"][0]["status"], "candidate");
            assert!(
                reply["message"]
                    .as_str()
                    .unwrap()
                    .contains("app/etc/config.php")
            );
        }
        fs::write(&order, "<?php return ['modules'=>[]];").unwrap();
        let empty = await_reply(
            || query(&mut server, "placed", filtered.clone()),
            |reply| reply["mode"] == "effective",
        );
        assert_eq!(empty["records"][0]["status"], "not_loaded");
        fs::remove_file(order).unwrap();
        await_reply(
            || query(&mut server, "placed", filtered.clone()),
            |reply| reply["mode"] == "candidates",
        );
        drop(server);
        let mut restarted = start(&project, &state);
        assert_eq!(
            query(&mut restarted, "placed", filtered)["records"][0]["status"],
            "candidate"
        );
    }

    #[test]
    fn declarations_preserve_duplicates_and_validate_pagination_and_scope() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        module(root, BASE, "Inspect_Base");
        events(
            root,
            BASE,
            r#"<event name="before_place"><observer name="first"/></event>
<event name="place_after"><observer name="second" disabled="false"/></event>
<event name="Place"><observer name="duplicate" instance="One"/><observer name="duplicate" instance="Two"/></event>
<event name="Place"><observer name="distinct"/></event>"#,
        );
        module(root, ADMIN, "Inspect_Later");
        events(
            root,
            ADMIN,
            r#"<event name="place_after"><observer name="other" instance="Three"/></event>"#,
        );
        let mut server = start(&project, &state);
        let first = query(
            &mut server,
            " PLACE ",
            json!({"limit":"2","area":"GLOBAL","path":"./src//vendor"}),
        );
        assert_eq!(first["mode"], "declarations");
        assert_eq!(first["total"], 5);
        assert_eq!(first["complete"], false);
        assert_eq!(first["records"][0]["key"], "Place");
        assert_eq!(first["records"][0]["name"], "duplicate");
        assert_eq!(first["records"][0]["instance"], "One");
        assert_eq!(first["records"][1]["instance"], "Two");
        assert_eq!(first["records"][1]["line"], 4);
        assert_eq!(first["records"][1]["module"], "Inspect_Base");
        let cursor = first["nextCursor"].clone();
        let rest = query(
            &mut server,
            "PLACE",
            json!({"limit":3,"area":"global","path":"src/vendor","cursor":cursor}),
        );
        assert_eq!(rest["offset"], 2);
        assert_eq!(rest["complete"], true);
        assert_eq!(rest["records"][0]["key"], "Place");
        assert_eq!(rest["records"][1]["key"], "place_after");
        assert_eq!(rest["records"][2]["key"], "before_place");
        let changed_scope = query(
            &mut server,
            "PLACE",
            json!({"cursor":cursor,"area":"adminhtml"}),
        );
        assert_eq!(changed_scope["status"], "stale_cursor");
        let text = tool(&mut server, json!({"eventName":"place","area":"adminhtml"}));
        assert!(text.starts_with("Found 1 event match(es)"));
        assert!(!text.contains("instance=One"));
        assert!(text.contains("observer=other instance=Three disabled=false"));
        for options in [
            json!({"limit":0}),
            json!({"cursor":"abc"}),
            json!({"area":3}),
            json!({"area":" "}),
            json!({"effectiveArea":null}),
            json!({"effectiveArea":"etc/adminhtml"}),
            json!({"path":"../vendor"}),
        ] {
            assert_eq!(
                query(&mut server, "place", options)["status"],
                "invalid_request"
            );
        }
        assert_eq!(
            query(&mut server, "", json!({}))["status"],
            "invalid_request"
        );
        assert_eq!(
            query(&mut server, "never", json!({}))["status"],
            "no_matches"
        );
        assert!(
            tool(&mut server, json!({"eventName":"place","format":"yaml"}))
                .contains("format must be")
        );
        assert!(tool(&mut server, json!({"eventName":"place","limit":1})).contains("require"));
        assert!(
            tool(
                &mut server,
                json!({"eventName":"place","module":"Inspect_Base"})
            )
            .contains("require")
        );
        assert!(tool(&mut server, json!({"eventName":"place","path":"src"})).contains("require"));

        events(
            root,
            BASE,
            r#"<event name="place"><observer name="replacement" instance="New"/></event>"#,
        );
        let stale = await_reply(
            || {
                query(
                    &mut server,
                    "PLACE",
                    json!({"limit":3,"area":"global","path":"src/vendor","cursor":cursor}),
                )
            },
            |reply| reply["status"] == "stale_cursor",
        );
        assert_eq!(stale["complete"], false);
    }

    #[test]
    fn malformed_sources_clear_old_records_and_report_relevant_incomplete_coverage() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        module(root, BASE, "Inspect_Base");
        module(root, ADMIN, "Inspect_Later");
        events(
            root,
            BASE,
            r#"<event name="known"><observer name="existing" instance="Known"/></event>"#,
        );
        let edited = events(
            root,
            ADMIN,
            r#"<event name="known"><observer name="extra" instance="Extra"/></event>"#,
        );
        write_file(
            root,
            ORDER,
            "<?php return ['modules'=>['Inspect_Base'=>1,'Inspect_Later'=>1]];",
        );
        let mut server = start(&project, &state);
        assert_eq!(query(&mut server, "known", json!({}))["total"], 2);
        fs::write(&edited, "<config><event></config>").unwrap();
        let partial = await_reply(
            || query(&mut server, "known", json!({})),
            |reply| reply["status"] == "partial",
        );
        assert_eq!(partial["total"], 1);
        assert_eq!(partial["incompleteSources"], json!([ADMIN]));
        assert_eq!(partial["complete"], false);
        assert_eq!(
            query(&mut server, "known", json!({"area":"global"}))["status"],
            "ok"
        );
        let effective = query(
            &mut server,
            "known",
            json!({"effectiveArea":"adminhtml","area":"global"}),
        );
        assert_eq!(effective["status"], "partial");
        assert_eq!(effective["incompleteSources"], json!([ADMIN]));
        assert_eq!(
            query(&mut server, "known", json!({"effectiveArea":"frontend"}))["status"],
            "ok"
        );
        fs::remove_file(edited).unwrap();
        await_reply(
            || query(&mut server, "known", json!({})),
            |reply| reply["status"] == "ok" && reply["total"] == 1,
        );
    }

    #[test]
    fn resolves_case_variants_across_scopes_after_merging_each_xml_scope() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        module(root, BASE, "Inspect_Base");
        module(root, ADMIN, "Inspect_Later");
        events(
            root,
            BASE,
            r#"<event name="Order_Placed"><observer name="log" instance="BaseLogger"/></event>"#,
        );
        events(
            root,
            ADMIN,
            r#"<event name="order_placed"><observer name="log" disabled="true"/></event>"#,
        );
        write_file(
            root,
            ORDER,
            "<?php return ['modules'=>['Inspect_Base'=>1,'Inspect_Later'=>1]];",
        );
        let mut server = start(&project, &state);
        let admin = query(
            &mut server,
            "order_placed",
            json!({"effectiveArea":"adminhtml"}),
        );
        assert_eq!(admin["status"], "ok");
        assert_eq!(admin["complete"], true);
        assert_eq!(admin["total"], 2);
        for row in admin["records"].as_array().unwrap() {
            assert_eq!(row["status"], "disabled", "{admin}");
            assert_eq!(row["decidedBy"], ADMIN);
            assert_eq!(row["instance"], "BaseLogger");
            assert_eq!(row["instanceFile"], BASE);
        }

        // The converter assigns the whole event after XML merge. An update of
        // the first spelling in a later module does not move its DOM position.
        events(
            root,
            BASE,
            r#"
<event name="Mixed"><observer name="first_only" instance="First"/><observer name="both" disabled="true"/></event>
<event name="mixed"><observer name="both" instance="Second"/></event>
<event name="Empty_Wins"><observer name="lost" instance="Lost"/></event>
<event name="empty_wins"/>"#,
        );
        events(
            root,
            LATER,
            r#"<event name="Mixed"><observer name="both" instance="LegacyUpdate"/></event>"#,
        );
        let global = await_reply(
            || query(&mut server, "mixed", json!({"effectiveArea":"global"})),
            |reply| reply["total"] == 4,
        );
        assert_eq!(global["records"][0]["status"], "applies", "{global}");
        assert_eq!(global["records"][0]["instance"], "Second");
        assert_eq!(global["records"][0]["key"], "mixed");
        for row in &global["records"].as_array().unwrap()[1..] {
            assert_eq!(row["status"], "overridden");
            assert_eq!(row["decidedBy"], BASE);
        }
        let empty = query(&mut server, "empty_wins", json!({"effectiveArea":"global"}));
        assert_eq!(empty["total"], 1);
        assert_eq!(empty["records"][0]["status"], "overridden");
        assert_eq!(empty["records"][0]["decidedBy"], BASE);
        let declared = query(&mut server, "mixed", json!({}));
        assert_eq!(declared["total"], 4);
        assert_eq!(declared["records"][0]["key"], "Mixed");
        assert_eq!(declared["records"][3]["key"], "mixed");

        events(
            root,
            BASE,
            r#"<event name="Shipped"><observer name="log" instance="GlobalLogger"/></event>"#,
        );
        events(
            root,
            ADMIN,
            r#"
<event name="Shipped"><observer name="log" disabled="true"/></event>
<event name="shipped"><observer name="inventory" instance="UpdateInventory"/></event>"#,
        );
        let combined = await_reply(
            || query(&mut server, "shipped", json!({"effectiveArea":"adminhtml"})),
            |reply| reply["total"] == 3,
        );
        let rows = combined["records"].as_array().unwrap();
        assert_eq!(
            rows.iter().filter(|row| row["status"] == "applies").count(),
            2
        );
        assert_eq!(
            rows.iter().find(|row| row["path"] == BASE).unwrap()["instance"],
            "GlobalLogger"
        );
        assert_eq!(
            rows.iter()
                .find(|row| row["declaredDisabled"] == true)
                .unwrap()["status"],
            "overridden"
        );
    }

    #[test]
    fn ignores_the_reserved_global_directory_at_runtime() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        module(root, BASE, "Inspect_Base");
        events(
            root,
            BASE,
            r#"<event name="placed"><observer name="log" instance="Handler"/></event>"#,
        );
        let unused = "src/vendor/inspect/base/etc/global/events.xml";
        events(
            root,
            unused,
            r#"<event name="placed"><observer name="log" disabled="true"/></event>"#,
        );
        write_file(
            root,
            ORDER,
            "<?php return ['modules'=>['Inspect_Base'=>1]];",
        );
        let mut server = start(&project, &state);
        for area in ["frontend", "global"] {
            let reply = query(&mut server, "placed", json!({"effectiveArea":area}));
            assert_eq!(reply["status"], "ok");
            assert_eq!(reply["complete"], true);
            assert_eq!(reply["records"][0]["path"], BASE);
            assert_eq!(reply["records"][0]["status"], "applies", "{reply}");
            assert_eq!(reply["records"][0]["decidedBy"], Value::Null);
            assert_eq!(reply["records"][1]["path"], unused);
            assert_eq!(reply["records"][1]["status"], "not_loaded");
        }
        let declared = query(&mut server, "placed", json!({"area":"global"}));
        assert_eq!(declared["total"], 2);
        write_file(root, unused, "<config><event></config>");
        drop(server);
        let mut restarted = start(&project, &state);
        let reply = query(
            &mut restarted,
            "placed",
            json!({"effectiveArea":"frontend"}),
        );
        assert_eq!(reply["status"], "ok");
        assert_eq!(reply["complete"], true);
        assert_eq!(
            query(&mut restarted, "placed", json!({}))["incompleteSources"],
            json!([unused])
        );
    }

    #[test]
    fn unreadable_observer_sources_only_affect_effective_coverage_when_loadable() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        let broken = "src/app/code/Inspect/Off/etc/events.xml";
        module(root, BASE, "Inspect_Base");
        module(root, broken, "Inspect_Off");
        events(
            root,
            BASE,
            r#"<event name="placed"><observer name="log" instance="Handler"/></event>"#,
        );
        write_file(root, broken, "<config><event></config>");
        let config = write_file(
            root,
            ORDER,
            "<?php return ['modules'=>['Inspect_Base'=>1]];",
        );
        let mut server = start(&project, &state);
        let options = json!({"effectiveArea":"frontend","module":"Inspect_Base"});
        let effective = query(&mut server, "placed", options.clone());
        assert_eq!(effective["status"], "ok", "{effective}");
        assert_eq!(effective["complete"], true);
        assert_eq!(effective["records"][0]["status"], "applies");
        let declarations = query(&mut server, "placed", json!({}));
        assert_eq!(declarations["status"], "partial");
        assert_eq!(declarations["incompleteSources"], json!([broken]));
        fs::write(
            &config,
            "<?php return ['modules'=>['Inspect_Base'=>1,'Inspect_Off'=>1]];",
        )
        .unwrap();
        let enabled = await_reply(
            || query(&mut server, "placed", options.clone()),
            |reply| reply["status"] == "partial",
        );
        assert_eq!(enabled["incompleteSources"], json!([broken]));
        fs::write(
            &config,
            "<?php return ['modules'=>['Inspect_Base'=>1,'Inspect_Off'=>0]];",
        )
        .unwrap();
        let disabled = await_reply(
            || query(&mut server, "placed", options.clone()),
            |reply| reply["status"] == "ok",
        );
        assert_eq!(disabled["complete"], true);
        fs::remove_file(root.join(broken).with_file_name("module.xml")).unwrap();
        let unknown_owner = await_reply(
            || query(&mut server, "placed", options.clone()),
            |reply| reply["status"] == "partial",
        );
        assert_eq!(unknown_owner["incompleteSources"], json!([broken]));
        fs::remove_file(config).unwrap();
        let unknown = await_reply(
            || query(&mut server, "placed", options.clone()),
            |reply| reply["mode"] == "candidates",
        );
        assert_eq!(unknown["incompleteSources"], json!([broken]));
        assert_eq!(unknown["complete"], false);
    }

    #[cfg(unix)]
    #[test]
    fn reads_a_linked_module_order_and_confines_observer_sources() {
        use std::os::unix::fs::symlink;

        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let root = project.path();
        let vendor = "src/deps/inspect/base/etc/events.xml";
        module(root, vendor, "Inspect_Base");
        events(
            root,
            vendor,
            r#"<event name="shipping"><observer name="base" instance="Shipping"/></event>"#,
        );
        write_file(
            root,
            "src/composer.json",
            r#"{"config":{"vendor-dir":"deps"}}"#,
        );
        events(
            root,
            BASE,
            r#"<event name="shipping"><observer name="obsolete" instance="Obsolete"/></event>"#,
        );
        module(root, ADMIN, "Inspect_Later");
        let external_events = events(
            outside.path(),
            "events.xml",
            r#"<event name="shipping"><observer name="external" instance="External"/></event>"#,
        );
        fs::create_dir_all(root.join(ADMIN).parent().unwrap()).unwrap();
        symlink(external_events, root.join(ADMIN)).unwrap();
        let excluded = events(
            root,
            "src/var/cache/copy.xml",
            r#"<event name="shipping"><observer name="generated" instance="Generated"/></event>"#,
        );
        symlink(excluded, root.join(LATER)).unwrap();
        fs::create_dir_all(root.join(ORDER).parent().unwrap()).unwrap();
        symlink("../../var/cache/modules.php", root.join(ORDER)).unwrap();
        let mut server = start(&project, &state);
        let options = json!({"effectiveArea":"adminhtml"});
        let missing = query(&mut server, "shipping", options.clone());
        assert_eq!(missing["mode"], "candidates");
        assert_eq!(missing["total"], 1);
        assert_eq!(missing["records"][0]["path"], vendor);

        let target = write_file(
            root,
            "src/var/cache/modules.php",
            "<?php return ['modules'=>['Inspect_Base'=>1]];",
        );
        let loaded = await_reply(
            || query(&mut server, "shipping", options.clone()),
            |reply| reply["records"][0]["status"] == "applies",
        );
        assert_eq!(loaded["complete"], true);
        let next = write_file(
            root,
            "src/var/cache/modules-new.php",
            "<?php return ['modules'=>['Inspect_Base'=>0]];",
        );
        fs::rename(next, target).unwrap();
        await_reply(
            || query(&mut server, "shipping", options.clone()),
            |reply| reply["records"][0]["status"] == "disabled_module",
        );

        // An external PHP alias cannot determine the load order for this checkout.
        fs::remove_file(root.join(ORDER)).unwrap();
        let external_config = write_file(
            outside.path(),
            "config.php",
            "<?php return ['modules'=>['Inspect_Base'=>1]];",
        );
        symlink(external_config, root.join(ORDER)).unwrap();
        await_reply(
            || query(&mut server, "shipping", options.clone()),
            |reply| reply["mode"] == "candidates",
        );
    }

    #[test]
    fn bounds_text_results_and_reports_an_oversized_source() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        module(root, BASE, "Inspect_Base");
        module(root, LATER, "Inspect_Later");
        let mut declarations = String::new();
        for i in 0..21 {
            declarations.push_str(&format!(r#"<event name="event_{i:02}">"#));
            for j in 0..11 {
                declarations.push_str(&format!(
                    r#"<observer name="observer_{j:02}" instance="Handler"/>"#
                ));
            }
            declarations.push_str("</event>");
        }
        events(root, BASE, &declarations);
        write_file(
            root,
            ORDER,
            "<?php return ['modules'=>['Inspect_Base'=>1]];",
        );
        let mut server = start(&project, &state);
        let text = tool(&mut server, json!({"eventName":"event_"}));
        assert!(text.contains("Found 21 event match(es)"));
        assert_eq!(text.matches("observer=observer_").count(), 200);
        assert!(text.contains("More results exist."));
        let resolved = tool(
            &mut server,
            json!({"eventName":"event_","effectiveArea":"global"}),
        );
        assert!(resolved.contains("Showing 200 of 231 records."));
        assert_eq!(resolved.matches("status=applies").count(), 200);
        assert_eq!(
            tool(&mut server, json!({"eventName":"missing"})),
            "No Magento events matched \"missing\"."
        );

        write_file(root, LATER, vec![b' '; 2 * 1024 * 1024 + 1]);
        let partial = await_reply(
            || query(&mut server, "missing", json!({})),
            |reply| reply["status"] == "partial",
        );
        assert_eq!(partial["incompleteSources"], json!([LATER]));
        assert_eq!(
            tool(&mut server, json!({"eventName":"missing"})),
            "Some observer declarations could not be read."
        );
    }
}

mod di {
    use super::*;

    const CATALOG: &str = "src/vendor/magento/module-catalog/etc/di.xml";
    const TARGET: &str = "Acme\\Service\\Target";
    const MODULE: &str = "src/app/code/Acme/Service";
    const GLOBAL: &str = "src/app/code/Acme/Service/etc/di.xml";
    const ADMIN: &str = "src/app/code/Acme/Service/etc/adminhtml/di.xml";
    const PRIMARY: &str = "src/app/etc/di.xml";

    fn tool(server: &mut Mcp, params: Value) -> String {
        server.call(
            "magento_inspect",
            json!({
                "mode":"query","queryType":"di-for-class","parametersJson":params.to_string()
            }),
        )
    }

    fn query(server: &mut Mcp, name: &str, options: Value) -> Value {
        let mut params = json!({"className":name,"format":"json"});
        params
            .as_object_mut()
            .unwrap()
            .extend(options.as_object().unwrap().clone());
        serde_json::from_str(&tool(server, params)).unwrap()
    }

    fn start(project: &TempDir, state: &TempDir) -> Mcp {
        let mut server = Mcp::start(project.path(), state.path());
        server.initialize();
        assert_eq!(server.configure()["status"], "ok");
        server
    }

    #[test]
    fn replays_the_catalog_di_declarations_in_text_and_json() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        write_module(
            project.path(),
            "src/vendor/magento/module-catalog",
            "Magento_Catalog",
        );
        let body = format!(
            "<?xml version=\"1.0\"?>\n{}{}",
            "\n".repeat(6),
            r#"<config>
    <type name="Magento\Theme\Block\Html\Topmenu">
        <plugin name="catalogTopmenu" type="Magento\Catalog\Plugin\Block\Topmenu"/>
    </type>
</config>"#
        );
        write_file(project.path(), CATALOG, body);
        let mut server = start(&project, &state);
        assert!(
            server
                .call("magento_inspect", json!({"mode":"help"}))
                .contains("- `di_config`:")
        );
        assert!(
            server
                .call(
                    "magento_inspect",
                    json!({"mode":"detailed_schema","queryType":"di"})
                )
                .contains("Required: className")
        );
        assert!(!state.path().join("index-v1").exists());

        let class = r"Magento\Theme\Block\Html\Topmenu";
        let plugin = r"Magento\Catalog\Plugin\Block\Topmenu";
        let expected = json!({
            "schemaVersion":1,"queryType":"di_config","query":class,
            "scope":{"module":null,"area":null,"path":null},"status":"ok",
            "total":2,"offset":0,"returned":2,"complete":true,"nextCursor":null,
            "records":[
                {"kind":"type","key":class,"path":CATALOG,"line":9,"module":"Magento_Catalog","area":"global","name":class,"arguments":[]},
                {"kind":"plugin","key":class,"path":CATALOG,"line":10,"module":"Magento_Catalog","area":"global",
                    "name":"catalogTopmenu","type":plugin,"sortOrder":0,"disabled":false}
            ]
        });
        assert_eq!(query(&mut server, class, json!({})), expected);
        assert_eq!(
            tool(&mut server, json!({"className":format!("  \\{class}  ")})),
            format!(
                "DI configuration for \"{class}\"\n\ntype declarations\n{CATALOG} -> type name={class}\n\nplugin declarations\n{CATALOG} -> plugin name=catalogTopmenu type={plugin} sortOrder=0 disabled=false scope=global"
            )
        );
        assert_eq!(
            query(&mut server, "topmenu", json!({}))["status"],
            "no_matches"
        );
        assert_eq!(
            query(&mut server, plugin, json!({}))["status"],
            "no_matches"
        );
    }

    #[test]
    fn returns_preference_roles_virtual_types_arguments_and_ordered_plugins() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        write_module(root, MODULE, "Acme_Service");
        write_module(root, "src", "Acme_Root");
        write_file(
            root,
            PRIMARY,
            r#"<config><preference for="Acme\Service\Target" type="AppDefault"/></config>"#,
        );
        write_file(
            root,
            "src/etc/di.xml",
            r#"<config><type name="Acme\Service\Target"/></config>"#,
        );
        write_file(root, ADMIN, r#"<config>
    <type name="Acme\Service\Target"><plugin name="zeta" type="Zeta" sortOrder="10"/><plugin name="alpha" disabled="TRUE" sortOrder="-7"/></type>
    <preference for="Acme\Service\Target" type="Acme\Service\Target"/>
</config>"#.replace('\n', "\r\n"));
        write_file(
            root,
            GLOBAL,
            r#"<config xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
    <!-- héllo 🛒 -->
    <virtualType name="Alias&amp;Xml" type="Acme\Service\Target"/>
    <virtualType name="Acme\Service\Target" type="Acme\Service\Target"/>
    <preference for="ServiceInterface" type="\Acme\Service\Target"/>
    <type name="Acme\Service\Target">
        <arguments><argument name="adapter" xsi:type="array"><item name="nested" xsi:type="string">x</item></argument><argument name="mode" xsi:type="string">strict</argument></arguments>
        <plugin name="global_plugin" type="GlobalPlugin" disabled="1" sortOrder="invalid"/>
    </type>
</config>"#,
        );
        let mut server = start(&project, &state);
        let reply = query(&mut server, &format!("\\{TARGET}"), json!({"limit":100}));
        assert_eq!(reply["status"], "ok", "{reply}");
        assert_eq!(reply["query"], format!("\\{TARGET}"));
        let rows = reply["records"].as_array().unwrap();
        assert_eq!(rows.len(), 12);
        assert!(rows.iter().all(|row| row["key"] == TARGET));
        let application = &rows[rows.len() - 2];
        assert_eq!(application["module"], Value::Null);
        assert_eq!(application["path"], PRIMARY);
        assert_eq!(application["area"], "global");
        assert_eq!(rows.last().unwrap()["module"], "Acme_Root");
        let admin = query(
            &mut server,
            TARGET,
            json!({"module":"Acme_Service", "area":"ADMINHTML","path":"./src//app/code/Acme"}),
        );
        let admin = admin["records"].as_array().unwrap();
        assert_eq!(
            admin
                .iter()
                .map(|row| row["kind"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["plugin", "plugin", "type", "preference", "preference"]
        );
        assert_eq!(admin[0]["name"], "alpha");
        assert_eq!(admin[0]["sortOrder"], -7);
        assert_eq!(admin[0]["disabled"], true);
        assert_eq!(admin[0]["type"], Value::Null);
        assert_eq!(admin[1]["name"], "zeta");
        assert_eq!(admin[0]["line"], 2);
        assert_eq!(admin[3]["role"], "for");
        assert_eq!(admin[4]["role"], "type");
        let global = query(&mut server, TARGET, json!({"path":GLOBAL}));
        assert_eq!(global["total"], 5);
        assert_eq!(global["records"][0]["name"], "Alias&Xml");
        assert_eq!(global["records"][0]["line"], 3);
        assert_eq!(global["records"][2]["role"], "type");
        assert_eq!(
            global["records"][3]["arguments"],
            json!(["adapter", "mode"])
        );
        assert_eq!(global["records"][4]["disabled"], true);
        assert_eq!(global["records"][4]["sortOrder"], 0);
        let alias = query(&mut server, "Alias&Xml", json!({}));
        assert_eq!(alias["total"], 1);
        assert_eq!(alias["records"][0]["type"], TARGET);
        let text = tool(&mut server, json!({"className":TARGET}));
        assert!(text.contains("preferences for class\n"));
        assert!(text.contains("preferences using class as implementation\n"));
        assert!(text.contains("virtual type declarations\n"));
        assert!(text.contains("arguments=adapter, mode"));
    }

    #[test]
    fn di_cursors_follow_source_edits_and_malformed_files_clear_old_facts() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        write_module(root, MODULE, "Acme_Service");
        let global = write_file(
            root,
            GLOBAL,
            format!(
                r#"<config><type name="{TARGET}"><plugin name="check" type="Check"/></type></config>"#
            ),
        );
        let admin = write_file(
            root,
            ADMIN,
            format!(r#"<config><preference for="{TARGET}" type="Admin"/></config>"#),
        );
        let mut server = start(&project, &state);
        let first = query(
            &mut server,
            TARGET,
            json!({"limit":"1","module":"Acme_Service"}),
        );
        assert_eq!(first["total"], 3);
        assert_eq!(first["complete"], false);
        assert_eq!(first["records"][0]["path"], ADMIN);
        let cursor = first["nextCursor"].clone();
        let second = query(
            &mut server,
            TARGET,
            json!({"module":"Acme_Service","cursor":cursor}),
        );
        assert_eq!(second["offset"], 1);
        assert_eq!(second["returned"], 2);
        assert_eq!(second["complete"], true);
        assert_eq!(
            query(
                &mut server,
                TARGET,
                json!({"area":"global","cursor":cursor})
            )["status"],
            "stale_cursor"
        );
        for options in [
            json!({"cursor":"abc"}),
            json!({"limit":0}),
            json!({"limit":101}),
            json!({"effectiveArea":"global"}),
            json!({"path":"../src"}),
        ] {
            assert_eq!(
                query(&mut server, TARGET, options)["status"],
                "invalid_request"
            );
        }
        assert_eq!(
            query(&mut server, "", json!({}))["status"],
            "invalid_request"
        );
        assert!(
            tool(&mut server, json!({"className":TARGET, "area":"global"})).contains("require")
        );
        assert!(
            tool(&mut server, json!({"className":TARGET, "format":"csv"}))
                .contains("format must be")
        );
        assert_eq!(
            tool(&mut server, json!({"className":"Other"})),
            "No DI configuration matched \"Other\"."
        );

        fs::write(&global, "<config><type></config>").unwrap();
        let partial = await_reply(
            || query(&mut server, TARGET, json!({})),
            |reply| reply["status"] == "partial",
        );
        assert_eq!(partial["incompleteSources"], json!([GLOBAL]));
        assert_eq!(partial["records"].as_array().unwrap().len(), 1);
        assert_eq!(partial["complete"], false);
        assert!(
            tool(&mut server, json!({"className":TARGET}))
                .contains("Some DI configuration files could not be read.")
        );
        assert_eq!(
            tool(&mut server, json!({"className":"Other"})),
            "Some DI configuration files could not be read."
        );
        assert_eq!(
            query(&mut server, TARGET, json!({"area":"adminhtml"}))["status"],
            "ok"
        );
        assert_eq!(
            query(
                &mut server,
                TARGET,
                json!({"module":"Acme_Service","cursor":cursor})
            )["status"],
            "stale_cursor"
        );

        fs::write(
            &global,
            format!(r#"<config><virtualType name="Replacement" type="{TARGET}"/></config>"#),
        )
        .unwrap();
        await_reply(
            || query(&mut server, TARGET, json!({})),
            |reply| reply["status"] == "ok" && reply["total"] == 2,
        );
        fs::remove_file(admin).unwrap();
        let final_page = await_reply(
            || query(&mut server, TARGET, json!({})),
            |reply| reply["total"] == 1,
        );
        assert_eq!(final_page["records"][0]["name"], "Replacement");
        drop(server);
        let mut restarted = start(&project, &state);
        assert_eq!(query(&mut restarted, TARGET, json!({})), final_page);
    }

    #[cfg(unix)]
    #[test]
    fn di_uses_configured_vendor_roots_and_confines_source_aliases() {
        use std::os::unix::fs::symlink;

        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let root = project.path();
        let custom = "src/deps/acme/service";
        let old = "src/vendor/acme/service";
        write_module(root, custom, "Acme_Service");
        write_module(root, old, "Acme_Stale");
        write_module(root, MODULE, "Acme_Service");
        let body = format!(r#"<config><type name="{TARGET}"/></config>"#);
        write_file(
            root,
            "src/composer.json",
            r#"{"config":{"vendor-dir":"deps"}}"#,
        );
        let installed = format!("{custom}/etc/di.xml");
        write_file(root, &installed, &body);
        write_file(root, &format!("{old}/etc/di.xml"), &body);
        let external = write_file(outside.path(), "di.xml", &body);
        symlink(external, root.join(GLOBAL)).unwrap();
        let excluded = write_file(root, "src/var/cache/ignored.xml", &body);
        fs::create_dir_all(root.join(ADMIN).parent().unwrap()).unwrap();
        symlink(excluded, root.join(ADMIN)).unwrap();
        let mut server = start(&project, &state);
        let initial = query(&mut server, TARGET, json!({}));
        assert_eq!(initial["status"], "ok");
        assert_eq!(initial["total"], 1);
        assert_eq!(initial["records"][0]["path"], installed);
        assert_eq!(initial["records"][0]["module"], "Acme_Service");
        write_file(root, "src/composer.json", "{}");
        let changed = await_reply(
            || query(&mut server, TARGET, json!({})),
            |reply| reply["records"][0]["module"] == "Acme_Stale",
        );
        assert_eq!(changed["total"], 1);
        fs::create_dir_all(root.join(PRIMARY).parent().unwrap()).unwrap();
        write_file(root, PRIMARY, vec![b' '; 2 * 1024 * 1024 + 1]);
        let partial = await_reply(
            || query(&mut server, TARGET, json!({})),
            |reply| reply["status"] == "partial",
        );
        assert_eq!(partial["incompleteSources"], json!([PRIMARY]));
    }
}

mod layout {
    use super::*;

    const CATALOG: &str = "src/vendor/magento/module-catalog";
    const CATALOG_LAYOUT: &str =
        "src/vendor/magento/module-catalog/view/frontend/layout/test_index_index.xml";
    const CATALOG_SECOND: &str =
        "src/vendor/magento/module-catalog/view/frontend/layout/test_index_index2.xml";
    const THEME: &str = "src/app/design/frontend/Acme/luma/Magento_Checkout";
    const BASE_OVERRIDE: &str =
        "src/app/design/frontend/Acme/luma/Magento_Checkout/layout/override/base/acme_checkout.xml";
    const PARENT_OVERRIDE: &str = "src/app/design/frontend/Acme/luma/Magento_Checkout/layout/override/theme/Magento/luma/acme_checkout.xml";

    fn tool(server: &mut Mcp, params: Value) -> String {
        server.call(
            "magento_inspect",
            json!({
                "mode":"query","queryType":"layout","parametersJson":params.to_string()
            }),
        )
    }

    fn query(server: &mut Mcp, name: &str, options: Value) -> Value {
        let mut params = json!({"name":name,"format":"json"});
        params
            .as_object_mut()
            .unwrap()
            .extend(options.as_object().unwrap().clone());
        serde_json::from_str(&tool(server, params)).unwrap()
    }

    fn start(project: &TempDir, state: &TempDir) -> Mcp {
        let mut server = Mcp::start(project.path(), state.path());
        server.initialize();
        assert_eq!(server.configure()["status"], "ok");
        server
    }

    #[test]
    fn replays_shared_module_layout_fixture_in_text_and_json() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        write_module(root, CATALOG, "Magento_Catalog");
        let body = r#"<?xml version="1.0"?>

<page xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:noNamespaceSchemaLocation="urn:magento:framework:View/Layout/etc/page_configuration.xsd">
    <body>
        <container name="test_index_index_container">
            <block name="test_index_index_block"/>
        </container>
        <container name="test_index_index_container2">
            <block name="test_index_index_block2"/>
        </container>
    </body>
</page>"#;
        write_file(root, CATALOG_LAYOUT, body);
        write_file(root, CATALOG_SECOND, "<page><body/></page>");
        let mut server = start(&project, &state);
        assert!(
            server
                .call("magento_inspect", json!({"mode":"help"}))
                .contains("- `layout_entities`:")
        );
        assert!(
            server
                .call(
                    "magento_inspect",
                    json!({"mode":"detailed_schema","queryType":"layout"})
                )
                .contains("Required: name")
        );
        assert!(!state.path().join("index-v1").exists());

        let reply = query(&mut server, "test_index", json!({"limit":100}));
        assert_eq!(reply["status"], "ok", "{reply}");
        assert_eq!(reply["complete"], true);
        let rows = reply["records"].as_array().unwrap();
        assert_eq!(
            rows.iter()
                .map(|row| row["kind"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "layout_handle",
                "layout_handle",
                "block",
                "block",
                "container",
                "container"
            ]
        );
        assert!(
            rows.iter()
                .all(|row| row["area"] == "frontend" && row["module"] == "Magento_Catalog")
        );
        assert_eq!(
            rows[0],
            json!({"kind":"layout_handle","key":"test_index_index","name":"test_index_index",
            "path":CATALOG_LAYOUT,"line":null,"module":"Magento_Catalog","area":"frontend"})
        );
        assert_eq!(rows[1]["path"], CATALOG_SECOND);
        assert_eq!(
            rows[3],
            json!({"kind":"block","key":"test_index_index_block2","name":"test_index_index_block2",
            "path":CATALOG_LAYOUT,"line":9,"module":"Magento_Catalog","area":"frontend","class":null,"template":null})
        );
        assert_eq!(
            rows[5],
            json!({"kind":"container","key":"test_index_index_container2","name":"test_index_index_container2",
            "path":CATALOG_LAYOUT,"line":8,"module":"Magento_Catalog","area":"frontend","htmlTag":null,"htmlClass":null})
        );
        let text = tool(&mut server, json!({"name":"test_index_index_block2"}));
        assert_eq!(
            text,
            format!(
                "Layout entities for \"test_index_index_block2\"\n\nblocks\ntest_index_index_block2 -> {CATALOG_LAYOUT} class=- template=-"
            )
        );
        assert_eq!(
            query(&mut server, "test_index", json!({"area":"adminhtml"}))["status"],
            "no_matches"
        );
        assert_eq!(
            tool(&mut server, json!({"name":"missing"})),
            "No layout handles, blocks, or containers matched \"missing\"."
        );
    }

    #[test]
    fn returns_theme_overrides_in_their_source_area_and_keeps_duplicate_declarations() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        write_module(root, "src", "Acme_Root");
        let page = r#"<page>
    <body><container name="acme_checkout.container" htmlTag="section" htmlClass="checkout wide"><block name="acme_checkout.block" class="Acme\Checkout\Block" template="Magento_Checkout::summary.phtml"/></container></body>
</page>"#;
        for path in [BASE_OVERRIDE, PARENT_OVERRIDE] {
            write_file(root, path, page);
        }
        for suffix in [
            "other/base/acme_checkout.xml",
            "override/theme/Magento/acme_checkout.xml",
            "override/base/extra/acme_checkout.xml",
        ] {
            write_file(root, &format!("{THEME}/layout/{suffix}"), page);
        }
        let direct = format!("{THEME}/page_layout/summary.xml");
        write_file(
            root,
            &direct,
            r#"<layout><referenceContainer name="lookalike" remove="true"><block name="repeat" template="One.phtml"/><block name="repeat" template="Two.phtml"/></referenceContainer><referenceBlock name="lookalike"/><container name="lookalike.real"/></layout>"#,
        );
        let vendor =
            "src/vendor/magento/theme-adminhtml-backend/Magento_Backend/layout/vendor_page.xml";
        write_file(root, vendor, "<page/>");
        write_file(
            root,
            "src/vendor/acme/blue/composer.json",
            r#"{"type":"magento2-theme"}"#,
        );
        let custom = "src/vendor/acme/blue/Magento_Catalog/layout/custom_page.xml";
        write_file(root, custom, "<page/>");
        let mut server = start(&project, &state);
        let reply = query(
            &mut server,
            "ACME_CHECKOUT",
            json!({"area":"FRONTEND","module":"Magento_Checkout"}),
        );
        assert_eq!(reply["status"], "ok", "{reply}");
        assert_eq!(reply["total"], 6);
        for (index, row) in reply["records"].as_array().unwrap().iter().enumerate() {
            assert_eq!(
                row["path"],
                if index % 2 == 0 {
                    BASE_OVERRIDE
                } else {
                    PARENT_OVERRIDE
                }
            );
            assert_eq!(row["area"], "frontend");
            assert_eq!(row["module"], "Magento_Checkout");
            assert_eq!(row["line"], if index < 2 { Value::Null } else { json!(2) });
        }
        assert_eq!(
            reply["records"][2]["template"],
            "Magento_Checkout::summary.phtml"
        );
        assert_eq!(reply["records"][4]["htmlClass"], "checkout wide");
        let repeated = query(&mut server, "repeat", json!({"path":direct}));
        assert_eq!(repeated["total"], 2);
        assert_eq!(repeated["records"][0]["template"], "One.phtml");
        assert_eq!(repeated["records"][1]["template"], "Two.phtml");
        assert_eq!(repeated["records"][1]["line"], 1);
        assert_eq!(query(&mut server, "lookalike", json!({}))["total"], 1);
        let installed = query(&mut server, "vendor_page", json!({}));
        assert_eq!(installed["records"][0]["area"], "adminhtml");
        assert_eq!(installed["records"][0]["module"], "Magento_Backend");
        let unlabelled = query(&mut server, "custom_page", json!({}));
        assert_eq!(unlabelled["records"][0]["module"], "Magento_Catalog");
        assert_eq!(unlabelled["records"][0]["area"], Value::Null);
        assert_eq!(
            query(&mut server, "custom_page", json!({"area":"frontend"}))["status"],
            "no_matches"
        );

        fs::remove_file(root.join(BASE_OVERRIDE)).unwrap();
        let changed = await_reply(
            || {
                query(
                    &mut server,
                    "acme_checkout",
                    json!({"module":"Magento_Checkout"}),
                )
            },
            |reply| reply["total"] == 3,
        );
        assert!(
            changed["records"]
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row["path"] == PARENT_OVERRIDE)
        );
        write_file(
            root,
            "src/vendor/acme/blueprint/theme.xml",
            "<theme><title>Blueprint</title></theme>",
        );
        let registered = "src/vendor/acme/blueprint/Magento_Catalog/layout/newly_added.xml";
        write_file(root, registered, "<page/>");
        let added = await_reply(
            || query(&mut server, "newly_added", json!({})),
            |reply| reply["total"] == 1,
        );
        assert_eq!(added["records"][0]["path"], registered);
        assert_eq!(added["records"][0]["module"], "Magento_Catalog");
    }

    #[test]
    fn composer_theme_area_comes_from_literal_registration() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        let theme = "src/vendor/hyva-themes/magento2-default-theme";
        let module = format!("{CATALOG}/view/frontend/layout/catalog_product_view.xml");
        let theme_layout = format!("{theme}/Magento_Catalog/layout/catalog_product_view.xml");
        write_module(root, CATALOG, "Magento_Catalog");
        write_file(root, &module, "<page><body/></page>");
        write_file(
            root,
            &format!("{theme}/composer.json"),
            r#"{"type":"magento2-theme"}"#,
        );
        write_file(
            root,
            &theme_layout,
            r#"<page><body><container name="product.detail.page.container"><block name="product.detail.page"/></container></body></page>"#,
        );
        let registration = write_file(
            root,
            &format!("{theme}/registration.php"),
            r#"<?php
            use Magento\Framework\Component\ComponentRegistrar;
            ComponentRegistrar::register(ComponentRegistrar::THEME, 'frontend/Hyva/default', __DIR__);
            "#,
        );
        let mut server = start(&project, &state);
        assert_eq!(
            query(&mut server, "catalog_product_view", json!({}))["total"],
            2
        );
        let frontend = json!({"area":"frontend","module":"Magento_Catalog"});
        let handles = query(&mut server, "catalog_product_view", frontend.clone());
        assert_eq!(handles["status"], "ok");
        assert_eq!(handles["complete"], true);
        assert_eq!(handles["total"], 2, "{handles}");
        assert!(
            handles["records"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["path"] == theme_layout)
        );
        let entities = query(&mut server, "product.detail.page", frontend.clone());
        assert_eq!(entities["status"], "ok");
        assert_eq!(entities["complete"], true);
        assert_eq!(entities["total"], 2);
        for (row, kind) in entities["records"]
            .as_array()
            .unwrap()
            .iter()
            .zip(["block", "container"])
        {
            assert_eq!(row["kind"], kind);
            assert_eq!(row["path"], theme_layout);
            assert_eq!(row["area"], "frontend");
        }

        fs::write(
            &registration,
            r#"<?php
            \Magento\Framework\Component\ComponentRegistrar::register(
                \Magento\Framework\Component\ComponentRegistrar::THEME,
                "adminhtml/Hyva/default",
                __DIR__,
            );
            "#,
        )
        .unwrap();
        let admin = await_reply(
            || {
                query(
                    &mut server,
                    "product.detail.page",
                    json!({"area":"adminhtml"}),
                )
            },
            |reply| reply["total"] == 2,
        );
        assert_eq!(admin["records"][0]["area"], "adminhtml");
        assert_eq!(
            query(&mut server, "product.detail.page", frontend)["status"],
            "no_matches"
        );
    }

    #[test]
    fn layout_pages_follow_edits_moves_and_xml_failures() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        let module = write_module(root, "src/app/code/Acme/Catalog", "Acme_Catalog");
        let base = "src/app/code/Acme/Catalog/view/base/page_layout/shop.xml";
        let frontend = "src/app/code/Acme/Catalog/view/frontend/layout/shop_item.xml";
        let old = write_file(
            root,
            base,
            "<layout>\r\n<!-- Test 🛒 -->\r\n<container name=\"shop\"><block name=\"item.shop\"/></container></layout>",
        );
        let edited = write_file(
            root,
            frontend,
            r#"<page><body><block name="shop.item"/></body></page>"#,
        );
        let mut server = start(&project, &state);
        let first = query(
            &mut server,
            "shop",
            json!({"module":"Acme_Catalog","limit":2}),
        );
        assert_eq!(first["total"], 5, "{first}");
        assert_eq!(first["records"][0]["area"], "base");
        assert_eq!(first["complete"], false);
        let cursor = first["nextCursor"].clone();
        let page = query(
            &mut server,
            "shop",
            json!({"module":"Acme_Catalog","cursor":cursor}),
        );
        assert_eq!(page["offset"], 2);
        assert_eq!(page["complete"], true);
        assert_eq!(page["records"][0]["key"], "shop.item");
        assert_eq!(page["records"][2]["line"], 3);
        assert_eq!(
            query(&mut server, "shop", json!({"cursor":cursor,"area":"base"}))["status"],
            "stale_cursor"
        );
        for options in [
            json!({"cursor":"abc"}),
            json!({"effectiveArea":"global"}),
            json!({"path":"../src"}),
            json!({"limit":101}),
        ] {
            assert_eq!(
                query(&mut server, "shop", options)["status"],
                "invalid_request"
            );
        }
        assert_eq!(
            query(&mut server, "", json!({}))["status"],
            "invalid_request"
        );
        assert!(tool(&mut server, json!({"name":"shop","area":"base"})).contains("require"));

        fs::write(&edited, "<page><body></page>").unwrap();
        let partial = await_reply(
            || query(&mut server, "shop", json!({})),
            |reply| reply["status"] == "partial",
        );
        assert_eq!(partial["incompleteSources"], json!([frontend]));
        assert_eq!(partial["total"], 4);
        assert_eq!(partial["complete"], false);
        assert_eq!(
            query(&mut server, "shop", json!({"area":"base"}))["status"],
            "ok"
        );
        assert_eq!(
            query(
                &mut server,
                "shop",
                json!({"module":"Acme_Catalog","cursor":cursor})
            )["status"],
            "stale_cursor"
        );
        fs::remove_file(edited).unwrap();

        fs::write(&module, "<config><module name=\"Acme_Renamed\"/></config>").unwrap();
        let moved_to = root.join("src/app/code/Acme/Catalog/view/adminhtml/layout/renamed.xml");
        fs::create_dir_all(moved_to.parent().unwrap()).unwrap();
        fs::rename(old, &moved_to).unwrap();
        let created = write_file(
            root,
            "src/app/code/Acme/Catalog/view/frontend/layout/created.xml",
            r#"<page><body><container name="added.container" htmlTag="section" htmlClass="hce"><block name="added.block" template="Acme_Renamed::added.phtml"/></container></body></page>"#,
        );
        let moved = await_reply(
            || {
                query(
                    &mut server,
                    "renamed",
                    json!({"module":"Acme_Renamed","area":"adminhtml"}),
                )
            },
            |reply| reply["total"] == 1,
        );
        assert_eq!(
            moved["records"][0]["path"],
            "src/app/code/Acme/Catalog/view/adminhtml/layout/renamed.xml"
        );
        assert_eq!(
            query(
                &mut server,
                "shop",
                json!({"path":"src/app/code/Acme/Catalog/view/base"})
            )["status"],
            "no_matches"
        );
        assert!(
            tool(&mut server, json!({"name":"added"})).contains("htmlTag=section htmlClass=hce")
        );
        fs::remove_file(created).unwrap();
        await_reply(
            || query(&mut server, "added", json!({})),
            |reply| reply["status"] == "no_matches",
        );
    }

    #[cfg(unix)]
    #[test]
    fn layout_respects_checkout_boundaries_and_composer_vendor_dir() {
        use std::os::unix::fs::symlink;

        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let root = project.path();
        let package = "src/deps/acme/shop";
        let fallback = "src/vendor/acme/shop";
        write_module(root, package, "Acme_Shop");
        write_module(root, fallback, "Acme_Stale");
        write_file(
            root,
            "src/composer.json",
            r#"{"config":{"vendor-dir":"deps"}}"#,
        );
        let local = format!("{package}/view/frontend/layout/boundary.xml");
        let ignored = format!("{fallback}/view/frontend/layout/boundary.xml");
        write_file(root, &local, "<page/>");
        write_file(root, &ignored, "<page/>");
        let bad = write_file(
            outside.path(),
            "outside.xml",
            r#"<page><block name="boundary.outside"/></page>"#,
        );
        let cache = write_file(
            root,
            "src/var/cache/output.xml",
            r#"<page><block name="boundary.cache"/></page>"#,
        );
        let missing = root.join(format!("{THEME}/layout"));
        fs::create_dir_all(&missing).unwrap();
        symlink(bad, missing.join("boundary_outside.xml")).unwrap();
        symlink(cache, missing.join("boundary_cache.xml")).unwrap();
        let mut server = start(&project, &state);
        let current = query(&mut server, "boundary", json!({}));
        assert_eq!(current["status"], "ok", "{current}");
        assert_eq!(current["total"], 1);
        assert_eq!(current["records"][0]["path"], local);
        write_file(root, "src/composer.json", "{}");
        let changed = await_reply(
            || query(&mut server, "boundary", json!({})),
            |reply| reply["records"][0]["module"] == "Acme_Stale",
        );
        assert_eq!(changed["total"], 1);
        assert_eq!(changed["records"][0]["path"], ignored);
    }

    #[test]
    fn text_layout_limits_keep_json_declarations_available() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        write_module(root, CATALOG, "Magento_Catalog");
        for i in 0..21 {
            write_file(
                root,
                &format!("{CATALOG}/view/frontend/layout/repeated_{i:02}.xml"),
                r#"<page><body><block name="repeated.block" class="Handler"/><block name="repeated.block" class="Handler"/></body></page>"#,
            );
        }
        let mut server = start(&project, &state);
        let text = tool(&mut server, json!({"name":"repeated"}));
        assert_eq!(text.matches("class=Handler").count(), 10);
        assert_eq!(
            text.lines()
                .filter(|line| line.starts_with("repeated_"))
                .count(),
            20
        );
        assert!(text.contains("More results exist."));
        let result = query(&mut server, "repeated", json!({"limit":100}));
        assert_eq!(result["total"], 63);
        assert_eq!(result["complete"], true);
    }
}

mod ui_component {
    use super::*;

    const CATALOG: &str = "src/vendor/magento/module-catalog";
    const COMPONENT: &str =
        "src/vendor/magento/module-catalog/view/frontend/ui_component/recently_viewed.xml";
    const SECOND: &str =
        "src/vendor/magento/module-catalog/view/frontend/ui_component/recently_viewed_2.xml";

    fn tool(server: &mut Mcp, params: Value) -> String {
        server.call(
            "magento_inspect",
            json!({
                "mode":"query","queryType":"ui-components","parametersJson":params.to_string()
            }),
        )
    }

    fn query(server: &mut Mcp, name: &str, options: Value) -> Value {
        let mut params = json!({"name":name,"format":"json"});
        params
            .as_object_mut()
            .unwrap()
            .extend(options.as_object().unwrap().clone());
        serde_json::from_str(&tool(server, params)).unwrap()
    }

    fn start(project: &TempDir, state: &TempDir) -> Mcp {
        let mut server = Mcp::start(project.path(), state.path());
        server.initialize();
        assert_eq!(server.configure()["status"], "ok");
        server
    }

    #[test]
    fn replays_the_recently_viewed_text_and_json_contract() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        write_module(root, CATALOG, "Magento_Catalog");
        let body = r#"<listing xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:noNamespaceSchemaLocation="urn:magento:module:Magento_Ui:etc/ui_configuration.xsd"><dataSource name="products"/></listing>"#;
        write_file(root, COMPONENT, body);
        write_file(root, SECOND, body);
        let mut server = start(&project, &state);
        assert!(
            server
                .call("magento_inspect", json!({"mode":"help"}))
                .contains("- `ui_component`:")
        );
        assert!(
            server
                .call(
                    "magento_inspect",
                    json!({"mode":"detailed_schema","queryType":"ui"})
                )
                .contains("Required: name")
        );
        assert!(!state.path().join("index-v1").exists());

        let reply = query(
            &mut server,
            "  RECENTLY_VIEWED  ",
            json!({"module":"Magento_Catalog","area":"FRONTEND"}),
        );
        assert_eq!(
            reply,
            json!({
                "schemaVersion":1,"queryType":"ui_component","query":"RECENTLY_VIEWED",
                "scope":{"module":"Magento_Catalog","area":"frontend","path":null},
                "status":"ok","total":2,"offset":0,"returned":2,"complete":true,"nextCursor":null,
                "records":[
                    {"kind":"ui_component","key":"recently_viewed","name":"recently_viewed","path":COMPONENT,
                        "line":null,"module":"Magento_Catalog","area":"frontend","rootTag":"listing"},
                    {"kind":"ui_component","key":"recently_viewed_2","name":"recently_viewed_2","path":SECOND,
                        "line":null,"module":"Magento_Catalog","area":"frontend","rootTag":"listing"}
                ]
            })
        );
        assert_eq!(
            tool(&mut server, json!({"name":"recently_viewed_2"})),
            format!(
                "Found 1 UI component match(es) for \"recently_viewed_2\".\n\nrecently_viewed_2\nfile: {SECOND}\nrootTag: listing"
            )
        );
        assert_eq!(
            tool(&mut server, json!({"name":"missing"})),
            "No UI components matched \"missing\"."
        );
        assert_eq!(
            query(
                &mut server,
                "VIEWED",
                json!({"path":"./src//vendor/magento/module-catalog"})
            )["total"],
            2
        );
    }

    #[test]
    fn returns_module_and_theme_candidates_including_registered_composer_themes() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        write_module(root, CATALOG, "Magento_Catalog");
        write_module(root, "src", "Acme_Root");
        write_file(root, COMPONENT, "<listing/>");
        let local =
            "src/app/design/frontend/Acme/shop/Magento_Catalog/ui_component/recently_viewed.xml";
        let composer_theme = "src/deps/hyva-themes/magento2-default-theme";
        let installed =
            format!("{composer_theme}/Magento_Catalog/ui_component/recently_viewed.xml");
        write_file(
            root,
            "src/composer.json",
            r#"{"config":{"vendor-dir":"deps"}}"#,
        );
        write_file(
            root,
            &format!("{composer_theme}/composer.json"),
            r#"{"type":"magento2-theme"}"#,
        );
        write_file(
            root,
            &format!("{composer_theme}/registration.php"),
            r#"<?php
            use Magento\Framework\Component\ComponentRegistrar;
            ComponentRegistrar::register(ComponentRegistrar::THEME, 'frontend/Hyva/default', __DIR__);
        "#,
        );
        write_file(root, &installed, r#"<ui:form xmlns:ui="urn:acme:ui"/>"#);
        write_file(root, local, "<form/>");
        let module_path = "src/app/code/Acme/Catalog";
        write_module(root, module_path, "Magento_Catalog");
        let deployed = format!("{module_path}/view/frontend/ui_component/recently_viewed.xml");
        write_file(root, &deployed, "<listing/>");
        let root_component = "src/view/base/ui_component/recently_viewed.xml";
        write_file(root, root_component, "<container/>");
        write_file(
            root,
            &format!("{module_path}/view/adminhtml/ui_component/recently_viewed.xml"),
            "<form/>",
        );
        write_file(
            root,
            &format!("{module_path}/view/frontend/ui_component/nested/recently_viewed.xml"),
            "<listing/>",
        );
        write_file(
            root,
            &format!("{module_path}/view/frontend/ui_component/recently_viewed.html"),
            "<listing/>",
        );
        write_file(
            root,
            &format!("{module_path}/view/frontend/layout/recently_viewed.xml"),
            "<page/>",
        );
        let mut server = start(&project, &state);
        // The configured vendor directory supersedes the conventional vendor path.
        let all = query(&mut server, "recently_viewed", json!({}));
        assert_eq!(all["total"], 5, "{all}");
        let filtered = query(
            &mut server,
            "recently_viewed",
            json!({"module":"Magento_Catalog","area":"frontend"}),
        );
        assert_eq!(filtered["status"], "ok");
        assert_eq!(filtered["total"], 3);
        assert_eq!(filtered["records"][0]["path"], deployed);
        assert_eq!(filtered["records"][1]["path"], local);
        assert_eq!(filtered["records"][2]["path"], installed);
        assert_eq!(filtered["records"][2]["rootTag"], "ui:form");
        let base = query(
            &mut server,
            "recently_viewed",
            json!({"area":"base","module":"Acme_Root"}),
        );
        assert_eq!(base["records"][0]["path"], root_component);
        assert_eq!(base["records"][0]["rootTag"], "container");

        write_file(
            root,
            &format!("{composer_theme}/registration.php"),
            r#"<?php
            use Magento\Framework\Component\ComponentRegistrar;
            ComponentRegistrar::register(ComponentRegistrar::THEME, 'adminhtml/Hyva/default', __DIR__);
        "#,
        );
        let updated = await_reply(
            || {
                query(
                    &mut server,
                    "recently_viewed",
                    json!({"module":"Magento_Catalog","area":"adminhtml","path":installed}),
                )
            },
            |reply| reply["total"] == 1,
        );
        assert_eq!(updated["records"][0]["rootTag"], "ui:form");
        assert_eq!(
            query(
                &mut server,
                "recently_viewed",
                json!({"module":"Magento_Catalog","area":"frontend"})
            )["total"],
            2
        );
    }

    #[test]
    fn component_pages_follow_edits_moves_and_xml_failures() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        let metadata = write_module(root, CATALOG, "Magento_Catalog");
        let first = write_file(root, COMPONENT, "<listing/>");
        let second = write_file(root, SECOND, "<listing/>");
        let mut server = start(&project, &state);
        let scope = || json!({"module":"Magento_Catalog","limit":1});
        let page = query(&mut server, "viewed", scope());
        assert_eq!(page["total"], 2);
        assert_eq!(page["complete"], false);
        let cursor = page["nextCursor"].clone();
        let next = query(
            &mut server,
            "viewed",
            json!({"module":"Magento_Catalog","cursor":cursor}),
        );
        assert_eq!(next["offset"], 1);
        assert_eq!(next["complete"], true);
        assert_eq!(next["records"][0]["path"], SECOND);
        assert_eq!(
            query(
                &mut server,
                "viewed",
                json!({"cursor":cursor,"area":"base"})
            )["status"],
            "stale_cursor"
        );
        for options in [
            json!({"cursor":"abc"}),
            json!({"effectiveArea":"global"}),
            json!({"path":"../src"}),
            json!({"limit":0}),
        ] {
            assert_eq!(
                query(&mut server, "viewed", options)["status"],
                "invalid_request"
            );
        }
        assert_eq!(
            query(&mut server, "", json!({}))["status"],
            "invalid_request"
        );
        assert!(tool(&mut server, json!({"name":"viewed","area":"base"})).contains("require"));

        fs::write(&second, "<form/>").unwrap();
        let changed = await_reply(
            || {
                query(
                    &mut server,
                    "viewed",
                    json!({"module":"Magento_Catalog","cursor":cursor}),
                )
            },
            |reply| reply["status"] == "stale_cursor",
        );
        assert_eq!(changed["complete"], false);
        assert_eq!(
            query(&mut server, "recently_viewed_2", json!({}))["records"][0]["rootTag"],
            "form"
        );
        fs::write(&first, "<listing><settings></listing>").unwrap();
        let partial = await_reply(
            || query(&mut server, "viewed", json!({})),
            |reply| reply["status"] == "partial",
        );
        assert_eq!(partial["incompleteSources"], json!([COMPONENT]));
        assert_eq!(partial["total"], 2);
        assert_eq!(partial["complete"], false);
        assert_eq!(partial["records"][0]["rootTag"], "-");
        assert_eq!(
            query(&mut server, "recently_viewed_2", json!({}))["status"],
            "ok"
        );
        assert_eq!(
            query(&mut server, "viewed", json!({"path":SECOND}))["status"],
            "ok"
        );
        fs::remove_file(first).unwrap();

        let moved_to = root.join(format!(
            "{CATALOG}/view/adminhtml/ui_component/renamed_grid.xml"
        ));
        fs::create_dir_all(moved_to.parent().unwrap()).unwrap();
        fs::rename(second, &moved_to).unwrap();
        fs::write(
            metadata,
            "<config><module name=\"Magento_NewCatalog\"/></config>",
        )
        .unwrap();
        let renamed = await_reply(
            || {
                query(
                    &mut server,
                    "renamed_grid",
                    json!({"module":"Magento_NewCatalog","area":"adminhtml"}),
                )
            },
            |reply| reply["total"] == 1,
        );
        assert_eq!(renamed["records"][0]["rootTag"], "form");
        assert_eq!(
            query(&mut server, "viewed", json!({}))["status"],
            "no_matches"
        );
        drop(server);
        let mut reopened = start(&project, &state);
        assert_eq!(
            query(
                &mut reopened,
                "renamed_grid",
                json!({"module":"Magento_NewCatalog","area":"adminhtml"})
            ),
            renamed
        );
    }

    #[cfg(unix)]
    #[test]
    fn components_confine_sources_and_cap_text_results() {
        use std::os::unix::fs::symlink;
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let external = TempDir::new().unwrap();
        let root = project.path();
        write_module(root, CATALOG, "Magento_Catalog");
        let dir = format!("{CATALOG}/view/adminhtml/ui_component");
        for i in 0..21 {
            write_file(root, &format!("{dir}/acme_grid_{i:02}.xml"), "<listing/>");
        }
        let outside = write_file(external.path(), "grid.xml", "<form/>");
        let cache = write_file(root, "src/var/cache/grid.xml", "<form/>");
        symlink(outside, root.join(format!("{dir}/acme_grid_outside.xml"))).unwrap();
        symlink(cache, root.join(format!("{dir}/acme_grid_cache.xml"))).unwrap();
        let mut server = start(&project, &state);
        let text = tool(&mut server, json!({"name":"acme_grid"}));
        assert!(text.starts_with("Found 21 UI component match(es)"));
        assert!(text.contains("More results exist."));
        assert_eq!(text.matches("rootTag: listing").count(), 20);
        let json = query(&mut server, "acme_grid", json!({"limit":100}));
        assert_eq!(json["total"], 21);
        assert_eq!(json["complete"], true);
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_component_directories_report_partial_coverage_for_scoped_descendants() {
        use std::os::unix::fs::symlink;

        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        write_module(root, CATALOG, "Magento_Catalog");
        write_file(root, COMPONENT, "<listing/>");
        let broken = format!("{CATALOG}/view/adminhtml/ui_component");
        let plain_file = write_file(root, "regular-file", "An invalid directory target");
        fs::create_dir_all(root.join(&broken).parent().unwrap()).unwrap();
        symlink(plain_file.join("child"), root.join(&broken)).unwrap();
        let mut server = start(&project, &state);
        let result = query(
            &mut server,
            "acme_grid",
            json!({
                "area":"adminhtml","module":"Magento_Catalog","path":format!("{broken}/acme_grid.xml")
            }),
        );
        assert_eq!(result["status"], "partial", "{result}");
        assert_eq!(result["complete"], false);
        assert_eq!(result["incompleteSources"], json!([broken]));
        assert_eq!(
            tool(&mut server, json!({"name":"acme_grid"})),
            "Some UI component definitions could not be read."
        );
        assert_eq!(
            query(&mut server, "viewed", json!({"area":"frontend"}))["status"],
            "ok"
        );
    }
}

mod ui_template {
    use super::*;

    const CATALOG: &str = "src/app/code/Foo/Bar2";

    fn tool(server: &mut Mcp, arguments: Value) -> String {
        server.call(
            "magento_inspect",
            json!({
                "mode":"query","queryType":"ui-template","parametersJson":arguments.to_string()
            }),
        )
    }

    fn query(server: &mut Mcp, path: &str) -> String {
        tool(server, json!({"templatePath":path}))
    }

    fn paths(reply: &str) -> Vec<&str> {
        reply
            .lines()
            .filter_map(|line| line.strip_prefix("file: "))
            .collect()
    }

    fn start(project: &TempDir, state: &TempDir) -> Mcp {
        let mut server = Mcp::start(project.path(), state.path());
        server.initialize();
        assert_eq!(server.configure()["status"], "ok");
        server
    }

    fn await_paths(server: &mut Mcp, path: &str, expected: &[&str]) {
        await_reply(
            || json!(query(server, path)),
            |result| paths(result.as_str().unwrap()) == expected,
        );
    }

    #[test]
    fn replays_the_shared_ui_template_candidates_fixture() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        let fixture: Value =
            serde_json::from_str(include_str!("fixtures/ui-template-query.json")).unwrap();
        for (path, content) in fixture["files"].as_object().unwrap() {
            write_file(root, path, content.as_str().unwrap());
        }
        let mut expected = Vec::new();
        for index in 0..fixture["boundedCount"].as_u64().unwrap() {
            let path =
                format!("{CATALOG}/view/frontend/web/template/bounds/{index}/wire-bounded.html");
            write_file(root, &path, "<div/>");
            expected.push(path);
        }
        let mut server = Mcp::start(root, state.path());
        server.initialize();
        assert!(
            server
                .call("magento_inspect", json!({"mode":"help"}))
                .contains("- `ui_template`:")
        );
        assert!(
            server
                .call(
                    "magento_inspect",
                    json!({"mode":"detailed_schema","queryType":"ui_template"})
                )
                .contains("Required: templatePath")
        );
        assert!(query(&mut server, "Foo_Bar2/widget").contains("disabled"));
        assert!(!state.path().join("index-v1").exists());
        assert_eq!(server.configure()["status"], "ok");
        for case in fixture["cases"].as_array().unwrap() {
            let alias = case["templatePath"].as_str().unwrap();
            let reply = query(&mut server, alias);
            let want: Vec<_> = case["paths"]
                .as_array()
                .unwrap()
                .iter()
                .map(|path| path.as_str().unwrap())
                .collect();
            assert_eq!(paths(&reply), want, "{reply}");
            assert!(reply.contains(&format!(
                "normalizedPath: {}",
                case["normalizedPath"].as_str().unwrap()
            )));
            assert!(reply.contains(&format!("totalCandidates: {}", want.len())));
            assert!(reply.contains(&format!("returnedCandidates: {}", want.len())));
            assert!(reply.contains("truncated: false\ncoverage: Static HTML file candidates in indexed scope; no effective theme fallback"));
            if want.is_empty() {
                assert!(reply.starts_with("No UI template files matched"), "{reply}");
            }
        }
        let bounded = query(&mut server, "wire-bounded");
        expected.sort();
        assert_eq!(
            paths(&bounded),
            expected
                .iter()
                .take(20)
                .map(String::as_str)
                .collect::<Vec<_>>()
        );
        assert!(bounded.contains("totalCandidates: 21\nreturnedCandidates: 20\ntruncated: true"));
    }

    #[test]
    fn rejects_nonliteral_template_aliases_and_keeps_the_text_contract() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        fs::create_dir(project.path().join("src")).unwrap();
        let mut server = start(&project, &state);
        for invalid in [
            "Magento_Ui",
            "Foo_Bar2/",
            "text!Foo_Bar2/.html",
            "../outside",
            "Foo_Bar2/./widget",
            "Foo_Bar2/../widget",
            "/absolute",
            "https://example.test/template",
            "file:///outside",
            r"C:\outside",
            r"Foo_Bar2\widget",
            "''",
            "text!",
            "Foo_Bar2/wi\tdget",
        ] {
            let reply = query(&mut server, invalid);
            assert!(
                reply.starts_with("Invalid templatePath"),
                "{invalid}: {reply}"
            );
        }
        assert!(query(&mut server, &"🛒".repeat(2049)).contains("maximum length is 4096"));
        assert!(tool(&mut server, json!({})).contains("Missing required parameter `templatePath`"));
        let error: Value = serde_json::from_str(&tool(
            &mut server,
            json!({"templatePath":"Foo_Bar2/widget","format":"json"}),
        ))
        .unwrap();
        assert_eq!(error["status"], "invalid_request");
        assert_eq!(error["query"], "");
        assert!(
            error["message"]
                .as_str()
                .unwrap()
                .contains("format `json` is not available")
        );
        assert!(!state.path().join("index-v1").exists());
    }

    #[test]
    fn matches_case_sensitive_template_aliases_in_modules_themes_and_library_roots() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        let catalog = "src/deps/acme/literal";
        write_module(root, catalog, "Acme_Catalog");
        write_file(
            root,
            "src/composer.json",
            r#"{"config":{"vendor-dir":"deps"}}"#,
        );
        let module = format!("{catalog}/view/base/web/templates/card/Tile.html");
        let fallback = "src/deps/acme/module-catalog/view/frontend/web/template/card/Tile.html";
        let alternate = "src/vendor/acme/module-catalog/view/base/web/template/card/Tile.html";
        let theme = "src/deps/acme/store-theme/Acme_Catalog/web/template/card/Tile.html";
        let library = "src/lib/web/card/Tile.html";
        write_file(root, &module, "<div/>");
        write_file(root, fallback, "<div/>");
        write_file(root, alternate, "<div/>");
        write_file(root, theme, "<div/>");
        write_file(
            root,
            "src/deps/acme/store-theme/composer.json",
            r#"{"type":"magento2-theme"}"#,
        );
        write_file(root, library, "<div/>");
        let mut server = start(&project, &state);
        assert_eq!(
            paths(&query(&mut server, "text!Acme_Catalog/card/Tile.html")),
            [&module, theme]
        );
        assert_eq!(
            paths(&query(
                &mut server,
                "'Acme_Catalog/templates/card/Tile.html'"
            )),
            [&module]
        );
        assert_eq!(
            paths(&query(&mut server, "card/Tile")),
            [&module, fallback, theme, library]
        );
        assert!(paths(&query(&mut server, "Acme_Catalog/card/tile")).is_empty());
        assert!(
            paths(&query(&mut server, "acme_Catalog/card/Tile"))
                .iter()
                .all(|path| *path != module)
        );
        let casing = "src/deps/acme/module-page-builder/view/base/web/template/Case.html";
        write_file(root, casing, "<div/>");
        await_paths(&mut server, "Acme_PageBuilder/Case", &[casing]);
        fs::remove_file(root.join(&module)).unwrap();
        await_paths(&mut server, "Acme_Catalog/card/Tile", &[fallback, theme]);
    }

    #[cfg(unix)]
    #[test]
    fn template_candidates_follow_renames_and_remain_confined() {
        use std::os::unix::fs::symlink;

        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let root = project.path();
        let metadata = write_module(root, CATALOG, "Foo_Bar2");
        let web = format!("{CATALOG}/view/frontend/web");
        let dir = format!("{web}/template");
        let source = write_file(root, &format!("{dir}/live.html"), "<div/>");
        write_file(root, &format!("{dir}/not.html.backup"), "<div/>");
        let outside_file = write_file(outside.path(), "outside.html", "<div/>");
        let cache = write_file(root, "src/var/cache/internal.html", "<div/>");
        symlink(outside_file, root.join(format!("{dir}/outside.html"))).unwrap();
        symlink(cache, root.join(format!("{dir}/internal.html"))).unwrap();
        symlink(".", root.join(format!("{dir}/loop"))).unwrap();
        let mut server = start(&project, &state);
        assert_eq!(
            paths(&query(&mut server, "Foo_Bar2/live")),
            [format!("{dir}/live.html")]
        );
        for alias in ["outside", "internal", "not", "Foo_Bar2/loop/live"] {
            assert!(paths(&query(&mut server, alias)).is_empty());
        }
        let renamed = format!("{dir}/renamed.html");
        fs::rename(source, root.join(&renamed)).unwrap();
        await_paths(&mut server, "Foo_Bar2/renamed", &[&renamed]);
        assert!(paths(&query(&mut server, "Foo_Bar2/live")).is_empty());
        fs::write(
            metadata,
            "<config><module name=\"Foo_BarRenamed\"/></config>",
        )
        .unwrap();
        await_paths(&mut server, "Foo_BarRenamed/renamed", &[&renamed]);
        let added = format!("{web}/new/nested/widget.html");
        write_file(root, &added, "<div/>");
        await_paths(&mut server, "Foo_BarRenamed/new/nested/widget", &[&added]);
        fs::remove_file(root.join(&renamed)).unwrap();
        await_paths(&mut server, "Foo_BarRenamed/renamed", &[]);
        drop(server);
        let mut reopened = start(&project, &state);
        assert_eq!(paths(&query(&mut reopened, "widget")), [added]);
    }

    #[cfg(unix)]
    #[test]
    fn template_inventory_keeps_local_aliases_and_recovers_unreadable_directories() {
        use std::os::unix::fs::symlink;

        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        let library = root.join("src/lib/web");
        let local = "src/lib/web/real/tile.html";
        let alias = "src/lib/web/alias/tile.html";
        write_file(root, local, "<div/>");
        symlink("real", library.join("alias")).unwrap();
        let plain = write_file(root, "src/regular-file", "An invalid directory target");
        symlink(plain.join("child"), library.join("broken")).unwrap();
        let mut server = start(&project, &state);
        assert_eq!(paths(&query(&mut server, "tile")), [alias, local]);
        let incomplete = query(&mut server, "missing");
        assert!(incomplete.starts_with("UI template candidate coverage is incomplete"));
        assert!(incomplete.contains("incompleteSource: src/lib/web/broken"));
        fs::remove_file(library.join("broken")).unwrap();
        let repaired = "src/lib/web/broken/missing.html";
        write_file(root, repaired, "<div/>");
        await_paths(&mut server, "missing", &[repaired]);
        assert!(!query(&mut server, "missing").contains("incompleteSource:"));
    }
}

mod acl_menu {
    use super::*;

    const CATALOG: &str = "src/vendor/magento/module-catalog";
    const ACL: &str = "src/vendor/magento/module-catalog/etc/acl.xml";
    const MENU: &str = "src/vendor/magento/module-catalog/etc/adminhtml/menu.xml";
    const ID: &str = "Magento_Catalog::test";

    fn tool(server: &mut Mcp, parameters: Value) -> String {
        server.call(
            "magento_inspect",
            json!({
                "mode":"query","queryType":"acl","parametersJson":parameters.to_string()
            }),
        )
    }

    fn query(server: &mut Mcp, identifier: &str, options: Value) -> Value {
        let mut parameters = json!({"identifier":identifier,"format":"json"});
        parameters
            .as_object_mut()
            .unwrap()
            .extend(options.as_object().unwrap().clone());
        serde_json::from_str(&tool(server, parameters)).unwrap()
    }

    fn start(project: &TempDir, state: &TempDir) -> Mcp {
        let mut server = Mcp::start(project.path(), state.path());
        server.initialize();
        assert_eq!(server.configure()["status"], "ok");
        server
    }

    #[test]
    fn replays_shared_acl_and_menu_text_and_json() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        write_module(root, CATALOG, "Magento_Catalog");
        write_file(
            root,
            ACL,
            r#"<?xml version="1.0"?>
<config xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:noNamespaceSchemaLocation="urn:magento:framework:Acl/etc/acl.xsd">
    <acl>
        <resources>
            <resource id="Magento_Catalog::test" title="Test Resource"/>
        </resources>
    </acl>
</config>"#,
        );
        write_file(
            root,
            MENU,
            r#"<?xml version="1.0"?>
<config>
    <menu>
        <add id="Magento_Catalog::catalog" title="Catalog" resource="Magento_Catalog::catalog"/>
        <add id="Magento_Catalog::inventory" title="Inventory" parent="Magento_Catalog::catalog" resource="Magento_Catalog::catalog"/>
    </menu>
</config>"#,
        );
        let mut server = start(&project, &state);
        assert!(
            server
                .call("magento_inspect", json!({"mode":"help"}))
                .contains("- `acl_or_menu`:")
        );
        assert!(
            server
                .call(
                    "magento_inspect",
                    json!({"mode":"detailed_schema","queryType":"menu"})
                )
                .contains("Required: identifier")
        );
        assert!(!state.path().join("index-v1").exists());

        let reply = query(&mut server, "magento_catalog", json!({}));
        assert_eq!(
            reply,
            json!({
                "schemaVersion":1,"queryType":"acl_or_menu","query":"magento_catalog",
                "scope":{"module":null,"area":null,"path":null},"status":"ok",
                "total":3,"offset":0,"returned":3,"complete":true,"nextCursor":null,
                "records":[
                    {"kind":"acl_resource","key":ID,"id":ID,"path":ACL,"line":5,"module":"Magento_Catalog","area":"global",
                        "title":"Test Resource","tree":[{"id":ID,"title":"Test Resource"}]},
                    {"kind":"menu_entry","key":"Magento_Catalog::catalog","id":"Magento_Catalog::catalog","path":MENU,"line":4,
                        "module":"Magento_Catalog","area":"adminhtml","title":"Catalog","resource":"Magento_Catalog::catalog","parent":"-","action":"-"},
                    {"kind":"menu_entry","key":"Magento_Catalog::inventory","id":"Magento_Catalog::inventory","path":MENU,"line":5,
                        "module":"Magento_Catalog","area":"adminhtml","title":"Inventory","resource":"Magento_Catalog::catalog","parent":"Magento_Catalog::catalog","action":"-"}
                ]
            })
        );
        assert_eq!(
            tool(&mut server, json!({"identifier":ID})),
            format!(
                "ACL and menu matches for \"{ID}\"\n\nacl resources\n{ID} -> title=Test Resource\ntree: {ID}(Test Resource)\nfile: {ACL}"
            )
        );
        let menu = server.call(
            "magento_inspect",
            json!({"mode":"query","queryType":"menu",
            "parametersJson":"{\"identifier\":\"Magento_Catalog::catalog\"}"}),
        );
        assert_eq!(
            menu,
            format!(
                "ACL and menu matches for \"Magento_Catalog::catalog\"\n\nmenu entries\nMagento_Catalog::catalog -> title=Catalog resource=Magento_Catalog::catalog parent=- action=-\nfile: {MENU}"
            )
        );
        assert_eq!(
            tool(&mut server, json!({"identifier":"missing"})),
            "No ACL resources or menu entries matched \"missing\"."
        );
    }

    #[test]
    fn keeps_duplicate_resources_and_source_ancestry_in_stable_order() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        let area_acl = "src/etc/adminhtml/acl.xml";
        let root_acl = "src/etc/acl.xml";
        let root_menu = "src/etc/adminhtml/menu.xml";
        write_module(root, "src", "Acme_Root");
        write_file(
            root,
            root_acl,
            r#"<config><acl><resources>
    <!-- 🛒 -->
    <resource id="Acme_Root::parent" title="Parent &amp; Tools">
        <resource id="Acme_Root::item" title="Zeta"/>
        <resource id="Acme_Root::item" title="Alpha"/>
        <resource id="Acme_Root::item_extra"/>
        <resource><resource id="Acme_Root::item_hidden" title="Orphan"/></resource>
    </resource>
</resources></acl></config>"#
                .replace('\n', "\r\n"),
        );
        write_file(
            root,
            area_acl,
            r#"<config><acl><resources><resource id="Acme_Root::item" title="Area"/></resources></acl></config>"#,
        );
        write_file(
            root,
            root_menu,
            r#"<config><menu>
    <add id="Acme_Root::item" title="Item" parent="Acme_Root::parent" resource="Acme_Root::item" action="acme/manage/index"/>
    <remove id="Acme_Root::item_remove"/><update id="Acme_Root::item_update"/>
</menu></config>"#,
        );
        write_file(
            root,
            "src/etc/menu.xml",
            r#"<config><menu><add id="Acme_Root::item_wrong_scope"/></menu></config>"#,
        );
        let mut server = start(&project, &state);
        let all = query(
            &mut server,
            "ACME_ROOT::ITEM",
            json!({"module":"Acme_Root"}),
        );
        assert_eq!(all["total"], 5, "{all}");
        let records = all["records"].as_array().unwrap();
        assert_eq!(
            records
                .iter()
                .map(|record| record["title"].as_str())
                .collect::<Vec<_>>(),
            [
                Some("Alpha"),
                Some("Zeta"),
                Some("Area"),
                None,
                Some("Item")
            ]
        );
        assert_eq!(records[0]["path"], root_acl);
        assert_eq!(records[0]["line"], 5);
        assert_eq!(
            records[0]["tree"],
            json!([
                {"id":"Acme_Root::parent","title":"Parent & Tools"},
                {"id":"Acme_Root::item","title":"Alpha"}
            ])
        );
        assert_eq!(records[4]["parent"], "Acme_Root::parent");
        assert_eq!(records[4]["action"], "acme/manage/index");
        let filtered = query(
            &mut server,
            "item",
            json!({"area":"ADMINHTML","path":"./src//etc/adminhtml"}),
        );
        assert_eq!(filtered["total"], 2);
        assert_eq!(filtered["records"][0]["kind"], "acl_resource");
        assert_eq!(filtered["records"][1]["kind"], "menu_entry");
        let rendered = tool(&mut server, json!({"identifier":"Acme_Root::item"}));
        assert!(rendered.contains("Acme_Root::item -> title=Alpha, Zeta, Area"));
        assert!(
            rendered.contains("tree: Acme_Root::parent(Parent & Tools) > Acme_Root::item(Alpha)")
        );
    }

    #[test]
    fn pages_track_ancestor_changes_and_remove_failed_declarations() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        let metadata = write_module(root, CATALOG, "Magento_Catalog");
        let xml = r#"<config><acl><resources><resource id="Magento_Backend::admin" title="Admin"><resource id="Magento_Catalog::edit" title="Edit"/></resource></resources></acl></config>"#;
        let acl = write_file(root, ACL, xml);
        let menu = write_file(
            root,
            MENU,
            r#"<config><menu><add id="Magento_Catalog::edit" title="Edit"/></menu></config>"#,
        );
        let mut server = start(&project, &state);
        let first = query(
            &mut server,
            "magento_catalog",
            json!({"module":"Magento_Catalog","limit":1}),
        );
        assert_eq!(first["total"], 2);
        let cursor = first["nextCursor"].clone();
        let next = query(
            &mut server,
            "magento_catalog",
            json!({"module":"Magento_Catalog","cursor":cursor}),
        );
        assert_eq!(next["offset"], 1);
        assert_eq!(next["complete"], true);
        assert_eq!(next["records"][0]["path"], MENU);
        for options in [
            json!({"cursor":"abc"}),
            json!({"effectiveArea":"global"}),
            json!({"path":"../src"}),
            json!({"limit":101}),
        ] {
            assert_eq!(
                query(&mut server, "magento_catalog", options)["status"],
                "invalid_request"
            );
        }
        assert_eq!(
            query(&mut server, "", json!({}))["status"],
            "invalid_request"
        );
        let changed_scope = query(
            &mut server,
            "magento_catalog",
            json!({"cursor":cursor,"area":"adminhtml"}),
        );
        assert_eq!(changed_scope["status"], "stale_cursor");

        fs::write(&acl, xml.replace("Admin", "Management")).unwrap();
        await_reply(
            || {
                query(
                    &mut server,
                    "magento_catalog",
                    json!({"cursor":cursor,"module":"Magento_Catalog"}),
                )
            },
            |reply| reply["status"] == "stale_cursor",
        );
        assert_eq!(
            query(&mut server, "::edit", json!({}))["records"][0]["tree"][0]["title"],
            "Management"
        );

        fs::write(&acl, "<config><acl></config>").unwrap();
        let partial = await_reply(
            || query(&mut server, "::edit", json!({})),
            |reply| reply["status"] == "partial",
        );
        assert_eq!(partial["incompleteSources"], json!([ACL]));
        assert_eq!(partial["total"], 1);
        assert_eq!(partial["records"][0]["kind"], "menu_entry");
        assert_eq!(partial["complete"], false);
        assert_eq!(
            query(&mut server, "::edit", json!({"area":"adminhtml"}))["status"],
            "ok"
        );
        fs::write(&acl, xml.replace("::edit", "::repaired")).unwrap();
        fs::write(
            metadata,
            "<config><module name=\"Magento_NewCatalog\"/></config>",
        )
        .unwrap();
        let repaired = await_reply(
            || {
                query(
                    &mut server,
                    "::repaired",
                    json!({"module":"Magento_NewCatalog"}),
                )
            },
            |reply| reply["total"] == 1,
        );
        assert_eq!(repaired["complete"], true);
        fs::remove_file(menu).unwrap();
        await_reply(
            || query(&mut server, "::edit", json!({})),
            |reply| reply["status"] == "no_matches",
        );
        drop(server);
        let mut reopened = start(&project, &state);
        assert_eq!(
            query(
                &mut reopened,
                "::repaired",
                json!({"module":"Magento_NewCatalog"})
            ),
            repaired
        );
    }

    #[cfg(unix)]
    #[test]
    fn confined_sources_and_text_limits_keep_acl_and_menu_results_bounded() {
        use std::os::unix::fs::symlink;
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let root = project.path();
        let module = "src/deps/acme/service";
        write_module(root, module, "Acme_Service");
        write_module(root, CATALOG, "Magento_Catalog");
        write_file(
            root,
            "src/composer.json",
            r#"{"config":{"vendor-dir":"deps"}}"#,
        );
        write_file(
            root,
            ACL,
            r#"<config><acl><resources><resource id="Acme_Service::cut_fallback"/></resources></acl></config>"#,
        );
        let mut definitions = String::new();
        for index in 0..21 {
            definitions.push_str(&format!(r#"<resource id="Acme_Service::cut_{index:02}"/>"#));
        }
        for _ in 0..11 {
            definitions.push_str(r#"<resource id="Acme_Service::repeated"/>"#);
        }
        let source = format!("{module}/etc/acl.xml");
        write_file(
            root,
            &source,
            format!("<config><acl><resources>{definitions}</resources></acl></config>"),
        );
        let outside = write_file(
            outside.path(),
            "menu.xml",
            r#"<config><menu><add id="Acme_Service::cut_outside"/></menu></config>"#,
        );
        fs::create_dir_all(root.join(format!("{module}/etc/adminhtml"))).unwrap();
        symlink(
            outside,
            root.join(format!("{module}/etc/adminhtml/menu.xml")),
        )
        .unwrap();
        let cache = write_file(
            root,
            "src/var/cache/ignored.xml",
            r#"<config><acl><resources><resource id="Acme_Service::cut_cache"/></resources></acl></config>"#,
        );
        fs::create_dir_all(root.join(format!("{module}/etc/frontend"))).unwrap();
        symlink(cache, root.join(format!("{module}/etc/frontend/acl.xml"))).unwrap();
        let mut server = start(&project, &state);
        let text = tool(&mut server, json!({"identifier":"cut_"}));
        assert_eq!(text.matches(" -> title=-").count(), 20);
        assert!(text.contains("More results exist."));
        assert_eq!(
            query(&mut server, "cut_", json!({"limit":100}))["total"],
            21
        );
        let repeated = tool(&mut server, json!({"identifier":"::repeated"}));
        assert_eq!(repeated.matches(&format!("file: {source}")).count(), 10);
        assert!(repeated.contains("More results exist."));
        assert_eq!(query(&mut server, "::repeated", json!({}))["total"], 11);
    }

    #[test]
    fn reports_incomplete_coverage_at_the_acl_depth_limit() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        write_module(root, CATALOG, "Magento_Catalog");
        let resources: String = (1..=65)
            .map(|depth| format!(r#"<resource id="Magento_Catalog::level_{depth}">"#))
            .collect();
        write_file(
            root,
            ACL,
            format!(
                "<config><acl><resources>{resources}{}</resources></acl></config>",
                "</resource>".repeat(65)
            ),
        );
        let mut server = start(&project, &state);
        let last = query(&mut server, "::level_64", json!({}));
        assert_eq!(last["status"], "partial");
        assert_eq!(last["complete"], false);
        assert_eq!(last["incompleteSources"], json!([ACL]));
        let tree = last["records"][0]["tree"].as_array().unwrap();
        assert_eq!(tree.len(), 64);
        assert_eq!(tree[0]["id"], "Magento_Catalog::level_1");
        assert_eq!(tree[63]["id"], "Magento_Catalog::level_64");
        assert_eq!(tree[0]["title"], Value::Null);
        let omitted = query(&mut server, "::level_65", json!({}));
        assert_eq!(omitted["total"], 0);
        assert_eq!(omitted["status"], "partial");
        assert_eq!(
            tool(&mut server, json!({"identifier":"::level_65"})),
            "Some ACL or menu declarations could not be fully indexed."
        );
        assert!(
            tool(&mut server, json!({"identifier":"::level_64"}))
                .contains("Some ACL or menu declarations could not be fully indexed.")
        );
    }
}

mod js_config {
    use super::*;
    const MODULE: &str = "src/app/code/Foo/Bar2";
    const CONFIG: &str = "src/app/code/Foo/Bar2/view/frontend/requirejs-config.js";
    const SCRIPT: &str = "src/app/code/Foo/Bar2/view/frontend/web/js/view/checkout-step.js";
    const TEMPLATE: &str = "src/app/code/Foo/Bar2/view/frontend/web/template/checkout-step.html";
    const LAYOUT: &str = "src/app/code/Foo/Bar2/view/frontend/layout/checkout_index_index.xml";

    fn tool(server: &mut Mcp, parameters: Value) -> String {
        server.call("magento_inspect", json!({
            "mode":"query","queryType":"requirejs-config","parametersJson":parameters.to_string()
        }))
    }

    fn query(server: &mut Mcp, name: &str, options: Value) -> Value {
        let mut parameters = json!({"name":name,"format":"json"});
        parameters
            .as_object_mut()
            .unwrap()
            .extend(options.as_object().unwrap().clone());
        serde_json::from_str(&tool(server, parameters)).unwrap()
    }

    fn start(project: &TempDir, state: &TempDir) -> Mcp {
        let mut server = Mcp::start(project.path(), state.path());
        server.initialize();
        assert_eq!(server.configure()["status"], "ok");
        server
    }

    #[test]
    fn replays_branch_requirejs_and_cross_file_ui_contracts() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        write_module(root, MODULE, "Foo_Bar2");
        let target = "Foo_Bar2/js/view/checkout-step";
        let mixin = "Foo_Bar2/js/view/checkout-step-mixin";
        let mixin_path = format!("{MODULE}/view/frontend/web/js/view/checkout-step-mixin.js");
        write_file(
            root,
            CONFIG,
            r#"var config = {
    map: {'*': {checkoutStepAlias: 'Foo_Bar2/js/view/checkout-step'}},
    paths: {checkoutStepPath: 'Foo_Bar2/js/view/checkout-step'},
    config: {mixins: {'Foo_Bar2/js/view/checkout-step': {
        'Foo_Bar2/js/view/checkout-step-mixin': true,
        'Foo_Bar2/js/disabled': false
    }}}
};"#,
        );
        write_file(
            root,
            SCRIPT,
            r#"define(['uiComponent'], function (Component) {
    return Component.extend({
        defaults: {
            template: 'Foo_Bar2/checkout-step',
            displayArea: 'checkout-steps'
        }
    });
});"#,
        );
        write_file(
            root,
            &mixin_path,
            "define([], function () { return function (target) { return target; }; });",
        );
        write_file(
            root,
            TEMPLATE,
            r#"<div data-bind="scope: getRegion('checkout-steps')"></div><!-- ko foreach: getRegion(&quot;another-region&quot;) --><!-- /ko -->"#,
        );
        write_file(
            root,
            LAYOUT,
            r#"<page xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><body><referenceBlock name="checkout.root">
<arguments><argument name="jsLayout" xsi:type="array"><item name="components" xsi:type="array">
<item name="checkout-step" xsi:type="array">
<item name="component" xsi:type="string">Foo_Bar2/js/view/checkout-step</item>
<item name="template" xsi:type="string">Foo_Bar2/checkout-step</item>
</item></item></argument></arguments></referenceBlock></body></page>"#,
        );
        let mut server = start(&project, &state);
        assert!(
            server
                .call("magento_inspect", json!({"mode":"help"}))
                .contains("- `js_config`:")
        );
        assert!(
            server
                .call(
                    "magento_inspect",
                    json!({"mode":"detailed_schema","queryType":"js_mixins"})
                )
                .contains("Required: name")
        );
        assert!(!state.path().join("index-v1").exists());

        let reply = query(
            &mut server,
            "checkout-step",
            json!({"module":"Foo_Bar2","area":"FRONTEND","limit":100}),
        );
        assert_eq!(reply["status"], "ok", "{reply}");
        assert_eq!(reply["complete"], true);
        let rows = reply["records"].as_array().unwrap();
        assert!(
            rows.iter()
                .all(|row| row["module"] == "Foo_Bar2" && row["area"] == "frontend")
        );
        let find = |kind: &str, path: &str| {
            rows.iter()
                .find(|row| row["kind"] == kind && row["path"] == path)
                .unwrap()
        };
        let enabled = rows
            .iter()
            .find(|row| row["kind"] == "js_mixin" && row["enabled"] == true)
            .unwrap();
        assert_eq!(
            enabled,
            &json!({"kind":"js_mixin","key":target,"target":target,"mixin":mixin,
            "enabled":true,"targetFiles":[SCRIPT],"mixinFiles":[mixin_path],"path":CONFIG,"line":5,
            "module":"Foo_Bar2","area":"frontend"})
        );
        assert!(
            rows.iter()
                .any(|row| row["mixin"] == "Foo_Bar2/js/disabled" && row["enabled"] == false)
        );
        assert_eq!(find("requirejs_map", CONFIG)["context"], "*");
        assert_eq!(find("requirejs_map", CONFIG)["key"], "checkoutStepAlias");
        assert_eq!(
            find("requirejs_path", CONFIG)["targetFiles"],
            json!([SCRIPT])
        );
        let component = find("ui_component_declaration", LAYOUT);
        assert_eq!(component["componentName"], "checkout-step");
        assert_eq!(component["componentJsPath"], target);
        assert_eq!(component["line"], 4);
        assert_eq!(component["candidates"], json!([SCRIPT]));
        assert_eq!(
            find("ui_template_declaration", LAYOUT)["candidates"],
            json!([TEMPLATE])
        );
        assert_eq!(find("ui_template_declaration", SCRIPT)["line"], 4);
        assert_eq!(
            find("knockout_template", SCRIPT)["candidates"],
            json!([TEMPLATE])
        );
        assert_eq!(find("display_area", SCRIPT)["value"], "checkout-steps");
        assert_eq!(find("get_region", TEMPLATE)["line"], 1);
        assert_eq!(
            query(&mut server, "another-region", json!({}))["records"][0]["kind"],
            "get_region"
        );
        let text = tool(&mut server, json!({"name":"checkout-step"}));
        for expected in [
            "mixins",
            "[\u{2a}] checkoutStepAlias",
            "paths",
            "ui components and templates",
            "knockout_template: Foo_Bar2/checkout-step",
            "display_area: checkout-steps",
            "get_region: checkout-steps",
        ] {
            assert!(text.contains(expected), "{text}");
        }
    }

    #[test]
    fn indexes_static_literals_and_skips_dynamic_expressions_and_js_trivia() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        write_module(root, MODULE, "Foo_Bar2");
        write_file(
            root,
            CONFIG,
            r#"const config = {
            map: { '*': { dynamic: 'Foo_Bar2/' + suffix, staticAlias: 'Foo_Bar2/js/view/checkout-step' } },
            paths: { invalid: getPath(), literalPath: "Foo_Bar2/js/view/checkout-step" },
            config: {mixins: {'Foo_Bar2/js/view/checkout-step': {'dynamic-mixin': runtimeEnabled}}}
        };"#,
        );
        write_file(
            root,
            SCRIPT,
            r#"define([], function () {
            if (enabled) /['"]template: 'fake-regex'/.test(input);
            // template: 'fake-comment'
            const str = "displayArea: 'fake-string'";
            const tpl = `template: 'fake-template-${name}'`;
            const quotient = count / 2;
            getRegion('dynamic-' + suffix);
            getRegion('literal-region');
            return { defaults: {
                template: 'dynamic-template-' + suffix, childTemplate: fetchName(),
                elementTmpl: 'text!Foo_Bar2/checkout-step.html', displayArea: "literal-area"
            }, children: { child: {component: 'Foo_Bar2/js/view/checkout-step', template: 'Foo_Bar2/checkout-step'} } };
        });"#,
        );
        write_file(root, TEMPLATE, "<div/>");
        let mut server = start(&project, &state);
        for omitted in ["fake-", "dynamic-", "invalid"] {
            assert_eq!(
                query(&mut server, omitted, json!({}))["status"],
                "no_matches",
                "{omitted}"
            );
        }
        let literal = query(&mut server, "literal", json!({}));
        let rows = literal["records"].as_array().unwrap();
        assert!(rows.iter().any(|row| row["kind"] == "requirejs_path"));
        assert!(rows.iter().any(|row| row["kind"] == "display_area"));
        assert!(rows.iter().any(|row| row["kind"] == "get_region"));
        let component = query(&mut server, "child", json!({}));
        assert!(
            component["records"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["kind"] == "ui_component_declaration"
                    && row["componentName"] == "child"
                    && row["key"] == "Foo_Bar2/js/view/checkout-step")
        );
        assert!(
            query(&mut server, "checkout-step", json!({}))["records"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["kind"] == "ui_template_declaration"
                    && row["key"] == "Foo_Bar2/checkout-step")
        );
    }

    #[test]
    fn js_pages_follow_source_and_candidate_changes() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        write_module(root, MODULE, "Foo_Bar2");
        let config = write_file(
            root,
            CONFIG,
            r#"var config = {map: {'*': {
            firstOld: 'Foo_Bar2/js/view/checkout-step', secondOld: 'Foo_Bar2/js/view/checkout-step'
        }}};"#,
        );
        let mut server = start(&project, &state);
        let first = query(&mut server, "old", json!({"limit":1}));
        assert_eq!(first["total"], 2);
        let cursor = first["nextCursor"].clone();
        assert_eq!(
            query(&mut server, "old", json!({"cursor":cursor}))["offset"],
            1
        );
        assert_eq!(
            query(&mut server, "old", json!({"cursor":cursor,"area":"base"}))["status"],
            "stale_cursor"
        );
        for options in [
            json!({"cursor":"abc"}),
            json!({"limit":0}),
            json!({"path":"../src"}),
            json!({"effectiveArea":"frontend"}),
        ] {
            assert_eq!(
                query(&mut server, "old", options)["status"],
                "invalid_request"
            );
        }
        assert_eq!(
            query(&mut server, "", json!({}))["status"],
            "invalid_request"
        );
        write_file(root, SCRIPT, "define([], function () { return {}; });");
        await_reply(
            || query(&mut server, "old", json!({"cursor":cursor})),
            |reply| reply["status"] == "stale_cursor",
        );
        assert_eq!(
            query(&mut server, "firstOld", json!({}))["records"][0]["targetFiles"],
            json!([SCRIPT])
        );
        fs::write(&config, "var config = {map: {").unwrap();
        let incomplete = await_reply(
            || query(&mut server, "old", json!({})),
            |reply| reply["status"] == "partial",
        );
        assert_eq!(incomplete["incompleteSources"], json!([CONFIG]));
        assert_eq!(incomplete["total"], 0);
        fs::write(
            &config,
            r#"let config = {paths: {newAlias: 'Foo_Bar2/js/view/checkout-step'}};"#,
        )
        .unwrap();
        let after = await_reply(
            || query(&mut server, "newAlias", json!({"path":CONFIG})),
            |reply| reply["total"] == 1,
        );
        assert_eq!(after["status"], "ok");
        assert_eq!(
            query(&mut server, "firstOld", json!({}))["status"],
            "no_matches"
        );
        fs::remove_file(config).unwrap();
        await_reply(
            || query(&mut server, "newAlias", json!({})),
            |reply| reply["status"] == "no_matches",
        );
    }

    #[test]
    fn resolves_library_and_theme_candidates_and_preserves_layout_component_context() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        write_module(root, MODULE, "Foo_Bar2");
        let lib = "src/lib/web/demo/helper.js";
        let lib_html = "src/lib/web/demo/panel.html";
        let theme = "src/app/design/frontend/Custom/Shop/Foo_Bar2/web/js/themed.js";
        let ui = format!("{MODULE}/view/adminhtml/ui_component/example_form.xml");
        write_file(root, lib, "define([], () => null);");
        write_file(root, lib_html, "<div>Library template</div>");
        write_file(root, theme, "define([], () => null);");
        write_file(
            root,
            CONFIG,
            r#"config = {paths: {
                'libr\u0061ry': "demo/helper.js",
                'theme-\uD83D\uDED2': "Foo_Bar2/js/themed",
                unavailable: "https://example.com/script",
                'different-\x6bey': 'demo/helper'
            }};"#,
        );
        let config_admin = format!("{MODULE}/view/adminhtml/requirejs-config.js");
        write_file(
            root,
            &config_admin,
            r#"require.config({
            paths: {library: 'demo/helper'}
        });"#,
        );
        write_file(
            root,
            &ui,
            r#"<form name="editor">
<fieldset name="settings"><field name="panel" component="Foo_Bar2/js/themed">
<settings><elementTmpl>demo/panel</elementTmpl><displayArea>my-panel</displayArea></settings>
</field></fieldset></form>"#,
        );
        write_file(
            root,
            TEMPLATE,
            r#"<div foreach="getRegion(&#x27;encoded-area&#39;)"></div>
<script type="text/x-magento-init">{"*":{"widget":{"template":"demo/panel"}}}</script>
<each args="element.getRegion('tag-area')" render="" />
<div each="getRegion('attribute-area')" render=""/>"#,
        );
        let mut server = start(&project, &state);
        for (alias, candidate, area) in [
            ("library", Some(lib), "frontend"),
            ("library", Some(lib), "adminhtml"),
            ("theme-🛒", Some(theme), "frontend"),
            ("different-key", Some(lib), "frontend"),
            ("unavailable", None, "frontend"),
        ] {
            let reply = query(&mut server, alias, json!({"area":area,"module":"Foo_Bar2"}));
            assert_eq!(reply["status"], "ok", "{reply}");
            assert_eq!(reply["total"], 1, "{reply}");
            assert_eq!(
                reply["records"][0]["targetFiles"],
                json!(candidate.into_iter().collect::<Vec<_>>())
            );
        }
        let reply = query(&mut server, "editor.settings.panel", json!({"path":ui}));
        assert_eq!(reply["status"], "ok", "{reply}");
        let records = reply["records"].as_array().unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["componentJsPath"], "Foo_Bar2/js/themed");
        assert_eq!(records[0]["line"], 2);
        assert_eq!(records[1]["candidates"], json!([lib_html]));
        assert_eq!(records[1]["line"], 3);
        let region = query(&mut server, "encoded-area", json!({"path":TEMPLATE}));
        assert_eq!(region["records"][0]["line"], 1, "{region}");
        for (region, line) in [("tag-area", 3), ("attribute-area", 4)] {
            let reply = query(&mut server, region, json!({"path":TEMPLATE}));
            assert_eq!(reply["status"], "ok", "{reply}");
            assert_eq!(reply["records"][0]["kind"], "get_region", "{reply}");
            assert_eq!(reply["records"][0]["line"], line, "{reply}");
        }
        let script = query(&mut server, "demo/panel", json!({"path":TEMPLATE}));
        assert!(
            script["records"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["kind"] == "ui_template_declaration"
                    && row["line"] == 2
                    && row["candidates"] == json!([lib_html]))
        );
        let rows = query(&mut server, "my-panel", json!({"area":"adminhtml"}));
        assert_eq!(
            rows["records"][0]["componentName"], "editor.settings.panel",
            "{rows}"
        );
    }

    #[test]
    fn qualified_js_candidates_include_registered_sources_and_theme_overrides() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        write_module(root, MODULE, "Foo_Bar2");
        let original = format!("{MODULE}/view/frontend/web/js/item.js");
        let theme = "src/app/design/frontend/Custom/Shop/Foo_Bar2/web/js/item.js";
        let inferred = "src/vendor/foo/module-bar2/view/frontend/web/js/item.js";
        for path in [original.as_str(), theme, inferred] {
            write_file(root, path, "define([], () => null);");
        }
        write_file(
            root,
            CONFIG,
            "var config = {paths: {itemAlias: 'Foo_Bar2/js/item'}};",
        );
        let mut server = start(&project, &state);
        let reply = query(&mut server, "itemAlias", json!({}));
        assert_eq!(reply["status"], "ok", "{reply}");
        assert_eq!(reply["records"][0]["targetFiles"], json!([original, theme]));
        fs::remove_file(root.join(original)).unwrap();
        await_reply(
            || query(&mut server, "itemAlias", json!({})),
            |result| result["records"][0]["targetFiles"] == json!([theme, inferred]),
        );
    }

    #[test]
    fn unqualified_js_candidates_include_theme_roots_and_library_assets() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        write_module(root, MODULE, "Foo_Bar2");
        let theme = "src/app/design/frontend/Custom/Shop/web/js/custom.js";
        let theme_override = "src/app/design/frontend/Custom/Shop/Foo_Bar2/web/js/custom.js";
        let library = "src/lib/web/js/custom.js";
        for path in [theme, theme_override, library] {
            write_file(root, path, "define([], () => null);");
        }
        write_file(
            root,
            CONFIG,
            "var config = {paths: {customAlias: 'js/custom'}};",
        );
        let mut server = start(&project, &state);
        let reply = query(&mut server, "customAlias", json!({}));
        assert_eq!(reply["status"], "ok", "{reply}");
        assert_eq!(reply["records"][0]["targetFiles"], json!([theme, library]));
    }

    #[test]
    fn xml_template_collections_keep_the_component_context_and_value_line() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        write_module(root, MODULE, "Foo_Bar2");
        let header = format!("{MODULE}/view/frontend/web/template/header.html");
        write_file(root, &header, "<div>Header</div>");
        write_file(
            root,
            LAYOUT,
            r#"<page xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><body><referenceBlock name="checkout.root">
<arguments><argument name="jsLayout" xsi:type="array"><item name="components" xsi:type="array">
<item name="widget" xsi:type="array">
<item name="component" xsi:type="string">Foo_Bar2/js/view/checkout-step</item>
<item name="config" xsi:type="array"><item name="templates" xsi:type="array">
    <item name="header" xsi:type="string">
        text!Foo_Bar2/header.html
    </item>
    <item name="displayArea" xsi:type="string">Foo_Bar2/secondary</item>
    <item name="flags" xsi:type="array"><item name="enabled" xsi:type="boolean">true</item></item>
</item></item>
</item></item></argument></arguments></referenceBlock></body></page>"#,
        );
        let mut server = start(&project, &state);
        let reply = query(&mut server, "Foo_Bar2/header", json!({"path":LAYOUT}));
        assert_eq!(reply["status"], "ok", "{reply}");
        assert_eq!(reply["total"], 1);
        assert_eq!(
            reply["records"][0],
            json!({
                "kind":"ui_template_declaration","key":"Foo_Bar2/header","value":"Foo_Bar2/header",
                "componentName":"widget","componentJsPath":"Foo_Bar2/js/view/checkout-step",
                "candidates":[header],"path":LAYOUT,"line":7,"module":"Foo_Bar2","area":"frontend"
            })
        );
        let secondary = query(&mut server, "Foo_Bar2/secondary", json!({"path":LAYOUT}));
        assert_eq!(
            secondary["records"][0]["kind"], "ui_template_declaration",
            "{secondary}"
        );
        assert_eq!(
            query(&mut server, "true", json!({"path":LAYOUT}))["status"],
            "no_matches"
        );
    }

    #[test]
    fn refreshes_pre_fix_js_evidence_after_reopening_the_index() {
        use sha2::{Digest, Sha256};

        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        write_module(root, MODULE, "Foo_Bar2");
        let javascript = "define([], () => ({children: {panel: {displayArea: 'sidebar'}}}));";
        write_file(root, SCRIPT, javascript);
        let mut server = start(&project, &state);
        assert_eq!(query(&mut server, "panel", json!({}))["total"], 1);
        drop(server);

        let directory = fs::read_dir(state.path().join("index-v1"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let database = fs::read_dir(directory)
            .unwrap()
            .map(|file| file.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "sqlite3"))
            .unwrap();
        let db = rusqlite::Connection::open(database).unwrap();
        // An older binary cached the same source bytes without the component declaration.
        assert_eq!(
            db.execute(
                "DELETE FROM js_evidence WHERE source=?1 AND kind='ui_component_declaration'",
                [SCRIPT]
            )
            .unwrap(),
            1
        );
        db.execute(
            "UPDATE js_source SET fingerprint=?1 WHERE path=?2",
            rusqlite::params![Sha256::digest(javascript).as_slice(), SCRIPT],
        )
        .unwrap();
        drop(db);

        let mut reopened = Mcp::start(project.path(), state.path());
        reopened.initialize();
        let reply = query(&mut reopened, "panel", json!({}));
        assert_eq!(reply["status"], "ok", "{reply}");
        assert_eq!(reply["records"][0]["componentName"], "panel");
    }

    #[test]
    fn named_js_children_are_indexed_without_explicit_component_paths() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        write_module(root, MODULE, "Foo_Bar2");
        write_file(
            root,
            SCRIPT,
            r#"define([], () => ({defaults: {children: {
    sidebarChild: { displayArea: 'sidebar', children: {
        panel: { config: { template: 'Foo_Bar2/checkout-step' } }
    }},
    emptyChild: {},
    explicitChild: { component: 'Foo_Bar2/js/explicit' }
}}}));"#,
        );
        let mut server = start(&project, &state);
        let reply = query(&mut server, "sidebarChild", json!({"path":SCRIPT}));
        assert_eq!(reply["status"], "ok", "{reply}");
        let records = reply["records"].as_array().unwrap();
        for (name, line) in [("sidebarChild", 2), ("sidebarChild.panel", 3)] {
            let row = records
                .iter()
                .find(|row| {
                    row["kind"] == "ui_component_declaration" && row["componentName"] == name
                })
                .unwrap_or_else(|| panic!("Missing {name} in {reply}"));
            assert_eq!(row["line"], line);
            assert_eq!(row["componentJsPath"], "Foo_Bar2/js/view/checkout-step");
            assert_eq!(row["candidates"], json!([SCRIPT]));
        }
        assert_eq!(
            query(&mut server, "emptyChild", json!({}))["status"],
            "no_matches"
        );
        let explicit = query(&mut server, "explicitChild", json!({}));
        assert_eq!(explicit["total"], 1, "{explicit}");
        assert_eq!(
            explicit["records"][0]["componentJsPath"],
            "Foo_Bar2/js/explicit"
        );
        assert!(
            tool(&mut server, json!({"name":"sidebarChild"})).contains("ui_component_declaration")
        );
    }

    #[test]
    fn limits_partial_sources_to_the_requested_scope_and_truncates_text() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        write_module(root, MODULE, "Foo_Bar2");
        let paths = (0..21)
            .map(|i| format!("test{i:02}: 'demo/helper'"))
            .collect::<Vec<_>>()
            .join(",");
        write_file(root, CONFIG, format!("var config = {{paths:{{{paths}}}}};"));
        let bad = format!("{MODULE}/view/adminhtml/ui_component/broken.xml");
        write_file(root, &bad, "<form><");
        let invalid = format!("{MODULE}/view/adminhtml/web/js/binary.js");
        fs::write(write_file(root, &invalid, ""), [0xff]).unwrap();
        let mut server = start(&project, &state);
        let text = tool(&mut server, json!({"name":"test"}));
        assert!(text.contains("test19 -> demo/helper"));
        assert!(!text.contains("test20 -> demo/helper"));
        assert!(text.contains("More results exist"));
        assert!(text.contains("could not be fully indexed"));
        let incomplete = query(&mut server, "unrelated", json!({"area":"adminhtml"}));
        assert_eq!(incomplete["incompleteSources"], json!([bad, invalid]));
        assert_eq!(incomplete["status"], "partial");
        assert_eq!(incomplete["complete"], false);
        let complete = query(&mut server, "test", json!({"area":"frontend","limit":100}));
        assert_eq!(complete["total"], 21);
        assert_eq!(complete["status"], "ok");
        assert_eq!(complete["complete"], true);
        assert!(
            tool(&mut server, json!({"name":"noMatch"})).contains("could not be fully indexed")
        );
        assert_eq!(
            query(&mut server, &"a".repeat(4097), json!({}))["status"],
            "invalid_request",
        );
    }
}

mod plugins_for_method {
    use super::*;

    const BASE: &str = "src/app/code/Acme/Base";
    const OVERRIDE: &str = "src/app/code/Acme/Override";
    const GLOBAL: &str = "src/app/code/Acme/Base/etc/di.xml";
    const ADMIN: &str = "src/app/code/Acme/Override/etc/adminhtml/di.xml";
    const PHP: &str = "src/app/code/Acme/Base/Models.php";
    const CLASS: &str = "Acme\\Domain\\Order";
    const PLUGIN: &str = "Acme\\Plugins\\Audit";

    fn tool(server: &mut Mcp, parameters: Value) -> String {
        server.call(
            "magento_inspect",
            json!({
                "mode":"query","queryType":"plugin-method","parametersJson":parameters.to_string()
            }),
        )
    }

    fn query(server: &mut Mcp, class: &str, method: &str, options: Value) -> Value {
        let mut parameters = json!({"className":class,"methodName":method,"format":"json"});
        parameters
            .as_object_mut()
            .unwrap()
            .extend(options.as_object().unwrap().clone());
        serde_json::from_str(&tool(server, parameters)).unwrap()
    }

    fn fixture(root: &Path) {
        write_module(root, BASE, "Acme_Base");
        write_module(root, OVERRIDE, "Acme_Override");
        write_file(
            root,
            PHP,
            r#"<?php
namespace Acme\Api { interface ParentContract {} interface Contract extends ParentContract {} }
namespace Acme\Domain {
    use Acme\Api\{Contract as OrderContract};
    class BaseOrder {}
    class Order extends BaseOrder implements OrderContract {
        public function save() {}
    }
}
namespace Acme\Plugins {
    trait AuditHooks { public function beforeSave() {} }
    class ParentAudit { public function aroundSave() {} }
    class Audit extends ParentAudit {
        use AuditHooks;
        function afterSave() {}
        protected function beforeDelete() {}
        public function afterSaveAll() {}
    }
    class Other { public function beforeSave() {} }
    class NoHook { public function beforeDelete() {} }
}"#,
        );
        write_file(
            root,
            GLOBAL,
            r#"<config>
<type name="Acme\Api\ParentContract"><plugin name="parent_api" type="Acme\Plugins\Other" sortOrder="10"/></type>
<type name="Acme\Domain\BaseOrder"><plugin name="base" type="Acme\Plugins\Other" sortOrder="15"/></type>
<type name="Acme\Domain\Order"><plugin name="audit" type="Acme\Plugins\Audit" sortOrder="20"/>
<plugin name="secondary" type="Acme\Plugins\Other" sortOrder="30"/>
<plugin name="missing" type="Acme\Plugins\Missing" sortOrder="50"/>
<plugin name="unrelated" type="Acme\Plugins\NoHook"/></type>
</config>"#,
        );
        write_file(
            root,
            ADMIN,
            r#"<config><type name="Acme\Domain\Order">
<plugin name="audit" disabled="true"/>
<plugin name="secondary" type="Acme\Plugins\NoHook" sortOrder="-10"/>
<plugin name="missing" disabled="true"/>
</type></config>"#,
        );
        write_file(
            root,
            "src/app/etc/config.php",
            "<?php return ['modules' => ['Acme_Base' => 1, 'Acme_Override' => 1]];",
        );
    }

    fn start(project: &TempDir, state: &TempDir) -> Mcp {
        let mut server = Mcp::start(project.path(), state.path());
        server.initialize();
        assert_eq!(server.configure()["status"], "ok");
        server
    }

    #[test]
    fn resolves_declarations_with_php_imports_inheritance_traits_and_locations() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        fixture(project.path());
        let mut server = start(&project, &state);
        assert!(
            server
                .call("magento_inspect", json!({"mode":"help"}))
                .contains("- `plugins_for_method`:")
        );
        assert!(
            server
                .call(
                    "magento_inspect",
                    json!({"mode":"detailed_schema","queryType":"plugins"})
                )
                .contains("methodName")
        );
        assert!(!state.path().join("index-v1").exists());

        let reply = query(
            &mut server,
            "\\Acme\\Domain\\Order",
            "save",
            json!({"path":GLOBAL,"area":"GLOBAL"}),
        );
        assert_eq!(reply["mode"], "declarations", "{reply}");
        assert_eq!(reply["status"], "partial", "{reply}");
        let records = reply["records"].as_array().unwrap();
        assert_eq!(records.len(), 5);
        assert!(records.iter().any(|row| row["name"] == "parent_api"));
        assert!(records.iter().any(|row| row["name"] == "base"));
        let audit = records.iter().find(|row| row["name"] == "audit").unwrap();
        assert_eq!(audit["path"], GLOBAL);
        assert_eq!(audit["line"], 4);
        assert_eq!(audit["module"], "Acme_Base");
        assert_eq!(audit["area"], "global");
        assert_eq!(audit["status"], "declaration");
        assert_eq!(audit["instance"], PLUGIN);
        assert_eq!(
            audit["pluginMethods"],
            json!(["afterSave", "aroundSave", "beforeSave"])
        );
        assert_eq!(
            audit["pluginMethodLocations"],
            json!([
                {"method":"afterSave","pluginKind":"after","methodPath":PHP,"methodLine":15},
                {"method":"aroundSave","pluginKind":"around","methodPath":PHP,"methodLine":12},
                {"method":"beforeSave","pluginKind":"before","methodPath":PHP,"methodLine":11}
            ])
        );
        let text = tool(
            &mut server,
            json!({"className":CLASS,"methodName":"save","area":"global"}),
        );
        for expected in [
            "Declaration-only results.",
            "before plugin",
            "pluginMethod: beforeSave()",
            PHP,
        ] {
            assert!(text.contains(expected), "{text}");
        }
        let direct_interface = query(
            &mut server,
            "Acme\\Api\\Contract",
            "save",
            json!({"effectiveArea":"frontend"}),
        );
        assert_eq!(
            direct_interface["status"], "no_matches",
            "{direct_interface}"
        );
    }

    #[test]
    fn resolves_effective_overrides_before_filters_and_tracks_saved_edits() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        fixture(project.path());
        let mut server = start(&project, &state);
        let scope = || json!({"effectiveArea":"adminhtml","module":"Acme_Base","area":"global"});
        let page = query(
            &mut server,
            CLASS,
            "save",
            json!({
                "effectiveArea":"adminhtml","module":"Acme_Base","area":"global","limit":1
            }),
        );
        assert_eq!(page["mode"], "effective", "{page}");
        assert_eq!(page["records"][0]["name"], "parent_api", "{page}");
        assert_eq!(page["records"][0]["status"], "applies");
        let cursor = page["nextCursor"].clone();
        assert!(cursor.is_string());
        let reply = query(&mut server, CLASS, "save", scope());
        let rows = reply["records"].as_array().unwrap();
        let decision = |name| rows.iter().find(|row| row["name"] == name).unwrap();
        assert_eq!(decision("audit")["status"], "disabled");
        assert_eq!(decision("audit")["decidedBy"], ADMIN);
        assert_eq!(decision("secondary")["status"], "overridden");
        assert_eq!(decision("secondary")["decidedBy"], ADMIN);
        let admin = query(
            &mut server,
            CLASS,
            "save",
            json!({"effectiveArea":"adminhtml","area":"adminhtml"}),
        );
        assert_eq!(admin["status"], "ok", "{admin}");
        let secondary = admin["records"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == "secondary")
            .unwrap();
        assert_eq!(secondary["status"], "no_interceptor");
        assert_eq!(secondary["pluginMethods"], json!([]));
        assert!(
            admin["records"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["name"] == "audit"
                    && row["instance"] == PLUGIN
                    && row["instanceFile"] == GLOBAL)
        );

        let mut other_method = scope();
        other_method["cursor"] = cursor.clone();
        assert_eq!(
            query(&mut server, CLASS, "delete", other_method)["status"],
            "stale_cursor"
        );
        let original = fs::read_to_string(project.path().join(PHP)).unwrap();
        write_file(
            project.path(),
            PHP,
            original.replace("function aroundSave()", "function aroundDelete()"),
        );
        let mut next = scope();
        next["cursor"] = cursor;
        let reply = await_reply(
            || query(&mut server, CLASS, "save", next.clone()),
            |r| r["status"] == "stale_cursor",
        );
        assert_eq!(reply["status"], "stale_cursor");

        write_file(
            project.path(),
            "src/app/etc/config.php",
            "<?php return getConfig();",
        );
        let candidates = await_reply(
            || query(&mut server, CLASS, "save", scope()),
            |r| r["mode"] == "candidates",
        );
        assert_eq!(candidates["status"], "partial");
        assert_eq!(candidates["complete"], false);
        assert!(
            candidates["records"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["status"] == "candidate")
        );
    }

    #[test]
    fn primary_scope_and_module_order_preserve_partial_plugin_overrides() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        fixture(root);
        let primary = "src/app/etc/di.xml";
        let override_global = "src/app/code/Acme/Override/etc/di.xml";
        write_file(
            root,
            primary,
            r#"<config><type name="Acme\Domain\Order">
<plugin name="chain" type="Acme\Plugins\Audit" sortOrder="90"/>
<plugin name="primaryOnly" type="Acme\Plugins\Other" sortOrder="-10"/>
</type></config>"#,
        );
        write_file(
            root,
            GLOBAL,
            r#"<config><type name="Acme\Domain\Order">
<plugin name="chain" disabled="true" sortOrder="80"/>
<plugin name="ordered" type="Acme\Plugins\Audit" sortOrder="20"/>
</type></config>"#,
        );
        write_file(
            root,
            override_global,
            r#"<config><type name="Acme\Domain\Order">
<plugin name="ordered" type="Acme\Plugins\Other" sortOrder="40"/>
</type></config>"#,
        );
        write_file(
            root,
            ADMIN,
            r#"<config><type name="Acme\Domain\Order">
<plugin name="chain" disabled="false"/>
</type></config>"#,
        );
        let misplaced = "src/app/code/Acme/Base/etc/global/di.xml";
        write_file(
            root,
            misplaced,
            r#"<config><type name="Acme\Domain\Order">
<plugin name="primaryOnly" disabled="true"/>
</type></config>"#,
        );
        let order = "src/app/etc/config.php";
        write_file(
            root,
            order,
            "<?php return ['modules' => ['Acme_Override' => true, 'Acme_Base' => true]];",
        );
        let mut server = start(&project, &state);
        let effective = query(
            &mut server,
            CLASS,
            "save",
            json!({"effectiveArea":"adminhtml"}),
        );
        assert_eq!(effective["status"], "ok", "{effective}");
        let records = effective["records"].as_array().unwrap();
        let applies: Vec<_> = records
            .iter()
            .filter(|row| row["status"] == "applies")
            .collect();
        assert_eq!(
            applies
                .iter()
                .map(|row| row["name"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["primaryOnly", "chain", "ordered"]
        );
        assert!(
            records
                .iter()
                .any(|row| row["path"] == misplaced && row["status"] == "not_loaded")
        );
        assert_eq!(applies[0]["area"], "primary");
        assert_eq!(applies[0]["module"], Value::Null);
        assert_eq!(applies[1]["declaredDisabled"], false);
        assert_eq!(applies[1]["instanceFile"], primary);
        assert_eq!(applies[1]["sortOrder"], 0);
        assert_eq!(applies[2]["instance"], PLUGIN);
        assert_eq!(applies[2]["sortOrder"], 20);
        assert!(records.iter().any(|row| row["name"] == "ordered"
            && row["path"] == override_global
            && row["status"] == "overridden"
            && row["decidedBy"] == GLOBAL));
        let text = tool(
            &mut server,
            json!({"className":CLASS,"methodName":"save","effectiveArea":"adminhtml","area":"primary"}),
        );
        assert!(
            text.contains("area=primary") && text.contains("status=applies"),
            "{text}"
        );
        assert!(text.contains(&format!("decidedBy={ADMIN}")), "{text}");
        assert!(!text.contains("area=adminhtml file="), "{text}");

        write_file(
            root,
            order,
            "<?php return ['modules' => ['Acme_Override' => false, 'Acme_Base' => 1]];",
        );
        let disabled = await_reply(
            || {
                query(
                    &mut server,
                    CLASS,
                    "save",
                    json!({"effectiveArea":"adminhtml"}),
                )
            },
            |result| {
                result["records"]
                    .as_array()
                    .is_some_and(|rows| rows.iter().any(|row| row["status"] == "disabled_module"))
            },
        );
        assert!(
            disabled["records"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["name"] == "chain"
                    && row["status"] == "disabled"
                    && row["decidedBy"] == GLOBAL)
        );
        write_file(root, ADMIN, "<config><broken>");
        let disabled = await_reply(
            || {
                query(
                    &mut server,
                    CLASS,
                    "save",
                    json!({"effectiveArea":"adminhtml"}),
                )
            },
            |result| {
                result["records"]
                    .as_array()
                    .is_some_and(|rows| rows.iter().all(|row| row["path"] != ADMIN))
            },
        );
        assert_eq!(disabled["complete"], true, "{disabled}");

        write_file(
            root,
            order,
            "<?php return ['modules' => ['Acme_Base' => 1, 'Acme_Override' => 1]];",
        );
        let broken = await_reply(
            || {
                query(
                    &mut server,
                    CLASS,
                    "save",
                    json!({"effectiveArea":"adminhtml"}),
                )
            },
            |result| result["status"] == "partial",
        );
        assert_eq!(broken["incompleteSources"], json!([ADMIN]));
    }

    #[test]
    fn locates_vendor_symbols_and_reports_uncertain_trait_hook_resolution() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        write_module(root, BASE, "Acme_Base");
        write_file(
            root,
            "src/composer.json",
            r#"{"config":{"vendor-dir":"deps"}}"#,
        );
        let service = "src/deps/acme/domain/src/Service.php";
        let audit = "src/deps/acme/domain/src/Audit.php";
        write_file(
            root,
            service,
            r#"<?php
namespace Vendor\Domain;
class ParentService {}
class Service extends namespace\ParentService {}
"#,
        );
        write_file(
            root,
            audit,
            r#"<?php
namespace Vendor\Plugins;
trait Hook { public function beforeSave() {} }
class Audit { use Hook { beforeSave as protected; } }
class Internal { protected function beforeSave() {} }
"#,
        );
        write_file(
            root,
            GLOBAL,
            r#"<config><type name="Vendor\Domain\Service">
<plugin name="adapted" type="Vendor\Plugins\Audit"/>
<plugin name="internal" type="Vendor\Plugins\Internal"/>
</type></config>"#,
        );
        write_file(
            root,
            "src/app/etc/config.php",
            "<?php return ['modules' => ['Acme_Base' => 1]];",
        );
        let mut server = start(&project, &state);
        let reply = query(
            &mut server,
            "vendor\\domain\\service",
            "save",
            json!({"effectiveArea":"frontend"}),
        );
        assert_eq!(reply["status"], "partial", "{reply}");
        assert_eq!(reply["incompleteSources"], json!([audit]));
        assert_eq!(reply["total"], 1);
        assert_eq!(reply["records"][0]["status"], "unresolved_class");
        assert_eq!(reply["records"][0]["pluginMethods"], json!([]));
        write_file(
            root,
            audit,
            r#"<?php
namespace Vendor\Plugins;
trait Hook { public function beforeSave() {} }
class Audit { use Hook; }
class Internal { protected function beforeSave() {} }
"#,
        );
        let ready = await_reply(
            || {
                query(
                    &mut server,
                    "Vendor\\Domain\\Service",
                    "save",
                    json!({"effectiveArea":"frontend"}),
                )
            },
            |result| result["status"] == "ok",
        );
        assert_eq!(ready["records"][0]["status"], "applies");
        assert_eq!(
            ready["records"][0]["pluginMethodLocations"][0]["methodPath"],
            audit
        );
        assert_eq!(
            query(&mut server, "Vendor\\Domain\\Service", "delete", json!({}))["status"],
            "no_matches"
        );
    }

    #[test]
    fn pages_the_legacy_fixture_from_a_module_at_the_magento_root() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        write_module(root, "src", "Inspect_Paged");
        write_file(
            root,
            "src/Models.php",
            "<?php class PagedTarget {} class PagedPlugin { function beforeSave() {} }",
        );
        let names: Vec<_> = (1..=207).map(|i| format!("record_{i}")).collect();
        let rows: String = names
            .iter()
            .map(|name| format!(r#"<plugin name="{name}" type="PagedPlugin"/>"#))
            .collect::<Vec<_>>()
            .join("\n");
        write_file(
            root,
            "src/etc/di.xml",
            format!(r#"<config><type name="PagedTarget">{rows}</type></config>"#),
        );
        write_file(
            root,
            "src/app/etc/config.php",
            "<?php return ['modules' => ['Inspect_Paged' => 1]];",
        );
        let mut server = start(&project, &state);
        let mut options = json!({"effectiveArea":"frontend","limit":100});
        for (page, chunk) in names.chunks(100).enumerate() {
            let reply = query(&mut server, "PagedTarget", "save", options.clone());
            assert_eq!(reply["status"], "ok", "{reply}");
            assert_eq!(reply["mode"], "effective");
            assert_eq!(reply["total"], names.len());
            assert_eq!(reply["offset"], page * 100);
            let records = reply["records"].as_array().unwrap();
            assert_eq!(
                records
                    .iter()
                    .map(|row| row["name"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                chunk
            );
            let done = (page + 1) * 100 >= names.len();
            assert_eq!(reply["complete"], done);
            assert_eq!(reply["nextCursor"].is_null(), done);
            options["cursor"] = reply["nextCursor"].clone();
        }
        let text = tool(
            &mut server,
            json!({"className":"PagedTarget","methodName":"save","effectiveArea":"frontend"}),
        );
        assert_eq!(text.matches("status=applies").count(), 200);
        assert!(text.contains("Showing 200 of 207 records."));
    }

    #[test]
    fn ambiguous_symbols_and_incomplete_inheritance_keep_effective_results_provisional() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        write_module(root, BASE, "Acme_Base");
        let duplicated = "src/app/code/Acme/Base/AAAlternate.php";
        write_file(
            root,
            PHP,
            r#"<?php
namespace Acme\Domain;
class Standard {}
class Order extends Standard {}
class Hook { function beforeSave() {} }
"#,
        );
        write_file(
            root,
            duplicated,
            r#"<?php
namespace Acme\Domain;
if (false) { class Order extends UnknownParent {} }
"#,
        );
        write_file(
            root,
            GLOBAL,
            r#"<config><type name="Acme\Domain\Order">
<plugin name="hook" type="Acme\Domain\Hook"/>
</type></config>"#,
        );
        write_file(
            root,
            "src/app/etc/config.php",
            "<?php return ['modules' => ['Acme_Base' => 1]];",
        );
        let mut server = start(&project, &state);
        let reply = query(
            &mut server,
            CLASS,
            "save",
            json!({"effectiveArea":"global"}),
        );
        assert_eq!(reply["mode"], "candidates", "{reply}");
        assert_eq!(reply["complete"], false);
        assert_eq!(reply["incompleteSources"], json!([duplicated]));
        assert_eq!(reply["records"][0]["status"], "candidate");

        fs::remove_file(root.join(duplicated)).unwrap();
        let ready = await_reply(
            || {
                query(
                    &mut server,
                    CLASS,
                    "save",
                    json!({"effectiveArea":"global"}),
                )
            },
            |result| result["mode"] == "effective",
        );
        assert_eq!(ready["status"], "ok", "{ready}");
        assert_eq!(ready["records"][0]["status"], "applies");
    }

    #[test]
    fn reports_unresolved_symbols_without_executing_project_php() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        write_module(root, BASE, "Acme_Base");
        write_file(
            root,
            PHP,
            r#"<?php
namespace Acme\Domain;
class Order extends MissingBase { public function save() {} }
throw new \Exception('Static inspection must never execute this file.');
"#,
        );
        write_file(
            root,
            GLOBAL,
            r#"<config><type name="Acme\Domain\Order"><plugin name="missing" type="Acme\Plugins\Audit"/></type></config>"#,
        );
        let bad = "src/app/code/Acme/Base/Broken.php";
        write_file(root, bad, "<?php namespace Unrelated; class Broken {");
        let mut server = start(&project, &state);
        assert_eq!(
            query(&mut server, CLASS, "", json!({}))["status"],
            "invalid_request"
        );
        assert_eq!(
            query(&mut server, CLASS, "save()", json!({}))["status"],
            "invalid_request"
        );
        let missing = query(&mut server, "Acme\\Domain\\Unknown", "save", json!({}));
        assert_eq!(missing["mode"], "unresolved_target");
        assert_eq!(missing["complete"], false);
        let reply = query(
            &mut server,
            CLASS,
            "save",
            json!({"effectiveArea":"global"}),
        );
        assert_eq!(reply["status"], "partial", "{reply}");
        assert_eq!(reply["complete"], false);
        assert!(
            reply["incompleteSources"]
                .as_array()
                .unwrap()
                .contains(&json!(PHP)),
            "{reply}"
        );
        assert_eq!(reply["records"][0]["pluginMethods"], Value::Null);
    }

    #[test]
    fn resolves_interface_overrides_in_php_inheritance_order() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        write_module(root, BASE, "Acme_Base");
        write_file(
            root,
            PHP,
            r#"<?php
namespace Acme;
interface A {}
interface B extends A {}
interface C extends B {}
class Target implements C { public function save() {} }
class PluginA { public function beforeSave() {} }
class PluginB { public function afterSave() {} }
"#,
        );
        write_file(
            root,
            GLOBAL,
            r#"<config>
<type name="Acme\A"><plugin name="shared" type="Acme\PluginA"/></type>
<type name="Acme\B"><plugin name="shared" type="Acme\PluginB"/></type>
</config>"#,
        );
        write_file(
            root,
            "src/app/etc/config.php",
            "<?php return ['modules' => ['Acme_Base' => 1]];",
        );
        let mut server = start(&project, &state);
        let reply = query(
            &mut server,
            "Acme\\Target",
            "save",
            json!({"effectiveArea":"global"}),
        );
        assert_eq!(reply["status"], "ok", "{reply}");
        assert_eq!(reply["complete"], true);
        assert_eq!(reply["records"][0]["status"], "applies");
        assert_eq!(reply["records"][0]["instance"], "Acme\\PluginB", "{reply}");
        assert_eq!(reply["records"][0]["target"], "Acme\\B");
        assert_eq!(reply["records"][0]["pluginMethods"], json!(["afterSave"]));
        assert_eq!(reply["records"][1]["status"], "overridden");
        assert_eq!(reply["records"][1]["target"], "Acme\\A");
    }

    #[test]
    fn an_abstract_trait_requirement_keeps_an_inherited_public_hook() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        write_module(root, BASE, "Acme_Base");
        write_file(
            root,
            PHP,
            r#"<?php
namespace Acme;
trait Requirement { abstract protected function beforeSave(); }
class BasePlugin {
    public function beforeSave() {}
}
class Plugin extends BasePlugin { use Requirement; }
class Target { public function save() {} }
"#,
        );
        write_file(
            root,
            GLOBAL,
            r#"<config><type name="Acme\Target"><plugin name="requiredHook" type="Acme\Plugin"/></type></config>"#,
        );
        write_file(
            root,
            "src/app/etc/config.php",
            "<?php return ['modules' => ['Acme_Base' => 1]];",
        );
        let mut server = start(&project, &state);
        for options in [json!({}), json!({"effectiveArea":"global"})] {
            let reply = query(&mut server, "Acme\\Target", "save", options);
            assert_eq!(reply["status"], "ok", "{reply}");
            assert_eq!(reply["complete"], true);
            assert_eq!(reply["total"], 1);
            assert_eq!(
                reply["records"][0]["pluginMethodLocations"],
                json!([{"method":"beforeSave","pluginKind":"before","methodPath":PHP,"methodLine":5}]),
            );
        }
        drop(server);
        use sha2::{Digest, Sha256};
        let index = fs::read_dir(state.path().join("index-v1"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let database = fs::read_dir(index)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "sqlite3"))
            .unwrap();
        let connection = rusqlite::Connection::open(database).unwrap();
        let old_fingerprint = Sha256::new_with_prefix(b"php-symbols-v1\0")
            .chain_update(fs::read(root.join(PHP)).unwrap())
            .finalize()
            .to_vec();
        // Simulate the cached method payload before abstractness was recorded.
        assert_eq!(
            connection
                .execute(
                    "UPDATE php_source SET fingerprint=?1 WHERE path=?2",
                    rusqlite::params![old_fingerprint, PHP],
                )
                .unwrap(),
            1
        );
        connection.execute(
            "UPDATE php_symbol SET payload=json_remove(payload,'$.methods[0].abstract_method') WHERE source=?1",
            [PHP],
        ).unwrap();
        drop(connection);
        let mut reopened = Mcp::start(project.path(), state.path());
        reopened.initialize();
        let result = query(
            &mut reopened,
            "Acme\\Target",
            "save",
            json!({"effectiveArea":"global"}),
        );
        assert_eq!(result["status"], "ok", "{result}");
        assert_eq!(
            result["records"][0]["pluginMethodLocations"][0]["methodLine"],
            5
        );
    }

    #[cfg(unix)]
    #[test]
    fn php_symbols_deduplicate_module_symlinks_and_keep_the_editable_path() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        write_module(root, BASE, "Acme_Base");
        write_file(
            root,
            PHP,
            r#"<?php
namespace Acme;
class Target { public function save() {} }
class Plugin { public function beforeSave() {} }
"#,
        );
        write_file(
            root,
            GLOBAL,
            r#"<config><type name="Acme\Target"><plugin name="audited" type="Acme\Plugin"/></type></config>"#,
        );
        write_file(
            root,
            "src/app/etc/config.php",
            "<?php return ['modules' => ['Acme_Base' => 1]];",
        );
        let alias = root.join("src/vendor/acme/base");
        fs::create_dir_all(alias.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink("../../app/code/Acme/Base", &alias).unwrap();
        let mut server = start(&project, &state);
        let options = json!({"effectiveArea":"global"});
        let reply = query(&mut server, "Acme\\Target", "save", options.clone());
        assert_eq!(reply["mode"], "effective", "{reply}");
        assert_eq!(reply["status"], "ok", "{reply}");
        assert_eq!(reply["complete"], true);
        assert_eq!(reply["records"][0]["status"], "applies");
        assert_eq!(
            reply["records"][0]["pluginMethodLocations"][0]["methodPath"],
            PHP
        );

        fs::remove_file(alias).unwrap();
        let clean = await_reply(
            || query(&mut server, "Acme\\Target", "save", options.clone()),
            |reply| reply["total"] == 1,
        );
        assert_eq!(clean["status"], "ok");
        assert_eq!(
            clean["records"][0]["pluginMethodLocations"][0]["methodPath"],
            PHP
        );
    }

    #[test]
    fn child_sort_order_ties_keep_the_order_resolved_by_the_parent() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        write_module(root, BASE, "Acme_Base");
        write_file(
            root,
            PHP,
            r#"<?php
namespace Acme;
class ParentType { public function save() {} }
class ChildType extends ParentType {}
class GrandchildType extends ChildType {}
class PluginA { public function beforeSave() {} }
class PluginB { public function afterSave() {} }
class PluginC { public function aroundSave() {} }
"#,
        );
        write_file(
            root,
            GLOBAL,
            r#"<config>
<type name="Acme\ParentType">
    <plugin name="A" type="Acme\PluginA" sortOrder="20"/>
    <plugin name="B" type="Acme\PluginB" sortOrder="10"/>
</type>
<type name="Acme\ChildType">
    <plugin name="A" sortOrder="10"/>
    <plugin name="C" type="Acme\PluginC" sortOrder="10"/>
</type>
<type name="Acme\GrandchildType">
    <plugin name="B" sortOrder="10"/>
</type>
</config>"#,
        );
        write_file(
            root,
            "src/app/etc/config.php",
            "<?php return ['modules' => ['Acme_Base' => 1]];",
        );
        let mut server = start(&project, &state);
        for (class, expected) in [
            ("Acme\\ParentType", vec!["B", "A"]),
            ("Acme\\ChildType", vec!["B", "A", "C"]),
            ("Acme\\GrandchildType", vec!["B", "A", "C"]),
        ] {
            let reply = query(
                &mut server,
                class,
                "save",
                json!({"effectiveArea":"global"}),
            );
            assert_eq!(reply["status"], "ok", "{reply}");
            assert_eq!(reply["complete"], true);
            let applied: Vec<_> = reply["records"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|row| row["status"] == "applies")
                .map(|row| row["name"].as_str().unwrap())
                .collect();
            assert_eq!(applied, expected, "{reply}");
        }
        let page1 = query(
            &mut server,
            "Acme\\ChildType",
            "save",
            json!({"effectiveArea":"global","limit":1}),
        );
        assert_eq!(page1["records"][0]["name"], "B", "{page1}");
        let page2 = query(
            &mut server,
            "Acme\\ChildType",
            "save",
            json!({
                "effectiveArea":"global","limit":1,"cursor":page1["nextCursor"]
            }),
        );
        assert_eq!(page2["records"][0]["name"], "A", "{page2}");
    }
}

mod compatibility {
    use super::*;
    const TOOL: &str = "magento_compatibility";
    mod analysis;

    fn call(server: &mut Mcp, arguments: Value, is_error: bool) -> Value {
        let reply = server.request("tools/call", json!({"name":TOOL,"arguments":arguments}));
        assert_eq!(reply["result"]["isError"], is_error, "{reply}");
        assert_eq!(reply["result"]["content"].as_array().unwrap().len(), 1);
        assert!(reply["result"].get("structuredContent").is_none());
        let content = &reply["result"]["content"][0];
        assert_eq!(content["type"], "text");
        let result: Value = serde_json::from_str(content["text"].as_str().unwrap()).unwrap();
        assert_eq!(result["schemaVersion"], 1);
        result
    }

    #[test]
    fn compatibility_discovery_help_and_errors_use_one_typed_json_text_result() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let mut server = Mcp::start(project.path(), state.path());
        server.initialize();
        let tools = server.request("tools/list", json!({}));
        let tool = tools["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == TOOL)
            .expect("advertised compatibility tool");
        let fields = &tool["inputSchema"]["properties"];
        assert_eq!(fields["targetVersion"]["type"], "string");
        assert_eq!(fields["includeReleases"]["type"], "boolean");
        assert_eq!(fields["excludedPaths"]["items"]["type"], "string");
        assert!(fields.get("parametersJson").is_none());
        let catalog = server.call("magento_intelligence", json!({"tool":TOOL}));
        assert!(catalog.contains("Call directly as magento_compatibility."));
        for mode in ["help", "detailed-schema"] {
            let docs = call(&mut server, json!({"mode":mode}), false);
            assert!(
                docs["documentation"]
                    .as_str()
                    .unwrap()
                    .contains("targetVersion")
            );
            assert_eq!(docs["nextStep"], "done");
            assert_eq!(docs["successful"], true);
        }
        let status = call(&mut server, json!({}), false);
        assert_eq!(status["operation"], "status");
        assert_eq!(status["pluginEnabled"], false);
        assert_eq!(status["nextStep"], "enable_support");
        for (parameters, parameter) in [
            (json!({"mode":false}), "mode"),
            (
                json!({"mode":"releases","includeReleases":"false"}),
                "includeReleases",
            ),
            (
                json!({"mode":"status","projectPath":state.path()}),
                "projectPath",
            ),
            (
                json!({"mode":"status","targetVersion":"../../master"}),
                "targetVersion",
            ),
        ] {
            let error = call(&mut server, parameters, true);
            assert_eq!(error["state"], "failed");
            assert_eq!(error["error"]["code"], "invalid_request");
            assert_eq!(error["error"]["parameter"], parameter);
            assert_eq!(error["nextStep"], "resolve_error");
            assert_eq!(error["nextCall"], Value::Null);
        }
        assert!(!state.path().join("index-v1").exists());
    }

    #[test]
    fn upgrade_uses_the_nested_locked_edition_and_preserves_every_preparation_option() {
        let project = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let root = project.path();
        write_module(root, "src/app/code/Acme/Example", "Acme_Example");
        write_file(
            root,
            "composer.lock",
            r#"{"packages":[{"name":"magento/product-community-edition","version":"2.3.6"}]}"#,
        );
        write_file(
            root,
            "src/composer.lock",
            r#"{"packages":[
            {"name":"magento/magento2-base","version":"2.4.3"},
            {"name":"magento/product-community-edition","version":"2.4.5"},
            {"name":"magento/product-enterprise-edition","version":"v2.4.8-p5"}
        ],"packages-dev":[{"name":"magento/product-enterprise-edition","version":"2.4.10"}]}"#,
        );
        let mut server = Mcp::start(root, state.path());
        server.initialize();
        assert_eq!(server.configure()["status"], "ok");
        let status = call(
            &mut server,
            json!({"mode":"status","projectPath":root}),
            false,
        );
        assert_eq!(status["detectedMagentoVersion"], "2.4.8-p5");
        assert_eq!(status["magentoVersionSource"], "composer.lock");
        assert_eq!(status["defaults"]["currentVersionSource"], "composer.lock");
        assert_eq!(status["nextStep"], "select_target");
        assert_eq!(status["pathBase"], json!(root.canonicalize().unwrap()));

        let result = call(
            &mut server,
            json!({
                "mode":"upgrade","targetVersion":"2.4.9","path":"src/app/code/Acme/Example",
                "minimumSeverity":"error","excludedPaths":[]
            }),
            false,
        );
        assert_eq!(result["operation"], "upgrade");
        assert_eq!(result["releaseDiscovery"], Value::Null);
        assert_eq!(result["readiness"]["releaseDataReady"], false);
        assert_eq!(
            result["readiness"]["missingVersions"],
            json!(["2.4.8-p5", "2.4.9"])
        );
        assert_eq!(result["nextStep"], "call");
        assert_eq!(
            result["nextCall"],
            json!({"tool":TOOL,"arguments":{
                "mode":"prepare","projectPath":root.canonicalize().unwrap(),
                "targetVersion":"2.4.8-p5","analysisTargetVersion":"2.4.9","currentVersion":"2.4.8-p5",
                "ignoreCurrentVersion":true,"explainSuppressed":true,"path":"src/app/code/Acme/Example",
                "minimumSeverity":"error","excludedPaths":[]
            }})
        );

        let explicit = call(
            &mut server,
            json!({
                "mode":"status","targetVersion":"2.4.9","currentVersion":"2.4.9","moduleName":"Acme_Example",
                "ignoreCurrentVersion":false
            }),
            false,
        );
        assert_eq!(explicit["defaults"]["currentVersionSource"], "explicit");
        assert_eq!(explicit["readiness"]["missingVersions"], json!(["2.4.9"]));
        for (args, parameter) in [
            (json!({"mode":"upgrade","targetVersion":"2.4.9"}), "path"),
            (
                json!({"mode":"upgrade","path":"src","moduleName":"Acme_Example"}),
                "path",
            ),
            (
                json!({"mode":"upgrade","path":"src","targetVersion":"2.4.7"}),
                "currentVersion",
            ),
            (
                json!({"mode":"upgrade","path":"src","ignoreCurrentVersion":false,"explainSuppressed":true}),
                "explainSuppressed",
            ),
        ] {
            let invalid = call(&mut server, args, true);
            assert_eq!(invalid["error"]["parameter"], parameter);
            assert_eq!(invalid["nextCall"], Value::Null);
        }
        write_file(root, "src/composer.lock", "{invalid");
        write_file(
            root,
            "src/composer.json",
            r#"{"require":{"magento/product-community-edition":"^2.4.9"}}"#,
        );
        let changed = call(&mut server, json!({}), false);
        assert_eq!(changed["detectedMagentoVersion"], Value::Null);
        assert!(
            changed["versionDetectionWarning"]
                .as_str()
                .unwrap()
                .contains("composer.lock")
        );
        assert!(!state.path().join("index-v1").exists());
    }
}
