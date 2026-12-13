# batchbox

<p align="center">
  <img src="assets/batchbox-mark.png" alt="batchbox mark" width="128">
</p>

Single-tool QuickJS MCP server for any MCP-compatible coding agent. Batch tool calls in parallel, filter raw output inside a fresh sandbox, and return only the answer.

- **Parallel:** run shell, file, and MCP calls together in one script instead of stalling one turn at a time.
- **Filtered:** parse, grep, and summarise inside a sealed QuickJS VM so noisy output stays out of context.
- **On demand:** put downstream stdio or streamable HTTP MCP servers behind one tool and discover them with `searchTools()`.

![One agent call into batchbox fans out to shell, files and MCP servers in parallel, filters the noise, and returns one answer](assets/batchbox-explainer.jpg)

## Install

Prebuilt macOS and Linux binaries (`arm64`, `x86_64`) are published on [GitHub Releases](https://github.com/Jeecabs/batchbox/releases):

```sh
curl -fsSL https://github.com/Jeecabs/batchbox/releases/latest/download/install.sh | sh
```

Or via `cargo-binstall` or source (Rust 1.98+):

```sh
cargo binstall batchbox
# or: cargo install --git https://github.com/Jeecabs/batchbox
```

Check your install and optional downstream server config:

```sh
batchbox --version
batchbox --check ~/.config/batchbox/servers.json
```

## Setup

Add `batchbox` to your agent's `mcpServers` config (pass a downstream `servers.json` path or set `BATCHBOX_MCP_CONFIG`):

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

Downstream `servers.json` uses standard `mcpServers` entries (stdio `command`/`args`/`env`/`cwd` or streamable HTTP `url`/`headers`, with `${VAR}` / `${VAR:-default}` expansion, `disabled`, and `enabledTools`/`disabledTools` filters). Servers connect lazily on the first script.

For Antigravity, see the bundled plugin in [antigravity-plugin/](antigravity-plugin/README.md).

## Example

```js
// @options: {"max_output_tokens": 2000}
const files = (await tools.bash({ command: "git ls-files '*.rs'" })).output.trim().split("\n");
const sizes = await Promise.all(files.map(async (path) => ({ path, lines: (await tools.read({ path })).split("\n").length })));
return sizes.sort((a, b) => b.lines - a.lines).slice(0, 5);
```

## Reference

Scripts run as an async function body (top-level `await` and `return` work) with an optional first-line directive `// @options: {"max_output_tokens": 2000, "timeout_ms": 60000}` (default budget: `10000` or `BATCHBOX_DEFAULT_MAX_OUTPUT_TOKENS`; longer output spills to a private temp file).

| API | Purpose |
| --- | --- |
| `tools.bash({ command, cwd?, timeout? })` | Run shell command; returns `{ output, truncated, full_output_path?, exit_code, wall_time_seconds }`. |
| `tools.read({ path, offset?, limit? })` | Read file text; `offset`/`limit` stream line-by-line for spill pagination. |
| `tools.write({ path, content })` | Write file, creating parent directories. |
| `tools.edit({ path, old_string, new_string, replace_all? })` | Atomic string replacement preserving permissions and symlinks. |
| `tools.mcp__<server>__<tool>(args)` | Call a downstream MCP tool. |
| `text(v)`, `console.log(...)`, `return v`, `image(v)`, `exit()` | Emit text, JSON, or images; end script early. |
| `store(key, value)`, `load(key)` | Session-scoped JSON state with optimistic concurrency. |
| `ALL_TOOLS`, `searchTools(q, opts?)`, `describeTool(name)`, `describeNamespace(name)` | BM25 discovery and schema inspection for configured tools. |

**Sandbox & security:** fresh QuickJS VM per call (`256 MB` heap, `64 MiB` output cap, no Node APIs, direct disk, sockets, or timers). Approving `batchbox` approves everything its scripts call via `tools.*`; allow it only where you trust shell and file access. See [SECURITY.md](SECURITY.md).

## Development

```sh
cargo clippy --all-targets -- -D warnings
cargo test
```
