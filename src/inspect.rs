use std::{
    collections::BTreeMap,
    ops::Range,
    path::{Path, PathBuf},
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    acl_menu, dependencies, di, discovery, exclusions,
    index::{Index, ModuleMatch},
    js_config, layout, observers, plugins,
    project::{Project, Settings},
    ui_component, ui_template,
    view_sources::Source as ViewSource,
};

const DEFAULT_LIMIT: usize = 20;
const MAX_LIMIT: usize = 100;
const QUERY_TYPE: &str = "module";
const CURSOR_VERSION: &str = "rust-v1";
const INDEXING: &str = "Indexes are not ready yet. Wait for indexing to finish and retry.";
const MISSING_TYPE: &str = "Provide queryType to inspect. Call magento_inspect with mode `help` for the compact query catalog.";
const MISSING_PARAMETER: &str = "Missing required parameter `moduleName` for queryType `module`.";
const TEXT_TRUNCATED_HINT: &str = "More results exist. Add \"format\":\"json\" to parametersJson and follow nextCursor to read every record; detailed_schema lists the filters of this queryType.";

pub(crate) const HELP: &str = r#"Magento inspection library

Use this as a three-step lookup flow to keep context small:
1. `help`: choose a queryType from this compact catalog.
2. `detailed_schema`: load detailed parameters only for the chosen queryType.
3. `query`: run the selected inspection with queryType and parametersJson.

Queries:
- `module`: Find modules by exact or partial Magento module name.
- `module_dependencies`: Inspect declared sequence ordering and Composer package requirements in either direction.
- `plugins_for_method`: Find declared plugin hooks or resolve them for an effective area.
- `di_config`: Find di.xml declarations related to a PHP FQN or virtual type.
- `observers_for_event`: Find observer declarations by full or partial Magento event name and resolve area overrides.
- `layout_entities`: Find layout handles, block names, and container names.
- `ui_component`: Find UI component XML definitions by component file name.
- `js_config`: Find literal RequireJS and UI component, template, and region declarations.
- `ui_template`: Resolve a literal UI template alias to candidate HTML files.
- `acl_or_menu`: Find ACL resources and admin menu entries by identifier.

Next: call mode `detailed_schema` with one queryType before querying."#;

const SCHEMA: &str = r#"queryType: module
Finds Magento modules by exact or partial module name.
Required: moduleName. Use `Vendor_Module` when known, or partial searches such as `Catalog`, `Magento_`, or `Foo`.
Example parametersJson:
{"moduleName":"Magento_Catalog"}

Structured results (optional): add "format":"json" to parametersJson.
Optional with format json: limit (1-100, default 20) and cursor (nextCursor from the previous page; keep the query and filters the same).
Supported JSON filters path.
path: project-relative directory or file prefix. A module at the project root has path `.`, which no path filter selects; its files, such as `etc/di.xml`, are selected as usual.
Reply: schemaVersion, queryType, query, scope, status (ok, no_matches, partial, indexing, unavailable, invalid_request, stale_cursor), total, offset, returned, complete, nextCursor, and records with kind, key, path, line, module, area and query-specific fields.
Line is null for module records. For successful replies, total counts records after filtering, and complete means the last matching record has been returned. Partial replies include incompleteSources.
Example parametersJson:
{"moduleName":"…","format":"json","limit":50}"#;

