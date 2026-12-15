---
name: batchbox
description: >-
  Write effective JavaScript orchestration scripts for the batchbox MCP tool.
  Use when batching parallel tool calls, filtering large command or file outputs,
  persisting small state across turns, or wiring downstream MCP servers into batchbox.
---

# Batchbox Playbook

Use `batchbox` (`mcp_batchbox_js_batchbox`) to collapse multi-step tool chains into one turn and keep raw intermediate data out of context.

## Patterns

### 1. Parallel fan-out with partial-failure resilience

Use `Promise.allSettled` so one bad file or failing command does not discard the rest:

```js
// @options: {"max_output_tokens": 2000, "timeout_ms": 60000}
const list = (await tools.bash({ command: "git ls-files '*.ts' '*.rs'" })).output.trim().split("\n").filter(Boolean);
const results = await Promise.allSettled(
  list.slice(0, 50).map(async (path) => ({
    path,
    lines: (await tools.read({ path })).split("\n").length,
  }))
);
const ok = results.filter((r) => r.status === "fulfilled").map((r) => r.value);
const failed = results.filter((r) => r.status === "rejected").map((r) => r.reason.message);
return { top: ok.sort((a, b) => b.lines - a.lines).slice(0, 10), failed };
```

### 2. Discover and call downstream MCP servers

Downstream servers configured via `BATCHBOX_MCP_CONFIG` or `${PLUGIN_DATA}/servers.json` are exposed as `tools.mcp__<server>__<tool>`:

```js
const matches = await searchTools("database tables");
const detail = matches[0] ? await describeTool(matches[0].name) : null;
return { matches, detail };
```

Use `describeNamespace(server)` to inspect a server's connection status, instructions, and tools, or `ALL_TOOLS` for the full list.

### 3. Persist small state across calls

`store(key, value)` and `load(key)` persist JSON values for the life of the session. Passing `undefined` deletes a key. Writes commit only when the script succeeds and no loaded key was modified concurrently by another script.

### 4. Stay within memory and output limits

- Each run has a 256 MB VM heap and a 64 MiB output cap.
- Top-level variables stay live until the script finishes. Build large temporary structures inside a helper function so QuickJS can collect them once summarized.
- For `tools.bash`, check `res.truncated` before `JSON.parse(res.output)`. Set `max_output_bytes` to raise the 1 MiB default up to 16 MiB. Truncated output keeps the start and end. The spill file contains up to the first 256 MiB. Use `await tools.read({ path: res.full_output_path })` for files up to 64 MiB or page by line with `offset` and `limit`.

## Configuring downstream MCP servers

To expose other MCP servers inside `batchbox` without modifying the plugin directory:

1. Create a standard `mcpServers` JSON file (supporting `command`/`args`/`env`/`cwd`, `url`/`serverUrl`/`headers`, `disabled`, `enabledTools`, and `disabledTools`).
2. Save it to `~/.gemini/antigravity-cli/plugin_data/batchbox/servers.json` (or set `BATCHBOX_MCP_CONFIG=/path/to/servers.json` in your shell).
3. Restart the `batchbox_js` server from `/mcp`.
