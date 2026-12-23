# <img src="assets/batchbox-mark.png" alt="" width="40" align="top"> batchbox

An MCP server that lets your coding agent run tools in parallel and filter their output in one call.

![The agent calls batchbox once. Shell commands, file reads and MCP calls run in parallel. One filtered result goes back to the agent.](assets/batchbox-explainer.svg)

The `batchbox` tool runs JavaScript in a fresh QuickJS sandbox. [Watch the demo and try the interactive example](https://jeecabs.github.io/batchbox/), or see the [full script](#example) below.

## Install

Prebuilt macOS and Linux binaries (`arm64`, `x86_64`) are published on [GitHub Releases](https://github.com/Jeecabs/batchbox/releases):

```sh
curl -fsSL https://github.com/Jeecabs/batchbox/releases/latest/download/install.sh | sh
```

Or build from [crates.io](https://crates.io/crates/batchbox) with Rust 1.98+ on macOS or Linux:

```sh
cargo install batchbox
```

Check the executable your shell finds:

```sh
command -v batchbox
batchbox --version
batchbox --check
```

## Updates and rollback

Repeat the command you originally used to update. Your MCP configuration stays in place.

**Cargo** installs to `~/.cargo/bin` by default. Run `cargo install batchbox` to update or `cargo install batchbox --version 0.2.0` to select a specific published version.

**The prebuilt installer** checks the archive checksum and runs the new binary before replacing `~/.local/bin/batchbox`. A failed download or incompatible binary leaves your current copy intact.

To pin a version or roll back, set `BATCHBOX_VERSION` on the shell running the installer. If you used a custom directory, pass the same `BATCHBOX_INSTALL_DIR` each time.

```sh
curl -fsSL https://github.com/Jeecabs/batchbox/releases/latest/download/install.sh | BATCHBOX_VERSION=v0.1.0 sh
```

Check `command -v batchbox` against your agent’s configured executable, especially if you have multiple copies. Restart the Batchbox MCP server or reopen the agent. Running sessions keep the old version until they restart.

## Setup

Add `batchbox` to your agent’s `mcpServers` config. Omit `args` if you only need shell and file tools.

```json
{
  "mcpServers": {
    "batchbox": {
      "command": "batchbox",
      "args": ["/path/to/servers.json"]
    }
  }
}
```

To connect other MCP servers, add their `mcpServers` entries to `servers.json`. Validate the file with `batchbox --check /path/to/servers.json`. Pass its path in `args` or set `BATCHBOX_MCP_CONFIG`. Servers connect when the first script runs. Your agent can find their tools with `searchTools()`.

| Transport | Settings |
| --- | --- |
| stdio | `command`, `args`, `env`, `cwd` |
| Streamable HTTP | `url`, `headers` |

Both support `${VAR}` and `${VAR:-default}` expansion. Use `disabled` to skip a server or `enabledTools` and `disabledTools` to filter its tools.

Claude Code normally hides MCP tools until the model searches for them. Batchbox asks to stay in view, which uses about 1,300 tokens of context per session.

For Antigravity, see the bundled plugin in [antigravity-plugin/](antigravity-plugin/README.md).

## Example

Find the five longest Rust files in a Git repository.

```js
// @options: {"max_output_tokens": 2000}
const { output } = await tools.bash({
  command: "git ls-files -z '*.rs'",
});
const paths = output
  .split("\0")
  .filter(Boolean);

async function countLines(path) {
  const file = await tools.read({ path });
  const lines = file.split("\n");
  if (lines.at(-1) === "") lines.pop();
  return { path, lines: lines.length };
}

const files = await Promise.all(
  paths.map(countLines)
);
return files
  .sort((a, b) => b.lines - a.lines)
  .slice(0, 5);
```

## Reference

Scripts run as an async function body (top-level `await` and `return` work) with an optional first-line directive `// @options: {"max_output_tokens": 2000, "timeout_ms": 60000}` (default budget: `10000` or `BATCHBOX_DEFAULT_MAX_OUTPUT_TOKENS`; longer output spills to a private temp file).

| API | Purpose |
| --- | --- |
| `tools.bash({ command, cwd?, timeout?, max_output_bytes? })` | Returns `{ output, truncated, full_output_path?, exit_code, wall_time_seconds }`. Check `truncated` before parsing. The default is 1 MiB, adjustable up to 16 MiB. |
| `tools.read({ path, offset?, limit? })` | Read file text; `offset`/`limit` stream line-by-line for spill pagination. |
| `tools.write({ path, content })` | Atomically creates or replaces a file, creating parent directories. Follows existing symlinks and preserves file permissions. Dangling links are rejected. |
| `tools.edit({ path, old_string, new_string, replace_all? })` | Atomic string replacement preserving permissions and symlinks. |
| `tools.edit({ path, edits: [{ old_string, new_string, replace_all? }, ...] })` | Applies replacements in order in memory (64 MiB maximum). Writes once if all succeed, otherwise reports failing indices. |
| `tools.mcp__<server>__<tool>(args)` | Call a downstream MCP tool. |
| `text(v)`, `console.log(...)`, `return v`, `image(v)`, `exit()` | Emit text, JSON, or images; end script early. |
| `store(key, value)`, `load(key)` | Session-scoped JSON state with optimistic concurrency. |
| `ALL_TOOLS`, `searchTools(q, opts?)`, `describeTool(name)`, `describeNamespace(name)` | BM25 discovery and schema inspection for configured tools. |

Hosts see one MCP tool, `batchbox`. Its annotations warn that scripts can change or destroy data, have additional effects on retry and interact with external services. Scripts can inspect each helper’s hints through `ALL_TOOLS`, `searchTools()` or `describeTool()`. Downstream servers may omit hints or supply inaccurate ones.

When a script runs, its result carries `batchbox/stats` in `_meta` for the host to show: `{ calls, failed, readBytes }`. `readBytes` is the text the calls gave the script, not counting images. Don’t read it as context saved: without Batchbox, an agent would have filtered some of that text itself. These are counts and sizes only, never commands, paths or output, and Batchbox sends them nowhere else.

A host that wants to show what ran can send `"batchbox/calls": true` in the request’s `_meta`. The result then also carries `batchbox/calls`, the script’s first 200 calls: `{ tool, status, target?, ms? }`. `status` is `ok`, `error` or `cancelled`, and `target` is the file’s path or the start of the command, up to 200 bytes. These can hold private details, so Batchbox lists them only for a host that asks, and never in the text the agent reads.

**Sandbox & security:** fresh QuickJS VM per call (`256 MB` heap, `64 MiB` output cap, no Node APIs, direct disk, sockets, or timers). Approving `batchbox` approves everything its scripts call via `tools.*`; allow it only where you trust shell and file access. See [SECURITY.md](SECURITY.md).

## Development

```sh
cargo clippy --all-targets -- -D warnings
cargo test
```
