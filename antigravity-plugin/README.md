# Codemode for Antigravity

Runs sandboxed JavaScript scripts in a QuickJS VM via `codemode-mcp` so Antigravity can batch, parallelize, and filter tool and MCP calls in a single turn.

## Prerequisites

Install the `codemode-mcp` binary (requires Rust 1.98 or newer on macOS or Linux):

```sh
cargo install --path /path/to/codemode-mcp
```

## Install

```sh
agy plugin install /path/to/codemode-mcp/antigravity-plugin
agy plugin list
```

Start a new session afterwards. The plugin:

- Registers `codemode-mcp` with `eager: true` so `codemode` is directly callable without lazy-loading overhead, sets a 600-second call timeout, and sets `CODEMODE_DEFAULT_MAX_OUTPUT_TOKENS=2500` so `codemode` handles output truncation and spill files before Antigravity's own tool-output truncation kicks in.
- Adds an always-on rule (`rules/codemode.md`) guiding when to batch with `codemode` versus calling native tools directly.
- Adds the `/codemode` skill (`skills/codemode/SKILL.md`) with orchestration patterns and sandbox tips.

## Downstream MCP servers

To let scripts call other MCP servers as `tools.mcp__<server>__<tool>`, either:

- Save a `mcpServers` JSON config to `${PLUGIN_DATA}/servers.json` (for `agy` CLI: `~/.gemini/antigravity-cli/plugin_data/codemode/servers.json`), or
- Set `CODEMODE_MCP_CONFIG=/path/to/servers.json` in your environment.

Both Claude Code `.mcp.json` and Antigravity `mcp_config.json` formats are supported (`url` or `serverUrl`, `headers`, `command`, `args`, `env`, `cwd`, `disabled`, `enabledTools`, `disabledTools`, plus `${VAR}` and `${VAR:-default}` expansion). Any self-reference to `codemode-mcp` is skipped automatically.

## Permissions

Approving `codemode` approves everything its scripts do. Nested `bash`, `read`, `write`, and `edit` calls run outside Antigravity's terminal sandbox and per-tool confirmation rules. To pre-approve in `~/.gemini/antigravity-cli/settings.json`, allow `mcp(codemode_js/codemode)` only where you trust unrestricted shell and file access.
