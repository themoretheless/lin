//! Isolated disposable Node.js `node:vm` sandbox for async TypeScript/JavaScript Code Mode.
//!
//! Spawns a bounded child `node` process with cleared environment (retaining only `PATH` to locate
//! `node`), strips TypeScript annotations via `node:module.stripTypeScriptTypes`, runs user code
//! inside `vm.createContext` with `codeGeneration: { strings: false, wasm: false }` and zero host
//! globals (`process`, `require`, `fetch`, `fs` are absent), and bridges `tools.*` / `lin.*`
//! calls over newline-delimited stdio JSON-RPC governed by [`ExecTracker`].

use super::stash::SessionStash;
use super::tracker::ExecTracker;
use super::types::{ExecuteOptions, ExecuteReport, SearchOptions};
use crate::mcp::context::RequestContext;
use crate::mcp::router::McpHandler;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read as _, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, RecvTimeoutError},
};
use std::time::Duration;

const POLL_QUANTUM_MS: u64 = 40;
const MAX_SANDBOX_LINE_BYTES: usize = 4 * 1024 * 1024;
const MAX_SANDBOX_TOTAL_STDOUT_BYTES: usize = 16 * 1024 * 1024;
const MAX_CAPTURED_STDERR_BYTES: usize = 8192;
const WARM_POOL_CAPACITY: usize = 2;

const NODE_BOOTSTRAP_JS: &str = r"
'use strict';
const vm = require('node:vm');
const readline = require('node:readline');
const mod = require('node:module');

const _writeStdout = process.stdout.write.bind(process.stdout);
const _exit = process.exit.bind(process);
const _setTimeout = setTimeout;
const _JSON_parse = JSON.parse;
const _JSON_stringify = JSON.stringify;
const _stripTs = typeof mod.stripTypeScriptTypes === 'function'
  ? mod.stripTypeScriptTypes.bind(mod)
  : null;
const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });

// Remove ambient host globals and neutralize outer-realm Function constructors so even
// prototype-chain gadgets cannot construct code or reach Node.js host objects (`A-01`).
try { delete globalThis.process; } catch {}
try { delete globalThis.Buffer; } catch {}
try { delete globalThis.require; } catch {}
try { delete globalThis.module; } catch {}
for (const proto of [
  Function.prototype,
  Object.getPrototypeOf(async function () {}),
  Object.getPrototypeOf(function* () {}),
  Object.getPrototypeOf(async function* () {}),
]) {
  try {
    Object.defineProperty(proto, 'constructor', {
      value: undefined,
      writable: false,
      configurable: false,
    });
  } catch {}
}

let activeRun = false;
let onReplyJson = null;

function writeRawLine(str) {
  _writeStdout(String(str) + '\n');
}

function writeFrame(obj) {
  writeRawLine(_JSON_stringify(obj));
}

