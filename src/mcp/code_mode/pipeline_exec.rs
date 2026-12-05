//! Zero-subprocess in-process Code Mode executors:
//! 1. Native `linql` execution (`language: "linql"`) with `:param` / `$param` binding from `input`.
//! 2. Structured JSON `pipeline` execution (`language: "pipeline"` or `steps: [...]`) with `$var`,
//!    `${var.path}`, `if`/`else`, `for_each`, `assert`, `stash_put`/`stash_get`, and data `op`s.

use super::stash::SessionStash;
use super::tracker::ExecTracker;
use super::types::{ExecuteOptions, ExecuteReport};
use crate::mcp::context::RequestContext;
use crate::mcp::router::McpHandler;
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::sync::Arc;

const MAX_TOP_LEVEL_STEPS: usize = 64;
const MAX_TOTAL_EXECUTIONS: usize = 256;
const MAX_NESTING_DEPTH: usize = 8;
const MAX_PIPELINE_VALUE_BYTES: usize = 8 * 1024 * 1024;

fn estimate_value_bytes(val: &Value) -> usize {
    match val {
        Value::Null | Value::Bool(_) => 8,
        Value::Number(_) => 16,
        Value::String(s) => 24 + s.len(),
        Value::Array(items) => {
            let mut sum = 24usize;
            for item in items {
                sum = sum.saturating_add(estimate_value_bytes(item));
                if sum > MAX_PIPELINE_VALUE_BYTES {
                    return sum;
                }
            }
            sum
        }
        Value::Object(map) => {
            let mut sum = 32usize;
            for (k, v) in map {
                sum = sum
                    .saturating_add(24 + k.len())
                    .saturating_add(estimate_value_bytes(v));
                if sum > MAX_PIPELINE_VALUE_BYTES {
                    return sum;
                }
            }
            sum
        }
    }
}

fn ensure_value_within_budget(val: &Value) -> Result<(), String> {
    if estimate_value_bytes(val) > MAX_PIPELINE_VALUE_BYTES {
        return Err(format!(
            "pipeline value exceeded maximum working-set budget ({} bytes)",
            MAX_PIPELINE_VALUE_BYTES
        ));
    }
    Ok(())
}

pub(crate) fn execute_linql_script<H: McpHandler>(
    handler: Arc<H>,
    stash: Arc<SessionStash>,
    ctx: &RequestContext,
    opts: &ExecuteOptions,
) -> Result<ExecuteReport, String> {
    let mut tracker = ExecTracker::new(handler, stash, ctx.clone(), opts);
    tracker.check_alive()?;
    let cleaned = strip_linql_pragma(&opts.code);
    if cleaned.is_empty() {
        return Err("empty LinQL Code Mode script".to_owned());
    }

    let tool_name = if tracker.is_read_only() {
        "lin_query"
    } else {
        match crate::parse::parse_program(cleaned) {
            Ok(stmts) if !stmts.is_empty() => {
                let is_ro = stmts.iter().all(|s| {
                    matches!(
                        s,
                        crate::ast::Stmt::Query(_)
                            | crate::ast::Stmt::Let { .. }
                            | crate::ast::Stmt::IdbSlice { .. }
                    )
                });
                if is_ro { "lin_query" } else { "lin_execute" }
            }
            Ok(_) => return Err("empty LinQL Code Mode script".to_owned()),
            Err(e) => return Err(format!("LinQL compile check failed: {}", e.message)),
        }
    };

    let has_params = opts.input.as_object().is_some_and(|m| !m.is_empty());
    let mut call_args = Map::new();
    if tool_name == "lin_query" {
        call_args.insert("query".to_owned(), Value::String(cleaned.to_owned()));
    } else {
        call_args.insert("statement".to_owned(), Value::String(cleaned.to_owned()));
    }
    if has_params {
        call_args.insert("params".to_owned(), opts.input.clone());
    }
    let outcome = tracker.call_backend_tool(tool_name, Value::Object(call_args))?;
    tracker.finish("linql", outcome.value)
}

fn strip_linql_pragma(code: &str) -> &str {
    let mut rest = code.trim();
    loop {
        if let Some(after) = rest.strip_prefix("//").or_else(|| rest.strip_prefix("--")) {
            if let Some(nl) = after.find('\n') {
                rest = after[nl + 1..].trim_start();
                continue;
            }
            return "";
        }
        break;
    }
    rest
}

