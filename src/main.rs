//! batchbox MCP server: one `batchbox` tool that runs a JavaScript script in a QuickJS sandbox.
//! Scripts call built-in tools and downstream MCP servers, and only their output reaches the model.

mod sandbox;
mod tools;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rmcp::model::{
    CacheScope, CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation, ListToolsResult, PaginatedRequestParams, ServerCapabilities,
    ServerConfig, Tool,
};
use rmcp::service::{NotificationContext, RequestContext};
use rmcp::{ErrorData, RoleServer, ServerHandler, ServiceExt};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::sync::watch;

use sandbox::{Finished, Item, Script, Status};
use tools::Registry;

const CHARS_PER_TOKEN: usize = 4;
const DEFAULT_MAX_OUTPUT_TOKENS: usize = 10_000;
/// Largest `timeout_ms`, matching pi.
const MAX_TIMEOUT_MS: u64 = 2_147_483_647;
/// Total `store()` size in UTF-16 units of key and JSON, as MAX_TOTAL in prelude.js counts it.
const STORE_LIMIT: usize = 1_048_576;
/// Calls listed for a host that asks what a script ran. `batchbox/stats` still counts them all.
const LISTED_CALLS: usize = 200;

struct Server {
    /// The current tools. Each script takes a snapshot; connect tasks publish a new registry as each
    /// downstream server finishes connecting, so no script holds a lock while a server is slow.
    registry: watch::Sender<Arc<Registry>>,
    /// Workspace directory from MCP `roots/list` (needed when a host spawns plugin servers in the
    /// plugin directory instead of the active workspace). `None` means unqueried or invalidated.
    workspace: Mutex<Option<Option<Arc<PathBuf>>>>,
    /// `store()` values: key -> JSON text. Lives as long as the client session's server process.
    store: Mutex<HashMap<String, String>>,
    /// Default token budget when a script omits `// @options: {"max_output_tokens": ...}`.
    default_max_output_tokens: usize,
}

#[derive(Debug)]
struct Options {
    max_output_tokens: usize,
    timeout: Option<Duration>,
}

const SUPPORTED: &str = "`max_output_tokens` and `timeout_ms`";

fn parse_default_max_output_tokens(raw: Option<&str>) -> Result<usize, String> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(DEFAULT_MAX_OUTPUT_TOKENS);
    };
    let n: u64 = raw
        .parse()
        .ok()
        .filter(|n| *n <= (1 << 53))
        .ok_or_else(|| format!("BATCHBOX_DEFAULT_MAX_OUTPUT_TOKENS must be a non-negative safe integer, got {raw:?}"))?;
    Ok(usize::try_from(n).unwrap_or(usize::MAX))
}

/// Split an optional first-line `// @options: {...}` from the script.
fn parse_source(input: &str, default_max_output_tokens: usize) -> Result<(&str, Options), String> {
    if input.trim().is_empty() {
        return Err("Expected JavaScript source text (non-empty). Provide JS only, optionally with a first line `// @options: {\"max_output_tokens\": 1000}`.".into());
    }
    // Otherwise the fence parses as a tagged template and fails with a bare "not a function".
    if input.trim_start().starts_with("```") {
        return Err("Expected raw JavaScript, not a markdown code block. Send the code without ``` fences.".into());
    }
    let mut options = Options { max_output_tokens: default_max_output_tokens, timeout: None };
    let newline = input.find('\n').unwrap_or(input.len());
    let Some(directive) = input[..newline].trim_end_matches('\r').trim_start().strip_prefix("// @options:") else {
        return Ok((input, options));
    };
    // Keep the newline so line numbers in errors match the script as written.
    let code = &input[newline..];
    if code.trim().is_empty() {
        return Err("The @options line must be followed by JavaScript source on subsequent lines".into());
    }
    let fields = match serde_json::from_str::<Value>(directive.trim()) {
        Ok(Value::Object(fields)) => fields,
        Ok(_) => return Err(format!("@options must be a JSON object with supported fields {SUPPORTED}")),
        Err(e) => return Err(format!("@options must be valid JSON with supported fields {SUPPORTED}: {e}")),
    };
    for (key, value) in fields {
        let n = value.as_u64().filter(|n| *n <= (1 << 53));
        match key.as_str() {
            "max_output_tokens" => {
                let n = n.ok_or("@options field `max_output_tokens` must be a non-negative safe integer")?;
                // Past usize (32-bit targets) the budget is unlimited anyway.
                options.max_output_tokens = usize::try_from(n).unwrap_or(usize::MAX)
            }
            "timeout_ms" => {
                let ms = n.filter(|n| (1..=MAX_TIMEOUT_MS).contains(n));
                options.timeout = Some(Duration::from_millis(ms.ok_or(format!("@options field `timeout_ms` must be a positive integer up to {MAX_TIMEOUT_MS}"))?));
            }
            _ => return Err(format!("@options only supports {SUPPORTED}; got `{key}`")),
        }
    }
    Ok((code, options))
}

/// Expand `${VAR}` and `${VAR:-default}` in every config string, as Claude Code does for `.mcp.json`,
/// so a copied config sends the token and not the literal `${GITHUB_TOKEN}`. An unset variable
/// with no default is an error, like in Claude Code.
fn expand_env(value: &mut Value) -> Result<(), String> {
    match value {
        Value::String(text) => {
            let mut expanded = String::new();
            let mut rest = text.as_str();
            while let Some(start) = rest.find("${") {
                let Some(len) = rest[start..].find('}') else { break };
                let inner = &rest[start + 2..start + len];
                let (name, default) = inner.split_once(":-").map_or((inner, None), |(name, default)| (name, Some(default)));
                // Like the shell, `:-` also replaces a variable that is set but empty.
                let found = std::env::var(name).ok().filter(|v| !v.is_empty() || default.is_none()).or(default.map(str::to_owned));
                expanded += &rest[..start];
                expanded += &found.ok_or(format!("environment variable {name} is not set and has no default"))?;
                rest = &rest[start + len + 1..];
            }
            *text = expanded + rest;
        }
        Value::Array(items) => items.iter_mut().try_for_each(expand_env)?,
        Value::Object(fields) => fields.values_mut().try_for_each(expand_env)?,
        _ => {}
    }
    Ok(())
}