const INNER_SETUP_JS = `
(function(hostSend, initJson) {
  'use strict';
  const init = JSON.parse(initJson);
  const runId = String(init.runId || '');
  let nextId = 1;
  const pending = new Map();

  function sendFrame(obj) {
    obj.runId = runId;
    hostSend(JSON.stringify(obj));
  }

  function hostRpc(op, payload) {
    const id = nextId++;
    return new Promise((resolve, reject) => {
      pending.set(id, { resolve, reject });
      sendFrame({ kind: 'rpc', id, op, payload });
    });
  }

  function formatItem(v) {
    if (typeof v === 'string') return v;
    try { return JSON.stringify(v); } catch { return String(v); }
  }

  function deepFreeze(val, seen = new Set()) {
    if (val === null || typeof val !== 'object' || seen.has(val)) return val;
    seen.add(val);
    for (const k of Object.keys(val)) deepFreeze(val[k], seen);
    return Object.freeze(val);
  }

  const safeConsole = Object.freeze({
    log: (...a) => sendFrame({ kind: 'log', text: a.map(formatItem).join(' ') }),
    info: (...a) => sendFrame({ kind: 'log', text: '[info] ' + a.map(formatItem).join(' ') }),
    warn: (...a) => sendFrame({ kind: 'log', text: '[warn] ' + a.map(formatItem).join(' ') }),
    error: (...a) => sendFrame({ kind: 'log', text: '[error] ' + a.map(formatItem).join(' ') }),
  });

  const toolsObj = Object.create(null);
  for (const name of init.toolNames) {
    toolsObj[name] = (args = {}) => hostRpc('tool', { name, args: args ?? {} });
  }
  Object.freeze(toolsObj);

  const stashApi = Object.freeze({
    put: (key, value) => hostRpc('stash_put', { key: String(key), value: value ?? null }),
    get: (key) => hostRpc('stash_get', { key: String(key) }),
    list: () => hostRpc('stash_list', {}),
    delete: (key) => hostRpc('stash_delete', { key: String(key) }),
    clear: () => hostRpc('stash_clear', {}),
  });

  const linApi = Object.freeze({
    call: (name, args = {}) => hostRpc('tool', { name: String(name), args: args ?? {} }),
    query: (query, params, limit) => {
      const a = { query: String(query) };
      if (params !== undefined && params !== null) a.params = params;
      if (limit !== undefined && limit !== null) a.limit = limit;
      return hostRpc('tool', { name: 'lin_query', args: a });
    },
    scalar: async (query, params) => {
      const a = { query: String(query) };
      if (params !== undefined && params !== null) a.params = params;
      const out = await hostRpc('tool', { name: 'lin_scalar', args: a });
      return out && typeof out === 'object' && 'value' in out ? out.value : out;
    },
    execute: (statement, params) => {
      const a = { statement: String(statement) };
      if (params !== undefined && params !== null) a.params = params;
      return hostRpc('tool', { name: 'lin_execute', args: a });
    },
    readResource: (uri) => hostRpc('resource', { uri: String(uri) }),
    search: (options = {}) => hostRpc('search', options ?? {}),
    stash: stashApi,
  });

  globalThis.tools = toolsObj;
  globalThis.lin = linApi;
  globalThis.input = deepFreeze(init.input ?? {});
  globalThis.console = safeConsole;
  try { delete globalThis.SharedArrayBuffer; } catch {}

  return function handleReplyJson(rawLine) {
    const msg = JSON.parse(rawLine);
    if (String(msg.runId || '') !== runId) return;
    const waiter = pending.get(msg.id);
    if (!waiter) return;
    pending.delete(msg.id);
    if (msg.ok) waiter.resolve(msg.value);
    else waiter.reject(new Error(String(msg.error || 'host RPC error')));
  };
})
`;

async function runSandbox(init) {
  const ctx = vm.createContext(Object.create(null), {
    name: 'LinCodeModeSandbox',
    codeGeneration: { strings: false, wasm: false },
  });

  const runId = String(init.runId || '');
  let closed = false;
  const hostSend = (frameStr) => {
    if (closed) return;
    writeRawLine(String(frameStr));
  };
  Object.setPrototypeOf(hostSend, null);
  Object.freeze(hostSend);

  try {
    const setupFn = new vm.Script(INNER_SETUP_JS, { filename: 'codemode_setup.js' }).runInContext(ctx);
    onReplyJson = setupFn(hostSend, _JSON_stringify({
      runId,
      input: init.input ?? {},
      toolNames: Array.isArray(init.toolNames) ? init.toolNames : [],
    }));

    const syncTimeoutMs = Math.max(50, Math.min(60000, Number(init.timeoutMs) || 15000));
    const rawBody = _stripTs
      ? _stripTs(`async function __lin_body__() {\n${init.code}\n}`, { mode: 'strip' })
      : `async function __lin_body__() {\n${init.code}\n}`;

    // The wrapper only gives the body an async return context; it is not a security boundary
    // (user code still runs in `ctx`), so syntactic tricks around it grant nothing.
    const guarded = `${rawBody};\n__lin_body__()`;

    const script = new vm.Script(guarded, { filename: 'codemode_user_script.ts' });
    const rawResult = await script.runInContext(ctx, { timeout: syncTimeoutMs });
    const normalized = rawResult === undefined ? null : _JSON_parse(_JSON_stringify(rawResult));
    closed = true;
    onReplyJson = null;
    writeFrame({ kind: 'done', runId, ok: true, result: normalized });
  } catch (err) {
    closed = true;
    onReplyJson = null;
    const text = err && err.stack ? String(err.stack) : String(err);
    writeFrame({ kind: 'done', runId, ok: false, error: text });
  }
}

rl.on('line', (line) => {
  if (!line.trim()) return;
  let msg;
  try { msg = _JSON_parse(line); } catch { return; }
  if (!activeRun && msg.kind === 'init') {
    activeRun = true;
    runSandbox(msg).finally(() => {
      onReplyJson = null;
      activeRun = false;
      if (msg.keepAlive === false) {
        _setTimeout(() => _exit(0), 5);
      }
    });
    return;
  }
  if (msg.kind === 'shutdown') {
    _exit(0);
    return;
  }
  if (msg.kind === 'reply' && typeof onReplyJson === 'function') {
    try { onReplyJson(line); } catch {}
  }
});
";

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum SandboxFrame {
    Log {
        #[serde(default, rename = "runId")]
        run_id: String,
        text: String,
    },
    Rpc {
        #[serde(default, rename = "runId")]
        run_id: String,
        id: u64,
        op: String,
        #[serde(default)]
        payload: Value,
    },
    Done {
        #[serde(default, rename = "runId")]
        run_id: String,
        ok: bool,
        #[serde(default)]
        result: Value,
        #[serde(default)]
        error: Option<String>,
    },
}