pub(crate) fn inspect(project: &mut Project, args: &Value) -> String {
    let kind = normalize_type(args["queryType"].as_str().unwrap_or_default());
    match args["mode"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_lowercase()
        .as_str()
    {
        "help" => return HELP.into(),
        "schema" | "detailed_schema" => {
            return match kind.as_str() {
                QUERY_TYPE => SCHEMA.into(),
                dependencies::NAME => dependencies::SCHEMA.into(),
                di::NAME => di::SCHEMA.into(),
                plugins::NAME => plugins::SCHEMA.into(),
                observers::NAME => observers::SCHEMA.into(),
                layout::NAME => layout::SCHEMA.into(),
                ui_component::NAME => ui_component::SCHEMA.into(),
                js_config::NAME => js_config::SCHEMA.into(),
                ui_template::NAME => ui_template::SCHEMA.into(),
                acl_menu::NAME => acl_menu::SCHEMA.into(),
                _ => unsupported(&kind).1,
            };
        }
        "query" => {}
        _ => return "mode must be help, detailed_schema, or query.".into(),
    }

    let raw = args["parametersJson"].as_str().unwrap_or_default();
    let parameters = match parameter_object(raw) {
        Ok(value) => value,
        Err(message) => return message,
    };
    let format = parameter_text(&parameters, "format")
        .unwrap_or_else(|| "text".into())
        .to_lowercase();
    let structured = format == "json";
    if kind == dependencies::NAME {
        return inspect_dependencies(project, &parameters);
    }
    if kind == ui_template::NAME {
        return inspect_ui_template(project, &parameters, structured);
    }
    if matches!(
        kind.as_str(),
        observers::NAME
            | di::NAME
            | plugins::NAME
            | layout::NAME
            | ui_component::NAME
            | js_config::NAME
            | acl_menu::NAME
    ) {
        return inspect_source(project, &parameters, &format, &kind);
    }
    if kind != QUERY_TYPE {
        let (status, message) = unsupported(&kind);
        return respond_error(structured, &kind, "", None, status, &message);
    }

    let (settings, root) = match configured_project(project) {
        Ok(configured) => configured,
        Err(message) => return respond_error(structured, &kind, "", None, "unavailable", &message),
    };

    let name = parameter_text(&parameters, "moduleName").unwrap_or_default();
    let options = match Options::parse(&parameters, &format, QUERY_TYPE) {
        Ok(options) => options,
        Err(message) => {
            return respond_error(structured, &kind, &name, None, "invalid_request", &message);
        }
    };
    if name.is_empty() {
        let message = if structured {
            MISSING_PARAMETER.into()
        } else {
            format!(
                "{MISSING_PARAMETER} Call magento_inspect with mode `detailed_schema` and queryType `module` for the expected parameters."
            )
        };
        return respond_error(
            structured,
            &kind,
            &name,
            Some(&options),
            "invalid_request",
            &message,
        );
    }

    let identity = (project.path.clone(), root.clone());
    let index = match ready_index(project, &settings, &root, false) {
        Ok(index) => index,
        Err((status, message)) => {
            return respond_error(structured, &kind, &name, Some(&options), status, &message);
        }
    };
    let results = index
        .query(&name, options.path.as_deref())
        .and_then(|records| Ok((records, index.incomplete_sources(options.path.as_deref())?)));
    let (records, incomplete) = match results {
        Ok(results) => results,
        Err(error) => {
            return respond_error(
                structured,
                &kind,
                &name,
                Some(&options),
                "unavailable",
                &error.to_string(),
            );
        }
    };
    if structured {
        render_json(&name, &options, &records, &incomplete, &identity)
    } else {
        render_text(&name, &records, &incomplete)
    }
}

fn inspect_dependencies(project: &mut Project, parameters: &Value) -> String {
    let (settings, root) = match configured_project(project) {
        Ok(configured) => configured,
        Err(message) => return dependencies::error("unavailable", &message),
    };
    let request = match dependencies::Request::parse(parameters) {
        Ok(request) => request,
        Err(message) => return dependencies::error("invalid_request", message),
    };
    let index = match ready_index(project, &settings, &root, false) {
        Ok(index) => index,
        Err((status, message)) => return dependencies::error(status, &message),
    };
    match index.module_dependencies(&request) {
        Ok(report) => report.to_string(),
        Err(error) => dependencies::error("unavailable", &error.to_string()),
    }
}

fn inspect_ui_template(project: &mut Project, parameters: &Value, structured: bool) -> String {
    let kind = ui_template::NAME;
    let raw = parameter_text(parameters, "templatePath").unwrap_or_default();
    if structured {
        return respond_error(
            true,
            kind,
            "",
            None,
            "invalid_request",
            "format `json` is not available for queryType `ui_template`. Omit format.",
        );
    }
    if raw.is_empty() {
        return "Missing required parameter `templatePath` for queryType `ui_template`. Call magento_inspect with mode `detailed_schema` and queryType `ui_template` for the expected parameters.".into();
    }
    let request = match ui_template::Request::parse(&raw) {
        Ok(request) => request,
        Err(message) => return message.into(),
    };
    let (settings, root) = match configured_project(project) {
        Ok(configured) => configured,
        Err(message) => return message,
    };
    let index = match ready_index(project, &settings, &root, false) {
        Ok(index) => index,
        Err((_, message)) => return message,
    };
    match index.ui_templates(&request) {
        Ok(candidates) => ui_template::render(&request, &candidates),
        Err(error) => error.to_string(),
    }
}

fn inspect_source(project: &mut Project, parameters: &Value, format: &str, kind: &str) -> String {
    let structured = format == "json";
    let parameter = match kind {
        di::NAME | plugins::NAME => "className",
        layout::NAME | ui_component::NAME | js_config::NAME => "name",
        acl_menu::NAME => "identifier",
        _ => "eventName",
    };
    let query = parameter_text(parameters, parameter).unwrap_or_default();
    let options = match Options::parse(parameters, format, kind) {
        Ok(options) => options,
        Err(message) => {
            return respond_error(structured, kind, &query, None, "invalid_request", &message);
        }
    };
    if query.is_empty() || (kind == di::NAME && di::normalize_name(&query).is_empty()) {
        let mut message =
            format!("Missing required parameter `{parameter}` for queryType `{kind}`.");
        if !structured {
            message.push_str(&format!(" Call magento_inspect with mode `detailed_schema` and queryType `{kind}` for the expected parameters."));
        }
        return respond_error(
            structured,
            kind,
            &query,
            Some(&options),
            "invalid_request",
            &message,
        );
    }
    if kind == js_config::NAME && (query.len() > 4096 || query.contains('\0')) {
        return respond_error(
            structured,
            kind,
            &query,
            Some(&options),
            "invalid_request",
            "name must be at most 4096 bytes and contain no NUL characters.",
        );
    }
    let method = if kind == plugins::NAME {
        let target = di::normalize_name(&query);
        if target.len() > 4096 || !target.split('\\').all(plugins::valid_identifier) {
            return respond_error(
                structured,
                kind,
                &query,
                Some(&options),
                "invalid_request",
                "className must be a PHP class or interface name.",
            );
        }
        let method = parameters["methodName"].as_str().unwrap_or_default().trim();
        if method.len() > 1024 || !plugins::valid_identifier(method) {
            return respond_error(
                structured,
                kind,
                &query,
                Some(&options),
                "invalid_request",
                "Provide methodName as a bare PHP method name such as save.",
            );
        }
        Some(method)
    } else {
        None
    };
    let (settings, root) = match configured_project(project) {
        Ok(configured) => configured,
        Err(message) => {
            return respond_error(
                structured,
                kind,
                &query,
                Some(&options),
                "unavailable",
                &message,
            );
        }
    };
    let identity = (project.path.clone(), root.clone());
    let index = match ready_index(project, &settings, &root, kind == plugins::NAME) {
        Ok(index) => index,
        Err((status, message)) => {
            return respond_error(structured, kind, &query, Some(&options), status, &message);
        }
    };
    match kind {
        plugins::NAME => render_plugins(
            index,
            di::normalize_name(&query),
            method.expect("validated plugin method"),
            &options,
            structured,
            &identity,
        ),
        di::NAME => render_di(index, &query, &options, structured, &identity),
        layout::NAME => render_layout(index, &query, &options, structured, &identity),
        ui_component::NAME => render_ui_components(index, &query, &options, structured, &identity),
        js_config::NAME => render_js_config(index, &query, &options, structured, &identity),
        acl_menu::NAME => render_acl_menu(index, &query, &options, structured, &identity),
        _ => render_observers(index, &query, &options, structured, &identity),
    }
}

fn render_plugins(
    index: &Index,
    target: &str,
    method: &str,
    options: &Options,
    structured: bool,
    identity: &(PathBuf, PathBuf),
) -> String {
    let kind = plugins::NAME;
    let effective = options.effective_area.as_deref();
    let request = plugins::Request {
        target,
        method,
        area: effective,
    };
    let mut resolution = match index.method_plugins(request, |source| {
        options.matches_source(
            &source.path,
            source.area.as_deref(),
            source.module.as_deref(),
        )
    }) {
        Ok(resolution) => resolution,
        Err(error) => {
            return respond_error(
                structured,
                kind,
                target,
                Some(options),
                "unavailable",
                &error.to_string(),
            );
        }
    };
    resolution.records.retain(|record| {
        options.matches_source(
            record["path"].as_str().expect("plugin source path"),
            record["area"].as_str(),
            record["module"].as_str(),
        )
    });
    for source in resolution.di_incomplete {
        if effective.is_some()
            || options.matches_unreadable_source(
                &source.path,
                source.area.as_deref(),
                source.module.as_deref(),
                source.area.is_none(),
            )
        {
            resolution.incomplete.insert(source.path);
        }
    }
    if resolution.order_unknown {
        let config = identity.1.join(discovery::MODULE_ORDER_PATH);
        if let Ok(path) = discovery::relative(&identity.0, &config) {
            resolution.incomplete.insert(path);
        }
    }
    let partial = !resolution.incomplete.is_empty() || resolution.mode == "candidates";
    if partial && !matches!(resolution.mode, "unresolved_target" | "candidates") {
        resolution.message.push(' ');
        resolution.message.push_str(plugins::INCOMPLETE);
    }
    if !structured {
        return plugins::render_text(
            target,
            method,
            &resolution.records,
            resolution.mode,
            &resolution.message,
            DEFAULT_LIMIT,
            TEXT_TRUNCATED_HINT,
        );
    }

    let scope = options.scope();
    let fingerprint = format!(
        "{:x}",
        Sha256::digest(
            serde_json::to_vec(&(
                identity,
                kind,
                target,
                method,
                &scope,
                resolution.mode,
                &resolution.records,
                &resolution.incomplete,
            ))
            .expect("plugin results are serializable")
        )
    );
    let (page, next) = match options.page(resolution.records.len(), &fingerprint) {
        Ok(page) => page,
        Err((status, message)) => {
            return respond_error(true, kind, target, Some(options), status, message);
        }
    };
    let status = if partial {
        "partial"
    } else if resolution.records.is_empty() {
        "no_matches"
    } else {
        "ok"
    };
    let mut reply = json!({
        "schemaVersion":1,"queryType":kind,"query":target,"scope":scope,"mode":resolution.mode,
        "message":resolution.message,"status":status,"total":resolution.records.len(),"offset":page.start,
        "returned":page.len(),"complete":next.is_none() && !partial && resolution.mode != "unresolved_target",
        "nextCursor":next,"records":resolution.records[page],
    });
    if partial {
        reply["incompleteSources"] = json!(resolution.incomplete);
    }
    reply.to_string()
}

fn render_observers(
    index: &Index,
    event: &str,
    options: &Options,
    structured: bool,
    identity: &(PathBuf, PathBuf),
) -> String {
    let kind = observers::NAME;
    let snapshot = match index.event_observers(event, options.effective_area.is_some()) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            return respond_error(
                structured,
                kind,
                event,
                Some(options),
                "unavailable",
                &error.to_string(),
            );
        }
    };
    let mut resolution = observers::resolve(&snapshot, options.effective_area.as_deref());
    resolution.decisions.retain(|decision| {
        let source = decision.source;
        options.matches_source(&source.path, Some(&source.area), source.module.as_deref())
    });
    let incomplete: Vec<_> = resolution
        .incomplete
        .iter()
        .filter(|source| {
            options.effective_area.is_some()
                || options.matches_source(
                    &source.path,
                    source.area.as_deref(),
                    source.module.as_deref(),
                )
        })
        .map(|source| source.path.as_str())
        .collect();
    let partial = !incomplete.is_empty();
    if partial {
        resolution.message = if resolution.complete {
            observers::INCOMPLETE.into()
        } else {
            format!("{} {}", resolution.message, observers::INCOMPLETE)
        };
    }
    if !structured {
        return observers::render_text(
            event,
            &resolution.decisions,
            options.effective_area.is_some(),
            &resolution.message,
            partial,
            TEXT_TRUNCATED_HINT,
        );
    }
    let records: Vec<_> = resolution
        .decisions
        .iter()
        .map(observers::Decision::json)
        .collect();
    let scope = options.scope();
    let fingerprint = format!(
        "{:x}",
        Sha256::digest(
            serde_json::to_vec(&(
                identity,
                kind,
                event,
                &scope,
                resolution.mode,
                &records,
                &incomplete
            ))
            .expect("observer results are serializable")
        )
    );
    let (page, next) = match options.page(records.len(), &fingerprint) {
        Ok(page) => page,
        Err((status, message)) => {
            return respond_error(true, kind, event, Some(options), status, message);
        }
    };
    let status = if partial {
        "partial"
    } else if records.is_empty() {
        "no_matches"
    } else {
        "ok"
    };
    let mut reply = json!({
        "schemaVersion":1,"queryType":kind,"query":event,"scope":scope,"mode":resolution.mode,
        "status":status,"message":resolution.message,"total":records.len(),"offset":page.start,
        "returned":page.len(),"complete":next.is_none() && resolution.complete && !partial,
        "nextCursor":next,"records":records[page]
    });
    if partial {
        reply["incompleteSources"] = json!(incomplete);
    }
    reply.to_string()
}

