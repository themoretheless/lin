//! Shared Code Mode execution types, limits, and outcome conversion helpers.

use crate::mcp::types::{CallToolResult, ContentBlock};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const CODE_MODE_MAX_CODE_CHARS: usize = 65_536;
pub const CODE_MODE_MAX_QUERY_CHARS: usize = 512;
pub const CODE_MODE_DEFAULT_TIMEOUT_MS: u64 = 15_000;
pub const CODE_MODE_MAX_TIMEOUT_MS: u64 = 60_000;
pub const CODE_MODE_DEFAULT_TOOL_CALLS: usize = 32;
pub const CODE_MODE_MAX_TOOL_CALLS: usize = 128;
pub const CODE_MODE_MAX_LOG_ENTRIES: usize = 128;
pub const CODE_MODE_MAX_LOG_CHARS: usize = 16_384;
pub const CODE_MODE_MAX_RESULT_BYTES: usize = 512 * 1024;
pub const CODE_MODE_MAX_SANDBOX_ATTACHMENT_BYTES: usize = 16 * 1024 * 1024;
pub const CODE_MODE_MAX_STASH_OPS: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CodeLanguage {
    Auto,
    Typescript,
    Javascript,
    Linql,
    Pipeline,
}

impl CodeLanguage {
    #[must_use]
    pub fn resolve(self, code: &str, has_steps: bool) -> ResolvedLanguage {
        if has_steps {
            return ResolvedLanguage::Pipeline;
        }
        match self {
            Self::Typescript | Self::Javascript => ResolvedLanguage::JsTs,
            Self::Linql => ResolvedLanguage::Linql,
            Self::Pipeline => ResolvedLanguage::Pipeline,
            Self::Auto => {
                let trimmed = code.trim_start();
                if trimmed.starts_with("// @linql")
                    || trimmed.starts_with("-- @linql")
                    || trimmed.starts_with("// language: linql")
                {
                    ResolvedLanguage::Linql
                } else if trimmed.starts_with('{')
                    && let Ok(val) = serde_json::from_str::<Value>(trimmed)
                    && val.get("steps").is_some_and(Value::is_array)
                {
                    ResolvedLanguage::Pipeline
                } else if looks_like_bare_linql(trimmed) {
                    ResolvedLanguage::Linql
                } else {
                    ResolvedLanguage::JsTs
                }
            }
        }
    }
}

