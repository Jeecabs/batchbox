//! Tools a script can call: the built-ins (bash, read, write, edit) and every tool of the
//! downstream MCP servers in the config, named `mcp__<server>__<tool>` like Claude Code names them.

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use rmcp::model::{CallToolRequestParams, ToolAnnotations};
use rmcp::service::RunningService;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::{RoleClient, ServiceExt};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, ReadBuf};

type Client = Arc<RunningService<RoleClient, ()>>;

enum Target {
    Bash,
    Read,
    Write,
    Edit,
    Mcp(Client, String),
}

struct Tool {
    annotations: Option<ToolAnnotations>,
    name: String,
    description: String,
    schema: Value,
    returns: &'static str,
    namespace: Option<String>,
    target: Target,
}

pub struct Registry {
    tools: Vec<Tool>,
    connections: Vec<Connection>,
    /// What the prelude receives, built once per connection instead of once per script.
    pub tools_json: String,
    pub namespaces_json: String,
}

const MCP_RETURNS: &str = "the MCP CallToolResult { content, structuredContent?, isError? }";

/// A script can run arbitrary shell commands, even with no downstream servers.
pub fn script_annotations() -> ToolAnnotations {
    ToolAnnotations::new().read_only(false).destructive(true).idempotent(false).open_world(true)
}

fn builtin(name: &str, description: &str, returns: &'static str, target: Target, schema: Value) -> Tool {
    let annotations = match target {
        Target::Bash => script_annotations(),
        Target::Read => ToolAnnotations::new().read_only(true).destructive(false).idempotent(true).open_world(false),
        // Even identical writes replace the inode. Edits can match their own replacement.
        Target::Write | Target::Edit => ToolAnnotations::new().read_only(false).destructive(true).idempotent(false).open_world(false),
        Target::Mcp(..) => unreachable!("downstream tools supply their own annotations"),
    };
    Tool { name: name.into(), description: description.into(), schema, returns, namespace: None, target, annotations: Some(annotations) }
}

fn builtins() -> Vec<Tool> {
    vec![
        builtin(
            "bash",
            "Run a bash command in the working directory (or cwd), stderr merged into stdout. A non-zero exit resolves; a timeout rejects.",
            "{ output, truncated, full_output_path?, exit_code, wall_time_seconds }",
            Target::Bash,
            json!({"type": "object", "required": ["command"], "properties": {
                "command": {"type": "string"},
                "max_output_bytes": {"type": "integer", "minimum": 1, "maximum": MAX_BASH_OUTPUT, "default": BASH_OUTPUT_LIMIT},
                "cwd": {"type": "string", "description": "Working directory for the command"},
                "timeout": {"type": "number", "description": "Seconds before the command is killed"}}}),
        ),
        builtin(
            "read",
            "Read a UTF-8 file.",
            "the file text",
            Target::Read,
            json!({"type": "object", "required": ["path"], "properties": {
                "path": {"type": "string"},
                "offset": {"type": "integer", "description": "1-based line to start at"},
                "limit": {"type": "integer", "description": "Number of lines"}}}),
        ),
        builtin(
            "write",
            "Atomically write a file, creating parent directories and following existing symlinks.",
            "a confirmation string",
            Target::Write,
            json!({"type": "object", "required": ["path", "content"], "properties": {
                "path": {"type": "string"}, "content": {"type": "string"}}}),
        ),
        builtin(
            "edit",
            "Apply one replacement or an ordered edits array atomically. Each old_string must match exactly once unless replace_all is set.",
            "a confirmation string",
            Target::Edit,
            json!({"type": "object", "required": ["path"], "oneOf": [
                {"required": ["old_string", "new_string"], "not": {"required": ["edits"]}},
                {"required": ["edits"], "not": {"anyOf": [{"required": ["old_string"]}, {"required": ["new_string"]}, {"required": ["replace_all"]}]}}
            ], "properties": {
                "edits": {"type": "array", "minItems": 1, "items": {"type": "object", "required": ["old_string", "new_string"],
                    "properties": {"old_string": {"type": "string"}, "new_string": {"type": "string"}, "replace_all": {"type": "boolean"}}}},
                "path": {"type": "string"}, "old_string": {"type": "string"}, "new_string": {"type": "string"},
                "replace_all": {"type": "boolean"}}}),
        ),
    ]
}

/// A failed server is retried by the first script after this long.
const RETRY_AFTER: Duration = Duration::from_secs(30);

/// One downstream server from the config, and where it is in connecting.
#[derive(Clone)]
pub struct Connection {
    name: String,
    config: Value,
    link: Link,
}

/// Where a server is in connecting. Each script calls `Registry::start_due()`, which moves due
/// servers to `Connecting`; the finished `open()` comes back as `Connected` or `Failed`.
#[derive(Clone)]
enum Link {
    /// Not tried yet. Due on the first script, which waits for it.
    New,
    /// Connected. Due again once its transport closes (the server exited); that reconnect is awaited.
    Connected(Client, Vec<rmcp::model::Tool>),
    /// Due RETRY_AFTER after `at`. Retries are not awaited, so a hung server cannot stall every script.
    Failed { error: String, at: Instant },
    /// An `open()` is running. Scripts wait for it only when `awaited`.
    Connecting { awaited: bool, last_error: Option<String> },
}