fn render_acl_menu(
    index: &Index,
    query: &str,
    options: &Options,
    structured: bool,
    identity: &(PathBuf, PathBuf),
) -> String {
    let kind = acl_menu::NAME;
    let key = query.to_lowercase();
    let result = index.acl_menu(&key);
    let unavailable = |error: anyhow::Error| {
        respond_error(
            structured,
            kind,
            query,
            Some(options),
            "unavailable",
            &error.to_string(),
        )
    };
    let (mut records, incomplete) = match result {
        Ok(result) => result,
        Err(error) => return unavailable(error),
    };
    records.retain(|row| {
        options.matches_source(
            &row.source.path,
            row.source.area.as_deref(),
            row.source.module.as_deref(),
        )
    });
    let incomplete: Vec<_> = incomplete
        .iter()
        .filter(|source| {
            options.matches_unreadable_source(
                &source.path,
                source.area.as_deref(),
                source.module.as_deref(),
                source.area.is_none(),
            )
        })
        .map(|source| source.path.as_str())
        .collect();
    if !structured {
        return acl_menu::render_text(
            query,
            &records,
            !incomplete.is_empty(),
            DEFAULT_LIMIT,
            TEXT_TRUNCATED_HINT,
            |record| index.acl_tree(record),
        )
        .unwrap_or_else(unavailable);
    }
    DeclarationQuery {
        kind,
        query,
        key: &key,
    }
    .render_with(
        options,
        identity,
        (&records, &incomplete),
        acl_menu::INCOMPLETE,
        |page| {
            page.iter()
                .map(|record| Ok(record.json(&index.acl_tree(record)?)))
                .collect::<anyhow::Result<Vec<_>>>()
        },
    )
}

