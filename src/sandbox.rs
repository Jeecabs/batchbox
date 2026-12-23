//! Runs one script in a fresh QuickJS VM on its own thread. The VM never blocks on tools: the
//! prelude's bridge spawns each call on tokio, and this thread waits for results, settles them, and
//! drains the job queue until the script reports "done", stalls, times out, or is cancelled.

use std::cell::RefCell;
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use rquickjs::context::EvalOptions;
use rquickjs::prelude::Rest;
use rquickjs::{Context, Ctx, Exception, Function, Object, Runtime, Value, qjs};
use serde_json::json;
use tokio::task::JoinHandle;

use crate::tools::Registry;

const MEMORY_LIMIT: usize = 256 * 1024 * 1024;
/// Script output is held outside the VM's memory limit, so it has its own, or a print loop could
/// take all the host's memory.
const OUTPUT_LIMIT: usize = 64 * 1024 * 1024;
const PRELUDE: &str = include_str!("prelude.js");

pub enum Item {
    Text(String),
    Image { data: String, mime: String },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    Running,
    Ok,
    Error,
    Cancelled,
}

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(match self {
            Status::Running => "running",
            Status::Ok => "ok",
            Status::Error => "error",
            Status::Cancelled => "cancelled",
        })
    }
}

pub struct Call {
    id: u32,
    pub name: String,
    pub status: Status,
    pub path: Option<String>,
    /// How a bash command starts. Only for a host that asks what ran, never for the agent or a log.
    pub command: Option<String>,
    /// `None` for a call that was still running when the script ended.
    pub took: Option<Duration>,
}

#[cfg(test)]
impl Call {
    pub fn new(name: &str, status: Status) -> Call {
        Call { id: 0, name: name.into(), status, path: None, command: None, took: None }
    }
}

/// One script run: the source without its options line, and what it runs against.
pub struct Script {
    pub code: String,
    /// When the batchbox call began. `timeout` counts from here, so time spent waiting on servers
    /// to connect comes out of the script's budget.
    pub started: Instant,
    pub timeout: Option<Duration>,
    pub registry: Arc<Registry>,
    /// Working directory for built-in tools, from MCP `roots/list` when the client provides it.
    pub cwd: Option<Arc<PathBuf>>,
    /// `load()` values at the start of the run: key -> JSON text.
    pub store: HashMap<String, String>,
}

/// A script that succeeded.
pub struct Finished {
    /// The top-level return value as JSON text.
    pub value: Option<String>,
    /// `store()` writes in order: JSON text to set the key, `None` to delete it.
    pub writes: Vec<(String, Option<String>)>,
    /// Keys `load()` took from the store snapshot, so a commit can tell when another script changed them.
    pub reads: Vec<String>,
}

pub struct Outcome {
    pub items: Vec<Item>,
    /// `Err` holds the error text shown after "Script error:".
    pub result: Result<Finished, String>,
    pub calls: Vec<Call>,
    /// Bytes of text the calls gave the script.
    pub read_bytes: usize,
}

impl Outcome {
    fn failed(message: String) -> Outcome {
        Outcome { items: vec![], result: Err(format!("Script sandbox failed: {message}")), calls: vec![], read_bytes: 0 }
    }
}

enum Msg {
    /// A tool call finished, how long it took, and its result JSON or the error message to reject with.
    Settle(u32, Duration, Result<String, String>),
    Cancel,
}

/// Settles one tool call. If the call's task panics first, dropping this rejects the call, so the
/// script sees an error instead of waiting forever on a promise nothing will settle.
struct Settle {
    id: u32,
    started: Instant,
    tx: Option<mpsc::Sender<Msg>>,
}

impl Settle {
    fn send(mut self, result: Result<String, String>) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Msg::Settle(self.id, self.started.elapsed(), result));
        }
    }
}

impl Drop for Settle {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Msg::Settle(self.id, self.started.elapsed(), Err("Tool call failed: the tool crashed".into())));
        }
    }
}

#[derive(Default)]
struct State {
    items: Vec<Item>,
    calls: Vec<Call>,
    tasks: Vec<JoinHandle<()>>,
    done: Option<Result<Finished, String>>,
    output_bytes: usize,
    /// Shared with the calls' tasks, which add to it as they finish.
    read_bytes: Arc<AtomicUsize>,
}