impl Link {
    /// What `describeNamespace()` shows for a server whose tools are missing.
    fn status(&self) -> String {
        match self {
            Link::New => "Not connected yet".into(),
            Link::Connected(..) => "Connected".into(),
            Link::Failed { error, .. } => format!("Failed to connect: {error}"),
            Link::Connecting { last_error: None, .. } => "Connecting".into(),
            Link::Connecting { last_error: Some(error), .. } => format!("Reconnecting; the last attempt failed: {error}"),
        }
    }
}

impl Connection {
    /// Connect, giving up after 30 seconds. The result replaces this server via `Registry::with()`.
    pub async fn open(self) -> Connection {
        let Connection { name, config, .. } = self;
        let connected = tokio::time::timeout(Duration::from_secs(30), connect(&config)).await;
        let link = match connected.unwrap_or_else(|_| Err("timed out after 30 seconds".into())) {
            Ok((client, tools)) => Link::Connected(client, tools),
            Err(error) => {
                eprintln!("batchbox: {name}: {error}");
                Link::Failed { error, at: Instant::now() }
            }
        };
        Connection { name, config, link }
    }

    fn is_due(&self) -> bool {
        match &self.link {
            Link::New => true,
            Link::Connected(client, _) => client.is_transport_closed(),
            Link::Failed { at, .. } => at.elapsed() >= RETRY_AFTER,
            Link::Connecting { .. } => false,
        }
    }

    fn is_awaited(&self) -> bool {
        matches!(self.link, Link::Connecting { awaited: true, .. })
    }

    /// This server marked as connecting, for a due one.
    fn connecting(&self) -> Connection {
        let (awaited, last_error) = match &self.link {
            Link::Failed { error, .. } => (false, Some(error.clone())),
            _ => (true, None),
        };
        Connection { link: Link::Connecting { awaited, last_error }, ..self.clone() }
    }
}

impl Registry {
    /// The built-ins plus every enabled server in `config.mcpServers` (supporting both Claude Code's
    /// `.mcp.json` and Antigravity's `mcp_config.json`), not yet connected: `start_due()` connects
    /// them, so startup does not wait on servers. Disabled entries and self-references are skipped.
    pub fn new(config: &Value) -> Registry {
        let servers = config.get("mcpServers").and_then(Value::as_object).cloned().unwrap_or_default();
        let connections = servers
            .into_iter()
            .filter(|(_, config)| config.get("disabled").and_then(Value::as_bool) != Some(true) && !is_self_server(config))
            .map(|(name, config)| Connection { name, config, link: Link::New })
            .collect();
        Registry::build(connections)
    }

    /// Names of all configured downstream servers.
    pub fn server_names(&self) -> Vec<&str> {
        self.connections.iter().map(|c| c.name.as_str()).collect()
    }

    /// Marks every due server as connecting: the registry to publish and the connections to
    /// `open()`, each to be put back with `with()`. `None` when no server is due.
    #[must_use]
    pub fn start_due(&self) -> Option<(Registry, Vec<Connection>)> {
        let due: Vec<Connection> = self.connections.iter().filter(|c| c.is_due()).cloned().collect();
        if due.is_empty() {
            return None;
        }
        let connections = self.connections.iter().map(|c| if c.is_due() { c.connecting() } else { c.clone() });
        Some((Registry::build(connections.collect()), due))
    }

    /// A new registry with `connection` in place of the server of the same name; `self` is unchanged.
    #[must_use]
    pub fn with(&self, connection: Connection) -> Registry {
        Registry::build(self.connections.iter().map(|c| if c.name == connection.name { connection.clone() } else { c.clone() }).collect())
    }

    /// A connect that scripts wait for is running.
    pub fn has_awaited_connects(&self) -> bool {
        self.connections.iter().any(Connection::is_awaited)
    }

    /// The servers scripts are waiting on, for the error when the wait uses up a script's timeout.
    pub fn awaited_servers(&self) -> Vec<&str> {
        self.connections.iter().filter(|c| c.is_awaited()).map(|c| c.name.as_str()).collect()
    }

    fn build(connections: Vec<Connection>) -> Registry {
        let mut tools = builtins();
        let mut namespaces = vec![];
        for Connection { name: server, config, link } in &connections {
            let Link::Connected(client, remote) = link else {
                namespaces.push(json!({"name": server, "description": link.status()}));
                continue;
            };
            let instructions = client.peer_info().and_then(|info| info.instructions.clone());
            namespaces.push(json!({"name": server, "instructions": instructions}));
            for tool in remote.iter().filter(|tool| tool_allowed(config, &tool.name)) {
                tools.push(Tool {
                    annotations: tool.annotations.clone(),
                    name: format!("mcp__{server}__{}", tool.name),
                    description: tool.description.as_deref().unwrap_or_default().into(),
                    schema: Value::Object((*tool.input_schema).clone()),
                    returns: MCP_RETURNS,
                    namespace: Some(server.clone()),
                    target: Target::Mcp(client.clone(), tool.name.to_string()),
                });
            }
        }
        let tools_json = tools
            .iter()
            .map(|t| json!({
                "name": t.name, "description": t.description, "schema": t.schema,
                "returns": t.returns, "namespace": t.namespace, "annotations": t.annotations,
            }))
            .collect::<Vec<_>>();
        Registry { tools_json: Value::Array(tools_json).to_string(), namespaces_json: Value::Array(namespaces).to_string(), tools, connections }
    }

