//! Shared execution budget, read-only policy, logging, and host RPC dispatch for Code Mode.

use super::stash::{SessionStash, StashEntrySummary};
use super::types::{
    AttachmentSummary, CODE_MODE_MAX_LOG_CHARS, CODE_MODE_MAX_LOG_ENTRIES,
    CODE_MODE_MAX_RESULT_BYTES, CODE_MODE_MAX_STASH_OPS, ExecuteOptions, ExecuteReport,
    ExtractedCallOutcome, SearchOptions, ToolCallTrace, extract_call_outcome,
};
use crate::mcp::context::RequestContext;
use crate::mcp::router::McpHandler;
use crate::mcp::types::{ContentBlock, ToolDef};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(crate) struct ExecTracker<H: McpHandler> {
    handler: Arc<H>,
    stash: Arc<SessionStash>,
    ctx: RequestContext,
    tool_map: HashMap<String, ToolDef>,
    read_only: bool,
    max_tool_calls: usize,
    stash_ops: usize,
    started_at: Instant,
    deadline: Instant,
    logs: Vec<String>,
    log_chars: usize,
    logs_truncated: bool,
    tool_calls: Vec<ToolCallTrace>,
    attachments: Vec<AttachmentSummary>,
    raw_attachments: Vec<ContentBlock>,
}

impl<H: McpHandler> ExecTracker<H> {
    pub(crate) fn new(
        handler: Arc<H>,
        stash: Arc<SessionStash>,
        ctx: RequestContext,
        opts: &ExecuteOptions,
    ) -> Self {
        let tool_map = handler
            .list_tools()
            .into_iter()
            .map(|t| (t.name.clone(), t))
            .collect();
        let started_at = Instant::now();
        let bounded_ms = opts.timeout_ms.min(3_600_000);
        let deadline = started_at
            .checked_add(Duration::from_millis(bounded_ms))
            .unwrap_or(started_at + Duration::from_secs(3600));
        Self {
            handler,
            stash,
            ctx,
            tool_map,
            read_only: opts.read_only,
            max_tool_calls: opts.max_tool_calls,
            stash_ops: 0,
            started_at,
            deadline,
            logs: Vec::new(),
            log_chars: 0,
            logs_truncated: false,
            tool_calls: Vec::new(),
            attachments: Vec::new(),
            raw_attachments: Vec::new(),
        }
    }

    pub(crate) fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub(crate) fn check_alive(&self) -> Result<(), String> {
        if self.ctx.is_cancelled() {
            return Err("Code Mode execution cancelled".to_owned());
        }
        if Instant::now() > self.deadline {
            return Err("Code Mode execution timed out".to_owned());
        }
        Ok(())
    }

    pub(crate) fn remaining_timeout(&self) -> Result<Duration, String> {
        self.check_alive()?;
        Ok(self.deadline.saturating_duration_since(Instant::now()))
    }

    pub(crate) fn push_log(&mut self, line: &str) {
        if self.logs.len() >= CODE_MODE_MAX_LOG_ENTRIES || self.log_chars >= CODE_MODE_MAX_LOG_CHARS
        {
            self.logs_truncated = true;
            return;
        }
        let budget = CODE_MODE_MAX_LOG_CHARS.saturating_sub(self.log_chars);
        if line.len() > budget {
            let clipped = floor_char_boundary(line, budget);
            self.logs.push(format!("{}...", &line[..clipped]));
            self.log_chars = CODE_MODE_MAX_LOG_CHARS;
            self.logs_truncated = true;
        } else {
            self.log_chars += line.len();
            self.logs.push(line.to_owned());
        }
    }

    pub(crate) fn call_backend_tool(
        &mut self,
        tool_name: &str,
        args: Value,
    ) -> Result<ExtractedCallOutcome, String> {
        self.check_alive()?;
        if tool_name.starts_with("lin_code_") || matches!(tool_name, "search" | "execute") {
            return Err(format!(
                "recursive Code Mode meta-tool call `{tool_name}` is forbidden"
            ));
        }
        if self.tool_calls.len() >= self.max_tool_calls {
            return Err(format!(
                "tool call budget ({}) exceeded when calling `{tool_name}`",
                self.max_tool_calls
            ));
        }
        let def = self
            .tool_map
            .get(tool_name)
            .ok_or_else(|| format!("unknown MCP tool `{tool_name}`"))?;
        if self.read_only {
            let is_ro = def
                .annotations
                .as_ref()
                .and_then(|a| a.read_only_hint)
                .unwrap_or(false);
            if !is_ro {
                return Err(format!(
                    "read_only mode blocked non-readOnly tool `{tool_name}`"
                ));
            }
            if tool_name == "lin_export_rows"
                && args
                    .as_object()
                    .and_then(|m| m.get("path"))
                    .is_some_and(|v| !v.is_null())
            {
                return Err(
                    "read_only mode blocked filesystem `path` export in `lin_export_rows` (omit `path` for inline output)"
                        .to_owned(),
                );
            }
        }
        let args_obj = match args {
            Value::Null => json!({}),
            Value::Object(_) => args,
            other => {
                return Err(format!(
                    "tool `{tool_name}` expects a JSON object of arguments, got {}",
                    value_kind(&other)
                ));
            }
        };
        let step = self.tool_calls.len() + 1;
        let call_start = Instant::now();
        let outcome = self.handler.call_tool(&self.ctx, tool_name, args_obj);
        let duration_ms = u64::try_from(call_start.elapsed().as_millis()).unwrap_or(u64::MAX);

        match outcome {
            Ok(raw) => {
                let extracted = extract_call_outcome(tool_name, raw);
                if extracted.ok {
                    self.tool_calls.push(ToolCallTrace {
                        step,
                        tool: tool_name.to_owned(),
                        duration_ms,
                        ok: true,
                        error: None,
                    });
                    self.attachments.extend(extracted.summaries.clone());
                    self.raw_attachments.extend(extracted.raw_blocks.clone());
                    Ok(extracted)
                } else {
                    let msg = format_error_value(&extracted.value);
                    self.tool_calls.push(ToolCallTrace {
                        step,
                        tool: tool_name.to_owned(),
                        duration_ms,
                        ok: false,
                        error: Some(msg.clone()),
                    });
                    Err(format!("tool `{tool_name}` failed: {msg}"))
                }
            }
            Err(err) => {
                self.tool_calls.push(ToolCallTrace {
                    step,
                    tool: tool_name.to_owned(),
                    duration_ms,
                    ok: false,
                    error: Some(err.clone()),
                });
                Err(format!("tool `{tool_name}` failed: {err}"))
            }
        }
    }

