# Headless Magento Intelligence

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/readme-banner-dark.png">
    <img src="assets/readme-banner.png" alt="Headless Magento Intelligence logo" width="100%">
  </picture>
</p>

Experimental headless code intelligence for Magento. The goal is to build a Model Context Protocol (MCP) server that indexes Magento projects so AI models can find and understand the code more easily.

I started this project for my own Magento work. It's a work in progress, and if you're curious, you're welcome to try it as it takes shape.

## Rust preview

The Rust preview serves `magento_inspect` with `module`, `module_dependencies`, `di_config`, `observers_for_event`, `layout_entities`, `ui_component`, and `ui_template`, `magento_diagnostics`, `configure_magento_project`, `get_magento_root_path`, `get_magento_indexing_exclusions`, `configure_magento_indexing_exclusions`, `describe_magento_cli_environment`, `magento_intelligence`, `magento_magerun`, `magento_maintenance`, and `magento_skills` over MCP stdio. Inspection queries use an SQLite index.

Build with Rust 1.89 or newer.

```sh
cargo build --release --locked
target/release/magento-intelligence serve --project /path/to/checkout
```

Register that command under `magento-hce` in an MCP client. Call `configure_magento_project` with `{"action":"configure","magentoPath":"src","enabled":true}` for a Magento root under `src/`. Use `"magentoPath":"."` when Magento is at the checkout root. Then call `magento_inspect` with `mode: "query"`, `queryType: "module"`, and a `parametersJson` string such as `{"moduleName":"Magento_Catalog","format":"json"}`.

Settings and indexes default to `$XDG_STATE_HOME/magento-intelligence` or `~/.local/state/magento-intelligence`. Use `--state-dir` to choose another location. The server watches the checkout and reuses indexed declarations using file fingerprints. Updates reconcile the scoped module inventory before publishing. Warm queries reuse that snapshot when the native watcher reports no changes. The server periodically reconciles the module inventory on demand where native watching is unavailable.

The module preview discovers declarations in the configured root, `app/code`, and standard Composer package directories, including an in-root `config.vendor-dir`. It keeps duplicate module names, prefers editable copies, and orders ties by path. Cursors from HCE require a new first page. Module dependencies and the remaining inspection and operational tools are tracked in the [migration plan](HEADLESS_RUST_MIGRATION_PLAN.md).

Use `magento_inspect` with `queryType: "module_dependencies"` and `parametersJson: "{\"moduleName\":\"Magento_Catalog\",\"direction\":\"dependents\"}"` to find inbound module sequence and Composer references. Results include project-relative source ranges and package mappings from Composer manifests located directly at module roots.

Use `di_config` with `parametersJson: "{\"className\":\"Magento\\\\Catalog\\\\Model\\\\Product\",\"format\":\"json\"}"` to look up declared preferences, types, argument names, virtual types, and plugins. The query searches `app/etc/di.xml` and global and area `di.xml` files in the configured module roots. Filter JSON results by module, area, or path.

Use `observers_for_event` with `parametersJson: "{\"eventName\":\"catalog_product_save_after\",\"effectiveArea\":\"frontend\",\"format\":\"json\"}"` to see which observer declarations apply in an area. Skip `effectiveArea` to list declarations. The query reads the module order from the literal array in `app/etc/config.php` and reports candidates with incomplete coverage when that order is unavailable.

Use `layout_entities` with `parametersJson: "{\"name\":\"catalog_product_view\",\"area\":\"frontend\",\"format\":\"json\"}"` to find layout handles, block declarations, and container declarations. The index searches module and theme layout files, including overrides targeting base layouts and parent themes. For Composer themes, a literal registration in `registration.php` supplies the area, with the package directory name as a fallback.

Use `ui_component` with `parametersJson: "{\"name\":\"product_form\",\"area\":\"adminhtml\",\"format\":\"json\"}"` to find module and theme UI component XML files by full or partial basename. Results include each matching file and its root tag.

Use `ui_template` with `parametersJson: "{\"templatePath\":\"text!Magento_Ui/form/element/input.html\"}"` to find literal HTML template candidates in module, theme, and library web roots. The text reply includes the normalized alias, candidate counts, and up to 20 project-relative paths.

Call `magento_skills` with `{"agentTarget":"agents"}` to check installed bundles, or with `{"mode":"install","skills":["magento-inspect"],"agentTarget":"agents"}` to install a selected bundle. The tool works before Magento setup and installs into the checkout's `.agents/skills/` folder for that target. The guides are based on Magento's `2026.3.7-alpha-2` release. [Bundled skill attribution](skills/COPYING.txt) · [OSL-3.0 license](skills/LICENSE.txt)

Call `magento_diagnostics` with `{"mode":"help"}` to see the XML rules and limits. After configuring Magento, call it with `{"mode":"check","filePath":"src/app/code/Acme/Catalog/etc/module.xml"}` to check one saved UTF-8 XML file. Paths are relative to the checkout. Findings include 1-based lines and columns and exclusive-end UTF-16 ranges using normalized line endings.

After configuring Magento, call `describe_magento_cli_environment` to see local wrappers, their working directories, and DDEV settings. The report ranks wrappers using the nearest in-project Docker Compose file and reads project command metadata without invoking the commands.

Call `magento_magerun` with `{"mode":"status"}` to see the selected runtime and any cached metadata. Use `commands` to search the installed catalogue and `command_help` for one command or alias. Metadata probes reuse the CLI environment's working directories and require DDEV to report a running project before executing there. The cache lasts five minutes. Pass `"refresh":true` to discard it. Use `mcp_config` to generate native MCP settings with command filters for installations that support them.

Call `magento_maintenance` in the default `check` mode with paths relative to Magento, including deletions, to get file evidence for Composer, Cloud patches, database setup, and caches. Use `verify` to run bounded diagnostics in the selected runtime, and pass `devMode: "no-dev"` to compare a production Composer installation. Corrective commands are returned as suggestions.

Call `get_magento_indexing_exclusions` to see effective exclusions and pending index refresh. Use `configure_magento_indexing_exclusions` with `{"action":"preview","additionalPaths":[".runtime"]}` to inspect proposed changes. Apply or update saves the policy and reconciles the index. Reset clears managed exclusions until you apply a policy again. The index enforces its source roots independently of these settings.

## Regression tests

The maintenance contract fixture uses Python 3 for its fake container launcher.

```sh
cargo test --locked
```

The stdio suite configures a nested checkout, replays module requests against captured HCE replies, and verifies that saved edits invalidate cursors and malformed XML drops obsolete declarations. The index suite compares persisted updates with a clean rebuild after create, edit, rename, delete, restart, and explicit reconciliation.

[The captured contract](tests/fixtures/hce-release-contract.json) came from the local `2026.3.7-alpha-2` build and the launcher at `e59791ec`. It includes the full legacy tool schemas and representative module, dependency, effective-observer, and vendor diagnostic replies. To refresh it, prepare the upstream shared Magento fixture under `src/`, add the `Foo_Bar` adminhtml observer override and module order from the HCE runtime contract test, add a `cacheable="false"` block to `src/vendor/magento/module-catalog/view/frontend/layout/default.xml`, and write `<config><module name="Wrong_Module"/></config>` to `src/vendor/contract/module-mismatched/etc/module.xml`. Pass the configured launcher's `setup --client stdio` output to the capture script.

```sh
python3 scripts/capture_hce_contract.py --setup-json /path/to/setup.json \
  --output tests/fixtures/hce-release-contract.json
```
