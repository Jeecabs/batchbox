# Changelog

All notable changes to `batchbox` will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.4.0] - 2026-12-23

### Added
- A host can show what a script ran by sending `"batchbox/calls": true` in the request's `_meta`. The result then lists the script's first 200 calls: the tool, how it ended, how long it took, and its path or the start of its command. Hosts that don't ask still get counts and sizes only.

## [0.3.0] - 2026-12-23

### Added
- Each script's result says how many calls it made, how many failed and how much text they gave the script. Hosts can read this from `batchbox/stats` in the result's `_meta`. It holds counts and sizes only, never commands, paths or output.

## [0.2.2] - 2026-12-23

### Fixed
- Scripts start straight away in Claude Code. Each one used to wait 2 seconds, because Claude Code says it has workspace roots but never answers when asked for them.
- Claude Code keeps `batchbox` in view instead of hiding it until the model searches for it. This uses about 1,300 tokens of context per session.
- The tool description is about 2,700 characters instead of 4,800. Claude Code cuts descriptions at 4,096, so it never saw `tools.write`, `tools.edit` or the list of MCP servers.

## [0.2.1] - 2026-12-17

### Fixed
- MCP hosts now see all four behaviour hints on the single `batchbox` tool. Scripts can modify files, repeat side effects and contact external services. The hints describe these capabilities without changing permissions.
- Scripts can inspect annotations for `bash`, `read`, `write` and `edit` through tool discovery. Batchbox also passes through annotations supplied by downstream servers.

## [0.2.0] - 2026-12-15

### Added
- Apply several replacements to one file with `tools.edit({ path, edits })`. If any fail, the error lists their indices and the file stays unchanged.
- Request up to 16 MiB of Bash output with `max_output_bytes`. The default remains 1 MiB.
- Failure summaries list affected file paths by outcome so you can check partial batches.

### Fixed
- Writes replace files atomically and preserve existing permissions. Writes and edits clean up temporary files on cancellation. Dangling symlinks are rejected.
- The installer verifies the downloaded binary before replacing an existing copy and warns when another copy takes precedence on PATH.

## [0.1.0] - 2026-12-13

### Added
- Sandboxed QuickJS MCP server (`batchbox`) enabling any MCP-compatible coding agent to batch, parallelize, and filter tool calls inside a single turn.
- Built-in `tools.bash`, `tools.read`, `tools.write`, and `tools.edit` tools plus downstream stdio and streamable HTTP MCP client support (`tools.mcp__<server>__<tool>`).
- On-demand BM25 tool discovery (`searchTools`, `describeTool`, `describeNamespace`, `ALL_TOOLS`) and optimistic-concurrency session state (`store`, `load`).
- CLI flags: `--version` / `-V`, `--help` / `-h`, `--config <path>` / `-c`, and `--check` to validate downstream MCP config, environment expansion, and `BATCHBOX_DEFAULT_MAX_OUTPUT_TOKENS` without starting the stdio server.
- Graceful `SIGINT` and `SIGTERM` shutdown handling so spill temp directories and downstream child servers clean up cleanly on termination.
- Private spill directories (`0700` dir, `0600` files, dead-PID sweep on startup), atomic symlink- and permission-preserving `tools.edit` writes, 64 MiB output cap, 256 MB QuickJS heap limit, and self-recursion guard.
- End-to-end stdio JSON-RPC integration tests (`tests/integration.rs`) alongside unit tests (`src/main.rs`).
- Cross-platform GitHub Actions CI (`ci.yml`), tagged release builds (`release.yml`) for macOS and Linux (`arm64` and `x86_64`), SHA-256 verified `install.sh`, `cargo-binstall` metadata, MIT `LICENSE`, `SECURITY.md`, and bundled Antigravity plugin (`antigravity-plugin/`).
- Reproducible HyperFrames launch film (`video/`, `assets/batchbox-showcase.mp4`) and unified geometric mark (`assets/batchbox-mark.png`).