pub(crate) fn execute_pipeline_script<H: McpHandler>(
    handler: Arc<H>,
    stash: Arc<SessionStash>,
    ctx: &RequestContext,
    opts: &ExecuteOptions,
) -> Result<ExecuteReport, String> {
    let mut tracker = ExecTracker::new(handler, stash, ctx.clone(), opts);
    tracker.check_alive()?;

    let spec_val = match &opts.steps_payload {
        Some(v) => v.clone(),
        None => serde_json::from_str::<Value>(&opts.code)
            .map_err(|e| format!("invalid pipeline JSON payload: {e}"))?,
    };
    let Some(obj) = spec_val.as_object() else {
        return Err("pipeline payload must be a JSON object with `steps`".to_owned());
    };
    let Some(steps) = obj.get("steps").and_then(Value::as_array) else {
        return Err("pipeline requires a non-empty `steps` array".to_owned());
    };
    if steps.is_empty() || steps.len() > MAX_TOP_LEVEL_STEPS {
        return Err(format!(
            "pipeline `steps` must contain 1..={MAX_TOP_LEVEL_STEPS} items"
        ));
    }

    let mut initial_vars = Map::new();
    if let Some(in_obj) = opts.input.as_object() {
        for (k, v) in in_obj {
            initial_vars.insert(k.clone(), v.clone());
        }
        initial_vars.insert("input".to_owned(), opts.input.clone());
    }
    if let Some(vars_obj) = obj.get("vars").and_then(Value::as_object) {
        for (k, v) in vars_obj {
            initial_vars.insert(k.clone(), v.clone());
        }
    }

    let stop_on_error = obj
        .get("stopOnError")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let include_trace = obj
        .get("includeTrace")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut env = PipelineEnv {
        vars: initial_vars,
        last: Value::Null,
        executions: 0,
        stop_on_error,
        include_trace,
        trace: Vec::new(),
    };

    run_steps(steps, 0, &mut env, &mut tracker)?;

    let final_result = match obj.get("return") {
        Some(ret_tmpl) => resolve_value(ret_tmpl, &env)?,
        None => env.last.clone(),
    };
    let wrapped = if env.include_trace {
        json!({
            "value": final_result,
            "stepsExecuted": env.executions,
            "trace": env.trace,
        })
    } else {
        final_result
    };
    tracker.finish("pipeline", wrapped)
}

struct PipelineEnv {
    vars: Map<String, Value>,
    last: Value,
    executions: usize,
    stop_on_error: bool,
    include_trace: bool,
    trace: Vec<Value>,
}

fn run_steps<H: McpHandler>(
    steps: &[Value],
    depth: usize,
    env: &mut PipelineEnv,
    tracker: &mut ExecTracker<H>,
) -> Result<Value, String> {
    if depth >= MAX_NESTING_DEPTH {
        return Err(format!(
            "pipeline nesting depth exceeded maximum of {MAX_NESTING_DEPTH}"
        ));
    }
    for (idx, step_val) in steps.iter().enumerate() {
        tracker.check_alive()?;
        let Some(step) = step_val.as_object() else {
            return Err(format!("step {idx} must be a JSON object"));
        };
        let (kind, output) = match execute_single_step(step, depth, env, tracker) {
            Ok((k, val)) => (k, val),
            Err(err) => {
                if env.stop_on_error {
                    let k = step_kind(step).unwrap_or("step");
                    return Err(format!("step {idx} ({k}) failed: {err}"));
                }
                let k = step_kind(step).unwrap_or("step");
                let err_val = json!({ "ok": false, "error": err });
                if let Some(binding) = step.get("as").and_then(Value::as_str)
                    && !binding.is_empty()
                {
                    env.vars.insert(binding.to_owned(), err_val.clone());
                }
                env.last = err_val;
                if env.include_trace {
                    env.trace.push(json!({
                        "index": idx,
                        "depth": depth,
                        "kind": k,
                        "ok": false,
                        "error": err,
                    }));
                }
                continue;
            }
        };

        if let Some(as_val) = step.get("as") {
            let Some(binding) = as_val.as_str().filter(|s| !s.is_empty()) else {
                return Err(format!("step {idx} `as` must be a non-empty string"));
            };
            env.vars.insert(binding.to_owned(), output.clone());
        }
        env.last = output;
        if env.include_trace {
            let mut entry = json!({
                "index": idx,
                "depth": depth,
                "kind": kind,
                "ok": true,
            });
            if let Some(as_name) = step.get("as").and_then(Value::as_str) {
                entry["as"] = json!(as_name);
            }
            if let Some(tool_name) = step.get("tool").and_then(Value::as_str) {
                entry["tool"] = json!(tool_name);
            }
            env.trace.push(entry);
        }
    }
    Ok(env.last.clone())
}