#[derive(Debug, Serialize)]
struct ReplyFrame<'a> {
    kind: &'static str,
    #[serde(rename = "runId")]
    run_id: &'a str,
    id: u64,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

struct SandboxWorker {
    _guard: ChildGuard,
    stdin: ChildStdin,
    rx: mpsc::Receiver<Result<String, String>>,
    stderr_buf: Arc<Mutex<String>>,
}

static WARM_NODE_WORKERS: OnceLock<Mutex<Vec<SandboxWorker>>> = OnceLock::new();
static NODE_SUPPORTS_PERMISSION: OnceLock<AtomicBool> = OnceLock::new();

fn warm_pool() -> &'static Mutex<Vec<SandboxWorker>> {
    WARM_NODE_WORKERS.get_or_init(|| Mutex::new(Vec::with_capacity(WARM_POOL_CAPACITY)))
}

fn node_supports_permission(node_bin: &str) -> bool {
    let flag = NODE_SUPPORTS_PERMISSION.get_or_init(|| {
        // The real spawn restores `PATH`; the probe must do the same or a PATH-installed
        // node (`/opt/homebrew/bin`, nvm) is reported as "flag unsupported" and the sandbox
        // silently runs without Node's permission model.
        let mut cmd = Command::new(node_bin);
        cmd.env_clear();
        if let Ok(path) = std::env::var("PATH") {
            cmd.env("PATH", path);
        }
        let ok = cmd
            .args(["--permission", "-e", ""])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        AtomicBool::new(ok)
    });
    flag.load(Ordering::Relaxed)
}

fn acquire_worker() -> Result<SandboxWorker, String> {
    if let Ok(mut pool) = warm_pool().lock() {
        while let Some(mut w) = pool.pop() {
            if w._guard.0.try_wait().ok().flatten().is_none() {
                while w.rx.try_recv().is_ok() {}
                if let Ok(mut sb) = w.stderr_buf.lock() {
                    sb.clear();
                }
                return Ok(w);
            }
        }
    }
    spawn_node_sandbox()
}