fn render_di(
    index: &Index,
    query: &str,
    options: &Options,
    structured: bool,
    identity: &(PathBuf, PathBuf),
) -> String {
    let kind = di::NAME;
    let key = di::normalize_name(query);
    let (mut records, incomplete) = match index.di_config(key) {
        Ok(result) => result,
        Err(error) => {
            return respond_error(
                structured,
                kind,
                query,
                Some(options),
                "unavailable",
                &error.to_string(),
            );
        }
    };
    let matches = |source: &di::Source| {
        options.matches_source(
            &source.path,
            source.area.as_deref(),
            source.module.as_deref(),
        )
    };
    records.retain(|row| matches(&row.source));
    let incomplete: Vec<_> = incomplete
        .iter()
        .filter(|source| matches(source))
        .map(|source| source.path.as_str())
        .collect();
    let partial = !incomplete.is_empty();
    if !structured {
        return di::render_text(key, &records, partial, DEFAULT_LIMIT, TEXT_TRUNCATED_HINT);
    }
    let records: Vec<_> = records.iter().map(|record| record.json(key)).collect();
    DeclarationQuery { kind, query, key }.render(
        options,
        identity,
        &records,
        &incomplete,
        di::INCOMPLETE,
    )
}

fn render_layout(
    index: &Index,
    query: &str,
    options: &Options,
    structured: bool,
    identity: &(PathBuf, PathBuf),
) -> String {
    let kind = layout::NAME;
    let key = query.to_lowercase();
    let (mut records, incomplete) = match index.layout_entities(&key) {
        Ok(result) => result,
        Err(error) => {
            return respond_error(
                structured,
                kind,
                query,
                Some(options),
                "unavailable",
                &error.to_string(),
            );
        }
    };
    records.retain(|row| options.matches_view_source(&row.source));
    let incomplete: Vec<_> = incomplete
        .iter()
        .filter(|source| {
            options.matches_source(
                &source.path,
                source.area.as_deref(),
                source.module.as_deref(),
            )
        })
        .map(|source| source.path.as_str())
        .collect();
    if !structured {
        return layout::render_text(
            query,
            &records,
            !incomplete.is_empty(),
            DEFAULT_LIMIT,
            TEXT_TRUNCATED_HINT,
        );
    }
    let records: Vec<_> = records.iter().map(layout::Record::json).collect();
    DeclarationQuery {
        kind,
        query,
        key: &key,
    }
    .render(options, identity, &records, &incomplete, layout::INCOMPLETE)
}