fn step_kind(step: &Map<String, Value>) -> Option<&'static str> {
    for k in [
        "tool",
        "resource",
        "set",
        "op",
        "if",
        "for_each",
        "assert",
        "stash_put",
        "stash_get",
        "log",
    ] {
        if step.contains_key(k) {
            return Some(k);
        }
    }
    None
}

fn execute_single_step<H: McpHandler>(
    step: &Map<String, Value>,
    depth: usize,
    env: &mut PipelineEnv,
    tracker: &mut ExecTracker<H>,
) -> Result<(&'static str, Value), String> {
    env.executions += 1;
    if env.executions > MAX_TOTAL_EXECUTIONS {
        return Err(format!(
            "pipeline execution budget exceeded (max {MAX_TOTAL_EXECUTIONS} steps)"
        ));
    }

    let kinds = [
        "tool",
        "resource",
        "set",
        "op",
        "if",
        "for_each",
        "assert",
        "stash_put",
        "stash_get",
        "log",
    ];
    let present: usize = kinds.iter().filter(|k| step.contains_key(**k)).count();
    if present != 1 {
        return Err(
            "step must contain exactly one of: tool, resource, set, op, if, for_each, assert, stash_put, stash_get, log"
                .to_owned(),
        );
    }

    if let Some(tool_val) = step.get("tool") {
        let resolved_name = resolve_value(tool_val, env)?;
        let Some(name) = resolved_name.as_str() else {
            return Err("`tool` name must resolve to a string".to_owned());
        };
        let args = match step.get("args") {
            None | Some(Value::Null) => json!({}),
            Some(tmpl) => resolve_value(tmpl, env)?,
        };
        let out = tracker.call_backend_tool(name, args)?;
        return Ok(("tool", out.value));
    }

    if let Some(res_val) = step.get("resource") {
        let resolved_uri = resolve_value(res_val, env)?;
        let Some(uri) = resolved_uri.as_str() else {
            return Err("`resource` URI must resolve to a string".to_owned());
        };
        return Ok(("resource", tracker.read_resource(uri)?));
    }

    if let Some(var_val) = step.get("set") {
        let Some(var_name) = var_val.as_str().filter(|s| !s.is_empty()) else {
            return Err("`set` must be a non-empty variable name".to_owned());
        };
        let Some(val_tmpl) = step.get("value") else {
            return Err("`set` step requires a `value` field".to_owned());
        };
        let resolved = resolve_value(val_tmpl, env)?;
        ensure_value_within_budget(&resolved)?;
        env.vars.insert(var_name.to_owned(), resolved.clone());
        let total_vars: usize = env
            .vars
            .iter()
            .map(|(k, v)| 24 + k.len() + estimate_value_bytes(v))
            .sum();
        if total_vars > MAX_PIPELINE_VALUE_BYTES {
            return Err(format!(
                "pipeline variables exceeded maximum memory budget ({} bytes)",
                MAX_PIPELINE_VALUE_BYTES
            ));
        }
        return Ok(("set", resolved));
    }

    if let Some(key_tmpl) = step.get("stash_put") {
        let resolved_key = resolve_value(key_tmpl, env)?;
        let Some(key) = resolved_key.as_str() else {
            return Err("`stash_put` key must resolve to a string".to_owned());
        };
        let val = match step.get("value") {
            Some(v) => resolve_value(v, env)?,
            None => env.last.clone(),
        };
        let summary = tracker.stash_put(key, &val)?;
        let json_sum = serde_json::to_value(summary).map_err(|e| e.to_string())?;
        return Ok(("stash_put", json_sum));
    }

    if let Some(key_tmpl) = step.get("stash_get") {
        let resolved_key = resolve_value(key_tmpl, env)?;
        let Some(key) = resolved_key.as_str() else {
            return Err("`stash_get` key must resolve to a string".to_owned());
        };
        return Ok(("stash_get", tracker.stash_get(key)?));
    }

    if let Some(log_tmpl) = step.get("log") {
        let resolved = resolve_value(log_tmpl, env)?;
        let text = value_to_display_string(&resolved);
        tracker.push_log(&text);
        return Ok(("log", Value::String(text)));
    }

    if let Some(op_val) = step.get("op") {
        let Some(op_name) = op_val.as_str() else {
            return Err("`op` must be a string".to_owned());
        };
        let res = execute_op(op_name, step, env, tracker)?;
        ensure_value_within_budget(&res)?;
        return Ok(("op", res));
    }

    if let Some(cond_val) = step.get("if") {
        let Some(then_steps) = step.get("then").and_then(Value::as_array) else {
            return Err("`if` step requires a `then` array".to_owned());
        };
        let branch = if eval_condition(cond_val, &env.last, env)? {
            then_steps.as_slice()
        } else if let Some(else_val) = step.get("else") {
            let Some(else_steps) = else_val.as_array() else {
                return Err("`if` step `else` must be an array".to_owned());
            };
            else_steps.as_slice()
        } else {
            return Ok(("if", env.last.clone()));
        };
        let out = run_steps(branch, depth + 1, env, tracker)?;
        return Ok(("if", out));
    }

    if let Some(iter_tmpl) = step.get("for_each") {
        let Some(body_steps) = step.get("steps").and_then(Value::as_array) else {
            return Err("`for_each` step requires a `steps` array".to_owned());
        };
        let item_var = step
            .get("item")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("item");
        let index_var = step
            .get("index")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("index");

        let resolved_items = resolve_value(iter_tmpl, env)?;
        let Some(items) = resolved_items.as_array() else {
            return Err("`for_each` target must resolve to a JSON array".to_owned());
        };
        let prev_item = env.vars.get(item_var).cloned();
        let prev_index = env.vars.get(index_var).cloned();
        let mut results = Vec::with_capacity(items.len());
        let loop_res = (|| -> Result<(), String> {
            for (idx, item) in items.iter().enumerate() {
                env.vars.insert(item_var.to_owned(), item.clone());
                env.vars.insert(index_var.to_owned(), json!(idx));
                env.last = item.clone();
                results.push(run_steps(body_steps, depth + 1, env, tracker)?);
            }
            Ok(())
        })();
        restore_var(&mut env.vars, item_var, prev_item);
        restore_var(&mut env.vars, index_var, prev_index);
        loop_res?;
        return Ok(("for_each", Value::Array(results)));
    }

    if let Some(cond_val) = step.get("assert") {
        if eval_condition(cond_val, &env.last, env)? {
            return Ok(("assert", Value::Bool(true)));
        }
        let msg = match step.get("message") {
            Some(m) => value_to_display_string(&resolve_value(m, env)?),
            None => "Pipeline assertion failed".to_owned(),
        };
        return Err(msg);
    }

    Err("invalid pipeline step".to_owned())
}