/// Join adjacent text items with a newline, so clients that concatenate content blocks do not run
/// one `console.log` into the next.
fn merge_text(items: Vec<Item>) -> Vec<Item> {
    let mut merged: Vec<Item> = Vec::with_capacity(items.len());
    for item in items {
        match (merged.last_mut(), item) {
            (Some(Item::Text(last)), Item::Text(text)) => {
                last.push('\n');
                last.push_str(&text);
            }
            (_, item) => merged.push(item),
        }
    }
    merged
}

/// "Tool calls made before the failure" with repeats counted, so a failed fan-out of hundreds of
/// calls reads `bash (ok), bash (cancelled) ×199` instead of listing each one.
fn summarize_calls(calls: &[sandbox::Call]) -> String {
    if calls.is_empty() {
        return "No tool calls were made.".to_owned();
    }
    let mut groups: Vec<(&str, Status, usize, Vec<String>)> = vec![];
    for call in calls {
        let index = groups.iter().position(|(name, status, ..)| *name == call.name && *status == call.status).unwrap_or_else(|| {
            groups.push((&call.name, call.status, 0, vec![]));
            groups.len() - 1
        });
        let (_, _, count, paths) = &mut groups[index];
        *count += 1;
        if paths.len() < 20 && (call.name != "read" || call.status != Status::Ok)
            && let Some(path) = &call.path {
            paths.push(format!("{path:?}"));
        }
    }
    let list: Vec<_> = groups.iter().map(|(name, status, n, paths)| {
        let mut label = format!("{name} ({status})");
        if *n > 1 { label.push_str(&format!(" ×{n}")); }
        if !paths.is_empty() {
            label.push_str(&format!(": {}", paths.join(", ")));
            if *n > paths.len() { label.push_str(&format!(" (+{} more)", n - paths.len())); }
        }
        label
    }).collect();
    // A file operation already on a blocking thread cannot be stopped, and an MCP server may finish a
    // request its client stopped waiting for, so "cancelled" alone would read as "never happened".
    let cancelled = if groups.iter().any(|(_, status, ..)| *status == Status::Cancelled) {
        "\nCancelled calls were still running when the script ended: bash commands were killed, but other calls may have taken effect."
    } else {
        ""
    };
    format!("Tool calls made before the failure (they are not undone): {}{cancelled}", list.join(", "))
}

fn list_call(call: &sandbox::Call) -> Value {
    let mut entry = json!({ "tool": call.name, "status": call.status.to_string() });
    if let Some(target) = call.path.as_ref().or(call.command.as_ref()) {
        entry["target"] = json!(target);
    }
    if let Some(took) = call.took {
        entry["ms"] = json!(took.as_millis() as u64);
    }
    entry
}