    pub fn parse_args(name: &str, args: Option<&str>) -> Result<Map<String, Value>, String> {
        match args.map(serde_json::from_str::<Value>) {
            None => Ok(Map::new()),
            Some(Ok(Value::Object(args))) => Ok(args),
            Some(Ok(_)) => Err(format!("{name}() takes one object argument")),
            // Valid JSON from the script, so this is serde_json's limit of 128 levels of nesting.
            Some(Err(e)) => Err(format!("{name}() arguments could not be passed on: {e}")),
        }
    }

    pub async fn call(&self, name: &str, args: Map<String, Value>, cwd: Option<&Path>) -> Result<Value, String> {
        let tool = self.tools.iter().find(|t| t.name == name).ok_or_else(|| format!("Unknown tool \"{name}\""))?;
        match &tool.target {
            Target::Bash => bash(&args, cwd).await,
            Target::Read => read(&args, cwd).await.map(Value::String),
            Target::Write => write(&args, cwd).await.map(Value::String),
            Target::Edit => edit(&args, cwd).await.map(Value::String),
            Target::Mcp(client, remote) => {
                let mut params = CallToolRequestParams::new(remote.clone());
                params.arguments = Some(args);
                let result = client.call_tool(params).await.map_err(|e| e.to_string())?;
                serde_json::to_value(result).map_err(|e| e.to_string())
            }
        }
    }
}

/// Validation summary of an `mcpServers` config file, used by `--check`.
pub struct ConfigReport {
    pub active: Vec<String>,
    pub disabled: Vec<String>,
    pub skipped_self: Vec<String>,
    pub unsupported_sse: Vec<String>,
    pub invalid: Vec<(String, String)>,
}

/// Inspect a parsed config JSON without connecting to any downstream server.
pub fn inspect_config(config: &Value) -> Result<ConfigReport, String> {
    let mut report = ConfigReport { active: vec![], disabled: vec![], skipped_self: vec![], unsupported_sse: vec![], invalid: vec![] };
    let Some(servers_val) = config.get("mcpServers") else {
        return Ok(report);
    };
    let Some(servers) = servers_val.as_object() else {
        return Err("`mcpServers` must be a JSON object".into());
    };
    for (name, entry) in servers {
        if !entry.is_object() {
            report.invalid.push((name.clone(), "server entry must be a JSON object".into()));
            continue;
        }
        if entry.get("disabled").and_then(Value::as_bool) == Some(true) {
            report.disabled.push(name.clone());
            continue;
        }
        if is_self_server(entry) {
            report.skipped_self.push(name.clone());
            continue;
        }
        if entry.get("type").and_then(Value::as_str) == Some("sse") || entry.get("sseUrl").is_some() {
            report.unsupported_sse.push(name.clone());
            continue;
        }
        let has_url = entry.get("url").or_else(|| entry.get("serverUrl")).and_then(Value::as_str).is_some_and(|s| !s.is_empty());
        let has_cmd = entry.get("command").and_then(Value::as_str).is_some_and(|s| !s.is_empty());
        if !has_url && !has_cmd {
            report.invalid.push((name.clone(), "needs a non-empty `command` or `url`/`serverUrl`".into()));
            continue;
        }
        report.active.push(name.clone());
    }
    Ok(report)
}

/// Whether a downstream server entry points back to `batchbox` itself, so passing a client's
/// own `mcp_config.json` (which contains batchbox) cannot recurse into itself.
fn is_self_server(server: &Value) -> bool {
    if server.get("url").or_else(|| server.get("serverUrl")).is_some() {
        return false;
    }
    let Some(command) = server.get("command").and_then(Value::as_str) else { return false };
    fn basename(p: &str) -> Option<&str> {
        std::path::Path::new(p).file_name().and_then(|n| n.to_str())
    }
    if basename(command) == Some("batchbox") {
        return true;
    }
    if let (Ok(cmd_path), Ok(self_path)) = (std::fs::canonicalize(command), std::env::current_exe().and_then(std::fs::canonicalize))
        && cmd_path == self_path
    {
        return true;
    }
    server
        .get("args")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|arg| matches!(basename(arg), Some("batchbox" | "batchbox.sh")))
}

/// Apply Antigravity's `enabledTools` allowlist and `disabledTools` denylist when present.
pub(crate) fn tool_allowed(server: &Value, tool_name: &str) -> bool {
    let list = |key: &str| -> Vec<&str> {
        server.get(key).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect()
    };
    let enabled = list("enabledTools");
    if !enabled.is_empty() && !enabled.contains(&tool_name) {
        return false;
    }
    !list("disabledTools").contains(&tool_name)
}

const STDERR_TAIL_LIMIT: usize = 4096;

struct StderrCapture {
    tail: Arc<Mutex<Vec<u8>>>,
    done: tokio::sync::oneshot::Receiver<()>,
}