fn restore_var(vars: &mut Map<String, Value>, name: &str, prev: Option<Value>) {
    match prev {
        Some(v) => {
            vars.insert(name.to_owned(), v);
        }
        None => {
            vars.remove(name);
        }
    }
}

fn execute_op<H: McpHandler>(
    op_name: &str,
    step: &Map<String, Value>,
    env: &PipelineEnv,
    tracker: &ExecTracker<H>,
) -> Result<Value, String> {
    let input = match step.get("input") {
        Some(tmpl) => resolve_value(tmpl, env)?,
        None => env.last.clone(),
    };
    match op_name {
        "get" => {
            let Some(path) = step.get("path").and_then(Value::as_str) else {
                return Err("op `get` requires a `path` string".to_owned());
            };
            Ok(navigate_path(&input, path).cloned().unwrap_or(Value::Null))
        }
        "len" => match &input {
            Value::Array(items) => Ok(json!(items.len())),
            Value::Object(map) => Ok(json!(map.len())),
            Value::String(s) => Ok(json!(s.chars().count())),
            Value::Null => Ok(json!(0)),
            _ => Err("op `len` expects array, object, string, or null".to_owned()),
        },
        "keys" => match &input {
            Value::Object(map) => Ok(Value::Array(
                map.keys().map(|k| Value::String(k.clone())).collect(),
            )),
            _ => Err("op `keys` expects an object".to_owned()),
        },
        "values" => match &input {
            Value::Object(map) => Ok(Value::Array(map.values().cloned().collect())),
            _ => Err("op `values` expects an object".to_owned()),
        },
        "pick" | "omit" => {
            let fields = required_fields_list(step, op_name)?;
            let keep = op_name == "pick";
            match &input {
                Value::Object(map) => Ok(Value::Object(filter_fields(map, &fields, keep))),
                Value::Array(items) => {
                    let mut out = Vec::with_capacity(items.len());
                    for item in items {
                        let Some(map) = item.as_object() else {
                            return Err(format!("op `{op_name}` array elements must be objects"));
                        };
                        out.push(Value::Object(filter_fields(map, &fields, keep)));
                    }
                    Ok(Value::Array(out))
                }
                _ => Err(format!("op `{op_name}` expects object or array of objects")),
            }
        }
        "filter" => {
            let Some(items) = input.as_array() else {
                return Err("op `filter` expects an array input".to_owned());
            };
            let Some(cond) = step.get("where") else {
                return Err("op `filter` requires a `where` condition".to_owned());
            };
            let mut out = Vec::new();
            let mut sub = clone_sub_env(env);
            for (idx, item) in items.iter().enumerate() {
                if idx & 63 == 0 {
                    tracker.check_alive()?;
                }
                sub.vars.insert("item".to_owned(), item.clone());
                sub.vars.insert("index".to_owned(), json!(idx));
                if eval_condition(cond, item, &sub)? {
                    out.push(item.clone());
                }
            }
            Ok(Value::Array(out))
        }
        "find" => {
            let Some(items) = input.as_array() else {
                return Err("op `find` expects an array input".to_owned());
            };
            let Some(cond) = step.get("where") else {
                return Err("op `find` requires a `where` condition".to_owned());
            };
            let mut sub = clone_sub_env(env);
            for (idx, item) in items.iter().enumerate() {
                if idx & 63 == 0 {
                    tracker.check_alive()?;
                }
                sub.vars.insert("item".to_owned(), item.clone());
                sub.vars.insert("index".to_owned(), json!(idx));
                if eval_condition(cond, item, &sub)? {
                    return Ok(item.clone());
                }
            }
            Ok(Value::Null)
        }
        "map" => {
            let Some(items) = input.as_array() else {
                return Err("op `map` expects an array input".to_owned());
            };
            let Some(select_tmpl) = step.get("select") else {
                return Err("op `map` requires a `select` template".to_owned());
            };
            let mut out = Vec::with_capacity(items.len());
            let mut sub = clone_sub_env(env);
            let mut acc_bytes = 24usize;
            for (idx, item) in items.iter().enumerate() {
                if idx & 63 == 0 {
                    tracker.check_alive()?;
                }
                sub.vars.insert("item".to_owned(), item.clone());
                sub.vars.insert("index".to_owned(), json!(idx));
                sub.last = item.clone();
                let mapped = resolve_value(select_tmpl, &sub)?;
                acc_bytes = acc_bytes.saturating_add(estimate_value_bytes(&mapped));
                if acc_bytes > MAX_PIPELINE_VALUE_BYTES {
                    return Err(format!(
                        "pipeline `map` output exceeded maximum working-set budget ({} bytes)",
                        MAX_PIPELINE_VALUE_BYTES
                    ));
                }
                out.push(mapped);
            }
            Ok(Value::Array(out))
        }
        "slice" => {
            let start_idx = match step.get("start") {
                None | Some(Value::Null) => 0isize,
                Some(v) => resolve_value(v, env)?
                    .as_i64()
                    .and_then(|n| isize::try_from(n).ok())
                    .ok_or("op `slice` `start` must be an integer")?,
            };
            let end_opt = match step.get("end") {
                None | Some(Value::Null) => None,
                Some(v) => Some(
                    resolve_value(v, env)?
                        .as_i64()
                        .and_then(|n| isize::try_from(n).ok())
                        .ok_or("op `slice` `end` must be an integer")?,
                ),
            };
            match &input {
                Value::Array(items) => {
                    let (s, e) = normalize_slice_bounds(items.len(), start_idx, end_opt);
                    Ok(Value::Array(items[s..e].to_vec()))
                }
                Value::String(text) => {
                    let chars: Vec<char> = text.chars().collect();
                    let (s, e) = normalize_slice_bounds(chars.len(), start_idx, end_opt);
                    Ok(Value::String(chars[s..e].iter().collect()))
                }
                _ => Err("op `slice` expects array or string".to_owned()),
            }
        }
        "merge" => {
            let Some(mut base) = input.as_object().cloned() else {
                return Err("op `merge` expects an object input".to_owned());
            };
            let Some(with_tmpl) = step.get("with") else {
                return Err("op `merge` requires a `with` object".to_owned());
            };
            let resolved = resolve_value(with_tmpl, env)?;
            let Some(extra) = resolved.as_object() else {
                return Err("op `merge` `with` must resolve to an object".to_owned());
            };
            for (k, v) in extra {
                base.insert(k.clone(), v.clone());
            }
            Ok(Value::Object(base))
        }
        "parse_json" => {
            let Some(text) = input.as_str() else {
                return Err("op `parse_json` expects a string input".to_owned());
            };
            serde_json::from_str(text).map_err(|e| format!("op `parse_json` invalid JSON: {e}"))
        }
        "stringify_json" => serde_json::to_string(&input)
            .map(Value::String)
            .map_err(|e| e.to_string()),
        other => Err(format!("unknown pipeline op `{other}`")),
    }
}