/// Pretty-print single-line JSON objects/arrays when spilling to disk so line-based offset/limit
/// reading can paginate them instead of seeing a single giant line.
fn format_for_spill(combined: &str) -> String {
    combined
        .split('\n')
        .map(|line| {
            let trimmed = line.trim();
            if matches!(trimmed.as_bytes().first(), Some(b'{' | b'['))
                && let Ok(value @ (Value::Object(_) | Value::Array(_))) = serde_json::from_str::<Value>(trimmed)
                && let Ok(pretty) = serde_json::to_string_pretty(&value)
            {
                pretty
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// When the text exceeds the token budget, keep its start and end in one item, spill the full text
/// to a temp file, and put images after it.
async fn truncate(items: Vec<Item>, max_tokens: usize) -> Vec<Item> {
    let combined = items.iter().filter_map(|i| if let Item::Text(t) = i { Some(t.as_str()) } else { None }).collect::<Vec<_>>().join("\n");
    let budget = max_tokens.saturating_mul(CHARS_PER_TOKEN);
    if combined.chars().count() <= budget {
        return items;
    }
    let spilled = format_for_spill(&combined);
    let chars = spilled.chars().count();
    let images = items.into_iter().filter(|i| matches!(i, Item::Image { .. }));
    // Whitespace-padded JSON can shrink below the budget once pretty-printed.
    if chars <= budget {
        return std::iter::once(Item::Text(spilled)).chain(images).collect();
    }
    let (head_chars, tail_chars) = (budget / 2, budget - budget / 2);
    let head: String = spilled.chars().take(head_chars).collect();
    let tail: String = spilled.chars().skip(chars.saturating_sub(tail_chars)).collect();
    let removed = chars.saturating_sub(budget).div_ceil(CHARS_PER_TOKEN);
    let mut text = format!(
        "Warning: truncated output (original token count: {})\nTotal output lines: {}\n\n{head}…{removed} tokens truncated…{tail}",
        chars.div_ceil(CHARS_PER_TOKEN),
        spilled.split('\n').count(),
    );
    let saved = async {
        let (path, mut file) = tools::create_temp("batchbox").await?;
        file.write_all(spilled.as_bytes()).await?;
        file.flush().await?;
        Ok::<_, std::io::Error>(path)
    };
    text += &match saved.await {
        Ok(path) => format!("\n\n[Full output: {} (read with offset/limit)]", path.display()),
        Err(e) => format!("\n\n[Could not save the full output: {e}]"),
    };
    std::iter::once(Item::Text(text)).chain(images).collect()
}

impl Server {
    async fn run(&self, input: &str, context: RequestContext<RoleServer>) -> CallToolResult {
        let started = Instant::now();
        let (code, options) = match parse_source(input, self.default_max_output_tokens) {
            Ok(parsed) => parsed,
            Err(error) => return CallToolResult::error(vec![ContentBlock::text(error)]),
        };
        // `timeout_ms` covers the whole call, so waiting on servers counts against it too.
        let registry = tokio::select! {
            registry = self.connect_servers(options.timeout) => registry,
            // The sandbox sees the same cancellation and ends the script at once.
            () = context.ct.cancelled() => self.registry.borrow().clone(),
        };
        let cwd = self.resolve_workspace(&context).await;
        let wants_calls = context.meta.get("batchbox/calls").and_then(Value::as_bool) == Some(true);
        let snapshot = self.store.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let outcome = match options.timeout.filter(|timeout| started.elapsed() >= *timeout) {
            // The wait used the whole budget, so the script would only start past its deadline.
            Some(timeout) => {
                let servers = registry.awaited_servers().join(", ");
                let error = format!("Script timed out: the {} ms timeout ran out while MCP servers were connecting ({servers})", timeout.as_millis());
                sandbox::Outcome { items: vec![], result: Err(error), calls: vec![], read_bytes: 0 }
            }
            None => {
                let script = Script { code: code.to_owned(), started, timeout: options.timeout, registry, cwd, store: snapshot.clone() };
                sandbox::run(script, context.ct.cancelled_owned()).await
            }
        };

        let mut items = outcome.items;
        let result = outcome.result.and_then(|finished| self.commit(&snapshot, finished));
        let ok = result.is_ok();
        match result {
            // A returned value is added like text(): strings as is, other values as JSON.
            Ok(Some(json)) => {
                let text = match serde_json::from_str(&json) {
                    Ok(Value::String(s)) => s,
                    _ => json,
                };
                items.push(Item::Text(text));
            }
            Ok(None) => {}
            Err(error) => items.push(Item::Text(format!("Script error:\n{error}\n\n{}", summarize_calls(&outcome.calls)))),
        }
        let header = format!(
            "{}\nWall time {:.1} seconds\nOutput:\n",
            if ok { "Script completed" } else { "Script failed" },
            started.elapsed().as_secs_f64()
        );
        let content = std::iter::once(ContentBlock::text(header))
            .chain(truncate(merge_text(items), options.max_output_tokens).await.into_iter().map(|item| match item {
                Item::Text(text) => ContentBlock::text(text),
                Item::Image { data, mime } => ContentBlock::image(data, mime),
            }))
            .collect();
        let mut reply = if ok { CallToolResult::success(content) } else { CallToolResult::error(content) };
        // For the host to show, since only batchbox knows these. Counts and sizes, never commands, paths or output.
        let meta = reply.meta.get_or_insert_default();
        meta.insert(
            "batchbox/stats".into(),
            json!({
                "calls": outcome.calls.len(),
                "failed": outcome.calls.iter().filter(|call| call.status == sandbox::Status::Error).count(),
                "readBytes": outcome.read_bytes,
            }),
        );
        // This one does hold paths and commands, so only a host that asked gets it.
        if wants_calls {
            meta.insert("batchbox/calls".into(), outcome.calls.iter().take(LISTED_CALLS).map(list_call).collect());
        }
        reply
    }

    /// Keep a successful script's `store()` writes, and resolve to its return value. Scripts run on a
    /// snapshot, so concurrent ones could lose updates and together pass the size limit each checked
    /// alone. Writes are dropped, failing the script, when a key it loaded has changed since or when
    /// they would pass STORE_LIMIT.
    fn commit(&self, snapshot: &HashMap<String, String>, finished: Finished) -> Result<Option<String>, String> {
        if finished.writes.is_empty() {
            return Ok(finished.value);
        }
        let mut store = self.store.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(key) = finished.reads.iter().find(|key| store.get(*key) != snapshot.get(*key)) {
            return Err(format!(
                "Another script changed store key {key:?} while this one ran, so this script's store() writes were not kept. Its tool calls still happened."
            ));
        }
        let mut next = store.clone();
        for (key, json) in finished.writes {
            match json {
                Some(json) => next.insert(key, json),
                None => next.remove(&key),
            };
        }
        let size: usize = next.iter().map(|(key, json)| key.encode_utf16().count() + json.encode_utf16().count()).sum();
        if size > STORE_LIMIT {
            return Err(format!(
                "store is full: with other scripts' writes, this script's would pass {STORE_LIMIT} characters of JSON, so they were not kept. Its tool calls still happened."
            ));
        }
        *store = next;
        Ok(finished.value)
    }

    /// Start connecting every downstream server that is due, then return the registry a script should
    /// run against. Connects run as background tasks; this waits, at most `wait`, only for a server's
    /// first connect or its reconnect after it exited, since a script likely needs those tools. A
    /// retry of a server that failed is never waited for: a hung server would stall every script.
    async fn connect_servers(&self, wait: Option<Duration>) -> Arc<Registry> {
        let mut due = vec![];
        self.registry.send_if_modified(|current| match current.start_due() {
            Some((marked, connections)) => {
                *current = Arc::new(marked);
                due = connections;
                true
            }
            None => false,
        });
        for connection in due {
            let registry = self.registry.clone();
            tokio::spawn(async move {
                let connection = connection.open().await;
                registry.send_modify(|current| *current = Arc::new(current.with(connection)));
            });
        }
        let mut changes = self.registry.subscribe();
        let ready = async {
            let _ = changes.wait_for(|registry| !registry.has_awaited_connects()).await;
        };
        match wait {
            Some(wait) => {
                // Out of time: the script runs with the servers still connecting listed as such.
                let _ = tokio::time::timeout(wait, ready).await;
            }
            None => ready.await,
        }
        self.registry.borrow().clone()
    }

    /// Resolve the active workspace directory via MCP `roots/list` when the client supports it.
    /// Hosts like Antigravity spawn plugin MCP servers in the plugin directory and expose the
    /// user's workspace through `roots`; clients without `roots` fall back to the process cwd.
    #[allow(deprecated)] // Antigravity still exposes workspace roots via roots/list.
    async fn resolve_workspace(&self, context: &RequestContext<RoleServer>) -> Option<Arc<PathBuf>> {
        if let Some(cached) = self.workspace.lock().unwrap_or_else(PoisonError::into_inner).clone() {
            return cached;
        }
        // Claude Code says it has roots but never answers `roots/list` on protocol 2026-07-28, so each script lost the
        // 2 seconds below. It starts servers in the project folder, so the process cwd is already right.
        let unanswered = since_2026_07_28(context) && context.client_info().is_some_and(|client| client.name == "claude-code");
        if unanswered || context.client_capabilities().is_none_or(|c| c.roots.is_none()) {
            *self.workspace.lock().unwrap_or_else(PoisonError::into_inner) = Some(None);
            return None;
        }
        let Ok(Ok(result)) = tokio::time::timeout(Duration::from_secs(2), context.peer.list_roots()).await else {
            return None;
        };
        let dir = result
            .roots
            .iter()
            .filter_map(|root| tools::file_uri_to_path(&root.uri))
            .find(|path| path.is_dir())
            .map(Arc::new);
        *self.workspace.lock().unwrap_or_else(PoisonError::into_inner) = Some(dir.clone());
        dir
    }

    fn description(&self) -> String {
        let registry = self.registry.borrow();
        let servers = registry.server_names();
        let mcp = if servers.is_empty() {
            "No MCP servers are configured.".to_owned()
        } else {
            format!(
                "MCP servers: {}. Their tools are `tools.mcp__<server>__<tool>`, resolve to the MCP CallToolResult `{{ content, structuredContent?, isError? }}`, and are not listed here: find them with `searchTools(query)`, `describeTool(name)`, `describeNamespace(server)`, or `ALL_TOOLS`.",
                servers.iter().map(|s| format!("`{s}`")).collect::<Vec<_>>().join(", ")
            )
        };
        let body = include_str!("description.md")
            .trim()
            .replace("{DEFAULT_MAX_OUTPUT_TOKENS}", &self.default_max_output_tokens.to_string());
        format!("{body}\n\n{mcp}")
    }
}

/// Versions are dates, so string order is release order.
fn since_2026_07_28(context: &RequestContext<RoleServer>) -> bool {
    context.protocol_version().is_some_and(|v| v.to_string().as_str() >= "2026-07-28")
}

impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION")))
            .with_instructions(
                "batchbox runs a JavaScript script that calls tools and returns only what the script outputs, so intermediate results never enter your context and many calls cost one round trip. \
                 Reach for it when a task needs several tool calls (run independent ones together with await Promise.allSettled([...])), a loop over many items, or one piece of a large result. \
                 For a single call whose full output you want, call the tool directly.",
            )
    }

    async fn list_tools(&self, _: Option<PaginatedRequestParams>, context: RequestContext<RoleServer>) -> Result<ListToolsResult, ErrorData> {
        let schema = json!({"type": "object", "required": ["code"], "properties": {"code": {"type": "string",
            "description": "Raw JavaScript source. Top-level await and return work. May start with a `// @options: {\"max_output_tokens\": 1000}` line."}}});
        let Value::Object(schema) = schema else { unreachable!() };
        // Claude Code hides MCP tools behind a search unless the tool asks to stay in the prompt.
        let Value::Object(meta) = json!({"anthropic/alwaysLoad": true}) else { unreachable!() };
        let tool = Tool::new("batchbox", self.description(), schema).with_annotations(tools::script_annotations()).with_meta(rmcp::model::MetaObject(meta));
        let tools = ListToolsResult::with_all_items(vec![tool]);
        // Protocol 2026-07-28 requires cache hints on list results; earlier versions must omit them.
        Ok(if since_2026_07_28(&context) { tools.with_ttl_ms(0).with_cache_scope(CacheScope::Public) } else { tools })
    }

    async fn on_roots_list_changed(&self, _: NotificationContext<RoleServer>) {
        *self.workspace.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    async fn call_tool(&self, request: CallToolRequestParams, context: RequestContext<RoleServer>) -> Result<CallToolResponse, ErrorData> {
        if request.name != "batchbox" {
            return Err(ErrorData::invalid_params(format!("Unknown tool {}", request.name), None));
        }
        let Some(code) = request.arguments.as_ref().and_then(|a| a.get("code")).and_then(Value::as_str) else {
            return Ok(CallToolResult::error(vec![ContentBlock::text("batchbox needs a `code` string")]).into());
        };
        Ok(self.run(code, context).await.into())
    }
}

#[derive(Debug, PartialEq, Eq)]
enum CliAction {
    Serve { config_path: Option<String> },
    Check { config_path: Option<String> },
    Help,
    Version,
}

const HELP_TEXT: &str = "\
batchbox — Sandboxed QuickJS MCP server for any MCP-compatible coding agent

USAGE:
  batchbox [OPTIONS] [CONFIG_PATH]

ARGS:
  [CONFIG_PATH]              Optional JSON file with `mcpServers` (standard .mcp.json / mcp_config.json format)

OPTIONS:
  -c, --config <PATH>        Path to downstream MCP servers JSON config
      --check                Validate config, environment expansion, and env settings, then exit
  -V, --version              Print version information
  -h, --help                 Print help information

ENVIRONMENT:
  BATCHBOX_MCP_CONFIG                 Fallback config file path when no CLI path is passed
  BATCHBOX_DEFAULT_MAX_OUTPUT_TOKENS  Default output budget in tokens (default: 10000)
";

fn parse_cli(args: impl IntoIterator<Item = String>) -> Result<CliAction, String> {
    let mut check = false;
    let mut config_path: Option<String> = None;
    let mut positional_only = false;
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        if !positional_only {
            match arg.as_str() {
                "-h" | "--help" => return Ok(CliAction::Help),
                "-V" | "--version" => return Ok(CliAction::Version),
                "--check" => {
                    check = true;
                    continue;
                }
                "-c" | "--config" => {
                    let path = iter.next().ok_or_else(|| format!("missing path after {arg}"))?;
                    if config_path.replace(path).is_some() {
                        return Err("config path specified more than once".into());
                    }
                    continue;
                }
                "--" => {
                    positional_only = true;
                    continue;
                }
                s if s.starts_with("--config=") => {
                    let path = s.trim_start_matches("--config=");
                    if path.is_empty() {
                        return Err("missing path after --config=".into());
                    }
                    if config_path.replace(path.to_owned()).is_some() {
                        return Err("config path specified more than once".into());
                    }
                    continue;
                }
                s if s.starts_with('-') && s != "-" => {
                    return Err(format!("unknown option `{s}` (try `--help`)"));
                }
                _ => {}
            }
        }
        if config_path.replace(arg).is_some() {
            return Err("unexpected extra positional argument (try `--help`)".into());
        }
    }
    Ok(if check { CliAction::Check { config_path } } else { CliAction::Serve { config_path } })
}

fn load_config(config_path: Option<&str>) -> Result<Value, String> {
    let Some(path) = config_path else {
        return Ok(json!({}));
    };
    let raw = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    let mut config: Value = serde_json::from_str(&raw).map_err(|e| format!("{path}: invalid JSON: {e}"))?;
    expand_env(&mut config).map_err(|e| format!("{path}: {e}"))?;
    Ok(config)
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let action = match parse_cli(std::env::args().skip(1)) {
        Ok(action) => action,
        Err(err) => {
            eprintln!("batchbox: {err}");
            std::process::exit(2);
        }
    };
    match action {
        CliAction::Help => {
            print!("{HELP_TEXT}");
            return Ok(());
        }
        CliAction::Version => {
            println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        CliAction::Check { config_path } => {
            let resolved = config_path.or_else(|| std::env::var("BATCHBOX_MCP_CONFIG").ok().filter(|s| !s.is_empty()));
            let default_max_output_tokens = parse_default_max_output_tokens(std::env::var("BATCHBOX_DEFAULT_MAX_OUTPUT_TOKENS").ok().as_deref())?;
            let config = load_config(resolved.as_deref())?;
            let report = tools::inspect_config(&config)?;
            println!("{} {} — configuration OK", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
            println!("  config: {}", resolved.as_deref().unwrap_or("(none — built-in tools only)"));
            println!("  default_max_output_tokens: {default_max_output_tokens}");
            println!("  downstream servers ({}): {}", report.active.len(), if report.active.is_empty() { "none".into() } else { report.active.join(", ") });
            if !report.disabled.is_empty() {
                println!("  skipped (disabled): {}", report.disabled.join(", "));
            }
            if !report.skipped_self.is_empty() {
                println!("  skipped (self-reference): {}", report.skipped_self.join(", "));
            }
            if !report.unsupported_sse.is_empty() {
                println!("  warning (unsupported SSE transport): {}", report.unsupported_sse.join(", "));
            }
            if !report.invalid.is_empty() {
                for (name, reason) in &report.invalid {
                    eprintln!("batchbox: invalid server `{name}`: {reason}");
                }
                std::process::exit(1);
            }
            return Ok(());
        }
        CliAction::Serve { config_path } => {
            // Optional config path (positional arg, --config, or BATCHBOX_MCP_CONFIG): `.mcp.json` or Antigravity
            // `mcp_config.json` shape (`{ "mcpServers": { name: { command, args, env, cwd } | { url | serverUrl, headers } } }`).
            let config_path = if std::env::var_os("BATCHBOX_NESTED").is_some() {
                None
            } else {
                config_path.or_else(|| std::env::var("BATCHBOX_MCP_CONFIG").ok().filter(|s| !s.is_empty()))
            };
            let config = load_config(config_path.as_deref())?;
            let default_max_output_tokens = parse_default_max_output_tokens(std::env::var("BATCHBOX_DEFAULT_MAX_OUTPUT_TOKENS").ok().as_deref())?;
            tokio::task::spawn_blocking(tools::sweep_temp);
            let server = Server {
                registry: watch::Sender::new(Arc::new(Registry::new(&config))),
                workspace: Default::default(),
                store: Default::default(),
                default_max_output_tokens,
            };
            let running = server.serve(rmcp::transport::stdio()).await?;
            let cancel = running.cancellation_token();
            let (sig_tx, mut sig_rx) = tokio::sync::oneshot::channel::<()>();
            let signal_task = tokio::spawn(async move {
                shutdown_signal().await;
                let _ = sig_tx.send(());
                cancel.cancel();
            });
            let result = running.waiting().await.map(|_| ()).map_err(|e| Box::new(e) as Box<dyn std::error::Error>);
            signal_task.abort();
            tools::remove_temp();
            // `tokio::io::stdin()` reads on a blocking thread that stays parked until EOF, which
            // would hang Tokio's runtime shutdown when SIGINT/SIGTERM arrives before stdin closes.
            if sig_rx.try_recv().is_ok() {
                std::process::exit(0);
            }
            result
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sandbox::Outcome;

    async fn run(code: &str, timeout_ms: Option<u64>) -> Outcome {
        let registry = Arc::new(Registry::new(&json!({})));
        let script = Script { code: code.into(), started: Instant::now(), timeout: timeout_ms.map(Duration::from_millis), registry, cwd: None, store: HashMap::new() };
        sandbox::run(script, std::future::pending()).await
    }

    #[test]
    fn options_line_is_stripped_but_keeps_line_numbers() {
        let (code, options) = parse_source("// @options: {\"timeout_ms\": 5}\nthrow 1", 2500).unwrap();
        assert_eq!((code, options.timeout, options.max_output_tokens), ("\nthrow 1", Some(Duration::from_millis(5)), 2500));
        assert!(parse_source("// @options: {\"foo\": 1}\nx", DEFAULT_MAX_OUTPUT_TOKENS).unwrap_err().contains("got `foo`"));
        assert!(parse_source("// @options: {\"timeout_ms\": 0}\nx", DEFAULT_MAX_OUTPUT_TOKENS).is_err());
        assert!(parse_source("// @options: {}", DEFAULT_MAX_OUTPUT_TOKENS).is_err());
        assert!(parse_source("```js\nreturn 1\n```", DEFAULT_MAX_OUTPUT_TOKENS).unwrap_err().contains("markdown"));
        assert_eq!(parse_default_max_output_tokens(Some("2500")).unwrap(), 2500);
        assert!(parse_default_max_output_tokens(Some("-1")).is_err());
    }

    #[tokio::test]
    async fn truncation_splits_on_char_boundaries_and_keeps_images() {
        let image = || Item::Image { data: "x".into(), mime: "image/png".into() };
        let items = truncate(vec![Item::Text("é".repeat(99)), image(), Item::Text("😀".repeat(9))], 5).await;
        assert!(matches!(&items[..], [Item::Text(t), Item::Image { .. }] if t.contains("tokens truncated")));

        // Single-line JSON output is pretty-printed on spill so offset/limit can paginate it.
        let minified = serde_json::to_string(&(0..40).map(|i| json!({"id": i, "label": "row"})).collect::<Vec<_>>()).unwrap();
        let spilled = truncate(vec![Item::Text(minified)], 10).await;
        let [Item::Text(report)] = &spilled[..] else { panic!("expected one text item") };
        assert!(report.contains("Total output lines: 162"), "{report}");
        let start = report.find("[Full output: ").unwrap() + "[Full output: ".len();
        let end = report[start..].find(" (read with offset/limit)]").unwrap() + start;
        let path = &report[start..end];
        let body = std::fs::read_to_string(path).unwrap();
        assert_eq!(body.lines().count(), 162);
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn stalled_and_busy_scripts_end() {
        let stalled = run("await new Promise(() => {})", None).await;
        assert!(stalled.result.err().unwrap().contains("can never settle"));
        let busy = run("while (true) {}", Some(100)).await;
        assert!(busy.result.err().unwrap().contains("timed out after 100 ms"));
        // Output lives outside the VM's memory limit, so with no timeout this loop would take the host's memory.
        let printing = run(r#"while (true) console.log("x".repeat(1e6))"#, None).await;
        assert!(printing.result.err().unwrap().contains("output passed 64 MiB"));
    }

    #[tokio::test]
    async fn running_out_of_memory_while_calls_settle_is_reported_as_memory() {
        // The caught array stays alive in the async frame, so settling the calls throws null.
        let code = r#"try { const a = []; while (true) a.push("x".repeat(1e6) + a.length); } catch {}
            await Promise.all(Array.from({ length: 200 }, () => tools.bash({ command: "true" })))"#;
        assert!(run(code, None).await.result.err().unwrap().contains("ran out of memory"));
        // Here memory runs out inside promise jobs, which used to read as a stall.
        let chain = run("let p = Promise.resolve(0); for (let i = 0; i < 1e6; i++) p = p.then((x) => x + 1); return await p", None).await;
        assert!(chain.result.err().unwrap().contains("out of memory"));
    }

    #[tokio::test]
    async fn store_reports_the_last_write_per_key_and_the_keys_loaded_from_the_snapshot() {
        let outcome = run(r#"store("a", 1); store("b", 2); store("b", undefined); load("a"); load("c"); return "x""#, None).await;
        let finished = outcome.result.unwrap();
        assert_eq!(finished.value.as_deref(), Some("\"x\""));
        assert_eq!(finished.writes, [("a".into(), Some("1".into())), ("b".into(), None)]);
        assert_eq!(finished.reads, ["c"]);
    }

    #[test]
    fn concurrent_store_writes_cannot_lose_updates_or_pass_the_limit() {
        let server = Server {
            registry: watch::Sender::new(Arc::new(Registry::new(&json!({})))),
            workspace: Default::default(),
            store: Default::default(),
            default_max_output_tokens: DEFAULT_MAX_OUTPUT_TOKENS,
        };
        let snapshot = HashMap::new();
        let finished = |reads: &[&str], key: &str, json: &str| Finished {
            value: None,
            writes: vec![(key.into(), Some(json.into()))],
            reads: reads.iter().map(|key| key.to_string()).collect(),
        };
        // Two scripts load n from the same snapshot and store n + 1: the second would lose the first's update.
        assert!(server.commit(&snapshot, finished(&["n"], "n", "1")).is_ok());
        assert!(server.commit(&snapshot, finished(&["n"], "n", "1")).unwrap_err().contains("changed store key \"n\""));
        // Each fits the limit against its snapshot, but not together.
        let half = format!("\"{}\"", "x".repeat(600_000));
        assert!(server.commit(&snapshot, finished(&[], "a", &half)).is_ok());
        assert!(server.commit(&snapshot, finished(&[], "b", &half)).unwrap_err().contains("store is full"));
    }

    #[tokio::test]
    async fn discovery_reports_the_capabilities_of_each_builtin() {
        let code = r#"
            const hints = {};
            for (const { name, annotations } of ALL_TOOLS) {
                const match = (await searchTools(name)).find(tool => tool.name === name);
                const expected = JSON.stringify(annotations);
                if (JSON.stringify(match.annotations) !== expected || !(await describeTool(name)).includes(expected))
                    throw new Error("Inconsistent annotations for " + name);
                hints[name] = annotations;
            }
            return hints;
        "#;
        let value = run(code, Some(5000)).await.result.unwrap().value.unwrap();
        let hints: Value = serde_json::from_str(&value).unwrap();
        let mutation = json!({"readOnlyHint": false, "destructiveHint": true, "idempotentHint": false, "openWorldHint": false});
        assert_eq!(hints, json!({
            "bash": {"readOnlyHint": false, "destructiveHint": true, "idempotentHint": false, "openWorldHint": true},
            "read": {"readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false},
            "write": mutation,
            "edit": mutation,
        }));
    }

    #[tokio::test]
    async fn bash_limits_apply_before_parsing_or_spawning() {
        let code = r#"const r = await tools.bash({command: "printf '[1'; head -c 1100000 /dev/zero | tr '\\000' ' '; printf ']'", max_output_bytes: 2000000});
            const small = await tools.bash({command: "printf abcdef", max_output_bytes: 5});
            return [r.truncated, JSON.parse(r.output), small.output, await tools.read({path: small.full_output_path})]"#;
        let result = run(code, Some(5000)).await.result.unwrap().value.unwrap();
        assert_eq!(result, r#"[false,[1],"ab\n[... output truncated ...]\ndef","abcdef"]"#);
        for limit in ["0", "1.5", "16777217"] {
            let code = format!(r#"await tools.bash({{command: "true", max_output_bytes: {limit}}})"#);
            assert!(run(&code, None).await.result.err().unwrap().contains("max_output_bytes"));
        }
    }

    #[tokio::test]
    async fn reads_of_endless_files_and_misspelled_tools_fail_clearly() {
        let code = r#"return [
            await tools.read({ path: "/dev/zero" }).catch((e) => e.message),
            await (async () => tools.raed({ path: "x" }))().catch((e) => e.message),
        ]"#;
        let value = run(code, Some(5000)).await.result.unwrap().value.unwrap();
        assert!(value.contains("/dev/zero is not a regular file") && value.contains(r#"Unknown tool \"raed\""#), "{value}");
    }

    #[tokio::test]
    async fn bash_spill_files_stop_at_their_limit() {
        let code = r#"const r = await tools.bash({ command: "head -c 300000000 /dev/zero" }); return [r.output.slice(524288, 524400), r.full_output_path]"#;
        let value = run(code, None).await.result.unwrap().value.unwrap();
        let [note, path]: [String; 2] = serde_json::from_str(&value).unwrap();
        assert!(note.contains("stops at 256 MiB"), "{note}");
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 256 * 1024 * 1024);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn replies_too_deep_for_rmcp_are_found_by_their_id() {
        let deep = |depth: usize| format!(r#"{{"jsonrpc":"2.0","result":{}"x"{},"id":7}}"#, "[".repeat(depth), "]".repeat(depth));
        assert_eq!(tools::too_deep_reply_id(deep(127).as_bytes()), Some(7));
        assert_eq!(tools::too_deep_reply_id(deep(126).as_bytes()), None);
        // Brackets inside strings do not count.
        let quoted = format!(r#"{{"id":3,"result":"{}"}}"#, "[".repeat(200));
        assert_eq!(tools::too_deep_reply_id(quoted.as_bytes()), None);
    }

    #[tokio::test]
    async fn bash_rejects_bad_timeouts_and_returns_despite_background_jobs() {
        let code = r#"return [
            await tools.bash({ command: "echo hi", timeout: 1e20 }).catch((e) => e.message),
            (await tools.bash({ command: "sleep 2 & echo started" })).output,
        ]"#;
        let outcome = run(code, Some(1500)).await;
        assert_eq!(outcome.result.unwrap().value.as_deref(), Some(r#"["timeout must be a positive number of seconds","started\n"]"#));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn calls_run_concurrently_and_unfinished_ones_are_cancelled() {
        let started = Instant::now();
        let outcome = run(r#"await Promise.all([1, 2, 3, 4].map(() => tools.bash({ command: "sleep 0.3" })))"#, None).await;
        assert!(outcome.result.is_ok() && started.elapsed() < Duration::from_millis(900));
        let outcome = run(r#"tools.bash({ command: "sleep 5" }); return 1"#, None).await;
        assert_eq!(outcome.calls.iter().map(|c| c.status).collect::<Vec<_>>(), [Status::Cancelled]);
        // The call finishes during the busy loop, but the script fails before settling it: it still ran.
        let outcome = run(r#"tools.bash({ command: "true" }); const t = Date.now(); while (Date.now() - t < 500) {} throw 1"#, None).await;
        assert_eq!(outcome.calls.iter().map(|c| c.status).collect::<Vec<_>>(), [Status::Ok]);
    }

    #[tokio::test]
    async fn failed_servers_are_waited_for_once_then_retry_in_the_background() {
        let registry = Registry::new(&json!({"mcpServers": {"gone": {"command": "/nonexistent/batchbox-test-server"}}}));
        let (connecting, due) = registry.start_due().expect("a never-tried server is due");
        assert!(connecting.has_awaited_connects(), "scripts wait for a first connect");
        assert!(connecting.start_due().is_none(), "a server already connecting is not started twice");
        let failed = connecting.with(due.into_iter().next().unwrap().open().await);
        assert!(failed.namespaces_json.contains("Failed to connect"));
        assert!(!failed.has_awaited_connects() && failed.start_due().is_none(), "a failed server waits before retrying");

        let sse = Registry::new(&json!({"mcpServers": {"old": {"type": "sse", "url": "http://127.0.0.1:9/sse"}}}));
        let (_, due) = sse.start_due().unwrap();
        let rejected = sse.with(due.into_iter().next().unwrap().open().await);
        assert!(rejected.namespaces_json.contains("SSE servers are not supported"));
    }

    #[tokio::test]
    async fn a_hung_server_cannot_hold_a_script_past_its_timeout() {
        let config = json!({"mcpServers": {"hung": {"command": "sleep", "args": ["60"]}}});
        let server = Server {
            registry: watch::Sender::new(Arc::new(Registry::new(&config))),
            workspace: Default::default(),
            store: Default::default(),
            default_max_output_tokens: DEFAULT_MAX_OUTPUT_TOKENS,
        };
        let started = Instant::now();
        let registry = server.connect_servers(Some(Duration::from_millis(200))).await;
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(registry.namespaces_json.contains("Connecting"));
    }

    #[test]
    fn config_strings_expand_env_vars_like_claude_code() {
        let mut config = json!({"env": {"A": "${HOME}/x", "B": "${BATCHBOX_TEST_UNSET:-fallback}", "C": ["${BATCHBOX_TEST_UNSET:-}"]}});
        expand_env(&mut config).unwrap();
        assert_eq!(config, json!({"env": {"A": format!("{}/x", std::env::var("HOME").unwrap()), "B": "fallback", "C": [""]}}));
        assert!(expand_env(&mut json!("${BATCHBOX_TEST_UNSET}")).unwrap_err().contains("BATCHBOX_TEST_UNSET"));
    }

    #[tokio::test]
    async fn antigravity_mcp_config_fields_and_self_guard_are_respected() {
        let config = json!({"mcpServers": {
            "off": {"command": "sleep", "args": ["60"], "disabled": true},
            "self_bin": {"command": "/Users/test/.cargo/bin/batchbox"},
            "self_wrapper": {"command": "sh", "args": ["/tmp/scripts/batchbox.sh"]},
            "legacy": {"sseUrl": "http://127.0.0.1:9/sse"},
            "remote": {"serverUrl": "http://127.0.0.1:9/mcp"},
        }});
        let registry = Registry::new(&config);
        assert_eq!(registry.server_names(), ["legacy", "remote"]);
        let (connecting, due) = registry.start_due().unwrap();
        let mut after = connecting;
        for conn in due {
            after = after.with(conn.open().await);
        }
        assert!(after.namespaces_json.contains("SSE servers are not supported"));
        assert!(!after.namespaces_json.contains("needs a command or a url"));

        let filtered = json!({"enabledTools": ["a", "b"], "disabledTools": ["b"]});
        assert!(tools::tool_allowed(&filtered, "a"));
        assert!(!tools::tool_allowed(&filtered, "b"));
        assert!(!tools::tool_allowed(&filtered, "c"));

        assert_eq!(tools::file_uri_to_path("file:///tmp/my%20repo"), Some(PathBuf::from("/tmp/my repo")));
        assert_eq!(tools::file_uri_to_path("file://localhost/tmp/a"), Some(PathBuf::from("/tmp/a")));
        assert_eq!(tools::file_uri_to_path("https://example.com/a"), None);
    }

    #[tokio::test]
    async fn read_validates_slice_args_streams_lines_and_bash_supports_cwd() {
        let (path, mut file) = tools::create_temp("batchbox-read-test").await.unwrap();
        file.write_all(b"line1\nline2\nline3\nline4\n").await.unwrap();
        file.flush().await.unwrap();
        let path_json = serde_json::to_string(&path).unwrap();
        let code = format!(
            r#"return [
                await tools.read({{ path: {path_json}, offset: 2, limit: 2 }}),
                await tools.read({{ path: {path_json}, offset: 0 }}).catch((e) => e.message),
                await tools.read({{ path: {path_json}, limit: -1 }}).catch((e) => e.message),
                await tools.read({{ path: {path_json}, offset: "2" }}).catch((e) => e.message),
                (await tools.bash({{ command: "pwd -P", cwd: "/tmp" }})).output.trim(),
            ]"#
        );
        let value = run(&code, Some(5000)).await.result.unwrap().value.unwrap();
        let rows: Vec<String> = serde_json::from_str(&value).unwrap();
        assert_eq!(rows[0], "line2\nline3\n");
        assert!(rows[1].contains("offset must be a positive integer"));
        assert!(rows[2].contains("limit must be a positive integer"));
        assert!(rows[3].contains("offset must be a positive integer"));
        assert!(rows[4].ends_with("/tmp"), "{rows:?}");
        std::fs::remove_file(path).unwrap();
        assert_ne!(tools::temp_path("uniq").unwrap(), tools::temp_path("uniq").unwrap());
    }

    #[tokio::test]
    async fn failed_stdio_server_includes_stderr_tail() {
        let config = json!({"mcpServers": {"crash": {"command": "sh", "args": ["-c", "echo 'missing API_KEY' >&2; exit 1"]}}});
        let registry = Registry::new(&config);
        let (connecting, due) = registry.start_due().unwrap();
        let failed = connecting.with(due.into_iter().next().unwrap().open().await);
        assert!(failed.namespaces_json.contains("missing API_KEY"), "{}", failed.namespaces_json);
    }

    #[test]
    fn failure_paths_are_bounded_and_escaped() {
        let mut calls = vec![];
        for i in 0..22 {
            let mut call = sandbox::Call::new("edit", Status::Cancelled);
            call.path = Some(format!("file\n{i}"));
            calls.push(call);
        }
        let summary = summarize_calls(&calls);
        assert!(summary.contains(r#"edit (cancelled) ×22: "file\n0""#));
        assert!(summary.contains(r#""file\n19" (+2 more)"#));
    }

    #[test]
    fn failure_summary_counts_repeated_calls() {
        let call = |name: &str, status| sandbox::Call::new(name, status);
        let calls = [call("bash", Status::Ok), call("bash", Status::Cancelled), call("read", Status::Error), call("bash", Status::Cancelled)];
        assert!(summarize_calls(&calls).contains("bash (ok), bash (cancelled) ×2, read (error)\nCancelled calls were still running"));
    }

    #[tokio::test]
    async fn truncation_handles_whitespace_padded_json_that_shrinks_below_budget() {
        let padded = format!("{}[1, 2]{}", " ".repeat(200), " ".repeat(200));
        let items = truncate(vec![Item::Text(padded), Item::Image { data: "x".into(), mime: "image/png".into() }], 10).await;
        assert!(matches!(&items[..], [Item::Text(t), Item::Image { .. }] if t == "[\n  1,\n  2\n]"));
    }

    #[test]
    fn cli_parsing_handles_flags_config_and_errors() {
        let s = |xs: &[&str]| xs.iter().map(|v| (*v).to_owned()).collect::<Vec<_>>();
        assert_eq!(parse_cli(s(&[])).unwrap(), CliAction::Serve { config_path: None });
        assert_eq!(parse_cli(s(&["--help"])).unwrap(), CliAction::Help);
        assert_eq!(parse_cli(s(&["-V"])).unwrap(), CliAction::Version);
        assert_eq!(parse_cli(s(&["servers.json"])).unwrap(), CliAction::Serve { config_path: Some("servers.json".into()) });
        assert_eq!(parse_cli(s(&["--check", "-c", "a.json"])).unwrap(), CliAction::Check { config_path: Some("a.json".into()) });
        assert_eq!(parse_cli(s(&["--config=b.json", "--check"])).unwrap(), CliAction::Check { config_path: Some("b.json".into()) });
        assert_eq!(parse_cli(s(&["--", "-weird.json"])).unwrap(), CliAction::Serve { config_path: Some("-weird.json".into()) });
        assert!(parse_cli(s(&["--unknown"])).unwrap_err().contains("unknown option"));
        assert!(parse_cli(s(&["a.json", "b.json"])).unwrap_err().contains("extra positional"));
    }

    #[tokio::test]
    async fn batch_edits_commit_once_or_report_all_failures() {
        let path = std::env::temp_dir().join(format!("batchbox-batch-{}", std::process::id()));
        std::fs::write(&path, "a a").unwrap();
        let script = format!(r#"const path = {}; "#, json!(path));
        let bad = r#"await tools.edit({path, edits: [
            {old_string:"a", new_string:"b", replace_all:true},
            {old_string:"b", new_string:"c"}, null, {old_string:"x", new_string:"y"}
        ]})"#;
        let outcome = run(&format!("{script}{bad}"), None).await;
        let error = outcome.result.err().unwrap();
        for index in 1..=3 {
            assert!(error.contains(&format!("edits[{index}]")), "{error}");
        }
        assert!(summarize_calls(&outcome.calls).contains(&format!("edit (error): {path:?}")));
        for invalid in ["edits: []", "old_string:'a', new_string:'x', edits:[{}]"] {
            assert!(run(&format!("{script}await tools.edit({{path, {invalid}}})"), None).await.result.is_err());
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a a");
        let good = r#"await tools.edit({path, edits: [
            {old_string:"a", new_string:"b", replace_all:true}, {old_string:"b b", new_string:"done"}
        ]})"#;
        run(&format!("{script}{good}"), None).await.result.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "done");
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn atomic_write_creates_parents_and_preserves_links_and_modes() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = std::env::temp_dir().join(format!("batchbox-write-test-{}", std::process::id()));
        let target = dir.join("nested/file");
        let link = dir.join("link");
        let write = |path: &std::path::Path, content: &str| format!("await tools.write({})", json!({ "path": path, "content": content }));
        run(&write(&target, "first"), None).await.result.unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "first");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o751)).unwrap();
        symlink("nested/file", &link).unwrap();
        run(&write(&link, "second"), None).await.result.unwrap();
        assert!(link.is_symlink());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "second");
        assert_eq!(std::fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o751);
        std::fs::remove_file(target).unwrap();
        assert!(run(&write(&link, "third"), None).await.result.is_err());
        assert!(link.is_symlink());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn edit_is_atomic_preserves_permissions_and_follows_symlinks() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = std::env::temp_dir().join(format!("batchbox-edit-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("script.sh");
        let link = dir.join("link.sh");
        std::fs::write(&target, "#!/bin/sh\necho old\n").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
        symlink(&target, &link).unwrap();

        let code = format!(
            r#"return await tools.edit({{ path: {}, old_string: "old", new_string: "new" }})"#,
            serde_json::to_string(&link).unwrap()
        );
        let outcome = run(&code, Some(5000)).await;
        assert!(outcome.result.is_ok(), "{:?}", outcome.result.err());
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "#!/bin/sh\necho new\n");
        assert_eq!(std::fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o755);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn returned_values_enforce_output_limit() {
        let outcome = run(r#"return "x".repeat(65 * 1024 * 1024)"#, None).await;
        assert!(outcome.result.err().unwrap().contains("output passed 64 MiB"));
    }
}
