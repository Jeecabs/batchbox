// Evaluated in the VM before the script. Keeps the host bridge in a closure so scripts cannot
// call it, and builds the script globals on top of it. Values cross the bridge as JSON text.
//
// bridge(kind, a, b, c), all strings or undefined:
//   "call"  (id, toolName, argsJson)    "text" (text)    "image" (base64, mimeType)
//   "done"  (ok ? "1" : "", okValueJson | errorJson, writesJson, readsJson)
// Returns { settle(id, ok, payload), run(fn), stalled() } for the host loop.
(function (bridge, toolsJson, namespacesJson, storeJson) {
	"use strict";
	const stringify = JSON.stringify;
	const parse = JSON.parse;
	const promiseThen = Promise.prototype.then;
	const ErrorCtor = Error;
	const pending = new Map();
	let nextId = 1;
	let finished = false;
	// Thrown by exit() to unwind the script after it already reported success.
	const EXIT = Object.freeze({});
	const define = (name, value) => Object.defineProperty(globalThis, name, { value, enumerable: true });

	function done(ok, payload, writes, reads) {
		if (finished) return;
		finished = true;
		bridge("done", ok ? "1" : "", payload, writes, reads);
	}

	// QuickJS stacks list frames only; prefix "Name: message" like V8 and drop prelude frames.
	function errorText(error) {
		const head = error.message ? error.name + ": " + error.message : String(error.name);
		const frames =
			typeof error.stack === "string"
				? error.stack.split("\n").filter((line) => line.trim() && !line.includes("batchbox-prelude.js"))
				: [];
		return [head, ...frames].join("\n");
	}

	function format(value) {
		if (typeof value === "string") return value;
		if (value instanceof ErrorCtor) return errorText(value);
		try {
			const json = stringify(value);
			return json === undefined ? String(value) : json;
		} catch {
			return String(value);
		}
	}

	function describeError(error) {
		// Sent as JSON null so the host can explain it (OUT_OF_MEMORY in sandbox.rs).
		if (error === null || (error instanceof ErrorCtor && error.name === "InternalError" && !error.message)) return "null";
		if (error instanceof ErrorCtor) return stringify({ name: error.name, message: error.message, stack: errorText(error) });
		return stringify({ message: format(error) });
	}

	// ---- tools, ALL_TOOLS, discovery ----

	const tools = Object.create(null);
	const allTools = [];
	const entries = [];
	for (const tool of parse(toolsJson)) {
		const jsName = tool.name.replace(/^[^A-Za-z_$]/u, "_").replace(/[^A-Za-z0-9_$]/gu, "_") || "_";
		const call = (args) =>
			new Promise((resolve, reject) => {
				let json;
				try {
					json = args === undefined ? undefined : stringify(args);
				} catch (error) {
					reject(error);
					return;
				}
				const id = nextId++;
				pending.set(id, { resolve, reject });
				bridge("call", String(id), tool.name, json);
			});
		// The first tool wins when two names normalize to the same identifier.
		if (!(jsName in tools)) {
			tools[jsName] = call;
			const summary = { name: jsName, description: tool.description };
			if (tool.annotations) summary.annotations = Object.freeze(tool.annotations);
			allTools.push(Object.freeze(summary));
			entries.push({ ...tool, jsName, summary });
		}
		if (!(tool.name in tools)) tools[tool.name] = call;
	}
	Object.freeze(tools);
	Object.freeze(allTools);
	// A misspelled tool would otherwise fail with a bare "not a function". `then` and `toJSON` stay
	// undefined so awaiting or printing `tools` still works.
	const toolsProxy = new Proxy(tools, {
		get(target, name) {
			if (typeof name !== "string" || name in target || name === "then" || name === "toJSON") return target[name];
			throw new TypeError("Unknown tool " + stringify(name) + ". Find tools with searchTools(query) or ALL_TOOLS");
		},
	});
	const namespaces = parse(namespacesJson);

	const tokenize = (value) => String(value).toLowerCase().split(/[^a-z0-9]+/).filter(Boolean);
	const docs = entries.map((tool) => tokenize(tool.name + " " + tool.description + " " + (tool.namespace ?? "")));
	const avgLength = docs.reduce((sum, doc) => sum + doc.length, 0) / (docs.length || 1);

	// BM25 (k1 = 1.2, b = 0.75) over name, description, and namespace.
	async function searchTools(query, options) {
		if (typeof query !== "string") throw new TypeError("searchTools() expects a query string");
		const limit = options?.limit ?? 8;
		if (!Number.isInteger(limit) || limit <= 0) throw new TypeError("searchTools() limit must be a positive integer");
		const namespace = options?.namespace;
		if (namespace != null && typeof namespace !== "string") throw new TypeError("searchTools() namespace must be a string");
		const terms = [...new Set(tokenize(query))];
		const df = new Map(terms.map((term) => [term, docs.filter((doc) => doc.includes(term)).length]));
		return entries
			.map((tool, i) => {
				if (namespace && tool.namespace !== namespace) return { tool, score: 0 };
				let score = 0;
				for (const term of terms) {
					const freq = docs[i].filter((token) => token === term).length;
					if (freq === 0) continue;
					const idf = Math.log(1 + (docs.length - df.get(term) + 0.5) / (df.get(term) + 0.5));
					score += (idf * freq * 2.2) / (freq + 1.2 * (0.25 + (0.75 * docs[i].length) / avgLength));
				}
				return { tool, score };
			})
			.filter((match) => match.score > 0)
			.sort((a, b) => b.score - a.score)
			.slice(0, limit)
			.map(({ tool }) => ({ ...tool.summary }));
	}

	// ponytail: the input JSON Schema stands in for a TypeScript declaration; render TS if models trip on it.
	async function describeTool(name) {
		if (typeof name !== "string") throw new TypeError("describeTool() expects a tool name");
		const tool = entries.find((entry) => entry.name === name || entry.jsName === name);
		if (!tool) return undefined;
		const hints = tool.annotations ? "\nAnnotations: " + stringify(tool.annotations) : "";
		return tool.description + hints + "\n\nInput schema: " + stringify(tool.schema) + "\nResolves to: " + tool.returns;
	}

	async function describeNamespace(name) {
		const namespace = namespaces.find((entry) => entry.name === name);
		if (!namespace) return undefined;
		const members = entries
			.filter((tool) => tool.namespace === name)
			.map((tool) => ({ ...tool.summary }));
		return { ...namespace, tools: members };
	}

	// ---- store / load: synchronous over a snapshot; writes are reported with a successful "done" ----

	const MAX_VALUE = 262144;
	// Checked against this script's snapshot; STORE_LIMIT in main.rs checks it again at commit.
	const MAX_TOTAL = 1048576;
	const stored = new Map(Object.entries(parse(storeJson)));
	const writes = new Map();
	const reads = new Set();
	let storedChars = 0;
	for (const [key, json] of stored) storedChars += key.length + json.length;

	function store(key, value) {
		if (typeof key !== "string") throw new TypeError("store() key must be a string");
		const previous = stored.has(key) ? key.length + stored.get(key).length : 0;
		if (value === undefined) {
			stored.delete(key);
			storedChars -= previous;
			writes.set(key, undefined);
			return;
		}
		let json;
		try {
			json = stringify(value);
		} catch (error) {
			throw new TypeError("store(" + stringify(key) + ") value is not JSON-serializable: " + format(error));
		}
		if (json === undefined) throw new TypeError("store(" + stringify(key) + ") value is not JSON-serializable");
		if (json.length > MAX_VALUE) throw new RangeError("store(" + stringify(key) + ") value exceeds " + MAX_VALUE + " characters of JSON");
		const next = storedChars - previous + key.length + json.length;
		if (next > MAX_TOTAL) throw new RangeError("store is full: stored values would exceed " + MAX_TOTAL + " characters of JSON");
		stored.set(key, json);
		storedChars = next;
		writes.set(key, json);
	}

	function load(key) {
		if (typeof key !== "string") throw new TypeError("load() key must be a string");
		if (!writes.has(key)) reads.add(key);
		const json = stored.get(key);
		return json === undefined ? undefined : parse(json);
	}

	const succeed = (value) =>
		done(true, value, stringify([...writes].map(([key, json]) => (json === undefined ? [key] : [key, json]))), stringify([...reads]));

	// ---- output ----

	function text(value) {
		const rendered =
			value === undefined || value === null || (typeof value !== "object" && typeof value !== "function")
				? String(value)
				: (stringify(value) ?? String(value));
		if (!finished) bridge("text", rendered);
	}

	const IMAGE_EXPECTS = "image expects a base64 data: URL, an object with image_url, or an image block { type: \"image\", data, mimeType }";
	const IMAGE_TYPES = ["image/png", "image/jpeg", "image/gif", "image/webp"];

	function image(value) {
		let url;
		if (typeof value === "string") url = value;
		else if (value && typeof value === "object" && typeof value.image_url === "string") url = value.image_url;
		else if (value && typeof value === "object" && value.type === "image" && typeof value.data === "string" && value.data) {
			url = value.data.toLowerCase().startsWith("data:") ? value.data : "data:" + value.mimeType + ";base64," + value.data;
		} else throw new TypeError(IMAGE_EXPECTS);
		if (/^https?:/i.test(url)) throw new TypeError("remote image URLs are not supported. Pass a base64 data: URL instead");
		const match = /^data:([^;,]*)((?:;[^;,]*)*),/i.exec(url);
		if (!match || !match[2].toLowerCase().split(";").includes("base64")) throw new TypeError(IMAGE_EXPECTS);
		const mimeType = match[1].toLowerCase();
		if (!IMAGE_TYPES.includes(mimeType)) throw new TypeError("image type " + stringify(mimeType) + " is not supported. Use PNG, JPEG, GIF, or WebP");
		if (!finished) bridge("image", url.slice(match[0].length), mimeType);
	}

	function exit() {
		succeed(undefined);
		throw EXIT;
	}

	const console = {};
	for (const level of ["log", "info", "warn", "error", "debug"]) {
		console[level] = (...args) => {
			if (!finished) bridge("text", args.map(format).join(" "));
		};
	}
	Object.freeze(console);

	define("tools", toolsProxy);
	define("ALL_TOOLS", allTools);
	define("searchTools", searchTools);
	define("describeTool", describeTool);
	define("describeNamespace", describeNamespace);
	define("store", store);
	define("load", load);
	define("text", text);
	define("image", image);
	define("exit", exit);
	define("console", console);

	return {
		settle(id, ok, payload) {
			const entry = pending.get(id);
			if (!entry) return;
			pending.delete(id);
			if (!ok) return entry.reject(new ErrorCtor(payload));
			let value;
			try {
				value = parse(payload);
			} catch (error) {
				return entry.reject(error);
			}
			entry.resolve(value);
		},
		run(fn) {
			let promise;
			try {
				promise = fn(toolsProxy, console);
			} catch (error) {
				return done(false, describeError(error));
			}
			promiseThen.call(
				promise,
				(value) => {
					let json;
					try {
						json = value === undefined ? undefined : stringify(value);
					} catch (error) {
						return done(false, describeError(error));
					}
					succeed(json);
				},
				(error) => {
					if (error !== EXIT) done(false, describeError(error));
				},
			);
		},
		// With no timers or I/O in the VM, a script that waits while no call is pending never resumes.
		stalled() {
			if (finished || pending.size > 0) return;
			done(
				false,
				stringify({
					name: "Error",
					message: "The script is waiting on a promise that can never settle: no tool call is pending, and timers do not exist here.",
				}),
			);
		},
	};
})