fn clone_sub_env(env: &PipelineEnv) -> PipelineEnv {
    PipelineEnv {
        vars: env.vars.clone(),
        last: env.last.clone(),
        executions: env.executions,
        stop_on_error: env.stop_on_error,
        include_trace: false,
        trace: Vec::new(),
    }
}

fn required_fields_list(
    step: &Map<String, Value>,
    op_name: &str,
) -> Result<BTreeSet<String>, String> {
    let Some(arr) = step.get("fields").and_then(Value::as_array) else {
        return Err(format!("op `{op_name}` requires a `fields` array"));
    };
    let mut out = BTreeSet::new();
    for v in arr {
        let Some(s) = v.as_str() else {
            return Err(format!("op `{op_name}` `fields` elements must be strings"));
        };
        out.insert(s.to_owned());
    }
    Ok(out)
}

fn filter_fields(
    map: &Map<String, Value>,
    fields: &BTreeSet<String>,
    keep: bool,
) -> Map<String, Value> {
    map.iter()
        .filter(|(k, _)| fields.contains(*k) == keep)
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

fn normalize_slice_bounds(len: usize, start: isize, end: Option<isize>) -> (usize, usize) {
    let clamp = |idx: isize| -> usize {
        let n = if idx < 0 { len as isize + idx } else { idx };
        n.clamp(0, len as isize) as usize
    };
    let s = clamp(start);
    let e = end.map_or(len, clamp);
    if e < s { (s, s) } else { (s, e) }
}

fn eval_condition(cond: &Value, subject: &Value, env: &PipelineEnv) -> Result<bool, String> {
    match cond {
        Value::Bool(b) => Ok(*b),
        Value::String(expr) => {
            if expr.starts_with('$') {
                Ok(is_truthy(&resolve_reference(expr, env)?))
            } else {
                Ok(navigate_path(subject, expr).is_some_and(is_truthy))
            }
        }
        Value::Object(obj) => {
            if let Some(all) = obj.get("all").and_then(Value::as_array) {
                for sub in all {
                    if !eval_condition(sub, subject, env)? {
                        return Ok(false);
                    }
                }
                return Ok(true);
            }
            if let Some(any) = obj.get("any").and_then(Value::as_array) {
                for sub in any {
                    if eval_condition(sub, subject, env)? {
                        return Ok(true);
                    }
                }
                return Ok(false);
            }
            if let Some(not) = obj.get("not") {
                return Ok(!eval_condition(not, subject, env)?);
            }
            let target = if let Some(val_tmpl) = obj.get("value") {
                resolve_value(val_tmpl, env)?
            } else if let Some(path_str) = obj.get("path").and_then(Value::as_str) {
                if path_str.starts_with('$') {
                    resolve_reference(path_str, env)?
                } else {
                    navigate_path(subject, path_str)
                        .cloned()
                        .unwrap_or(Value::Null)
                }
            } else {
                subject.clone()
            };
            if let Some(rhs) = obj.get("eq") {
                return Ok(json_eq(&target, &resolve_value(rhs, env)?));
            }
            if let Some(rhs) = obj.get("neq") {
                return Ok(!json_eq(&target, &resolve_value(rhs, env)?));
            }
            if let Some(rhs) = obj.get("gt") {
                return compare_numbers(&target, &resolve_value(rhs, env)?, |a, b| a > b);
            }
            if let Some(rhs) = obj.get("gte") {
                return compare_numbers(&target, &resolve_value(rhs, env)?, |a, b| a >= b);
            }
            if let Some(rhs) = obj.get("lt") {
                return compare_numbers(&target, &resolve_value(rhs, env)?, |a, b| a < b);
            }
            if let Some(rhs) = obj.get("lte") {
                return compare_numbers(&target, &resolve_value(rhs, env)?, |a, b| a <= b);
            }
            if let Some(needle_tmpl) = obj.get("contains") {
                let needle = resolve_value(needle_tmpl, env)?;
                return match (&target, &needle) {
                    (Value::String(hay), Value::String(pat)) => Ok(hay.contains(pat.as_str())),
                    (Value::Array(items), val) => Ok(items.iter().any(|x| json_eq(x, val))),
                    (Value::Object(map), Value::String(k)) => Ok(map.contains_key(k)),
                    _ => Ok(false),
                };
            }
            if let Some(want) = obj.get("exists").and_then(Value::as_bool) {
                return Ok((!target.is_null()) == want);
            }
            if obj.contains_key("path") || obj.contains_key("value") {
                return Ok(is_truthy(&target));
            }
            Err("invalid condition object".to_owned())
        }
        _ => Err("condition must be boolean, string path/ref, or object".to_owned()),
    }
}

fn json_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(na), Value::Number(nb)) => {
            na == nb
                || matches!(
                    (na.as_f64(), nb.as_f64()),
                    (Some(fa), Some(fb)) if fa == fb
                )
        }
        _ => a == b,
    }
}

