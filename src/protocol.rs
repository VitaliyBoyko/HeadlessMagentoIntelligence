use std::{
    io::{BufRead, Write},
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, SyncSender, TrySendError},
    },
    thread,
};

use anyhow::{Result, bail};
use serde_json::{Value, json};

use crate::{
    cli_environment, compatibility, diagnostics, exclusions, inspect, magerun, maintenance,
    project::Project, skills,
};

const VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const MAX_LINE_BYTES: usize = 1024 * 1024;
const MAX_QUEUED_REQUESTS: usize = 16;
const MAX_QUEUED_MESSAGES: usize = MAX_QUEUED_REQUESTS * 2;

#[derive(Clone, Copy)]
enum Tool {
    Compatibility,
    Configure,
    ConfigureExclusions,
    DescribeCliEnvironment,
    GetExclusions,
    Root,
    Diagnostics,
    Inspect,
    Intelligence,
    Magerun,
    Maintenance,
    Skills,
}

const TOOLS: [Tool; 12] = [
    Tool::Compatibility,
    Tool::Configure,
    Tool::ConfigureExclusions,
    Tool::DescribeCliEnvironment,
    Tool::GetExclusions,
    Tool::Root,
    Tool::Diagnostics,
    Tool::Inspect,
    Tool::Intelligence,
    Tool::Magerun,
    Tool::Maintenance,
    Tool::Skills,
];