fn looks_like_bare_linql(src: &str) -> bool {
    if src.is_empty() {
        return false;
    }
    for kw in [
        "const ",
        "let ",
        "var ",
        "await ",
        "async ",
        "function ",
        "return ",
        "return;",
        "import ",
        "interface ",
        "type ",
        "for (",
        "for(",
        "if (",
        "if(",
        "try {",
        "try{",
        "console.",
        "tools.",
        "lin.",
        "=>",
    ] {
        if src.starts_with(kw) || src.contains(kw) {
            return false;
        }
    }
    crate::parse::parse_program(src).is_ok()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResolvedLanguage {
    JsTs,
    Linql,
    Pipeline,
}

impl ResolvedLanguage {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::JsTs => "typescript",
            Self::Linql => "linql",
            Self::Pipeline => "pipeline",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct SearchOptions {
    pub query: Option<String>,
    pub domain: Option<String>,
    pub read_only_only: bool,
    pub include_schemas: bool,
    pub include_typescript: bool,
    pub include_linql_guide: bool,
    pub limit: usize,
}

#[derive(Clone, Debug)]
pub struct ExecuteOptions {
    pub code: String,
    pub steps_payload: Option<Value>,
    pub language: CodeLanguage,
    pub input: Value,
    pub timeout_ms: u64,
    pub max_tool_calls: usize,
    pub read_only: bool,
    pub forward_attachments: bool,
}

impl Default for ExecuteOptions {
    fn default() -> Self {
        Self {
            code: String::new(),
            steps_payload: None,
            language: CodeLanguage::Auto,
            input: json!({}),
            timeout_ms: CODE_MODE_DEFAULT_TIMEOUT_MS,
            max_tool_calls: CODE_MODE_DEFAULT_TOOL_CALLS,
            read_only: false,
            forward_attachments: true,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolCallTrace {
    pub step: usize,
    pub tool: String,
    pub duration_ms: u64,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AttachmentSummary {
    pub kind: String,
    pub tool: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
    pub byte_length: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SandboxAttachment {
    pub kind: String,
    pub tool: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
    pub byte_length: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_base64: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ExecuteReport {
    pub language: &'static str,
    pub result: Value,
    pub logs: Vec<String>,
    pub logs_truncated: bool,
    pub tool_calls: Vec<ToolCallTrace>,
    pub attachments: Vec<AttachmentSummary>,
    pub raw_attachments: Vec<ContentBlock>,
    pub duration_ms: u64,
}

impl ExecuteReport {
    #[must_use]
    pub fn to_wire_json(&self) -> Value {
        json!({
            "language": self.language,
            "result": self.result,
            "logs": self.logs,
            "logs_truncated": self.logs_truncated,
            "tool_calls": self.tool_calls,
            "attachments": self.attachments,
            "duration_ms": self.duration_ms,
        })
    }
}

#[derive(Clone, Debug)]
pub struct ExtractedCallOutcome {
    pub ok: bool,
    pub value: Value,
    pub summaries: Vec<AttachmentSummary>,
    pub sandbox_attachments: Vec<SandboxAttachment>,
    pub raw_blocks: Vec<ContentBlock>,
}

#[must_use]
pub fn extract_call_outcome(tool_name: &str, result: CallToolResult) -> ExtractedCallOutcome {
    let mut summaries = Vec::new();
    let mut sandbox_attachments = Vec::new();
    let mut raw_blocks = Vec::new();
    let mut inline_budget = 0usize;

    for block in &result.content {
        if let Some((summary, sb)) = extract_block_attachment(tool_name, block, &mut inline_budget)
        {
            summaries.push(summary);
            sandbox_attachments.push(sb);
            raw_blocks.push(block.clone());
        }
    }

    let value = if let Some(structured) = result.structured_content {
        structured
    } else {
        result
            .content
            .iter()
            .find_map(|b| match b {
                ContentBlock::Text { text } => Some(
                    serde_json::from_str::<Value>(text)
                        .unwrap_or_else(|_| Value::String(text.clone())),
                ),
                _ => None,
            })
            .unwrap_or(Value::Null)
    };

    ExtractedCallOutcome {
        ok: !result.is_error,
        value,
        summaries,
        sandbox_attachments,
        raw_blocks,
    }
}

fn extract_block_attachment(
    tool_name: &str,
    block: &ContentBlock,
    inline_budget: &mut usize,
) -> Option<(AttachmentSummary, SandboxAttachment)> {
    match block {
        ContentBlock::Image { data, mime_type } => {
            let byte_length = data.len() * 3 / 4;
            let can_inline = inline_b64_ok(inline_budget, byte_length);
            Some(pair_attachment(
                "image",
                tool_name,
                Some(mime_type.clone()),
                None,
                byte_length,
                None,
                can_inline.then(|| data.clone()),
            ))
        }
        ContentBlock::Audio { data, mime_type } => Some(pair_attachment(
            "audio",
            tool_name,
            Some(mime_type.clone()),
            None,
            data.len() * 3 / 4,
            None,
            None,
        )),
        ContentBlock::ResourceLink { uri, mime_type, .. } => Some(pair_attachment(
            "resource_link",
            tool_name,
            mime_type.clone(),
            Some(uri.clone()),
            0,
            None,
            None,
        )),
        ContentBlock::Resource { resource } => {
            let byte_length = resource.blob.as_ref().map_or_else(
                || resource.text.as_ref().map_or(0, String::len),
                |b| b.len() * 3 / 4,
            );
            let can_inline = inline_b64_ok(inline_budget, byte_length);
            Some(pair_attachment(
                "resource",
                tool_name,
                resource.mime_type.clone(),
                Some(resource.uri.clone()),
                byte_length,
                can_inline.then(|| resource.text.clone()).flatten(),
                can_inline.then(|| resource.blob.clone()).flatten(),
            ))
        }
        ContentBlock::Text { .. } => None,
    }
}

fn inline_b64_ok(inline_budget: &mut usize, byte_length: usize) -> bool {
    if *inline_budget + byte_length <= CODE_MODE_MAX_SANDBOX_ATTACHMENT_BYTES {
        *inline_budget += byte_length;
        true
    } else {
        false
    }
}

fn pair_attachment(
    kind: &str,
    tool_name: &str,
    mime_type: Option<String>,
    uri: Option<String>,
    byte_length: usize,
    text: Option<String>,
    data_base64: Option<String>,
) -> (AttachmentSummary, SandboxAttachment) {
    (
        AttachmentSummary {
            kind: kind.to_owned(),
            tool: tool_name.to_owned(),
            mime_type: mime_type.clone(),
            uri: uri.clone(),
            byte_length,
        },
        SandboxAttachment {
            kind: kind.to_owned(),
            tool: tool_name.to_owned(),
            mime_type,
            uri,
            byte_length,
            text,
            data_base64,
        },
    )
}
