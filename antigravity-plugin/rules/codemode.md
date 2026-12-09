---
trigger: always_on
description: Routing guidance and permission boundary for the eager-loaded codemode MCP tool.
---

# codemode

- Use `codemode` when a task needs several tool calls (fan out independent ones with `Promise.allSettled`), a loop over many files or items, or filtering/aggregating large output before it enters context.
- Use native tools directly for a single file read, edit, or command whose full output you want.
- Nested calls inside `codemode` run outside Antigravity's terminal sandbox and per-tool confirmation rules. Keep scripts scoped to what the user asked for.