fn render_ui_components(
    index: &Index,
    query: &str,
    options: &Options,
    structured: bool,
    identity: &(PathBuf, PathBuf),
) -> String {
    let kind = ui_component::NAME;
    let key = query.to_lowercase();
    let (mut records, incomplete) = match index.ui_components(&key) {
        Ok(result) => result,
        Err(error) => {
            return respond_error(
                structured,
                kind,
                query,
                Some(options),
                "unavailable",
                &error.to_string(),
            );
        }
    };
    records.retain(|row| options.matches_view_source(&row.source));
    let incomplete: Vec<_> = incomplete
        .iter()
        .filter(|item| options.matches_unreadable_view_source(&item.source, item.directory))
        .map(|item| item.source.path.as_str())
        .collect();
    if !structured {
        return ui_component::render_text(
            query,
            &records,
            !incomplete.is_empty(),
            DEFAULT_LIMIT,
            TEXT_TRUNCATED_HINT,
        );
    }
    let records: Vec<_> = records.iter().map(ui_component::Component::json).collect();
    DeclarationQuery {
        kind,
        query,
        key: &key,
    }
    .render(
        options,
        identity,
        &records,
        &incomplete,
        ui_component::INCOMPLETE,
    )
}

fn render_js_config(
    index: &Index,
    query: &str,
    options: &Options,
    structured: bool,
    identity: &(PathBuf, PathBuf),
) -> String {
    let kind = js_config::NAME;
    let key = query.to_lowercase();
    let unavailable = |error: anyhow::Error| {
        respond_error(
            structured,
            kind,
            query,
            Some(options),
            "unavailable",
            &error.to_string(),
        )
    };
    let (mut records, incomplete) = match index.js_config(&key) {
        Ok(result) => result,
        Err(error) => return unavailable(error),
    };
    records.retain(|row| options.matches_view_source(&row.source));
    let incomplete: Vec<_> = incomplete
        .iter()
        .filter(|item| options.matches_unreadable_view_source(&item.source, item.directory))
        .map(|item| item.source.path.as_str())
        .collect();
    if !structured {
        return js_config::render_text(
            query,
            &records,
            !incomplete.is_empty(),
            DEFAULT_LIMIT,
            TEXT_TRUNCATED_HINT,
        );
    }
    // Include candidates in the cursor fingerprint so candidate-only edits invalidate a page.
    let mut candidates = std::collections::HashMap::<_, Vec<String>>::new();
    let records: anyhow::Result<Vec<_>> = records
        .iter()
        .map(|record| {
            record.json(|asset, alias| {
                use std::collections::hash_map::Entry;
                match candidates.entry((asset, alias.to_owned())) {
                    Entry::Occupied(entry) => Ok(entry.get().clone()),
                    Entry::Vacant(entry) => {
                        Ok(entry.insert(index.js_asset_paths(asset, alias)?).clone())
                    }
                }
            })
        })
        .collect();
    match records {
        Ok(records) => DeclarationQuery {
            kind,
            query,
            key: &key,
        }
        .render(
            options,
            identity,
            &records,
            &incomplete,
            js_config::INCOMPLETE,
        ),
        Err(error) => unavailable(error),
    }
}

struct DeclarationQuery<'a> {
    kind: &'static str,
    query: &'a str,
    key: &'a str,
}