    pub(crate) fn read_resource(&self, uri: &str) -> Result<Value, String> {
        self.check_alive()?;
        if let Some(builtin) = super::read_codemode_resource(self.handler.as_ref(), uri) {
            return Ok(builtin);
        }
        let contents = self
            .handler
            .read_resource(&self.ctx, uri)
            .map_err(|e| format!("read_resource `{uri}`: {}", e.message))?;
        let items: Vec<Value> = contents
            .into_iter()
            .map(|c| {
                let parsed = c
                    .text
                    .as_deref()
                    .and_then(|t| serde_json::from_str::<Value>(t).ok());
                json!({
                    "uri": c.uri,
                    "mimeType": c.mime_type,
                    "text": c.text,
                    "blob": c.blob,
                    "json": parsed,
                })
            })
            .collect();
        if items.len() == 1
            && let Some(parsed) = items[0].get("json").filter(|v| !v.is_null())
        {
            return Ok(parsed.clone());
        }
        Ok(Value::Array(items))
    }

    pub(crate) fn search(&self, opts: &SearchOptions) -> Result<Value, String> {
        self.check_alive()?;
        super::search_catalog(self.handler.as_ref(), opts)
    }

    fn bump_stash(&mut self, write: bool) -> Result<(), String> {
        self.check_alive()?;
        if write && self.read_only {
            return Err("read_only mode blocked session stash mutation".to_owned());
        }
        if self.stash_ops >= CODE_MODE_MAX_STASH_OPS {
            return Err(format!(
                "session stash operation budget ({CODE_MODE_MAX_STASH_OPS}) exceeded"
            ));
        }
        self.stash_ops += 1;
        Ok(())
    }

    pub(crate) fn stash_put(
        &mut self,
        key: &str,
        value: &Value,
    ) -> Result<StashEntrySummary, String> {
        self.bump_stash(true)?;
        self.stash.put(key, value)
    }

    pub(crate) fn stash_get(&mut self, key: &str) -> Result<Value, String> {
        self.bump_stash(false)?;
        self.stash.get(key)
    }

    pub(crate) fn stash_list(&mut self) -> Result<Vec<StashEntrySummary>, String> {
        self.bump_stash(false)?;
        self.stash.list()
    }

    pub(crate) fn stash_delete(&mut self, key: &str) -> Result<bool, String> {
        self.bump_stash(true)?;
        self.stash.delete(key)
    }

    pub(crate) fn stash_clear(&mut self) -> Result<usize, String> {
        self.bump_stash(true)?;
        self.stash.clear()
    }

    pub(crate) fn finish(
        self,
        language: &'static str,
        result: Value,
    ) -> Result<ExecuteReport, String> {
        let encoded = serde_json::to_string(&result)
            .map_err(|e| format!("failed to serialize Code Mode result: {e}"))?;
        if encoded.len() > CODE_MODE_MAX_RESULT_BYTES {
            return Err(format!(
                "Code Mode return value ({} bytes) exceeds limit {CODE_MODE_MAX_RESULT_BYTES}; store large payloads in `lin.stash.put` and return a summary",
                encoded.len()
            ));
        }
        let duration_ms = u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok(ExecuteReport {
            language,
            result,
            logs: self.logs,
            logs_truncated: self.logs_truncated,
            tool_calls: self.tool_calls,
            attachments: self.attachments,
            raw_attachments: self.raw_attachments,
            duration_ms,
        })
    }
}

fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    if max_bytes >= s.len() {
        return s.len();
    }
    let mut idx = max_bytes;
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn value_kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn format_error_value(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => serde_json::to_string(other).unwrap_or_else(|_| "tool error".to_owned()),
    }
}