impl Tool {
    fn name(self) -> &'static str {
        match self {
            Self::Compatibility => compatibility::NAME,
            Self::Configure => "configure_magento_project",
            Self::ConfigureExclusions => "configure_magento_indexing_exclusions",
            Self::GetExclusions => "get_magento_indexing_exclusions",
            Self::DescribeCliEnvironment => "describe_magento_cli_environment",
            Self::Root => "get_magento_root_path",
            Self::Diagnostics => "magento_diagnostics",
            Self::Inspect => "magento_inspect",
            Self::Intelligence => "magento_intelligence",
            Self::Magerun => "magento_magerun",
            Self::Maintenance => "magento_maintenance",
            Self::Skills => "magento_skills",
        }
    }

    fn details(self) -> (&'static str, Value, &'static [&'static str]) {
        match self {
            Self::Compatibility => (compatibility::DESCRIPTION, compatibility::properties(), &[]),
            Self::Configure => (
                "Read or persist Magento project settings. Use status to read settings and configure to update enabled, magentoPath, cliToolCandidates, or excludeGeneratedFiles. Paths belong to the opened project. Settings survive tool calls and engine restarts.",
                json!({"action":{"type":"string"}, "magentoPath":{"type":"string"},
                    "enabled":{"type":"boolean"}, "cliToolCandidates":{"type":"array","items":{"type":"string"}},
                    "excludeGeneratedFiles":{"type":"boolean"}}),
                &[],
            ),
            Self::ConfigureExclusions => (
                "Manage Magento indexing exclusions. Use preview or status to inspect proposed changes, apply or update to save exclusions, and reset to remove them. additionalPaths accepts project-relative output directories such as .runtime/.",
                json!({"action":{"type":"string"}, "enabled":{"type":"boolean"},
                    "additionalPaths":{"type":"array","items":{"type":"string"}}}),
                &[],
            ),
            Self::GetExclusions => (
                "Read Magento indexing exclusion settings, effective paths, reasons, skipped candidates, and pending index refresh. Use configure_magento_indexing_exclusions in preview mode to inspect proposed changes.",
                json!({}),
                &[],
            ),
            Self::DescribeCliEnvironment => (
                "Describe project-local Magento, PHP, Composer and Magerun wrappers, Docker Compose priority, working directories, and DDEV configuration and commands. Reads project files and launcher metadata without running commands.",
                json!({}),
                &[],
            ),
            Self::Root => (
                "Read this HCE project's configured Magento root without changing settings or requiring indexing.",
                json!({}),
                &[],
            ),
            Self::Diagnostics => (
                "Check one project-relative XML file for Magento module declarations and default layout cacheability. Use mode=help for supported rules and limits. Results include severity and source ranges.",
                json!({"mode":{"type":"string"}, "filePath":{"type":"string"},
                    "ruleIds":{"type":"array","items":{"type":"string"}}, "limit":{"type":"integer"}}),
                &[],
            ),
            Self::Inspect => (
                "Inspect Magento modules, dependencies, DI configuration, observers, layouts, UI components, UI templates, ACL resources, admin menus, and JavaScript configuration. Use help, detailed_schema, or query. Query types include module, module_dependencies, di_config, plugins_for_method, observers_for_event, layout_entities, ui_component, ui_template, acl_or_menu, and js_config.",
                json!({"mode":{"type":"string"}, "queryType":{"type":"string"},
                    "parametersJson":{"type":"string"}}),
                &["mode"],
            ),
            Self::Intelligence => (
                "Discover the available Magento tools and their parameters.",
                json!({"tool":{"type":"string","description":"Exact tool name to show its full description and argument schema. Omit for the catalog."}}),
                &[],
            ),
            Self::Magerun => (
                "Inspect the selected Magerun runtime. Use help or status for file detection and cached metadata, commands for a searchable catalogue, command_help for one installed command, and mcp_config for native MCP settings. Metadata requests may run bounded version, list, and help probes.",
                json!({"mode":{"type":"string"}, "command":{"type":"string"}, "search":{"type":"string"},
                    "offset":{"type":"integer"}, "limit":{"type":"integer"}, "refresh":{"type":"boolean"},
                    "include":{"type":"string"}, "exclude":{"type":"string"}}),
                &[],
            ),
            Self::Maintenance => (
                maintenance::DESCRIPTION,
                json!({"mode":{"type":"string"}, "checkIds":{"type":"array","items":{"type":"string"}},
                    "changedFiles":{"type":"array","items":{"type":"string"}}, "newlyEnabledModules":{"type":"array","items":{"type":"string"}},
                    "devMode":{"type":"string"}}),
                &[],
            ),
            Self::Skills => (
                "Manage bundled Magento skills with help, read-only status, or explicit install. Select skills and a project, agents, Codex, or Claude target. Customized copies are preserved by default.",
                json!({"mode":{"type":"string"}, "skills":{"type":"array","items":{"type":"string"}},
                    "agentTarget":{"type":"string"}, "overwrite":{"type":"boolean"}}),
                &[],
            ),
        }
    }

    fn schema(self) -> Value {
        let (description, properties, required) = self.details();
        let mut schema = json!({"name":self.name(), "description":description,
            "inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":false}});
        if matches!(
            self,
            Self::Diagnostics
                | Self::DescribeCliEnvironment
                | Self::Magerun
                | Self::Maintenance
                | Self::GetExclusions
        ) {
            schema["annotations"] = json!({"readOnlyHint":true});
        }
        schema
    }

    fn call(self, server: &mut Server, args: &Value, cancelled: &Cancellation) -> String {
        let project = &mut server.project;
        match self {
            Self::Compatibility => unreachable!("compatibility renders its own tool result"),
            Self::Configure => project.configure(args).to_string(),
            Self::ConfigureExclusions => exclusions::configure(project, args, cancelled),
            Self::GetExclusions => exclusions::status(project),
            Self::DescribeCliEnvironment => cli_environment::describe(project).to_string(),
            Self::Root => project.root().to_string(),
            Self::Diagnostics => diagnostics::execute(project, args).to_string(),
            Self::Inspect => inspect::inspect(project, args),
            Self::Skills => skills::execute(&project.path, args),
            Self::Magerun => server.magerun.execute(project, args, cancelled).to_string(),
            Self::Maintenance => server
                .maintenance
                .execute(project, args, cancelled)
                .to_string(),
            Self::Intelligence => {
                let name = args["tool"].as_str().unwrap_or_default();
                if let Some(tool) = TOOLS.into_iter().find(|tool| tool.name() == name) {
                    let description = tool.details().0;
                    let schema = serde_json::to_string_pretty(&tool.schema()["inputSchema"])
                        .expect("tool schema is serializable");
                    return format!("{name}\n{description}\nCall directly as {name}.\n{schema}");
                }
                let mut lines = Vec::new();
                if !name.trim().is_empty() {
                    lines.push(format!(
                        "Magento tool '{name}' is unavailable in this session."
                    ));
                }
                lines.extend([
                    "Magento and Adobe Commerce MCP tools".into(),
                    "For a full description and argument schema, call magento_intelligence with the exact tool name.".into(),
                ]);
                let mut tools = TOOLS;
                tools.sort_by_key(|tool| tool.name());
                lines.extend(tools.map(|tool| {
                    let description = tool.details().0;
                    let summary = description.split(". ").next().unwrap_or(description);
                    format!("- {} (direct): {summary}", tool.name())
                }));
                lines.join("\n")
            }
        }
    }
}

struct Server {
    project: Project,
    initialized: bool,
    magerun: magerun::Service,
    maintenance: maintenance::Service,
    compatibility: compatibility::Service,
}