impl DeclarationQuery<'_> {
    fn render(
        self,
        options: &Options,
        identity: &(PathBuf, PathBuf),
        records: &[Value],
        incomplete: &[&str],
        message: &str,
    ) -> String {
        self.render_with(options, identity, (records, incomplete), message, Ok)
    }

    fn render_with<'a, T: serde::Serialize, R: serde::Serialize>(
        self,
        options: &Options,
        identity: &(PathBuf, PathBuf),
        (records, incomplete): (&'a [T], &[&str]),
        message: &str,
        render_page: impl FnOnce(&'a [T]) -> anyhow::Result<R>,
    ) -> String {
        let Self { kind, query, key } = self;
        let partial = !incomplete.is_empty();
        let scope = options.scope();
        let fingerprint = format!(
            "{:x}",
            Sha256::digest(
                serde_json::to_vec(&(identity, kind, key, &scope, records, incomplete))
                    .expect("inspection records are serializable")
            )
        );
        let (page, next) = match options.page(records.len(), &fingerprint) {
            Ok(page) => page,
            Err((status, message)) => {
                return respond_error(true, kind, query, Some(options), status, message);
            }
        };
        let status = if partial {
            "partial"
        } else if records.is_empty() {
            "no_matches"
        } else {
            "ok"
        };
        let rows = match render_page(&records[page.clone()]) {
            Ok(rows) => rows,
            Err(error) => {
                return respond_error(
                    true,
                    kind,
                    query,
                    Some(options),
                    "unavailable",
                    &error.to_string(),
                );
            }
        };
        let mut reply = json!({
            "schemaVersion":1,"queryType":kind,"query":query,"scope":scope,"status":status,
            "total":records.len(),"offset":page.start,"returned":page.len(),
            "complete":next.is_none() && !partial,"nextCursor":next,"records":rows
        });
        if partial {
            reply["message"] = json!(message);
            reply["incompleteSources"] = json!(incomplete);
        }
        reply.to_string()
    }
}

fn configured_project(project: &mut Project) -> Result<(Settings, PathBuf), String> {
    let settings = project.load().map_err(|error| error.to_string())?;
    if !settings.enabled {
        project.index = None;
        return Err("Magento integration is disabled; use configure_magento_project.".into());
    }
    let path = settings
        .magento_path
        .as_deref()
        .ok_or("Magento root is not configured; use configure_magento_project.")?;
    let root = discovery::resolve_root(&project.path, path)
        .map_err(|_| "Configured Magento root is unavailable or outside this project; use configure_magento_project.")?;
    Ok((settings, root))
}

fn ready_index<'a>(
    project: &'a mut Project,
    settings: &Settings,
    root: &Path,
    php: bool,
) -> Result<&'a mut Index, (&'static str, String)> {
    let index = project
        .index(root, exclusions::policy(settings))
        .map_err(|error| {
            let message = error.to_string();
            let status = if message.starts_with("Magento state is busy") {
                "indexing"
            } else {
                "unavailable"
            };
            (status, message)
        })?;
    match index.ensure_inspection_fresh(php) {
        Ok(true) => Ok(index),
        Ok(false) => Err(("indexing", INDEXING.into())),
        Err(error) => Err(("unavailable", error.to_string())),
    }
}

fn normalize_type(raw: &str) -> String {
    let kind = raw.trim().to_lowercase().replace('-', "_");
    match kind.as_str() {
        "magento_module" | "modules" => QUERY_TYPE.into(),
        "di" | "di_for_class" => di::NAME.into(),
        "js" | "requirejs" | "requirejs_config" | "js_mixins" | "js_mixin" => {
            js_config::NAME.into()
        }
        "plugins" | "plugin_method" => plugins::NAME.into(),
        "observers" | "event_observers" => observers::NAME.into(),
        "layout" => layout::NAME.into(),
        "ui" | "ui_components" => ui_component::NAME.into(),
        "acl" | "menu" => acl_menu::NAME.into(),
        _ => kind,
    }
}

fn unsupported(kind: &str) -> (&'static str, String) {
    match kind {
        "" => ("invalid_request", MISSING_TYPE.into()),
        _ => (
            "invalid_request",
            format!(
                "Unknown queryType `{kind}`. Supported values: module, module_dependencies, di_config, plugins_for_method, observers_for_event, layout_entities, ui_component, ui_template, acl_or_menu, js_config. Call magento_inspect with mode `help` for the compact query catalog."
            ),
        ),
    }
}

fn parameter_object(raw: &str) -> Result<Value, String> {
    if raw.trim().is_empty() {
        return Ok(json!({}));
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(value) if value.is_object() => Ok(value),
        Ok(_) => Err("parametersJson must be a valid JSON object.".into()),
        Err(error) => Err(format!(
            "parametersJson must be a valid JSON object. {error}"
        )),
    }
}

fn parameter_text(parameters: &Value, name: &str) -> Option<String> {
    let value = parameters.get(name)?;
    match value {
        Value::Null => None,
        Value::String(value) => Some(value.trim().into()),
        value => Some(value.to_string()),
    }
}

