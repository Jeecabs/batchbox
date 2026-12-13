#!/bin/sh
set -eu

# GUI launches (Antigravity App and IDE) often omit Cargo, Homebrew, and user bin directories from PATH.
for dir in "$HOME/.cargo/bin" "$HOME/.local/bin" "/opt/homebrew/bin" "/usr/local/bin"; do
  case ":${PATH:-}:" in
    *":$dir:"*) ;;
    *) [ -d "$dir" ] && PATH="$dir:${PATH:-}" ;;
  esac
done
export PATH

if [ -n "${BATCHBOX_BIN:-}" ]; then
  BIN="$BATCHBOX_BIN"
else
  BIN=$(command -v batchbox 2>/dev/null || true)
fi

if [ -z "$BIN" ] || [ ! -x "$BIN" ]; then
  echo "batchbox binary not found on PATH (~/.cargo/bin, ~/.local/bin, /opt/homebrew/bin). Install from https://github.com/Jeecabs/batchbox/releases or run: cargo binstall batchbox" >&2
  exit 127
fi

if [ -n "${BATCHBOX_MCP_CONFIG:-}" ]; then
  exec "$BIN" "$BATCHBOX_MCP_CONFIG"
fi

if [ -n "${PLUGIN_DATA:-}" ] && [ -f "$PLUGIN_DATA/servers.json" ]; then
  exec "$BIN" "$PLUGIN_DATA/servers.json"
fi

exec "$BIN"