impl Server {
    fn handle(&mut self, request: Value, cancelled: &Cancellation) -> Option<Value> {
        let Some(method) = request["method"]
            .as_str()
            .filter(|_| request["jsonrpc"] == "2.0")
        else {
            return Some(error(Value::Null, -32600, "Invalid JSON-RPC request"));
        };
        let id = request.get("id")?.clone();
        let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
        if !params.is_object() {
            return Some(error(id, -32602, "Expected named parameters"));
        }
        let response = match self.dispatch(method, &params, cancelled) {
            Ok(result) => json!({"jsonrpc":"2.0", "id":id, "result":result}),
            Err((code, message)) => error(id, code, &message),
        };
        Some(response)
    }

    fn dispatch(
        &mut self,
        method: &str,
        params: &Value,
        cancelled: &Cancellation,
    ) -> std::result::Result<Value, (i32, String)> {
        match method {
            "initialize" if self.initialized => Err((-32600, "Already initialized".into())),
            "initialize" => {
                self.initialized = true;
                let version = params["protocolVersion"]
                    .as_str()
                    .filter(|value| VERSIONS.contains(value))
                    .unwrap_or(VERSIONS[0]);
                Ok(
                    json!({"protocolVersion":version,"capabilities":{"tools":{}},
                          "serverInfo":{"name":"magento-hce","version":"1"}}),
                )
            }
            "ping" => Ok(json!({})),
            _ if !self.initialized => Err((-32600, "Initialize the server first".into())),
            "tools/list" => Ok(json!({"tools":TOOLS.map(Tool::schema)})),
            "tools/call" => self.call(params, cancelled),
            _ => Err((-32601, format!("Unknown method: {method}"))),
        }
    }

    fn call(
        &mut self,
        params: &Value,
        cancelled: &Cancellation,
    ) -> std::result::Result<Value, (i32, String)> {
        let name = params["name"].as_str().unwrap_or_default();
        let empty = json!({});
        let args = params.get("arguments").unwrap_or(&empty);
        let tool = TOOLS
            .into_iter()
            .find(|tool| {
                tool.name() == name && (args.is_object() || matches!(tool, Tool::Compatibility))
            })
            .ok_or((-32602, "Unknown tool or invalid arguments".into()))?;
        if matches!(tool, Tool::Compatibility) {
            let (body, is_error) = self.compatibility.execute(&self.project, args, cancelled);
            return Ok(tool_result(&body, is_error));
        }
        let (_, properties, required) = tool.details();
        let args_object = args.as_object().expect("tool arguments are an object");
        if required
            .iter()
            .any(|field| !args_object.contains_key(*field))
            || args_object
                .keys()
                .any(|field| properties.get(field).is_none())
        {
            return Err((
                -32602,
                "Arguments do not match the advertised tool schema".into(),
            ));
        }
        let wrong_type = args_object.iter().find(|(field, value)| {
            if value.is_null()
                && matches!(
                    field.as_str(),
                    "enabled" | "cliToolCandidates" | "excludeGeneratedFiles" | "additionalPaths"
                )
            {
                return false;
            }
            match properties[*field]["type"].as_str() {
                Some("boolean") => !value.is_boolean(),
                Some("array") => value.as_array().is_none_or(|items| {
                    matches!(
                        tool,
                        Tool::Skills
                            | Tool::Diagnostics
                            | Tool::Maintenance
                            | Tool::ConfigureExclusions
                    ) && items.iter().any(|item| !item.is_string())
                }),
                Some("integer") => !value.is_i64() && !value.is_u64(),
                _ => !value.is_string(),
            }
        });
        if let Some((field, _)) = wrong_type {
            return Ok(tool_result(&format!("Invalid value for `{field}`."), true));
        }
        Ok(tool_result(&tool.call(self, args, cancelled), false))
    }
}

fn tool_result(text: &str, is_error: bool) -> Value {
    json!({"content":[{"type":"text","text":text}],"isError":is_error})
}