struct Options {
    limit: usize,
    cursor: Option<String>,
    path: Option<String>,
    module: Option<String>,
    area: Option<String>,
    effective_area: Option<String>,
}

type CursorError = (&'static str, &'static str);

impl Options {
    fn parse(parameters: &Value, format: &str, kind: &str) -> Result<Self, String> {
        let effective = matches!(kind, observers::NAME | plugins::NAME);
        if !matches!(format, "text" | "json") {
            return Err("format must be `text` or `json`.".into());
        }
        let supplied = ["limit", "cursor", "module", "area", "path"]
            .into_iter()
            .filter(|key| parameters.get(key).is_some() && !(effective && *key == "area"))
            .collect::<Vec<_>>();
        if format == "text" && !supplied.is_empty() {
            let names = supplied
                .into_iter()
                .map(|name| format!("`{name}`"))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(format!("{names} require `\"format\":\"json\"`."));
        }
        for filter in ["module", "area"] {
            if kind == QUERY_TYPE && parameters.get(filter).is_some() {
                return Err(format!(
                    "Filter `{filter}` is not supported for this queryType. Supported filters: `path`."
                ));
            }
        }
        let limit = match parameters.get("limit") {
            None => DEFAULT_LIMIT,
            Some(value) => value
                .as_u64()
                .and_then(|value| usize::try_from(value).ok())
                .or_else(|| value.as_str().and_then(|value| value.parse::<usize>().ok()))
                .filter(|value| (1..=MAX_LIMIT).contains(value))
                .ok_or("limit must be an integer from 1 to 100.")?,
        };
        if !effective && parameters.get("effectiveArea").is_some() {
            return Err("effectiveArea is not supported for this queryType.".into());
        }
        let path = parameter_text(parameters, "path")
            .filter(|text| !text.is_empty())
            .map(|raw| normalize_path(&raw))
            .transpose()?;
        let cursor = parameter_text(parameters, "cursor").filter(|text| !text.is_empty());
        Ok(Self {
            limit,
            cursor,
            path,
            module: parameter_text(parameters, "module").filter(|text| !text.is_empty()),
            area: if effective {
                area_parameter(parameters, "area")?
            } else {
                parameter_text(parameters, "area")
                    .filter(|area| !area.is_empty())
                    .map(|area| area.to_lowercase())
            },
            effective_area: area_parameter(parameters, "effectiveArea")?,
        })
    }

    fn scope(&self) -> Value {
        let mut scope = json!({"module":self.module, "area":self.area, "path":self.path});
        if let Some(area) = &self.effective_area {
            scope["effectiveArea"] = json!(area);
        }
        scope
    }

    fn matches_source(&self, path: &str, area: Option<&str>, module: Option<&str>) -> bool {
        self.module
            .as_deref()
            .is_none_or(|filter| module == Some(filter))
            && self
                .area
                .as_deref()
                .is_none_or(|filter| area.is_none_or(|area| filter == area))
            && self.path.as_deref().is_none_or(|filter| {
                path == filter
                    || path
                        .strip_prefix(filter)
                        .is_some_and(|tail| tail.starts_with('/'))
            })
    }

    fn matches_view_source(&self, source: &ViewSource) -> bool {
        self.matches_source(
            &source.path,
            Some(source.area.as_deref().unwrap_or_default()),
            source.module.as_deref(),
        )
    }

    fn matches_unreadable_view_source(&self, source: &ViewSource, directory: bool) -> bool {
        let area = source.area.as_deref();
        self.matches_unreadable_source(
            &source.path,
            if directory {
                area
            } else {
                Some(area.unwrap_or_default())
            },
            source.module.as_deref(),
            directory,
        )
    }

    fn matches_unreadable_source(
        &self,
        source_path: &str,
        area: Option<&str>,
        module: Option<&str>,
        directory: bool,
    ) -> bool {
        if !directory {
            return self.matches_source(source_path, area, module);
        }
        // An unreadable directory can conceal a narrower path or an owner we cannot determine.
        let path = self
            .path
            .as_deref()
            .filter(|filter| {
                filter
                    .strip_prefix(source_path)
                    .is_some_and(|tail| tail.starts_with('/'))
            })
            .unwrap_or(source_path);
        let module = module.or(self.module.as_deref());
        self.matches_source(path, area, module)
    }

    fn page(
        &self,
        total: usize,
        fingerprint: &str,
    ) -> Result<(Range<usize>, Option<String>), CursorError> {
        let offset = self
            .cursor
            .as_deref()
            .map(|cursor| cursor_offset(cursor, fingerprint))
            .transpose()?
            .unwrap_or_default();
        if offset > total {
            return Err((
                "invalid_request",
                "cursor points past the end of the result. Start again without cursor.",
            ));
        }
        let end = (offset + self.limit).min(total);
        let next = (end < total)
            .then(|| URL_SAFE_NO_PAD.encode(format!("{CURSOR_VERSION}:{end}:{fingerprint}")));
        Ok((offset..end, next))
    }
}

