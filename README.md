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

The Rust preview serves `magento_inspect` with `module`, `module_dependencies`, `di_config`, `plugins_for_method`, `observers_for_event`, `layout_entities`, `ui_component`, `ui_template`, `acl_or_menu`, and `js_config`, `magento_diagnostics`, `configure_magento_project`, `get_magento_root_path`, `get_magento_indexing_exclusions`, `configure_magento_indexing_exclusions`, `describe_magento_cli_environment`, `magento_intelligence`, `magento_magerun`, `magento_maintenance`, `magento_skills`, and `magento_compatibility` over MCP stdio. Inspection queries use an SQLite index.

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

Use `plugins_for_method` with `className` and `methodName` to trace public PHP interception hooks to their DI declarations and saved source locations. Set `effectiveArea` to merge configuration in enabled module and PHP inheritance order. JSON records include hook locations, override and disable evidence, and incomplete coverage when relevant symbols or module order are unavailable.

Use `observers_for_event` with `parametersJson: "{\"eventName\":\"catalog_product_save_after\",\"effectiveArea\":\"frontend\",\"format\":\"json\"}"` to see which observer declarations apply in an area. Skip `effectiveArea` to list declarations. The query reads the module order from the literal array in `app/etc/config.php` and reports candidates with incomplete coverage when that order is unavailable.

Use `layout_entities` with `parametersJson: "{\"name\":\"catalog_product_view\",\"area\":\"frontend\",\"format\":\"json\"}"` to find layout handles, block declarations, and container declarations. The index searches module and theme layout files, including overrides targeting base layouts and parent themes. For Composer themes, a literal registration in `registration.php` supplies the area, with the package directory name as a fallback.

Use `ui_component` with `parametersJson: "{\"name\":\"product_form\",\"area\":\"adminhtml\",\"format\":\"json\"}"` to find module and theme UI component XML files by full or partial basename. Results include each matching file and its root tag.

Use `ui_template` with `parametersJson: "{\"templatePath\":\"text!Magento_Ui/form/element/input.html\"}"` to find literal HTML template candidates in module, theme, and library web roots. The text reply includes the normalized alias, candidate counts, and up to 20 project-relative paths.

Use `js_config` with `parametersJson: "{\"name\":\"Magento_Checkout/js/action/place-order\",\"format\":\"json\"}"` to find literal RequireJS mixins, map and paths entries, and UI component, template, and region evidence. Records include source lines and candidate JavaScript or HTML files where applicable. Use `module`, `area`, and `path` to filter sources, and follow `nextCursor` for more results. This query indexes static declarations in Magento view and web sources.

Use `acl_or_menu` with `parametersJson: "{\"identifier\":\"Magento_Catalog::catalog\",\"format\":\"json\"}"` to find ACL resource declarations and admin menu additions. Results include each declaration's source, ACL ancestry, or menu resource, parent, and action.

Call `magento_skills` with `{"agentTarget":"agents"}` to check installed bundles, or with `{"mode":"install","skills":["magento-inspect"],"agentTarget":"agents"}` to install a selected bundle. The tool works before Magento setup and installs into the checkout's `.agents/skills/` folder for that target. The guides are based on Magento's `2026.3.7-alpha-2` release. [Bundled skill attribution](skills/COPYING.txt) · [OSL-3.0 license](skills/LICENSE.txt)

Call `magento_diagnostics` with `{"mode":"help"}` to see the XML rules and limits. After configuring Magento, call it with `{"mode":"check","filePath":"src/app/code/Acme/Catalog/etc/module.xml"}` to check one saved UTF-8 XML file. Paths are relative to the checkout. Findings include 1-based lines and columns and exclusive-end UTF-16 ranges using normalized line endings.

After configuring Magento, call `describe_magento_cli_environment` to see local wrappers, their working directories, and DDEV settings. The report ranks wrappers using the nearest in-project Docker Compose file and reads project command metadata without invoking the commands.