fn compare_numbers<F: FnOnce(f64, f64) -> bool>(
    a: &Value,
    b: &Value,
    cmp: F,
) -> Result<bool, String> {
    let (Some(fa), Some(fb)) = (a.as_f64(), b.as_f64()) else {
        return Ok(false);
    };
    Ok(cmp(fa, fb))
}

fn is_truthy(val: &Value) -> bool {
    match val {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        Value::Array(arr) => !arr.is_empty(),
        Value::Object(obj) => !obj.is_empty(),
    }
}

fn resolve_value(template: &Value, env: &PipelineEnv) -> Result<Value, String> {
    match template {
        Value::Null | Value::Bool(_) | Value::Number(_) => Ok(template.clone()),
        Value::String(s) => resolve_string(s, env),
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            let mut acc_bytes = 24usize;
            for item in items {
                let resolved = resolve_value(item, env)?;
                acc_bytes = acc_bytes.saturating_add(estimate_value_bytes(&resolved));
                if acc_bytes > MAX_PIPELINE_VALUE_BYTES {
                    return Err(format!(
                        "pipeline array value exceeded maximum working-set budget ({} bytes)",
                        MAX_PIPELINE_VALUE_BYTES
                    ));
                }
                out.push(resolved);
            }
            Ok(Value::Array(out))
        }
        Value::Object(obj) => {
            let mut out = Map::with_capacity(obj.len());
            let mut acc_bytes = 32usize;
            for (k, v) in obj {
                let resolved = resolve_value(v, env)?;
                acc_bytes = acc_bytes
                    .saturating_add(24 + k.len())
                    .saturating_add(estimate_value_bytes(&resolved));
                if acc_bytes > MAX_PIPELINE_VALUE_BYTES {
                    return Err(format!(
                        "pipeline object value exceeded maximum working-set budget ({} bytes)",
                        MAX_PIPELINE_VALUE_BYTES
                    ));
                }
                out.insert(k.clone(), resolved);
            }
            Ok(Value::Object(out))
        }
    }
}