impl StderrCapture {
    fn spawn(mut stderr: tokio::process::ChildStderr) -> Self {
        let tail = Arc::new(Mutex::new(Vec::<u8>::new()));
        let (done_tx, done) = tokio::sync::oneshot::channel();
        let sink = tail.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            while let Ok(n @ 1..) = stderr.read(&mut buf).await {
                let mut guard = sink.lock().unwrap_or_else(PoisonError::into_inner);
                guard.extend_from_slice(&buf[..n]);
                if guard.len() > STDERR_TAIL_LIMIT {
                    let drop = guard.len() - STDERR_TAIL_LIMIT;
                    guard.drain(..drop);
                }
            }
            let _ = done_tx.send(());
        });
        Self { tail, done }
    }

    async fn annotate(self, error: String) -> String {
        let _ = tokio::time::timeout(Duration::from_millis(50), self.done).await;
        let bytes = self.tail.lock().unwrap_or_else(PoisonError::into_inner);
        let start = bytes.iter().take(4).position(|b| b & 0xC0 != 0x80).unwrap_or(0);
        let text = String::from_utf8_lossy(&bytes[start..]);
        let text = text.trim();
        if text.is_empty() { error } else { format!("{error}\nstderr:\n{text}") }
    }
}

async fn connect(server: &Value) -> Result<(Client, Vec<rmcp::model::Tool>), String> {
    let strings = |key: &str| -> Vec<(String, String)> {
        let map = server.get(key).and_then(Value::as_object);
        map.into_iter().flatten().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned()))).collect()
    };
    // The MCP spec replaced the SSE transport with streamable HTTP, and rmcp has no SSE client. Without
    // this check an SSE server would get streamable HTTP requests and fail with a confusing handshake error.
    if server.get("type").and_then(Value::as_str) == Some("sse") || server.get("sseUrl").is_some() {
        return Err("SSE servers are not supported. Most also serve streamable HTTP: use \"type\": \"http\" with that URL, often ending in /mcp".into());
    }
    let mut stderr = None;
    let client = if let Some(url) = server.get("url").or_else(|| server.get("serverUrl")).and_then(Value::as_str) {
        let headers = strings("headers")
            .into_iter()
            .map(|(k, v)| Ok((k.parse().map_err(|_| format!("bad header {k}"))?, v.parse().map_err(|_| format!("bad header value for {k}"))?)))
            .collect::<Result<_, String>>()?;
        let config = StreamableHttpClientTransportConfig::with_uri(url).custom_headers(headers);
        ().serve(StreamableHttpClientTransport::from_config(config)).await.map_err(|e| e.to_string())?
    } else {
        let command = server.get("command").and_then(Value::as_str).ok_or("needs a command or a url")?;
        let mut cmd = tokio::process::Command::new(command);
        cmd.args(server.get("args").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str));
        if let Some(cwd) = server.get("cwd").and_then(Value::as_str) {
            cmd.current_dir(cwd);
        }
        cmd.envs(strings("env"))
            .env("BATCHBOX_NESTED", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd.spawn().map_err(|e| e.to_string())?;
        let (stdin, stdout) = (child.stdin.take().ok_or("no stdin")?, child.stdout.take().ok_or("no stdout")?);
        stderr = child.stderr.take().map(StderrCapture::spawn);
        let (read, write) = tokio::io::duplex(64 * 1024);
        tokio::spawn(relay(stdout, write));
        match ().serve((Relayed { read, _child: child }, stdin)).await {
            Ok(client) => client,
            Err(e) => return Err(match stderr { Some(s) => s.annotate(e.to_string()).await, None => e.to_string() }),
        }
    };
    let tools = match client.list_all_tools().await {
        Ok(tools) => tools,
        Err(e) => return Err(match stderr { Some(s) => s.annotate(e.to_string()).await, None => e.to_string() }),
    };
    Ok((Arc::new(client), tools))
}

/// A server's stdout as rmcp reads it, through `relay`. It owns the process, so dropping the client
/// kills the server, as rmcp's own child process transport does.
struct Relayed {
    read: tokio::io::DuplexStream,
    _child: tokio::process::Child,
}

impl tokio::io::AsyncRead for Relayed {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.read).poll_read(cx, buf)
    }
}

/// rmcp drops a reply it cannot parse, and serde_json stops at 128 levels of nesting, so a tool
/// result nested deeper would leave its call waiting forever. Between a stdio server and rmcp, this
/// turns such a reply into an error for the same request.
async fn relay(stdout: tokio::process::ChildStdout, mut to_rmcp: tokio::io::DuplexStream) {
    let mut stdout = tokio::io::BufReader::new(stdout);
    let mut line = vec![];
    while stdout.read_until(b'\n', &mut line).await.is_ok_and(|n| n > 0) {
        if let Some(id) = too_deep_reply_id(&line) {
            let message = "The server's reply is nested more than 127 levels deep, past what the MCP client can parse";
            line = format!("{}\n", json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603, "message": message}})).into_bytes();
        }
        if to_rmcp.write_all(&line).await.is_err() {
            return;
        }
        line.clear();
    }
}

