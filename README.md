# codemode-mcp

<p align="center">
  <img src="assets/tabby-conductor.png" alt="Tabby cat conductor orchestrating code and developer tools" width="280">
</p>

An MCP server for Claude Code and Google Antigravity (`agy`) with one tool, `codemode`. The model writes a JavaScript script that calls tools, and only the script's output comes back. A script can run calls in parallel, chain them, and filter large results before the model sees them.

Scripts run in a QuickJS sandbox with no Node APIs, file system, network, or timers. They reach the outside world through built-in tools (`bash`, `read`, `write`, `edit`) and through any MCP servers you point it at.

New to the idea? [Watch the explainer](assets/explainer.mp4).

## Install

```sh
cargo install --path .
```

Requires Rust 1.98 or newer, on macOS or Linux.

## Use

### Claude Code

```sh
claude mcp add codemode -- codemode-mcp
```

To let scripts call other MCP servers, pass a config file (or set `CODEMODE_MCP_CONFIG`):

```sh
claude mcp add codemode -- codemode-mcp ~/.config/codemode/servers.json
```

### Google Antigravity (`agy` CLI, App, IDE)

Install the bundled Antigravity plugin (eager-loads `codemode` so it avoids lazy-loading round trips, sets `CODEMODE_DEFAULT_MAX_OUTPUT_TOKENS=2500` below `agy`'s tool-output truncation threshold, sets a 600-second timeout, and includes an always-on routing rule plus the `/codemode` skill):

```sh
agy plugin install ./antigravity-plugin
agy plugin list
```

To configure downstream MCP servers with the plugin, save an `mcpServers` JSON file at `~/.gemini/antigravity-cli/plugin_data/codemode/servers.json` (or set `CODEMODE_MCP_CONFIG`).

To register the MCP server directly without the plugin instead, add it to `~/.gemini/config/mcp_config.json` with `eager: true` and an increased timeout:

```json
{
  "mcpServers": {
    "codemode": {
      "command": "codemode-mcp",
      "timeoutSeconds": 600,
      "tools": {
        "codemode": { "eager": true }
      }
    }
  }
}
```

### Downstream MCP servers

Both Claude Code `.mcp.json` and Antigravity `mcp_config.json` shapes are supported:

```json
{
  "mcpServers": {
    "github": { "command": "github-mcp-server", "args": ["stdio"], "env": { "GITHUB_TOKEN": "..." } },
    "docs": { "type": "http", "url": "https://example.com/mcp", "headers": { "Authorization": "Bearer ..." } }
  }
}
```

Servers use stdio (`command`, optional `args`, `env`, `cwd`) or streamable HTTP (`url` or `serverUrl`, optional `headers`); the older SSE transport (`"type": "sse"` or `sseUrl`) is not supported. Entries with `"disabled": true` or pointing back to `codemode-mcp` itself are skipped, and `enabledTools` / `disabledTools` filters are applied when present. Strings in the config expand `${VAR}` and `${VAR:-default}` from the environment, as in `.mcp.json`.

Servers connect on the first script, so the host client starts without waiting on them; that script waits for them, within its `timeout_ms`. A server that fails to connect shows up in `describeNamespace(name)` with the error and is retried in the background 30 seconds later, so a broken server never holds up a script. A server that exits reconnects on the next script.

Then ask the agent to use codemode, or let it pick the tool when a task needs several calls:

```js
// @options: {"max_output_tokens": 2000}
const files = (await tools.bash({ command: "git ls-files '*.rs'" })).output.trim().split("\n");
const sizes = await Promise.all(files.map(async (path) => ({ path, lines: (await tools.read({ path })).split("\n").length })));
return sizes.sort((a, b) => b.lines - a.lines).slice(0, 5);
```

### Permissions

Approving `codemode` approves everything its scripts do. Nested `bash`, `write`, and `edit` calls do not go through Claude Code's or Antigravity's permission rules or terminal sandbox, so allow the tool (`mcp(codemode_js/codemode)` for the Antigravity plugin) only where you would allow those.

## Reference

### Scripts

The input is raw JavaScript, run as the body of an async function: top-level `await` and `return` work. It may start with an options line:

```js
// @options: {"max_output_tokens": 2000, "timeout_ms": 60000}
```

| Option | Default | Meaning |
| --- | --- | --- |
| `max_output_tokens` | 10000 (or `CODEMODE_DEFAULT_MAX_OUTPUT_TOKENS`) | Output budget. Longer output keeps its start and end, and the full text (with single-line JSON pretty-printed) is saved to a temp file whose path is in the result. Temp files last until the server exits. |
| `timeout_ms` | none | Hard deadline for the whole call, including any wait for servers to connect. |

The result starts with `Script completed` or `Script failed`, the wall time, and the output. A failed script keeps its partial output, then `Script error:`, the error, and the tool calls made before the failure. Calls still running when a script ends are cancelled: bash commands are killed with their child processes, while a file write or MCP call already under way may still take effect.

### Globals

| Global | Purpose |
| --- | --- |
| `tools.<name>(args)` | Call a tool. Names that are not valid identifiers have those characters replaced with `_`. |
| `text(value)`, `console.log(...)`, `return value` | Add text to the output. Non-strings are added as JSON. |
| `image(value)` | Add a PNG, JPEG, GIF, or WebP image from a base64 `data:` URL, `{ image_url }`, or an MCP image block. |
| `exit()` | End the script successfully. |
| `store(key, value)`, `load(key)` | Keep small JSON values across scripts for the life of the Claude Code session. Writes are kept only when the script succeeds and no key it loaded was changed by another script while it ran. |
| `ALL_TOOLS` | Every callable tool as `{ name, description }`. |
| `searchTools(query, { limit?, namespace? })` | Rank tools by relevance (BM25). |
| `describeTool(name)` | A tool's description, input schema, and result shape. |
| `describeNamespace(name)` | An MCP server's instructions and tools. |

### Tools

| Tool | Resolves to |
| --- | --- |
| `bash({ command, cwd?, timeout? })` | `{ output, truncated, full_output_path?, exit_code, wall_time_seconds }`, also for non-zero exits. stderr is merged into stdout. Output past 1 MiB keeps its first and last 512 KiB, and `full_output_path` holds the first 256 MiB. |
| `read({ path, offset?, limit? })` | The text of a regular file. `offset` is a 1-based line, `limit` a line count; when either is set, the file is streamed line-by-line so large spill files can be paginated. |
| `write({ path, content })` | A confirmation. Creates parent directories. |
| `edit({ path, old_string, new_string, replace_all? })` | A confirmation. `old_string` must match once unless `replace_all` is set. |
| `mcp__<server>__<tool>(args)` | The MCP `CallToolResult`, including `isError`. |

A call that fails or gets bad arguments rejects with an `Error`. Use `Promise.allSettled()` to keep the results that succeed.

### Limits

Each script gets a fresh VM with a 256 MB heap; running out throws `InternalError: out of memory`. Values declared in a top-level block stay alive until the script returns, so build large temporary data inside a function. Output is held outside the heap and capped at 64 MiB; past it, printing throws a `RangeError`. A script that waits on a promise that can never settle fails immediately, since nothing can resume it.

## Contributing

```sh
cargo clippy --all-targets
cargo test
```

Tests cover behavior the compiler cannot check: the options line, config expansion, output truncation and limits, stalled, timed-out, and out-of-memory scripts, store writes and conflicts, call concurrency and cancellation, replies too deep to parse, and when scripts wait on server connects. Keep new tests to that kind of edge case.