fn release_worker(mut worker: SandboxWorker) {
    if worker._guard.0.try_wait().ok().flatten().is_some() {
        return;
    }
    if let Ok(mut pool) = warm_pool().lock()
        && pool.len() < WARM_POOL_CAPACITY
    {
        pool.push(worker);
        return;
    }
    let _ = writeln!(worker.stdin, r#"{{"kind":"shutdown"}}"#);
    let _ = worker.stdin.flush();
}

pub(crate) fn execute_js_script<H: McpHandler>(
    handler: Arc<H>,
    stash: Arc<SessionStash>,
    ctx: &RequestContext,
    opts: &ExecuteOptions,
) -> Result<ExecuteReport, String> {
    let tool_names: Vec<String> = handler.list_tools().into_iter().map(|t| t.name).collect();
    let mut tracker = ExecTracker::new(handler, stash, ctx.clone(), opts);
    tracker.check_alive()?;
    let run_id = crate::scalars::UuidVal::new_v4().to_string();
    let mut worker = acquire_worker()?;
    if let Err(send_err) = send_json_line(
        &mut worker.stdin,
        &json!({
            "kind": "init",
            "runId": run_id,
            "code": opts.code,
            "input": opts.input,
            "toolNames": tool_names,
            "timeoutMs": opts.timeout_ms,
            "keepAlive": true,
        }),
    ) {
        // Warm worker pipe closed concurrently; respawn once cleanly.
        worker = spawn_node_sandbox()?;
        send_json_line(
            &mut worker.stdin,
            &json!({
                "kind": "init",
                "runId": run_id,
                "code": opts.code,
                "input": opts.input,
                "toolNames": tool_names,
                "timeoutMs": opts.timeout_ms,
                "keepAlive": true,
            }),
        )
        .map_err(|_| send_err)?;
    }

    match drive_rpc_loop(
        &mut tracker,
        &run_id,
        &mut worker.stdin,
        &worker.rx,
        &worker.stderr_buf,
    ) {
        Ok(result_val) => {
            release_worker(worker);
            tracker.finish("typescript", result_val)
        }
        Err(err) => {
            // Drop/kill tainted or timed-out worker without returning it to the warm pool.
            drop(worker);
            Err(err)
        }
    }
}


fn spawn_node_sandbox() -> Result<SandboxWorker, String> {
    let node_bin = std::env::var("LIN_NODE_BIN")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "node".to_owned());
    let use_perm = node_supports_permission(&node_bin);
    let mut cmd = Command::new(&node_bin);
    cmd.env_clear();
    if let Ok(path) = std::env::var("PATH") {
        cmd.env("PATH", path);
    }
    cmd.arg("--no-warnings")
        .arg("--max-old-space-size=128")
        .arg("--disallow-code-generation-from-strings");
    if use_perm {
        cmd.arg("--permission");
    }
    cmd.arg("-e")
        .arg(NODE_BOOTSTRAP_JS)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| {
        format!(
            "failed to spawn `{node_bin}` for TypeScript Code Mode ({e}); install Node.js >= 22 or pass `language: \"linql\"` / `language: \"pipeline\"` for zero-subprocess execution"
        )
    })?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| "missing sandbox stdin pipe".to_owned())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "missing sandbox stdout pipe".to_owned())?;
    let stderr_buf = Arc::new(Mutex::new(String::new()));
    if let Some(stderr) = child.stderr.take() {
        let stderr_clone = Arc::clone(&stderr_buf);
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut chunk = [0u8; 1024];
            while let Ok(n) = reader.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                if let Ok(mut guard) = stderr_clone.lock()
                    && guard.len() < MAX_CAPTURED_STDERR_BYTES
                {
                    let rem = MAX_CAPTURED_STDERR_BYTES - guard.len();
                    guard.push_str(&String::from_utf8_lossy(&chunk[..n.min(rem)]));
                }
            }
        });
    }
    let (tx, rx) = mpsc::sync_channel(64);
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut total_bytes = 0usize;
        let mut line_buf = Vec::with_capacity(4096);
        loop {
            line_buf.clear();
            let n = match read_bounded_sandbox_line(&mut reader, &mut line_buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) => {
                    let _ = tx.send(Err(format!("sandbox stdout read error: {e}")));
                    break;
                }
            };
            total_bytes = total_bytes.saturating_add(n);
            if line_buf.len() > MAX_SANDBOX_LINE_BYTES
                || total_bytes > MAX_SANDBOX_TOTAL_STDOUT_BYTES
            {
                let _ = tx.send(Err(
                    "sandbox stdout exceeded maximum frame/output byte budget".to_owned(),
                ));
                break;
            }
            let mapped = String::from_utf8(line_buf.clone())
                .map_err(|e| format!("sandbox stdout invalid UTF-8: {e}"));
            if tx.send(mapped).is_err() {
                break;
            }
        }
    });
    Ok(SandboxWorker {
        _guard: ChildGuard(child),
        stdin,
        rx,
        stderr_buf,
    })
}

fn read_bounded_sandbox_line<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
) -> std::io::Result<usize> {
    let mut total = 0usize;
    loop {
        let avail = reader.fill_buf()?;
        if avail.is_empty() {
            return Ok(total);
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if out.len() <= MAX_SANDBOX_LINE_BYTES {
                let space = (MAX_SANDBOX_LINE_BYTES + 1).saturating_sub(out.len());
                let slice_end = take.min(space);
                out.extend_from_slice(&avail[..slice_end]);
            }
            reader.consume(take);
            total += take;
            while matches!(out.last(), Some(b'\n' | b'\r')) {
                out.pop();
            }
            return Ok(total);
        }
        let len = avail.len();
        if out.len() <= MAX_SANDBOX_LINE_BYTES {
            let space = (MAX_SANDBOX_LINE_BYTES + 1).saturating_sub(out.len());
            out.extend_from_slice(&avail[..len.min(space)]);
        }
        reader.consume(len);
        total += len;
        if total > MAX_SANDBOX_TOTAL_STDOUT_BYTES {
            return Ok(total);
        }
    }
}