/// The request id of a JSON-RPC line nested deeper than serde_json parses, found with a byte scan
/// since serde_json cannot read it. rmcp sends numeric ids, so only a number is taken.
pub fn too_deep_reply_id(line: &[u8]) -> Option<u64> {
    let number = |rest: &[u8]| {
        let rest = rest.trim_ascii_start().strip_prefix(b":")?.trim_ascii_start();
        std::str::from_utf8(&rest[..rest.iter().take_while(|b| b.is_ascii_digit()).count()]).ok()?.parse().ok()
    };
    let (mut depth, mut deepest, mut in_string, mut escaped, mut id) = (0usize, 0, false, false, None);
    for (i, &byte) in line.iter().enumerate() {
        if in_string {
            match byte {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match byte {
            b'{' | b'[' => {
                depth += 1;
                deepest = deepest.max(depth);
            }
            b'}' | b']' => depth = depth.saturating_sub(1),
            b'"' => {
                in_string = true;
                if depth == 1 && id.is_none() {
                    id = line[i..].strip_prefix(b"\"id\"").and_then(number);
                }
            }
            _ => {}
        }
    }
    id.filter(|_| deepest >= 128)
}

fn str_arg<'a>(args: &'a Map<String, Value>, key: &str) -> Result<&'a str, String> {
    args.get(key).and_then(Value::as_str).ok_or_else(|| format!("missing string argument \"{key}\""))
}

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

/// Unique temp file path for spilled output, in a directory only this user can read.
pub fn temp_path(prefix: &str) -> std::io::Result<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
    let seq = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
    let dir = temp_dir(std::process::id());
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        // On a shared /tmp another user can create the path first, so reuse only our own private directory.
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let meta = std::fs::symlink_metadata(&dir)?;
            // SAFETY: geteuid has no preconditions.
            if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
                return Err(std::io::Error::other(format!("{} is not a private directory of this user", dir.display())));
            }
        }
        result => result?,
    }
    Ok(dir.join(format!("{prefix}-{nanos:x}-{seq:x}.txt")))
}

/// Create a brand-new private temp file (`O_EXCL`, mode `0600`), guaranteeing concurrent spills
/// never overwrite each other.
pub async fn create_temp(prefix: &str) -> std::io::Result<(PathBuf, tokio::fs::File)> {
    let path = temp_path(prefix)?;
    let mut opts = tokio::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let file = opts.open(&path).await?;
    Ok((path, file))
}

/// A process's directory for spilled output. The model may read those files later in the session,
/// so they are removed only when the process exits (`remove_temp`) or is found dead (`sweep_temp`).
fn temp_dir(pid: u32) -> PathBuf {
    std::env::temp_dir().join(format!("batchbox-{pid}"))
}

pub fn remove_temp() {
    let _ = std::fs::remove_dir_all(temp_dir(std::process::id()));
}