fn error(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

#[derive(Default)]
pub(crate) struct Cancellation {
    request: AtomicBool,
    shutdown: Arc<AtomicBool>,
}

impl Cancellation {
    pub(crate) fn is_cancelled(&self) -> bool {
        self.request.load(Ordering::Relaxed) || self.shutdown.load(Ordering::Acquire)
    }
}

enum Input {
    Request(Value, Arc<Cancellation>),
    Overloaded(Value),
    Error(&'static str),
}

/// Serve newline-delimited JSON-RPC. Output is reserved for protocol messages.
/// Read notifications independently so cancellation can reach an active tool.
pub fn serve(
    project: Project,
    input: impl BufRead + Send + 'static,
    mut output: impl Write,
) -> Result<()> {
    let mut server = Server {
        project,
        initialized: false,
        magerun: magerun::Service::default(),
        maintenance: maintenance::Service::default(),
        compatibility: compatibility::Service::default(),
    };
    let (sender, receiver) = mpsc::sync_channel(MAX_QUEUED_MESSAGES);
    let queued = Arc::new(AtomicUsize::new(0));
    let shutdown = Arc::new(AtomicBool::new(false));
    let reader = {
        let queued = Arc::clone(&queued);
        let shutdown = Arc::clone(&shutdown);
        thread::spawn(move || {
            let result = read_inputs(input, &sender, &queued, &shutdown);
            // EOF and input errors cancel active work before closing the channel.
            shutdown.store(true, Ordering::Release);
            result
        })
    };
    for input in receiver {
        queued.fetch_sub(1, Ordering::Relaxed);
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        let reply = match input {
            Input::Request(request, cancelled) => server.handle(request, &cancelled),
            Input::Overloaded(id) => Some(error(id, -32000, "Server request queue is full")),
            Input::Error(message) => Some(error(Value::Null, -32700, message)),
        };
        if let Some(reply) = reply {
            serde_json::to_writer(&mut output, &reply)?;
            output.write_all(b"\n")?;
            output.flush()?;
        }
    }
    reader
        .join()
        .map_err(|_| anyhow::anyhow!("MCP input reader failed"))?
}

fn read_inputs(
    mut input: impl BufRead,
    sender: &SyncSender<Input>,
    queued: &AtomicUsize,
    shutdown: &Arc<AtomicBool>,
) -> Result<()> {
    // Weak request tokens expire after dispatch. Every token observes the
    // same shutdown flag, even if a probe is already running.
    let mut pending = Vec::<(Value, Weak<Cancellation>)>::new();
    let mut line = Vec::new();
    while let Some(overflow) = read_line(&mut input, &mut line)? {
        let message = if overflow {
            Input::Error("Request exceeds size limit")
        } else if let Ok(request) = serde_json::from_slice::<Value>(&line) {
            if request["jsonrpc"] == "2.0"
                && request["method"].is_string()
                && request.get("id").is_none()
            {
                if request["method"] == "notifications/cancelled"
                    && let Some(id) = request["params"].get("requestId")
                {
                    for (request_id, token) in &pending {
                        if request_id == id
                            && let Some(token) = token.upgrade()
                        {
                            token.request.store(true, Ordering::Relaxed);
                        }
                    }
                }
                continue;
            }

            if queued.load(Ordering::Relaxed) >= MAX_QUEUED_REQUESTS {
                Input::Overloaded(request["id"].clone())
            } else {
                let cancelled = Arc::new(Cancellation {
                    request: AtomicBool::new(false),
                    shutdown: Arc::clone(shutdown),
                });
                pending.retain(|(_, token)| token.strong_count() > 0);
                if let Some(id) = request.get("id") {
                    pending.push((id.clone(), Arc::downgrade(&cancelled)));
                }
                Input::Request(request, cancelled)
            }
        } else {
            Input::Error("Invalid JSON")
        };

        // Reserve bounded capacity for overload replies. If it is exhausted,
        // close the session so the reader can cancel the probe and exit.
        queued.fetch_add(1, Ordering::Relaxed);
        match sender.try_send(message) {
            Ok(()) => {}
            Err(TrySendError::Disconnected(_)) => break,
            Err(TrySendError::Full(_)) => bail!("MCP response queue is full"),
        }
    }
    Ok(())
}

fn read_line(input: &mut impl BufRead, line: &mut Vec<u8>) -> std::io::Result<Option<bool>> {
    line.clear();
    let mut overflow = false;
    loop {
        let buffer = input.fill_buf()?;
        if buffer.is_empty() {
            return Ok((!line.is_empty() || overflow).then_some(overflow));
        }
        let newline = buffer.iter().position(|byte| *byte == b'\n');
        let length = newline.map_or(buffer.len(), |position| position + 1);
        overflow |= line.len() + length > MAX_LINE_BYTES;
        if !overflow {
            line.extend_from_slice(&buffer[..length]);
        }
        input.consume(length);
        if newline.is_some() {
            return Ok(Some(overflow));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, BufReader, Read};

    use super::*;

    #[test]
    fn reports_an_input_error_on_shutdown() {
        struct BrokenInput;

        impl Read for BrokenInput {
            fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::new(
                    io::ErrorKind::ConnectionReset,
                    "test input failure",
                ))
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let project = Project::open(directory.path(), &directory.path().join("state")).unwrap();
        let result = serve(project, BufReader::new(BrokenInput), Vec::new());
        assert_eq!(
            result.unwrap_err().downcast::<io::Error>().unwrap().kind(),
            io::ErrorKind::ConnectionReset
        );
    }
}