Call `magento_magerun` with `{"mode":"status"}` to see the selected runtime and any cached metadata. Use `commands` to search the installed catalogue and `command_help` for one command or alias. Metadata probes reuse the CLI environment's working directories and require DDEV to report a running project before executing there. The cache lasts five minutes. Pass `"refresh":true` to discard it. Use `mcp_config` to generate native MCP settings with command filters for installations that support them.

Call `magento_maintenance` in the default `check` mode with paths relative to Magento, including deletions, to get file evidence for Composer, Cloud patches, database setup, and caches. Use `verify` to run bounded diagnostics in the selected runtime, and pass `devMode: "no-dev"` to compare a production Composer installation. Corrective commands are returned as suggestions.

Call `get_magento_indexing_exclusions` to see effective exclusions and pending index refresh. Use `configure_magento_indexing_exclusions` with `{"action":"preview","additionalPaths":[".runtime"]}` to inspect proposed changes. Apply or update saves the policy and reconciles the index. Reset clears managed exclusions until you apply a policy again. The index enforces its source roots independently of these settings.

## Import settings from HCE

Run the import for an existing HCE checkout before configuring it in the Rust server. Use the HCE workspace directory that contains both `magento-hce.pyz` and `settings/`. With the legacy launcher's default data directory, it is under `${XDG_DATA_HOME:-$HOME/.local/share}/magento-hce/projects/`.

```sh
target/release/magento-intelligence import-legacy-settings \
  --project /path/to/checkout --legacy-workspace /path/to/hce/workspace
```

The import validates the saved project identity, Magento root, and wrapper paths. It copies the root, enabled setting, and wrapper list into a new Rust settings file and refuses to replace existing Rust settings. A disabled project can retain a missing root inside the checkout. Restore or replace that directory before enabling Magento integration. If you use `--state-dir` for the import, use the same directory with `serve` and `setup-preview`.

### Verify and configure a preview

After importing settings or configuring the checkout with `configure_magento_project`, stop any running Rust MCP session for this checkout. A Rust server that has run an indexed query holds the checkout's index lock until the process exits. If your MCP client started the server, close that client session before running setup with the exact name of a module in the checkout.

```sh
target/release/magento-intelligence setup-preview \
  --project /path/to/checkout --check-module Magento_Catalog
```

The command refreshes the Rust index for the saved Magento root and prints an MCP stdio configuration only after it finds the requested declaration. If you already registered a Rust server for this checkout, replace that registration with the emitted `magento-hce-preview` entry before restarting the client session. Keep any legacy HCE `magento-hce` entry alongside the preview. The preview uses absolute executable, project, and state paths.

## Analyze Magento upgrades

Call `magento_compatibility` with `mode: "status"` to read the installed Magento release from the configured root's `composer.lock`. Use `mode: "upgrade"` with a project-relative `path` or exact `moduleName`. Supply `targetVersion` for an exact release or omit it to select the next published stable feature release.

Follow `nextCall` through release preparation, analysis, and result pages. Preparation reads the official Magento Open Source tag archives and caches their PHP symbols and type relationships. Run preparation again for snapshots written before type relationships were recorded. Set `MAGENTO_COMPATIBILITY_RELEASES_URL` to use a GitHub-compatible release catalog.

To analyze directly, call `mode: "analyze"` with `targetVersion` and one path or module. The scanner reads saved PHP, PHTML, XML, and HTML files, including component tests. Use `excludedPaths` to skip finding locations and `minimumSeverity` to filter findings. Analysis can resolve declarations elsewhere in the connected project, including inside excluded paths. Check `scope.dependencyResolution` for directories or sources the dependency scan skipped. Set `ignoreCurrentVersion: true` to suppress baseline issues and `explainSuppressed: true` to see counts by rule and severity. The guided upgrade enables both options by default.

Use `results` with `runId`, `offset`, and `limit` to retrieve findings and `cancel` with `runId` to stop an active run. Terminal reports are stored in the server state directory and can be reopened after a restart.

Coverage is based on Magento Open Source snapshots and statically resolved references. Commerce extensions, third-party APIs, and references resolved only at runtime fall outside this coverage. Removed symbols are identified by comparing the specified release snapshots.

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