/// Remove the spill directories of processes that died without cleaning up.
pub fn sweep_temp() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|n| n.strip_prefix("batchbox-")).and_then(|p| p.parse::<u32>().ok()).filter(|&p| p > 0) else {
            continue;
        };
        let Ok(raw) = libc::pid_t::try_from(pid) else { continue };
        // SAFETY: signal 0 sends nothing; it only checks that the process exists.
        let alive = unsafe { libc::kill(raw, 0) } == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
        if !alive {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Output kept in memory; past it, the first and last half are kept and the rest spills to a file.
const BASH_OUTPUT_LIMIT: usize = 1024 * 1024;
const MAX_BASH_OUTPUT: usize = 16 * 1024 * 1024;

/// The spill file stops here, so a command that never stops printing (`yes`) cannot fill the disk.
const SPILL_LIMIT: usize = 256 * 1024 * 1024;

/// Collected bash output: all of it while small, then its head and tail plus a spill file.
#[derive(Default)]
struct Output {
    limit: usize,
    kept: Vec<u8>,
    head: Vec<u8>,
    spill: Option<(PathBuf, tokio::fs::File)>,
    spilled: usize,
}

impl Output {
    async fn push(&mut self, chunk: &[u8]) -> std::io::Result<()> {
        let half = self.limit / 2;
        self.kept.extend_from_slice(chunk);
        match &mut self.spill {
            Some((_, file)) => {
                let room = SPILL_LIMIT.saturating_sub(self.spilled).min(chunk.len());
                file.write_all(&chunk[..room]).await?;
                self.spilled += room;
            }
            None if self.kept.len() > self.limit => {
                let (path, mut file) = create_temp("batchbox-bash").await?;
                file.write_all(&self.kept).await?;
                self.spilled = self.kept.len();
                self.head = self.kept[..half].to_vec();
                self.spill = Some((path, file));
            }
            None => return Ok(()),
        }
        if self.kept.len() > self.limit {
            self.kept.drain(..self.kept.len() - self.limit.div_ceil(2));
        }
        Ok(())
    }

    /// The output text, and the spill file when it was truncated.
    async fn finish(self) -> std::io::Result<(String, Option<PathBuf>)> {
        let Some((path, mut file)) = self.spill else { return Ok((String::from_utf8_lossy(&self.kept).into_owned(), None)) };
        // Flush so the script can read the whole file as soon as the call resolves.
        file.flush().await?;
        let tail = &self.kept[self.kept.len().saturating_sub(self.limit.div_ceil(2))..];
        // Cut on character boundaries: drop a partial character at the end of the head and the start of the tail.
        let head = match std::str::from_utf8(&self.head) {
            Err(e) if e.error_len().is_none() => &self.head[..e.valid_up_to()],
            _ => &self.head[..],
        };
        let tail = &tail[tail.iter().take(4).position(|b| b & 0xC0 != 0x80).unwrap_or(tail.len().min(4))..];
        let note = if self.spilled >= SPILL_LIMIT { "output truncated; the full output file stops at 256 MiB" } else { "output truncated" };
        let text = format!("{}\n[... {note} ...]\n{}", String::from_utf8_lossy(head), String::from_utf8_lossy(tail));
        Ok((text, Some(path)))
    }
}

/// Convert a `file://` MCP root URI into a local path, decoding percent-escaped UTF-8 bytes.
pub fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let encoded = rest.strip_prefix("localhost").filter(|s| s.starts_with('/')).unwrap_or(rest);
    if !encoded.starts_with('/') {
        return None;
    }
    let bytes = encoded.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = ((bytes[i + 1] as char).to_digit(16), (bytes[i + 2] as char).to_digit(16))
        {
            out.push((hi as u8) << 4 | lo as u8);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok().map(PathBuf::from)
}

fn resolve_path(cwd: Option<&Path>, path: &str) -> PathBuf {
    let p = Path::new(path);
    if p.is_absolute() {
        p.to_path_buf()
    } else if let Some(dir) = cwd {
        dir.join(p)
    } else {
        p.to_path_buf()
    }
}

async fn bash(args: &Map<String, Value>, cwd: Option<&Path>) -> Result<Value, String> {
    let command = str_arg(args, "command")?;
    let limit = positive_int_arg(args, "max_output_bytes")?.unwrap_or(BASH_OUTPUT_LIMIT);
    if limit > MAX_BASH_OUTPUT {
        return Err(format!("max_output_bytes must be at most {MAX_BASH_OUTPUT} (16 MiB)"));
    }
    let run_dir = match args.get("cwd") {
        None | Some(Value::Null) => cwd.map(Path::to_path_buf),
        Some(Value::String(dir)) if !dir.is_empty() => Some(resolve_path(cwd, dir)),
        Some(_) => return Err("cwd must be a non-empty string".into()),
    };
    let timeout = match args.get("timeout") {
        None | Some(Value::Null) => None,
        Some(t) => Some(
            t.as_f64()
                .and_then(|t| Duration::try_from_secs_f64(t).ok())
                .filter(|t| !t.is_zero())
                .ok_or("timeout must be a positive number of seconds")?,
        ),
    };
    let started = Instant::now();
    let mut cmd = tokio::process::Command::new("bash");
    cmd.arg("-c").arg(format!("exec 2>&1; {command}")).stdin(Stdio::null()).stdout(Stdio::piped()).process_group(0).kill_on_drop(true);
    if let Some(ref dir) = run_dir {
        cmd.current_dir(dir);
    }
    let mut child = cmd.spawn().map_err(|e| match &run_dir {
        Some(dir) => format!("failed to start bash in {}: {e}", dir.display()),
        None => format!("failed to start bash: {e}"),
    })?;
    let mut group = KillGroup(child.id());
    let mut stdout = child.stdout.take().ok_or("no stdout")?;
    let run = async {
        let mut output = Output { limit, ..Output::default() };
        let mut buf = vec![0u8; 64 * 1024];
        let status = loop {
            tokio::select! {
                read = stdout.read(&mut buf) => match read.map_err(|e| e.to_string())? {
                    0 => break child.wait().await,
                    n => output.push(&buf[..n]).await.map_err(|e| e.to_string())?,
                },
                status = child.wait() => {
                    // Background jobs can keep stdout open after bash exits: keep draining while
                    // bytes arrive (up to a 100 ms idle gap, capped at 5 s total so a noisy
                    // background job cannot hold the call open forever).
                    let max_drain = tokio::time::Instant::now() + Duration::from_secs(5);
                    loop {
                        let remaining = max_drain.saturating_duration_since(tokio::time::Instant::now());
                        if remaining.is_zero() {
                            break;
                        }
                        let wait = remaining.min(Duration::from_millis(100));
                        match tokio::time::timeout(wait, stdout.read(&mut buf)).await {
                            Ok(Ok(n @ 1..)) => output.push(&buf[..n]).await.map_err(|e| e.to_string())?,
                            _ => break,
                        }
                    }
                    break status;
                }
            }
        }
        .map_err(|e| e.to_string())?;
        // Finished on its own: background jobs it started keep running, like in a shell.
        group.0 = None;
        let (output, spill) = output.finish().await.map_err(|e| e.to_string())?;
        Ok::<_, String>(json!({
            "output": output,
            "truncated": spill.is_some(),
            "full_output_path": spill,
            "exit_code": status.code(),
            "wall_time_seconds": started.elapsed().as_secs_f64(),
        }))
    };
    match timeout {
        Some(t) => tokio::time::timeout(t, run).await.map_err(|_| format!("Command timed out after {} seconds", t.as_secs_f64()))?,
        None => run.await,
    }
}

/// Kills the command's whole process group when a cancelled or timed-out call drops it.
struct KillGroup(Option<u32>);

impl Drop for KillGroup {
    fn drop(&mut self) {
        if let Some(pgid) = self.0.and_then(|pid| libc::pid_t::try_from(pid).ok()) {
            // SAFETY: killpg only sends a signal; the group is the one bash leads.
            unsafe { libc::killpg(pgid, libc::SIGKILL) };
        }
    }
}

/// Past this, a file or returned slice would not fit in the script's heap anyway.
const READ_LIMIT: usize = 64 * 1024 * 1024;

/// A UTF-8 file's text, for whole-file `read` and `edit`. Regular files only: a device like
/// /dev/zero never ends and a FIFO can block forever, and a started read cannot be cancelled, so
/// either would hold the server's memory or a thread past the script.
async fn read_text(path: &str, cwd: Option<&Path>) -> Result<String, String> {
    read_resolved(path, &resolve_path(cwd, path)).await
}

async fn read_resolved(path: &str, resolved: &Path) -> Result<String, String> {
    let meta = tokio::fs::metadata(resolved).await.map_err(|e| format!("{path}: {e}"))?;
    if !meta.is_file() {
        return Err(format!("{path} is not a regular file; use bash for directories, devices, and pipes"));
    }
    if meta.len() > READ_LIMIT as u64 {
        return Err(format!("{path} is {} bytes, past the 64 MiB limit; pass offset/limit or use bash (head, sed, grep) on large files", meta.len()));
    }
    tokio::fs::read_to_string(resolved).await.map_err(|e| match e.kind() {
        std::io::ErrorKind::InvalidData => format!("{path} is not UTF-8 text; use bash (base64, xxd) for binary files"),
        _ => format!("{path}: {e}"),
    })
}

fn positive_int_arg(args: &Map<String, Value>, key: &str) -> Result<Option<usize>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let n = v.as_u64().filter(|&n| n >= 1).ok_or_else(|| format!("{key} must be a positive integer"))?;
            Ok(Some(usize::try_from(n).unwrap_or(usize::MAX)))
        }
    }
}