fn resolve_string(input: &str, env: &PipelineEnv) -> Result<Value, String> {
    if let Some(escaped) = input.strip_prefix("$$")
        && !input.contains("${")
    {
        return Ok(Value::String(format!("${escaped}")));
    }
    if input.starts_with('$') && !input.starts_with("${") && !input.contains("${") {
        return resolve_reference(input, env);
    }
    if !input.contains("${") {
        return Ok(Value::String(input.to_owned()));
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(dollar_idx) = rest.find('$') {
        out.push_str(&rest[..dollar_idx]);
        let after = &rest[dollar_idx..];
        if let Some(after_esc) = after.strip_prefix("$${") {
            out.push_str("${");
            rest = after_esc;
            continue;
        }
        if let Some(after_brace) = after.strip_prefix("${") {
            let Some(close_idx) = after_brace.find('}') else {
                return Err(format!("unclosed interpolation in `{input}`"));
            };
            let expr = after_brace[..close_idx].trim();
            if expr.is_empty() {
                return Err(format!("empty interpolation `${{}}` in `{input}`"));
            }
            let val = resolve_reference_body(expr, env)?;
            let piece = value_to_display_string(&val);
            if out.len().saturating_add(piece.len()) > MAX_PIPELINE_VALUE_BYTES {
                return Err(format!(
                    "pipeline string interpolation exceeded maximum working-set budget ({} bytes)",
                    MAX_PIPELINE_VALUE_BYTES
                ));
            }
            out.push_str(&piece);
            rest = &after_brace[close_idx + 1..];
        } else {
            out.push('$');
            rest = &after[1..];
        }
    }
    out.push_str(rest);
    Ok(Value::String(out))
}

fn value_to_display_string(val: &Value) -> String {
    match val {
        Value::String(s) => s.clone(),
        Value::Null => "null".to_owned(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::Array(_) | Value::Object(_) => serde_json::to_string(val).unwrap_or_default(),
    }
}

fn resolve_reference(expr: &str, env: &PipelineEnv) -> Result<Value, String> {
    let body = expr
        .strip_prefix('$')
        .ok_or_else(|| format!("invalid variable reference `{expr}`"))?;
    resolve_reference_body(body, env)
}

fn resolve_reference_body(body: &str, env: &PipelineEnv) -> Result<Value, String> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Err("empty variable reference `$`".to_owned());
    }
    let split_idx = trimmed.find(['.', '[']).unwrap_or(trimmed.len());
    let root = &trimmed[..split_idx];
    let tail = &trimmed[split_idx..];

    let base_owned: Option<Value>;
    let base_ref: &Value = match root {
        "last" => &env.last,
        "vars" => {
            base_owned = Some(Value::Object(env.vars.clone()));
            base_owned.as_ref().unwrap_or(&Value::Null)
        }
        name => match env.vars.get(name) {
            Some(v) => v,
            None => return Ok(Value::Null),
        },
    };
    if tail.is_empty() {
        return Ok(base_ref.clone());
    }
    Ok(navigate_path(base_ref, tail)
        .cloned()
        .unwrap_or(Value::Null))
}

