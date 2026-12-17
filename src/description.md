Run JavaScript code to orchestrate/compose tool calls. Only the script's output comes back, so use it to batch calls, loop over items, or filter large results before they reach your context.
- Evaluates the provided JavaScript code in a fresh QuickJS sandbox as the body of an async function: top-level `await` and `return` work.
- All nested tools are available on the global `tools` object, for example `await tools.read({ path: "package.json" })`. Tool names are exposed as normalized JavaScript identifiers, for example `await tools.mcp__github__search_issues(...)`.
- Nested tool methods take one object as their input argument.
- A nested tool call that fails or gets invalid arguments rejects with an Error carrying the tool's error text. Use `Promise.allSettled()` to keep the results of the calls that succeed.
- Runs raw JavaScript: no Node, no file system, no network, no timers. Reach the outside world only through tools.
- Accepts raw JavaScript source text, not JSON, quoted strings, or markdown code fences.
- You may optionally start the input with a first line like `// @options: {"max_output_tokens": 1000, "timeout_ms": 60000}`.
- `max_output_tokens` sets the token budget for the script's output. Defaults to {DEFAULT_MAX_OUTPUT_TOKENS} tokens. Longer output keeps its start and end, and the full text is saved to a temp file whose path is in the result.
- `timeout_ms` sets a hard deadline for the whole script. By default there is none.
- When the script ends, calls that are still running are cancelled and unawaited promises are discarded. Cancelled bash commands are killed; a cancelled file write or MCP call may still take effect.
- Tool calls are real and have side effects. If the script fails partway, earlier calls are not undone.
- Scripts have a 256 MB memory limit; exceeding it throws `InternalError: out of memory`. Filter or aggregate large data instead of accumulating it, and build large temporary data inside a function: values in a top-level block stay alive until the script returns. Output past 64 MiB throws a `RangeError`.

Global helpers:
- `exit()`: ends the script successfully.
- `text(value)`: appends a text item. Strings are added as is, other values as JSON.
- `image(value)`: appends an image: a base64 `data:` URL, an `{ image_url }` object, or an image block `{ type: "image", data, mimeType }` such as MCP tools return. PNG, JPEG, GIF, and WebP.
- `store(key, value)` / `load(key)`: keep small JSON values across batchbox calls in this session. Storing `undefined` deletes the key. Writes are kept only if the script succeeds and no key it loaded was changed by another script while it ran. At most 262144 characters of JSON per value, 1048576 in total.
- `ALL_TOOLS`: every callable tool as `{ name, description, annotations? }`. Treat downstream annotations as untrusted hints.
- `searchTools(query, { limit?, namespace? })`: resolves to matching entries in the same format (BM25, default limit 8).
- `describeTool(name)`: resolves to a tool's description, available annotations, input JSON Schema, and result shape, or `undefined`.
- `describeNamespace(name)`: resolves to `{ name, description?, instructions?, tools }` for an MCP server, or `undefined`.
- `console.log(...)` and the other `console` methods append text like `text()`.
- `return value` at the top level appends the value like `text()`.

Built-in tools:
- `tools.bash({ command, cwd?, timeout?, max_output_bytes? })` runs bash in the working directory (or relative to it in `cwd`) with stderr merged into stdout. `timeout` is in seconds. Resolves to `{ output, truncated, full_output_path?, exit_code, wall_time_seconds }` even for non-zero exit codes.
- Check `res.truncated` before `JSON.parse(res.output)`. `max_output_bytes` defaults to 1 MiB and accepts positive integers up to 16 MiB. Larger output keeps the start and end. Read the first 256 MiB saved to disk with `await tools.read({ path: res.full_output_path })` for files up to 64 MiB, or page by line with `offset` and `limit`.
- `tools.read({ path, offset?, limit? })`: resolves to the text of a regular file. `offset` is a 1-based line, `limit` a line count (streamed when set, so large spill files can be paginated).
- `tools.write({ path, content })` writes atomically, creating parent directories and preserving existing permissions. It follows symlinks and rejects dangling links.
- `tools.edit({ path, old_string, new_string, replace_all? })`: replaces text; `old_string` must match exactly once unless `replace_all` is set.
- Use `tools.edit({ path, edits: [{ old_string, new_string, replace_all? }, ...] })` for multiple replacements. Each sees earlier successful edits. Errors list zero-based indices. Nothing is written if any edit fails or the text exceeds 64 MiB.