/// Stream a line slice from a regular file without loading the whole file into memory, so large
/// bash spill files (up to 256 MiB) can be paginated with `offset`/`limit`.
async fn read_slice(path: &str, cwd: Option<&Path>, offset: usize, limit: Option<usize>) -> Result<String, String> {
    let resolved = resolve_path(cwd, path);
    let meta = tokio::fs::metadata(&resolved).await.map_err(|e| format!("{path}: {e}"))?;
    if !meta.is_file() {
        return Err(format!("{path} is not a regular file; use bash for directories, devices, and pipes"));
    }
    let file = tokio::fs::File::open(&resolved).await.map_err(|e| format!("{path}: {e}"))?;
    let mut reader = tokio::io::BufReader::with_capacity(64 * 1024, file);
    let mut to_skip = offset - 1;
    while to_skip > 0 {
        let buf = reader.fill_buf().await.map_err(|e| format!("{path}: {e}"))?;
        if buf.is_empty() {
            return Ok(String::new());
        }
        let mut consumed = 0;
        for (i, &b) in buf.iter().enumerate() {
            if b == b'\n' {
                to_skip -= 1;
                consumed = i + 1;
                if to_skip == 0 {
                    break;
                }
            }
        }
        if to_skip > 0 {
            consumed = buf.len();
        }
        reader.consume(consumed);
    }

    let mut remaining = limit.unwrap_or(usize::MAX);
    let mut out = Vec::new();
    while remaining > 0 {
        let buf = reader.fill_buf().await.map_err(|e| format!("{path}: {e}"))?;
        if buf.is_empty() {
            break;
        }
        let mut take_bytes = buf.len();
        for (i, &b) in buf.iter().enumerate() {
            if b == b'\n' {
                remaining -= 1;
                if remaining == 0 {
                    take_bytes = i + 1;
                    break;
                }
            }
        }
        if out.len() + take_bytes > READ_LIMIT {
            return Err(format!("{path}: requested slice exceeds the 64 MiB limit; use a smaller limit or bash (head, sed, grep)"));
        }
        out.extend_from_slice(&buf[..take_bytes]);
        reader.consume(take_bytes);
    }
    String::from_utf8(out).map_err(|_| format!("{path} is not UTF-8 text; use bash (base64, xxd) for binary files"))
}

async fn read(args: &Map<String, Value>, cwd: Option<&Path>) -> Result<String, String> {
    let path = str_arg(args, "path")?;
    let offset = positive_int_arg(args, "offset")?;
    let limit = positive_int_arg(args, "limit")?;
    if offset.is_none() && limit.is_none() {
        return read_text(path, cwd).await;
    }
    read_slice(path, cwd, offset.unwrap_or(1), limit).await
}

