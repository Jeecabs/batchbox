---
trigger: always_on
description: When and how to use the codemode MCP tool for batched and filtered tool orchestration.
---

# codemode

`codemode` evaluates a JavaScript script in a fresh QuickJS sandbox and returns only what the script outputs, so intermediate tool results stay out of context and many calls cost one round trip.

- Reach for `codemode` when a task needs several tool calls (run independent ones together with `await Promise.allSettled([...])`), a loop over many files or items, or a small summary filtered out of large output.
- Use native tools directly for a single file read, edit, or command whose full output you want.
- Pass raw JavaScript source only, with no markdown code fences. Top-level `await` and `return` work.
- Start with an optional `// @options: {"max_output_tokens": 2000, "timeout_ms": 60000}` line when tightening output budgets or setting a hard deadline.
- The sandbox has no Node APIs, filesystem, network, or timers. Reach the outside world only through `tools.bash`, `tools.read`, `tools.write`, `tools.edit`, and any configured downstream `tools.mcp__<server>__<tool>` methods.
- Nested calls inside `codemode` run outside Antigravity's terminal sandbox and per-tool confirmation rules. Keep scripts scoped to what the user asked for.
