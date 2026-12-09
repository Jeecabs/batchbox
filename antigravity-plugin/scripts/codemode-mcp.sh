#!/bin/sh
set -eu

# GUI launches (Antigravity App and IDE) often omit Cargo's bin directory from PATH.
for dir in "$HOME/.cargo/bin" "$HOME/.local/bin"; do
  case ":${PATH:-}:" in
    *":$dir:"*) ;;
    *) [ -d "$dir" ] && PATH="$dir:${PATH:-}" ;;
  esac
done
export PATH

BIN=$(command -v codemode-mcp 2>/dev/null || true)
if [ -z "$BIN" ]; then
  echo "codemode-mcp binary not found on PATH or in ~/.cargo/bin. Install it with: cargo install --path <codemode-mcp-dir>" >&2
  exit 127
fi

if [ -n "${CODEMODE_MCP_CONFIG:-}" ]; then
  exec "$BIN" "$CODEMODE_MCP_CONFIG"
fi

if [ -n "${PLUGIN_DATA:-}" ] && [ -f "$PLUGIN_DATA/servers.json" ]; then
  exec "$BIN" "$PLUGIN_DATA/servers.json"
fi

exec "$BIN"
