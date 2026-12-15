# Batchbox for Antigravity

Runs sandboxed JavaScript scripts in a QuickJS VM via `batchbox` so Antigravity can batch, parallelize, and filter tool and MCP calls in a single turn.

## Prerequisites

Install the `batchbox` binary (prebuilt binaries for macOS and Linux are available on [GitHub Releases](https://github.com/Jeecabs/batchbox/releases)):

```sh
curl -fsSL https://github.com/Jeecabs/batchbox/releases/latest/download/install.sh | sh
```

Alternatively, run `cargo install batchbox` with Rust 1.98+ on macOS or Linux to build from [crates.io](https://crates.io/crates/batchbox).

To update, repeat the same install command and restart Antigravity. The plugin launches a separate binary. Set `BATCHBOX_BIN` to its absolute path if you have multiple copies. See [updates and rollback](../README.md#updates-and-rollback) for version pinning.

## Install

```sh
agy plugin install /path/to/batchbox/antigravity-plugin
agy plugin list
```

Start a new session afterwards. The plugin:

- Registers `batchbox` with `eager: true` so it is directly callable without lazy-loading overhead, sets a 600-second call timeout, and sets `BATCHBOX_DEFAULT_MAX_OUTPUT_TOKENS=2500` so `batchbox` handles output truncation and spill files before Antigravity's own tool-output truncation kicks in.
- Adds an always-on rule (`rules/batchbox.md`) guiding when to batch with `batchbox` versus calling native tools directly.
- Adds the `/batchbox` skill (`skills/batchbox/SKILL.md`) with orchestration patterns and sandbox tips.

## Downstream MCP servers

To let scripts call other MCP servers as `tools.mcp__<server>__<tool>`, either:

- Save a `mcpServers` JSON config to `${PLUGIN_DATA}/servers.json` (for `agy` CLI: `~/.gemini/antigravity-cli/plugin_data/batchbox/servers.json`), or
- Set `BATCHBOX_MCP_CONFIG=/path/to/servers.json` in your environment.

Standard `mcpServers` JSON shapes are supported (`url` or `serverUrl`, `headers`, `command`, `args`, `env`, `cwd`, `disabled`, `enabledTools`, `disabledTools`, plus `${VAR}` and `${VAR:-default}` expansion). Any self-reference to `batchbox` is skipped automatically.

## Permissions

Approving `batchbox` approves everything its scripts do. Nested `bash`, `read`, `write`, and `edit` calls run outside Antigravity's terminal sandbox and per-tool confirmation rules. To pre-approve in `~/.gemini/antigravity-cli/settings.json`, allow `mcp(batchbox_js/batchbox)` only where you trust unrestricted shell and file access.
