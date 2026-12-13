# Security Policy

## Trust Boundary & Threat Model

`batchbox` runs untrusted JavaScript inside a fresh QuickJS VM per call with no Node.js APIs, no direct filesystem access, no network sockets, and no timers.

**Important:** The QuickJS sandbox isolates script execution and resource usage (`256 MB` heap limit, `4 MiB` JS stack, `64 MiB` output cap), **not** the built-in tools or downstream MCP servers that the script is allowed to call.

- Approving the `batchbox` tool approves every call its scripts make to `tools.bash`, `tools.read`, `tools.write`, `tools.edit`, and configured downstream `tools.mcp__*` servers.
- Nested calls execute directly from the `batchbox` process and **do not** pass through your host coding agent's per-tool confirmation prompts or terminal sandbox.
- Only enable or pre-approve `batchbox` (e.g., `mcp(batchbox_js/batchbox)` in Antigravity) in workspaces and environments where you trust shell and file access.

## Built-in Protections

- **Private spill directories:** Truncated script outputs and bash spill files live in `$TMPDIR/batchbox-<pid>` created with mode `0700` (verified to belong to the current UID with no group/other access) and files created with `O_EXCL` and mode `0600`. Spill directories are removed on clean exit (`SIGINT`/`SIGTERM`/EOF) and dead-PID directories are swept on startup.
- **Resource bounds:** Each script runs in an isolated VM with a `256 MB` heap ceiling, `64 MiB` output cap, `256 MiB` bash spill file ceiling, `64 MiB` file read ceiling (with line-streaming `offset`/`limit` for larger files), and `1 MiB` total `store()` cap (`256 KiB` per value).
- **Non-recursive environment expansion:** `${VAR}` and `${VAR:-default}` strings in downstream MCP configs are expanded once in a single pass; expanded values are not re-scanned.
- **Self-recursion guard:** Downstream config entries pointing back to `batchbox` (or `batchbox.sh`) are skipped automatically, and child stdio servers receive `BATCHBOX_NESTED=1`.
- **Atomic file edits:** `tools.edit` writes via a private sibling temp file (`0600`) and atomically renames over the target while preserving permissions and symlinks, preventing half-written files on script cancellation.
- **Process group cleanup:** Timed-out or cancelled `tools.bash` calls terminate the command's entire process group (`SIGKILL`).

## Reporting a Vulnerability

If you discover a security vulnerability, please **do not** open a public issue. Instead, report it privately via GitHub Security Advisories on [Jeecabs/batchbox](https://github.com/Jeecabs/batchbox/security/advisories/new) with reproduction steps and affected versions.