async fn write(args: &Map<String, Value>, cwd: Option<&Path>) -> Result<String, String> {
    let (path, content) = (str_arg(args, "path")?, str_arg(args, "content")?);
    let resolved = resolve_path(cwd, path);
    if let Some(parent) = resolved.parent().filter(|p| !p.as_os_str().is_empty()) {
        tokio::fs::create_dir_all(parent).await.map_err(|e| format!("{path}: {e}"))?;
    }
    let (target, perms) = match tokio::fs::symlink_metadata(&resolved).await {
        Ok(_) => {
            let (target, perms) = existing_target(&resolved).await.map_err(|e| format!("{path}: {e}"))?;
            (target, Some(perms))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (resolved, None),
        Err(e) => return Err(format!("{path}: {e}")),
    };
    atomic_write(&target, content.as_bytes(), perms).await.map_err(|e| format!("{path}: {e}"))?;
    Ok(format!("Wrote {} bytes to {path}", content.len()))
}

/// Resolve before reading so a later link change cannot redirect the commit.
/// Rename only checks the directory, so check write access without truncating.
async fn existing_target(path: &Path) -> std::io::Result<(PathBuf, std::fs::Permissions)> {
    let target = tokio::fs::canonicalize(path).await?;
    let meta = tokio::fs::metadata(&target).await?;
    if !meta.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    tokio::fs::OpenOptions::new().write(true).open(&target).await?;
    Ok((target, meta.permissions()))
}

fn apply_edit(text: &mut String, args: &Map<String, Value>, path: &str) -> Result<usize, String> {
    let (old, new) = (str_arg(args, "old_string")?, str_arg(args, "new_string")?);
    let replace_all = match args.get("replace_all") {
        None => false,
        Some(value) => value.as_bool().ok_or("replace_all must be a boolean")?,
    };
    if old.is_empty() {
        return Err("old_string must not be empty".into());
    }
    let count = text.matches(old).count();
    match count {
        0 => return Err(format!("old_string not found in {path}")),
        n if n > 1 && !replace_all => return Err(format!("old_string matches {n} times in {path}; add context or set replace_all")),
        _ => {}
    }
    // A short replace_all can otherwise expand exponentially across a batch.
    let size = (text.len() - count * old.len()).saturating_add(count.saturating_mul(new.len()));
    if size > READ_LIMIT {
        return Err("edited text would exceed 64 MiB".into());
    }
    *text = text.replace(old, new);
    Ok(count)
}

async fn edit(args: &Map<String, Value>, cwd: Option<&Path>) -> Result<String, String> {
    let path = str_arg(args, "path")?;
    let edits = match args.get("edits") {
        None => None,
        Some(_) if ["old_string", "new_string", "replace_all"].iter().any(|key| args.contains_key(*key)) => {
            return Err("edits cannot be combined with old_string, new_string or replace_all".into());
        }
        Some(Value::Array(items)) if !items.is_empty() => Some(items),
        Some(_) => return Err("edits must be a non-empty array".into()),
    };
    let (target, perms) = existing_target(&resolve_path(cwd, path)).await.map_err(|e| format!("{path}: {e}"))?;
    let mut updated = read_resolved(path, &target).await?;
    let mut count = 0;
    if let Some(items) = edits {
        let mut errors = vec![];
        for (index, item) in items.iter().enumerate() {
            let result = item.as_object().ok_or_else(|| "expected an object".to_owned())
                .and_then(|entry| apply_edit(&mut updated, entry, path));
            match result {
                Ok(n) => count += n,
                Err(reason) => errors.push(format!("edits[{index}]: {reason}")),
            }
        }
        if !errors.is_empty() {
            return Err(errors.join("\n"));
        }
    } else {
        count = apply_edit(&mut updated, args, path)?;
    }
    atomic_write(&target, updated.as_bytes(), Some(perms)).await.map_err(|e| format!("{path}: {e}"))?;
    Ok(format!("Edited {path} ({count} replacement{})", if count == 1 { "" } else { "s" }))
}

/// Own the temporary name from exclusive creation until rename. Both operations run
/// with the guard on the blocking thread, even if the awaiting task is cancelled.
struct PendingFile(Option<PathBuf>);

impl PendingFile {
    async fn create(target: &Path, mode: u32) -> std::io::Result<(Self, tokio::fs::File)> {
        use std::os::unix::fs::OpenOptionsExt;
        let parent = target.parent().unwrap_or_else(|| Path::new("."));
        let seq = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(".batchbox-edit-{}-{seq:x}.tmp", std::process::id()));
        tokio::task::spawn_blocking(move || {
            let file = std::fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(&tmp)?;
            Ok((Self(Some(tmp)), tokio::fs::File::from_std(file)))
        }).await?
    }

    async fn commit(mut self, target: PathBuf) -> std::io::Result<()> {
        tokio::task::spawn_blocking(move || {
            std::fs::rename(self.0.as_ref().expect("pending file should own its temporary path"), target)?;
            self.0 = None;
            drop(self);
            Ok(())
        }).await?
    }
}

impl Drop for PendingFile {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

async fn atomic_write(target: &Path, bytes: &[u8], perms: Option<std::fs::Permissions>) -> std::io::Result<()> {
    // New files use normal creation permissions subject to umask.
    let mode = if perms.is_some() { 0o600 } else { 0o666 };
    let (pending, mut file) = PendingFile::create(target, mode).await?;
    file.write_all(bytes).await?;
    file.flush().await?;
    if let Some(perms) = perms {
        file.set_permissions(perms).await?;
    }
    drop(file);
    pending.commit(target.to_owned()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancelling_a_staged_write_removes_only_its_temp_file() {
        let dir = std::env::temp_dir().join(format!("batchbox-cancel-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let target = dir.join("original");
        std::fs::write(&target, "original").unwrap();
        let (ready, staged) = tokio::sync::oneshot::channel();
        let task = tokio::spawn({
            let target = target.clone();
            async move {
                let (_pending, mut file) = PendingFile::create(&target, 0o600).await.unwrap();
                file.write_all(b"partial").await.unwrap();
                ready.send(()).unwrap();
                std::future::pending::<()>().await;
            }
        });
        staged.await.unwrap();
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "original");
        assert!(atomic_write(&dir.join("original"), b"done", None).await.is_ok());
        let folder = dir.join("folder");
        std::fs::create_dir(&folder).unwrap();
        assert!(atomic_write(&folder, b"bad", None).await.is_err());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