fn drive_rpc_loop<H: McpHandler>(
    tracker: &mut ExecTracker<H>,
    expected_run_id: &str,
    stdin: &mut ChildStdin,
    rx: &mpsc::Receiver<Result<String, String>>,
    stderr_buf: &Arc<Mutex<String>>,
) -> Result<Value, String> {
    loop {
        let remaining = tracker.remaining_timeout()?;
        let wait = remaining.min(Duration::from_millis(POLL_QUANTUM_MS));
        let raw_line = match rx.recv_timeout(wait) {
            Ok(Ok(line)) => line,
            Ok(Err(err)) => return Err(err),
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                let diag = stderr_buf
                    .lock()
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty());
                return Err(match diag {
                    Some(msg) => format!(
                        "Code Mode sandbox terminated unexpectedly before returning a result: {msg}"
                    ),
                    None => {
                        "Code Mode sandbox terminated unexpectedly before returning a result"
                            .to_owned()
                    }
                });
            }
        };
        if raw_line.trim().is_empty() {
            continue;
        }
        let frame: SandboxFrame = serde_json::from_str(&raw_line)
            .map_err(|e| format!("malformed sandbox protocol frame: {e}"))?;
        match frame {
            SandboxFrame::Log { run_id, text } => {
                if run_id != expected_run_id {
                    return Err("sandbox runId mismatch on log frame".to_owned());
                }
                tracker.push_log(&text);
            }
            SandboxFrame::Rpc {
                run_id,
                id,
                op,
                payload,
            } => {
                if run_id != expected_run_id {
                    return Err("sandbox runId mismatch on rpc frame".to_owned());
                }
                let outcome = handle_sandbox_rpc(tracker, &op, payload);
                let reply = match outcome {
                    Ok(val) => ReplyFrame {
                        kind: "reply",
                        run_id: expected_run_id,
                        id,
                        ok: true,
                        value: Some(val),
                        error: None,
                    },
                    Err(err) => ReplyFrame {
                        kind: "reply",
                        run_id: expected_run_id,
                        id,
                        ok: false,
                        value: None,
                        error: Some(err),
                    },
                };
                send_json_line(stdin, &reply)?;
            }
            SandboxFrame::Done {
                run_id,
                ok,
                result,
                error,
            } => {
                if run_id != expected_run_id {
                    return Err("sandbox runId mismatch on done frame".to_owned());
                }
                return if ok {
                    Ok(result)
                } else {
                    Err(error.unwrap_or_else(|| "Code Mode script failed".to_owned()))
                };
            }
        }
    }
}

fn handle_sandbox_rpc<H: McpHandler>(
    tracker: &mut ExecTracker<H>,
    op: &str,
    payload: Value,
) -> Result<Value, String> {
    match op {
        "tool" => {
            let name = payload
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing tool name".to_owned())?;
            let args = payload.get("args").cloned().unwrap_or_else(|| json!({}));
            Ok(tracker.call_backend_tool(name, args)?.value)
        }
        "resource" => {
            let uri = payload
                .get("uri")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing resource uri".to_owned())?;
            tracker.read_resource(uri)
        }
        "search" => {
            let opts = SearchOptions {
                query: payload
                    .get("query")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                domain: payload
                    .get("domain")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                read_only_only: payload
                    .get("read_only_only")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                include_schemas: payload
                    .get("include_schemas")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                include_typescript: payload
                    .get("include_typescript")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
                include_linql_guide: payload
                    .get("include_linql_guide")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                limit: payload
                    .get("limit")
                    .and_then(Value::as_u64)
                    .map_or(20, |n| usize::try_from(n).unwrap_or(20).clamp(1, 100)),
            };
            tracker.search(&opts)
        }
        "stash_put" => {
            let key = payload
                .get("key")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing stash key".to_owned())?;
            let val = payload.get("value").cloned().unwrap_or(Value::Null);
            let summary = tracker.stash_put(key, &val)?;
            serde_json::to_value(summary).map_err(|e| e.to_string())
        }
        "stash_get" => {
            let key = payload
                .get("key")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing stash key".to_owned())?;
            tracker.stash_get(key)
        }
        "stash_list" => {
            let items = tracker.stash_list()?;
            serde_json::to_value(items).map_err(|e| e.to_string())
        }
        "stash_delete" => {
            let key = payload
                .get("key")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing stash key".to_owned())?;
            Ok(Value::Bool(tracker.stash_delete(key)?))
        }
        "stash_clear" => {
            let n = tracker.stash_clear()?;
            Ok(json!({ "cleared": n }))
        }
        other => Err(format!("unsupported sandbox host op `{other}`")),
    }
}

fn send_json_line<T: Serialize>(stdin: &mut ChildStdin, msg: &T) -> Result<(), String> {
    let encoded = serde_json::to_string(msg).map_err(|e| e.to_string())?;
    writeln!(stdin, "{encoded}").map_err(|e| format!("sandbox stdin write error: {e}"))?;
    stdin
        .flush()
        .map_err(|e| format!("sandbox stdin flush error: {e}"))
}