/// Run `script` to completion. When `cancelled` resolves, the script is interrupted and its
/// pending tool calls are cancelled.
pub async fn run(script: Script, cancelled: impl Future<Output = ()> + Send + 'static) -> Outcome {
    let (tx, rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let watcher = tokio::spawn({
        let (tx, stop) = (tx.clone(), stop.clone());
        async move {
            cancelled.await;
            stop.store(true, Ordering::Relaxed);
            let _ = tx.send(Msg::Cancel);
        }
    });
    let handle = tokio::runtime::Handle::current();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let spawned = std::thread::Builder::new().stack_size(8 * 1024 * 1024).spawn(move || {
        let outcome = execute(&script, &stop, tx, rx, handle);
        let _ = done_tx.send(outcome);
    });
    let outcome = match spawned {
        Ok(_) => done_rx.await.unwrap_or_else(|_| Outcome::failed("the script thread panicked".into())),
        Err(error) => Outcome::failed(format!("could not start the script thread: {error}")),
    };
    watcher.abort();
    outcome
}

fn execute(script: &Script, stop: &Arc<AtomicBool>, tx: mpsc::Sender<Msg>, rx: mpsc::Receiver<Msg>, handle: tokio::runtime::Handle) -> Outcome {
    let Script { code, started, timeout, registry, cwd, store } = script;
    let timeout = *timeout;
    let deadline = timeout.map(|t| *started + t);
    let Ok(rt) = Runtime::new() else { return Outcome::failed("could not create runtime".into()) };
    rt.set_memory_limit(MEMORY_LIMIT);
    // Deep recursion throws a catchable RangeError well before the 8 MiB thread stack runs out.
    rt.set_max_stack_size(4 * 1024 * 1024);
    let interrupt = stop.clone();
    rt.set_interrupt_handler(Some(Box::new(move || {
        interrupt.load(Ordering::Relaxed) || deadline.is_some_and(|d| Instant::now() >= d)
    })));
    let Ok(context) = Context::full(&rt) else { return Outcome::failed("could not create context".into()) };
    let state = Rc::new(RefCell::new(State::default()));

    let result = context.with(|ctx| {
        let bridge = {
            let (state, registry, cwd, tx) = (state.clone(), registry.clone(), cwd.clone(), tx.clone());
            Function::new(ctx.clone(), move |ctx: Ctx, kind: String, args: Rest<Value>| {
                let arg = |i: usize| args.0.get(i).and_then(Value::as_string).and_then(|s| s.to_string().ok());
                let (a, b, c, d) = (arg(0), arg(1), arg(2), arg(3));
                let mut state = state.borrow_mut();
                if matches!(kind.as_str(), "text" | "image") {
                    state.output_bytes += a.as_ref().map_or(0, String::len);
                    if state.output_bytes > OUTPUT_LIMIT {
                        return Err(Exception::throw_range(&ctx, "Script output passed 64 MiB. Filter or summarize it in the script, or save it with tools.write"));
                    }
                }
                match kind.as_str() {
                    "call" => {
                        let id: u32 = a.and_then(|a| a.parse().ok()).unwrap_or_default();
                        let name = b.unwrap_or_default();
                        // Capture the actual serialised arguments even if the task never starts. Never log commands or contents.
                        let args = Registry::parse_args(&name, c.as_deref());
                        let start_of = |key: &str| args.as_ref().ok()?.get(key)?.as_str().map(|text| {
                            let end = text.floor_char_boundary(200);
                            if end == text.len() { text.to_owned() } else { format!("{}…", &text[..end]) }
                        });
                        let path = matches!(name.as_str(), "read" | "write" | "edit").then(|| start_of("path")).flatten();
                        let command = (name == "bash").then(|| start_of("command")).flatten();
                        state.calls.push(Call { id, name: name.clone(), status: Status::Running, path, command, took: None });
                        let (registry, cwd, settle) = (registry.clone(), cwd.clone(), Settle { id, started: Instant::now(), tx: Some(tx.clone()) });
                        let read_bytes = state.read_bytes.clone();
                        state.tasks.push(handle.spawn(async move {
                            let result = match args {
                                Ok(args) => registry.call(&name, args, cwd.as_deref().map(PathBuf::as_path)).await,
                                Err(error) => Err(error),
                            };
                            read_bytes.fetch_add(result.as_ref().map_or_else(String::len, text_bytes), Ordering::Relaxed);
                            settle.send(result.map(|value| value.to_string()));
                        }));
                    }
                    "text" => state.items.push(Item::Text(a.unwrap_or_default())),
                    "image" => state.items.push(Item::Image { data: a.unwrap_or_default(), mime: b.unwrap_or_default() }),
                    "done" if a.as_deref() == Some("1") => {
                        if let Some(ref value) = b {
                            state.output_bytes = state.output_bytes.saturating_add(value.len());
                            if state.output_bytes > OUTPUT_LIMIT {
                                state.done = Some(Err("RangeError: Script output passed 64 MiB. Filter or summarize it in the script, or save it with tools.write".into()));
                                return Ok(());
                            }
                        }
                        // Entries are [key, json] to set a key and [key] to delete it.
                        let writes: Vec<Vec<String>> = c.and_then(|c| serde_json::from_str(&c).ok()).unwrap_or_default();
                        let writes = writes.into_iter().filter_map(|w| Some((w.first()?.clone(), w.get(1).cloned())));
                        let reads = d.and_then(|d| serde_json::from_str(&d).ok()).unwrap_or_default();
                        state.done = Some(Ok(Finished { value: b, writes: writes.collect(), reads }));
                    }
                    "done" => state.done = Some(Err(error_text(b.as_deref().unwrap_or("{}")))),
                    _ => {}
                }
                Ok(())
            })
        };
        let setup = (|| -> rquickjs::Result<(Function, Function, Function)> {
            let bridge = bridge?;
            let factory: Function = ctx.eval_with_options(PRELUDE, options("batchbox-prelude.js"))?;
            let api: Object = factory.call((bridge, registry.tools_json.as_str(), registry.namespaces_json.as_str(), json!(store).to_string()))?;
            Ok((api.get("settle")?, api.get("run")?, api.get("stalled")?))
        })();
        // The prelude's `run`, `settle`, and `stalled` report through "done" and never throw on their
        // own, so a throw from one is the engine failing under it: the interrupt for the deadline or a
        // cancel, or memory running out. The script cannot go on, and swallowing the throw would leave
        // a promise unsettled and misreport the failure as a stall.
        let engine_failure = |ctx: &Ctx| {
            let error = exception_text(ctx);
            interrupted(stop, timeout, deadline).unwrap_or(error)
        };
        let Ok((settle, run, stalled)) = setup else {
            let error = exception_text(&ctx);
            return Err(interrupted(stop, timeout, deadline).unwrap_or(format!("Script sandbox failed: {error}")));
        };

        // The prefix shares the script's first line, so reported line numbers match the script.
        match ctx.eval_with_options::<Function, _>(format!("(async (tools, console) => {{{code}\n}})"), options("batchbox.js")) {
            Ok(script) => {
                if run.call::<_, ()>((script,)).is_err() {
                    return Err(engine_failure(&ctx));
                }
            }
            Err(_) => return Err(exception_text(&ctx)),
        }

        loop {
            if !run_jobs(&ctx) {
                return Err(engine_failure(&ctx));
            }
            if let Some(result) = state.borrow_mut().done.take() {
                return result;
            }
            if let Some(reason) = interrupted(stop, timeout, deadline) {
                return Err(reason);
            }
            if stalled.call::<_, ()>(()).is_err() {
                return Err(engine_failure(&ctx));
            }
            if let Some(result) = state.borrow_mut().done.take() {
                return result;
            }
            let wait = deadline.map(|d| d.saturating_duration_since(Instant::now()));
            let msg = match wait {
                Some(wait) => rx.recv_timeout(wait).ok(),
                None => rx.recv().ok(),
            };
            if let Some(Msg::Settle(id, took, result)) = msg {
                mark(&mut state.borrow_mut().calls, id, took, result.is_ok());
                let (ok, payload) = match result {
                    Ok(json) => (true, json),
                    Err(error) => (false, error),
                };
                if settle.call::<_, ()>((id, ok, payload)).is_err() {
                    return Err(engine_failure(&ctx));
                }
            }
        }
    });
    let mut state = state.take();
    // A call that finished as the script ended was never settled, but it ran, so it is not cancelled.
    for msg in rx.try_iter() {
        if let Msg::Settle(id, took, result) = msg {
            mark(&mut state.calls, id, took, result.is_ok());
        }
    }
    // Calls still running when the script ends are cancelled.
    state.tasks.iter().for_each(JoinHandle::abort);
    for call in &mut state.calls {
        if call.status == Status::Running {
            call.status = Status::Cancelled;
        }
    }
    Outcome { items: state.items, result, calls: state.calls, read_bytes: state.read_bytes.load(Ordering::Relaxed) }
}

/// The text in a tool result, as an agent calling the tool itself would have received it. An MCP result can repeat its
/// `content` in `structuredContent`, so only `content` counts. Images are not text.
fn text_bytes(value: &serde_json::Value) -> usize {
    use serde_json::Value::{Array, Object, String as Text};
    match value {
        Text(text) => text.len(),
        Array(items) => items.iter().map(text_bytes).sum(),
        // `output` is what bash returns, `resource` a file embedded in an MCP result.
        Object(fields) => ["content", "text", "output", "resource"].iter().find_map(|key| fields.get(*key)).map_or(0, text_bytes),
        _ => 0,
    }
}

fn mark(calls: &mut [Call], id: u32, took: Duration, ok: bool) {
    if let Some(call) = calls.iter_mut().find(|call| call.id == id) {
        call.status = if ok { Status::Ok } else { Status::Error };
        call.took = Some(took);
    }
}

/// Runs every pending job; `false` when the engine failed under one, leaving the exception for
/// `exception_text`. A throw in a promise callback rejects that callback's promise, so a job fails
/// only when the engine does: out of memory or interrupted. `Ctx::execute_pending_job` drops that
/// exception, and QuickJS ignores failing to queue a job when out of memory, leaving the exception
/// pending and the promise unsettled; either way running out of memory read as a stall.
fn run_jobs(ctx: &Ctx) -> bool {
    let mut job_ctx = std::ptr::null_mut();
    loop {
        // SAFETY: this thread holds the runtime for the length of `context.with`, and `job_ctx` only
        // receives the context the job ran in, the one context of this runtime.
        match unsafe { qjs::JS_ExecutePendingJob(qjs::JS_GetRuntime(ctx.as_raw().as_ptr()), &mut job_ctx) } {
            0 => return !ctx.has_exception(),
            n if n < 0 => return false,
            _ => {}
        }
    }
}

fn options(filename: &str) -> EvalOptions {
    let mut options = EvalOptions::default();
    options.global = true;
    options.strict = false;
    options.filename = Some(filename.into());
    options
}

fn interrupted(stop: &AtomicBool, timeout: Option<Duration>, deadline: Option<Instant>) -> Option<String> {
    if stop.load(Ordering::Relaxed) {
        return Some("Script aborted: the client cancelled the call".into());
    }
    let timeout = timeout?.as_millis();
    deadline.filter(|d| Instant::now() >= *d).map(|_| format!("Script timed out: Execution timed out after {timeout} ms"))
}

/// When QuickJS runs out of memory while building the error, it throws `null` or an InternalError
/// with no message, so without this a script that ran out of memory fails with a bare "Error: null"
/// or "InternalError".
const OUT_OF_MEMORY: &str = "InternalError: the script ran out of memory, so the error itself could not be built. \
     Values declared in a top-level block stay alive until the script returns, so build large temporary data inside a function.";

fn exception_text(ctx: &Ctx) -> String {
    let error = ctx.catch();
    if error.is_null() {
        return OUT_OF_MEMORY.into();
    }
    let Some(object) = error.as_object() else {
        return format!("Error: {}", error.get::<rquickjs::Coerced<String>>().map(|s| s.0).unwrap_or_default());
    };
    let get = |key: &str| object.get::<_, Option<String>>(key).ok().flatten().unwrap_or_default();
    let (name, message, stack) = (get("name"), get("message"), get("stack"));
    if name == "InternalError" && message.is_empty() {
        return OUT_OF_MEMORY.into();
    }
    let head = if message.is_empty() { name } else { format!("{name}: {message}") };
    let frames = stack.lines().filter(|line| !line.trim().is_empty() && !line.contains("batchbox-prelude.js"));
    std::iter::once(head.as_str()).chain(frames).collect::<Vec<_>>().join("\n")
}

/// Text of a `describeError()` payload from the prelude.
fn error_text(json: &str) -> String {
    let error: serde_json::Value = serde_json::from_str(json).unwrap_or(json!({}));
    if error.is_null() {
        return OUT_OF_MEMORY.into();
    }
    let field = |key: &str| error.get(key).and_then(serde_json::Value::as_str).map(str::to_owned);
    field("stack").unwrap_or_else(|| match (field("name"), field("message")) {
        (Some(name), Some(message)) => format!("{name}: {message}"),
        (name, message) => format!("{}: {}", name.as_deref().unwrap_or("Error"), message.unwrap_or_default()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_results_count_their_text_once_and_skip_images() {
        let result = json!({
            "content": [
                { "type": "text", "text": "héllo" },
                { "type": "image", "data": "aGVsbG8=", "mimeType": "image/png" },
                { "type": "resource", "resource": { "uri": "file:///notes.txt", "text": "notes" } }
            ],
            "structuredContent": { "text": "héllo" }
        });
        assert_eq!(text_bytes(&result), "héllo".len() + "notes".len());
    }
}