fn area_parameter(parameters: &Value, name: &str) -> Result<Option<String>, String> {
    parameters
        .get(name)
        .map(|value| {
            value
                .as_str()
                .map(str::trim)
                .filter(|area| discovery::is_area_name(area))
                .map(str::to_ascii_lowercase)
                .ok_or_else(|| {
                    format!("`{name}` must be a nonblank area name such as `frontend` or `global`.")
                })
        })
        .transpose()
}

fn normalize_path(raw: &str) -> Result<String, String> {
    let path = raw.replace('\\', "/");
    let parts: Vec<_> = path
        .split('/')
        .filter(|part| !matches!(*part, "" | "."))
        .collect();
    if path.starts_with('/')
        || matches!(path.as_bytes(), [letter, b':', ..] if letter.is_ascii_alphabetic())
        || parts.is_empty()
        || parts.contains(&"..")
    {
        return Err(
            "path must be a project-relative directory or file, such as `app/code/Vendor/Module`."
                .into(),
        );
    }
    Ok(parts.join("/"))
}

fn respond_error(
    json_output: bool,
    kind: &str,
    query: &str,
    options: Option<&Options>,
    status: &str,
    message: &str,
) -> String {
    if !json_output {
        return message.into();
    }
    json!({"schemaVersion":1, "queryType":kind, "query":query, "scope":options.map(Options::scope),
           "status":status, "message":message, "total":0, "offset":0, "returned":0,
           "complete":false, "nextCursor":null, "records":[]})
    .to_string()
}

fn render_json(
    name: &str,
    options: &Options,
    records: &[ModuleMatch],
    incomplete: &[String],
    identity: &(std::path::PathBuf, std::path::PathBuf),
) -> String {
    let fingerprint = format!(
        "{:x}",
        Sha256::digest(
            serde_json::to_vec(&(identity, name, &options.path, records, incomplete))
                .expect("module results are serializable")
        )
    );
    let (page, next) = match options.page(records.len(), &fingerprint) {
        Ok(page) => page,
        Err((status, message)) => {
            return respond_error(true, QUERY_TYPE, name, Some(options), status, message);
        }
    };
    let status = if !incomplete.is_empty() {
        "partial"
    } else if records.is_empty() {
        "no_matches"
    } else {
        "ok"
    };
    let mut reply = json!({"schemaVersion":1, "queryType":QUERY_TYPE, "query":name, "scope":options.scope(),
        "status":status, "total":records.len(), "offset":page.start, "returned":page.len(),
        "complete":next.is_none() && incomplete.is_empty(), "nextCursor":next, "records":records[page]});
    if !incomplete.is_empty() {
        reply["message"] = json!("Some module declarations could not be read.");
        reply["incompleteSources"] = json!(incomplete);
    }
    reply.to_string()
}

fn cursor_offset(cursor: &str, fingerprint: &str) -> Result<usize, CursorError> {
    const INVALID: (&str, &str) = (
        "invalid_request",
        "cursor is not a nextCursor value from this tool.",
    );
    const STALE: (&str, &str) = (
        "stale_cursor",
        "The query scope or results changed since this cursor was issued. Start again without cursor.",
    );
    let decoded = URL_SAFE_NO_PAD.decode(cursor).map_err(|_| INVALID)?;
    let encoded = std::str::from_utf8(&decoded).map_err(|_| INVALID)?;
    let mut parts = encoded.split(':');
    let (Some(version @ ("v1" | CURSOR_VERSION)), Some(offset), Some(hash), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(INVALID);
    };
    let offset = offset.parse::<usize>().map_err(|_| INVALID)?;
    if version != CURSOR_VERSION || hash != fingerprint {
        return Err(STALE);
    }
    Ok(offset)
}

fn render_text(name: &str, records: &[ModuleMatch], incomplete: &[String]) -> String {
    let mut counts = BTreeMap::new();
    for record in records {
        *counts.entry(&record.name).or_insert(0) += 1;
    }
    let mut text = if counts.is_empty() && !incomplete.is_empty() {
        "Some module declarations could not be read.".into()
    } else if counts.is_empty() {
        format!("No Magento modules matched \"{name}\".")
    } else {
        format!(
            "Found {} Magento module match(es) for \"{name}\".",
            counts.len()
        )
    };
    let mut last = None;
    let mut shown = 0;
    for record in records {
        if last != Some(&record.name) {
            if shown == DEFAULT_LIMIT {
                text.push_str("\n\n");
                text.push_str(TEXT_TRUNCATED_HINT);
                break;
            }
            last = Some(&record.name);
            shown += 1;
        }
        use std::fmt::Write;
        let _ = write!(text, "\n\n{}\npath: {}", record.name, record.path);
        if counts[&record.name] > 1 {
            let _ = write!(
                text,
                "\npreferred: {}",
                if record.preferred { "yes" } else { "no" }
            );
        }
        let _ = write!(
            text,
            "\neditable: {}\netc: {}\nview: {}",
            if record.editable { "yes" } else { "no" },
            record.etc,
            record.view.as_deref().unwrap_or("-")
        );
    }
    if !incomplete.is_empty() && !records.is_empty() {
        text.push_str("\n\nSome module declarations could not be read.");
    }
    text
}