enum PathSegment<'a> {
    Key(&'a str),
    Index(usize),
}

fn parse_path_segments(path: &str) -> Vec<PathSegment<'_>> {
    let mut segments = Vec::new();
    let mut i = 0usize;
    let bytes = path.as_bytes();
    while i < bytes.len() {
        match bytes[i] {
            b'.' => i += 1,
            b'[' => {
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i] != b']' {
                    i += 1;
                }
                let inner = path[start..i].trim();
                if i < bytes.len() && bytes[i] == b']' {
                    i += 1;
                }
                if let Ok(idx) = inner.parse::<usize>() {
                    segments.push(PathSegment::Index(idx));
                } else {
                    segments.push(PathSegment::Key(inner.trim_matches(['"', '\''])));
                }
            }
            _ => {
                let start = i;
                while i < bytes.len() && bytes[i] != b'.' && bytes[i] != b'[' {
                    i += 1;
                }
                let tok = &path[start..i];
                if let Ok(idx) = tok.parse::<usize>() {
                    segments.push(PathSegment::Index(idx));
                } else if !tok.is_empty() {
                    segments.push(PathSegment::Key(tok));
                }
            }
        }
    }
    segments
}

fn navigate_path<'a>(mut current: &'a Value, path: &str) -> Option<&'a Value> {
    for seg in parse_path_segments(path) {
        current = match (current, seg) {
            (Value::Object(map), PathSegment::Key(k)) => map.get(k)?,
            (Value::Array(items), PathSegment::Index(i)) => items.get(i)?,
            _ => return None,
        };
    }
    Some(current)
}
