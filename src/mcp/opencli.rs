//! Deterministic OpenCLI Specification (`1.0.0-alpha.16`) generator, CLI flag tokenizer,
//! dot-path `--set` / `@file` argument builder, and JSON-first command runner for `lin`.

use crate::mcp::catalog_tools::{build_backend_tool_catalog, infer_tool_domain};
use crate::mcp::code_mode::{
    CODE_MODE_DEFAULT_TIMEOUT_MS, CODE_MODE_DEFAULT_TOOL_CALLS, CodeLanguage, CodeModeHandler,
    ExecuteOptions, SearchOptions, search_catalog,
};
use crate::mcp::context::RequestContext;
use crate::mcp::db_server::{LinMcpOptions, LinMcpServer};
use crate::mcp::router::McpHandler;
use crate::mcp::types::{CallToolResult, ContentBlock, ToolDef, base64_decode, base64_encode};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const OPENCLI_SPEC_VERSION: &str = "1.0.0-alpha.16";
const MAX_ARG_FILE_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OpenCliChoice {
    pub value: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OpenCliArity {
    pub min: usize,
    pub max: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OpenCliOption {
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub required: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub persistent: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arity: Option<OpenCliArity>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accepted_types: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<OpenCliChoice>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub metadata: Map<String, Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OpenCliArgument {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub required: bool,
    pub ordinal: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arity: Option<OpenCliArity>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accepted_types: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<OpenCliChoice>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OpenCliCommand {
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<OpenCliOption>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub arguments: Vec<OpenCliArgument>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<OpenCliCommand>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub examples: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_codes: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub interactive: bool,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub metadata: Map<String, Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OpenCliInfo {
    pub title: String,
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub binary: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OpenCliConventions {
    pub group_options: bool,
    pub option_argument_separator: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OpenCliDocument {
    #[serde(rename = "opencli")]
    pub opencli_version: String,
    pub info: OpenCliInfo,
    pub conventions: OpenCliConventions,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<OpenCliOption>,
    pub commands: Vec<OpenCliCommand>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub metadata: Map<String, Value>,
}

#[must_use]
pub fn build_lin_opencli_document() -> OpenCliDocument {
    let tools = build_backend_tool_catalog();
    build_opencli_document(
        "lin",
        "Lin Pipe Database Engine OpenCLI & MCP",
        crate::VERSION,
        "Typed pipe-dialect database engine, distributed RPC/shard/cold-tier CLI, MCP server (stdio + loopback Streamable HTTP), and Code Mode runner (TypeScript/JS + LinQL + JSON Pipelines).",
        lin_global_options(),
        lin_top_level_commands(),
        &tools,
    )
}

#[must_use]
pub fn build_opencli_document(
    binary: &str,
    title: &str,
    version: &str,
    description: &str,
    global_options: Vec<OpenCliOption>,
    mut commands: Vec<OpenCliCommand>,
    tools: &[ToolDef],
) -> OpenCliDocument {
    let exit_codes = BTreeMap::from([
        ("0".to_owned(), "Success".to_owned()),
        (
            "1".to_owned(),
            "Tool, server, or operational error".to_owned(),
        ),
        (
            "2".to_owned(),
            "Compile-time LinQL error or invalid CLI usage".to_owned(),
        ),
        (
            "3".to_owned(),
            "Runtime execution or readiness error".to_owned(),
        ),
        (
            "4".to_owned(),
            "I/O, storage format, or checksum corruption error".to_owned(),
        ),
    ]);
    for cmd in &mut commands {
        if cmd.exit_codes.is_none() {
            cmd.exit_codes = Some(exit_codes.clone());
        }
    }

    let domain_group = synthesize_mcp_domain_commands(binary, tools);
    if !domain_group.commands.is_empty() {
        commands.push(domain_group);
    }

    let mut metadata = Map::new();
    metadata.insert("mcpProtocolVersion".to_owned(), json!("2025-11-25"));
    metadata.insert("codeModeSupported".to_owned(), json!(true));
    metadata.insert("totalMcpTools".to_owned(), json!(tools.len()));

    OpenCliDocument {
        opencli_version: OPENCLI_SPEC_VERSION.to_owned(),
        info: OpenCliInfo {
            title: title.to_owned(),
            version: version.to_owned(),
            description: Some(description.to_owned()),
            binary: binary.to_owned(),
        },
        conventions: OpenCliConventions {
            group_options: false,
            option_argument_separator: " ".to_owned(),
        },
        options: global_options,
        commands,
        metadata,
    }
}

fn lin_global_options() -> Vec<OpenCliOption> {
    vec![
        str_opt(
            "data",
            &[],
            "Durable database directory (omit for in-memory fixture)",
            false,
            true,
        ),
        flag_opt("cold", "Open `--data` directory with the mmap/S3 cold tier enabled", true),
        flag_opt("follower", "Open `--data` directory as a read-only hot-standby follower", true),
        flag_opt(
            "json-errors",
            "Emit structured JSON diagnostics on stderr with stable exit codes",
            true,
        ),
    ]
}

fn lin_top_level_commands() -> Vec<OpenCliCommand> {
    vec![
        OpenCliCommand {
            name: "run".to_owned(),
            description: Some("Execute a LinQL query, DML, or DDL statement".to_owned()),
            arguments: vec![pos_arg("query", 0, false, "Inline LinQL statement or `-` for stdin")],
            options: vec![
                choice_opt("format", "Output format", &["compact", "table", "json", "jsonl"]),
                str_opt("file", &[], "Read LinQL program from file path", false, false),
                flag_opt("explain", "Append compiled query plan after results", false),
                flag_opt("gpu", "Enable hardware WGSL compute acceleration (`--features gpu`)", false),
            ],
            examples: vec![
                "lin run --format json 'docs | wing == \"rag\" | { id, title } | take 5'".to_owned(),
                "lin --data .lin run 'insert docs [{ id: \"d1\", title: \"Hello\", body: \"World\" }]'".to_owned(),
            ],
            ..OpenCliCommand::default()
        },
        OpenCliCommand {
            name: "explain".to_owned(),
            description: Some("Compile and explain a LinQL query plan".to_owned()),
            arguments: vec![pos_arg("query", 0, true, "LinQL query to explain")],
            options: vec![choice_opt("graph", "Graph plan format", &["mermaid", "dot"])],
            examples: vec!["lin explain 'docs | search \"wal\" | take 5'".to_owned()],
            ..OpenCliCommand::default()
        },
        OpenCliCommand {
            name: "mcp".to_owned(),
            description: Some("Start the Lin MCP server over stdio or loopback Streamable HTTP (`--codemode` or full tools)".to_owned()),
            interactive: true,
            options: vec![
                flag_opt("codemode", "Expose 2-tool Code Mode surface (`lin_code_search` + `lin_code_execute`)", false),
                flag_opt("no-codemode", "Expose all 31 individual Lin MCP tools directly", false),
                str_opt("http", &[], "Bind loopback Streamable HTTP address (`127.0.0.1:port`)", false, false),
                int_opt("http-port", "Bind loopback Streamable HTTP on `127.0.0.1:<port>`"),
                flag_opt("read-only", "Block all mutating tools and DML/DDL writes", false),
                flag_opt("empty", "Start with an empty in-memory catalog instead of fixture data when `--data` is omitted", false),
                int_opt("page-size", "Cursor pagination page size for `*/list`"),
            ],
            examples: vec![
                "lin --data .lin mcp --codemode".to_owned(),
                "lin mcp --codemode --http-port 8788".to_owned(),
            ],
            ..OpenCliCommand::default()
        },
        OpenCliCommand {
            name: "opencli".to_owned(),
            aliases: vec!["spec".to_owned()],
            description: Some("Emit, write, or verify the OpenCLI 1.0.0-alpha.16 specification document".to_owned()),
            options: vec![
                str_opt("output", &["o"], "Write generated opencli.json to path", false, false),
                str_opt("check", &[], "Verify existing opencli.json matches generated specification", false, false),
                flag_opt("compact", "Emit compact single-line JSON", false),
            ],
            examples: vec![
                "lin opencli -o integrations/opencli/opencli.json".to_owned(),
                "lin opencli --check integrations/opencli/opencli.json".to_owned(),
            ],
            ..OpenCliCommand::default()
        },
        OpenCliCommand {
            name: "tools".to_owned(),
            description: Some("Progressive discovery over Lin MCP tools, domains, JSON schemas, and TypeScript `.d.ts` SDK".to_owned()),
            arguments: vec![pos_arg("query", 0, false, "Optional keyword filter")],
            options: vec![
                choice_opt("domain", "Filter by tool domain", &["query", "dml", "search", "schema", "inspect", "ops"]),
                flag_opt("dts", "Include compact TypeScript `.d.ts` SDK declarations", false),
                flag_opt("linql", "Include zero-subprocess LinQL & Pipeline Code Mode reference", false),
                flag_opt("schemas", "Include full JSON input/output schemas", false),
                flag_opt("read-only", "Return only read-only tools", false),
                int_opt("limit", "Maximum tools returned (1..=100)"),
                flag_opt("compact", "Emit single-line compact JSON", false),
            ],
            examples: vec![
                "lin tools search --dts".to_owned(),
                "lin tools --domain schema --schemas".to_owned(),
            ],
            ..OpenCliCommand::default()
        },
        OpenCliCommand {
            name: "call".to_owned(),
            description: Some("Invoke any Lin MCP tool directly in-process with `--args`, `--args-file`, or dot-path `--set` (`@file`, `@json:file`, `@base64:file`)".to_owned()),
            arguments: vec![pos_arg("tool", 0, true, "Registered MCP tool name (e.g. `lin_query`, `lin_catalog`, `lin_search`)")],
            options: vec![
                str_opt("args", &["a"], "Inline JSON object of tool arguments", false, false),
                str_opt("args-file", &[], "Path to JSON file containing tool arguments", false, false),
                str_opt("set", &["s"], "Repeatable dot-path assignment `key.sub=value`", false, false),
                str_opt("output", &["o"], "Save first returned binary attachment to disk", false, false),
                flag_opt("read-only", "Open database in read-only mode", false),
                flag_opt("empty", "Use empty database when `--data` is omitted", false),
                flag_opt("compact", "Emit single-line compact JSON", false),
            ],
            examples: vec![
                "lin call lin_stats".to_owned(),
                "lin --data .lin call lin_query --set 'query=docs | take 3'".to_owned(),
            ],
            ..OpenCliCommand::default()
        },
        OpenCliCommand {
            name: "codemode".to_owned(),
            aliases: vec!["exec".to_owned()],
            description: Some("Execute a sandboxed Code Mode script (async TypeScript/JS, in-process `linql`, or JSON `pipeline`) chaining multiple Lin operations".to_owned()),
            options: vec![
                str_opt("eval", &["e"], "Inline TypeScript/JS, LinQL, or JSON pipeline source", false, false),
                str_opt("file", &["f"], "Path to `.ts`, `.js`, `.linql`, or `.json` script file", false, false),
                choice_opt("lang", "Execution language", &["auto", "typescript", "javascript", "linql", "pipeline"]),
                str_opt("input", &["i"], "JSON object exposed as `input` / `:param` bindings", false, false),
                flag_opt("read-only", "Block all mutating tools, DML/DDL, and stash writes", false),
                flag_opt("empty", "Use empty database when `--data` is omitted", false),
                int_opt("timeout-ms", "Execution wall-clock timeout in milliseconds"),
                int_opt("max-calls", "Maximum backend tool calls allowed"),
                flag_opt("compact", "Emit single-line compact JSON", false),
            ],
            examples: vec![
                "lin codemode -e 'const s = await tools.lin_stats(); const top = await lin.query(\"docs | take 2\"); return { gen: s.gen, n: top.returned_rows };'".to_owned(),
                "lin codemode --lang linql --input '{\"w\":\"rag\"}' -e 'docs | wing == :w | { id, title } | take 3'".to_owned(),
            ],
            ..OpenCliCommand::default()
        },
        OpenCliCommand {
            name: "import".to_owned(),
            description: Some("Stream-import JSONL or CSV rows into a collection".to_owned()),
            options: vec![
                str_opt("collection", &["c"], "Target collection name", true, false),
                choice_opt("format", "Input format", &["jsonl", "csv"]),
                str_opt("file", &["in"], "Input file path (omit for stdin)", false, false),
                str_opt("reject-file", &[], "Path to write rejected rows", false, false),
                int_opt("batch-size", "Rows per commit batch"),
            ],
            ..OpenCliCommand::default()
        },
        OpenCliCommand {
            name: "export".to_owned(),
            description: Some("Stream-export query results to JSONL or CSV".to_owned()),
            options: vec![
                str_opt("query", &["q"], "LinQL query to export", true, false),
                choice_opt("format", "Export format", &["jsonl", "csv"]),
                str_opt("out", &["o"], "Output file path (omit for stdout)", false, false),
            ],
            ..OpenCliCommand::default()
        },
        OpenCliCommand {
            name: "inspect".to_owned(),
            description: Some("Non-mutating inspection of `storage`, `wal`, `indexes`, or `locks`".to_owned()),
            arguments: vec![pos_arg("target", 0, true, "`storage` | `wal` | `indexes` | `locks`")],
            ..OpenCliCommand::default()
        },
        OpenCliCommand {
            name: "health".to_owned(),
            description: Some("Report database health JSON".to_owned()),
            ..OpenCliCommand::default()
        },
        OpenCliCommand {
            name: "readiness".to_owned(),
            description: Some("Report database readiness JSON".to_owned()),
            ..OpenCliCommand::default()
        },
        OpenCliCommand {
            name: "stats".to_owned(),
            description: Some("Show database counters and generation".to_owned()),
            ..OpenCliCommand::default()
        },
        OpenCliCommand {
            name: "backup".to_owned(),
            description: Some("Export, import, or verify portable `LIN\\x04` backups".to_owned()),
            arguments: vec![
                pos_arg("action", 0, true, "`export` | `import` | `verify`"),
                pos_arg("path", 1, true, "Backup file path"),
            ],
            ..OpenCliCommand::default()
        },
        OpenCliCommand {
            name: "serve".to_owned(),
            description: Some("Start networked TCP/TLS primary/replica `LinServer`".to_owned()),
            interactive: true,
            options: vec![
                str_opt("listen", &[], "Bind `HOST:PORT`", false, false),
                str_opt("token", &[], "Shared bearer token", false, false),
                str_opt("primary", &[], "Upstream primary `HOST:PORT` for replica mode", false, false),
            ],
            ..OpenCliCommand::default()
        },
        OpenCliCommand {
            name: "client".to_owned(),
            description: Some("Execute LinQL against a remote `LinServer` or replica pool".to_owned()),
            options: vec![
                str_opt("connect", &[], "Primary `HOST:PORT`", true, false),
                choice_opt("consistency", "Read consistency", &["weak", "session", "strong"]),
            ],
            ..OpenCliCommand::default()
        },
        OpenCliCommand {
            name: "shard".to_owned(),
            description: Some("Route distributed LinQL queries or DML across `ShardedCluster` nodes".to_owned()),
            options: vec![
                str_opt("shards", &[], "Comma-separated `H1:P1,H2:P2` shard endpoints", true, false),
                choice_opt("strategy", "Sharding hash strategy", &["jump", "mod"]),
            ],
            ..OpenCliCommand::default()
        },
        OpenCliCommand {
            name: "remote".to_owned(),
            description: Some("Push, pull, hydrate, or evict cold segments in `fs://` or `s3://` Object Storage".to_owned()),
            arguments: vec![pos_arg("action", 0, true, "`push` | `pull` | `hydrate` | `evict`")],
            options: vec![str_opt("store", &[], "`fs://<dir>` or `s3://<bucket>[/<prefix>]`", true, false)],
            ..OpenCliCommand::default()
        },
        OpenCliCommand {
            name: "repl".to_owned(),
            description: Some("Start interactive multiline LinQL shell".to_owned()),
            interactive: true,
            options: vec![choice_opt("format", "Output format", &["compact", "table", "json", "jsonl"])],
            ..OpenCliCommand::default()
        },
        OpenCliCommand {
            name: "config".to_owned(),
            description: Some("Show effective runtime quotas and environment configuration (`lin config effective`)".to_owned()),
            arguments: vec![pos_arg("subcommand", 0, true, "`effective`")],
            ..OpenCliCommand::default()
        },
        OpenCliCommand {
            name: "completions".to_owned(),
            description: Some("Generate shell completion scripts (`bash`, `zsh`, `fish`)".to_owned()),
            arguments: vec![pos_arg("shell", 0, true, "`bash` | `zsh` | `fish`")],
            ..OpenCliCommand::default()
        },
        OpenCliCommand {
            name: "version".to_owned(),
            description: Some("Print crate version or full build/codec capabilities JSON".to_owned()),
            options: vec![flag_opt("capabilities", "Emit JSON build features and codec matrix", false)],
            ..OpenCliCommand::default()
        },
    ]
}

fn synthesize_mcp_domain_commands(binary: &str, tools: &[ToolDef]) -> OpenCliCommand {
    let mut grouped: BTreeMap<&'static str, Vec<&ToolDef>> = BTreeMap::new();
    for tool in tools {
        grouped
            .entry(infer_tool_domain(&tool.name))
            .or_default()
            .push(tool);
    }
    let mut domain_cmds = Vec::new();
    for (domain, mut items) in grouped {
        items.sort_by(|a, b| a.name.cmp(&b.name));
        let leaf_cmds = items
            .into_iter()
            .map(|t| tool_def_to_opencli_command(binary, domain, t))
            .collect();
        domain_cmds.push(OpenCliCommand {
            name: domain.to_owned(),
            description: Some(format!("Generated `{domain}` MCP tool wrappers")),
            commands: leaf_cmds,
            ..OpenCliCommand::default()
        });
    }
    OpenCliCommand {
        name: "rpc".to_owned(),
        description: Some(
            "Schema-typed domain commands generated 1:1 from Lin MCP `ToolDef` JSON Schemas"
                .to_owned(),
        ),
        commands: domain_cmds,
        ..OpenCliCommand::default()
    }
}

fn tool_def_to_opencli_command(binary: &str, domain: &str, tool: &ToolDef) -> OpenCliCommand {
    let short = tool
        .name
        .strip_prefix("lin_")
        .unwrap_or(&tool.name)
        .replace('_', "-");
    let options = schema_to_opencli_options(&tool.input_schema);
    let ro = tool
        .annotations
        .as_ref()
        .and_then(|a| a.read_only_hint)
        .unwrap_or(false);
    let idem = tool
        .annotations
        .as_ref()
        .and_then(|a| a.idempotent_hint)
        .unwrap_or(false);
    let mut metadata = Map::new();
    metadata.insert("mcpTool".to_owned(), json!(tool.name));
    metadata.insert("domain".to_owned(), json!(domain));
    metadata.insert("readOnlyHint".to_owned(), json!(ro));
    metadata.insert("idempotentHint".to_owned(), json!(idem));

    OpenCliCommand {
        name: short,
        aliases: vec![tool.name.clone()],
        description: Some(tool.description.clone()),
        options,
        examples: vec![format!("{binary} call {}", tool.name)],
        metadata,
        ..OpenCliCommand::default()
    }
}

#[must_use]
pub fn schema_to_opencli_options(schema: &Value) -> Vec<OpenCliOption> {
    let Some(props) = schema.get("properties").and_then(Value::as_object) else {
        return Vec::new();
    };
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    // Map iteration order depends on serde_json's `preserve_order` feature.
    let mut names: Vec<&str> = props.keys().map(String::as_str).collect();
    names.sort_unstable();
    let mut out = Vec::with_capacity(props.len());
    for prop_name in names {
        let prop_schema = &props[prop_name];
        let flag = prop_name.replace('_', "-");
        let is_req = required.contains(&prop_name);
        let accepted_types = extract_accepted_types(prop_schema);
        let is_bool = accepted_types.len() == 1 && accepted_types[0] == "boolean";
        let choices = extract_choices(prop_schema);
        let mut meta = Map::new();
        meta.insert("jsonField".to_owned(), json!(prop_name));
        if let Some(def) = prop_schema.get("default") {
            meta.insert("default".to_owned(), def.clone());
        }
        out.push(OpenCliOption {
            name: flag.clone(),
            aliases: if is_bool {
                vec![format!("no-{flag}")]
            } else {
                Vec::new()
            },
            description: prop_schema
                .get("description")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            required: is_req,
            persistent: false,
            group: None,
            arity: Some(if is_bool {
                OpenCliArity { min: 0, max: 1 }
            } else {
                OpenCliArity { min: 1, max: 1 }
            }),
            accepted_types,
            choices,
            metadata: meta,
        });
    }
    out
}

fn extract_accepted_types(prop_schema: &Value) -> Vec<String> {
    if let Some(s) = prop_schema.get("type").and_then(Value::as_str) {
        return vec![map_json_type(s).to_owned()];
    }
    if let Some(arr) = prop_schema.get("type").and_then(Value::as_array) {
        let mapped: Vec<String> = arr
            .iter()
            .filter_map(Value::as_str)
            .filter(|t| *t != "null")
            .map(|t| map_json_type(t).to_owned())
            .collect();
        if !mapped.is_empty() {
            return mapped;
        }
    }
    vec!["string".to_owned()]
}

fn map_json_type(raw: &str) -> &'static str {
    match raw {
        "integer" => "integer",
        "number" => "number",
        "boolean" => "boolean",
        "array" | "object" => "json",
        _ => "string",
    }
}

fn extract_choices(prop_schema: &Value) -> Vec<OpenCliChoice> {
    let Some(arr) = prop_schema.get("enum").and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .map(|v| OpenCliChoice {
            value: match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            },
            description: None,
        })
        .collect()
}

fn pos_arg(name: &str, ordinal: usize, required: bool, desc: &str) -> OpenCliArgument {
    OpenCliArgument {
        name: name.to_owned(),
        description: Some(desc.to_owned()),
        required,
        ordinal,
        arity: Some(OpenCliArity {
            min: usize::from(required),
            max: 1,
        }),
        accepted_types: vec!["string".to_owned()],
        choices: Vec::new(),
    }
}

fn flag_opt(name: &str, desc: &str, persistent: bool) -> OpenCliOption {
    OpenCliOption {
        name: name.to_owned(),
        aliases: vec![format!("no-{name}")],
        description: Some(desc.to_owned()),
        required: false,
        persistent,
        group: None,
        arity: Some(OpenCliArity { min: 0, max: 1 }),
        accepted_types: vec!["boolean".to_owned()],
        choices: Vec::new(),
        metadata: Map::new(),
    }
}

fn str_opt(
    name: &str,
    aliases: &[&str],
    desc: &str,
    required: bool,
    persistent: bool,
) -> OpenCliOption {
    OpenCliOption {
        name: name.to_owned(),
        aliases: aliases.iter().map(|s| (*s).to_owned()).collect(),
        description: Some(desc.to_owned()),
        required,
        persistent,
        group: None,
        arity: Some(OpenCliArity { min: 1, max: 1 }),
        accepted_types: vec!["string".to_owned()],
        choices: Vec::new(),
        metadata: Map::new(),
    }
}

fn int_opt(name: &str, desc: &str) -> OpenCliOption {
    OpenCliOption {
        name: name.to_owned(),
        aliases: Vec::new(),
        description: Some(desc.to_owned()),
        required: false,
        persistent: false,
        group: None,
        arity: Some(OpenCliArity { min: 1, max: 1 }),
        accepted_types: vec!["integer".to_owned()],
        choices: Vec::new(),
        metadata: Map::new(),
    }
}

fn choice_opt(name: &str, desc: &str, values: &[&str]) -> OpenCliOption {
    OpenCliOption {
        name: name.to_owned(),
        aliases: Vec::new(),
        description: Some(desc.to_owned()),
        required: false,
        persistent: false,
        group: None,
        arity: Some(OpenCliArity { min: 1, max: 1 }),
        accepted_types: vec!["string".to_owned()],
        choices: values
            .iter()
            .map(|v| OpenCliChoice {
                value: (*v).to_owned(),
                description: None,
            })
            .collect(),
        metadata: Map::new(),
    }
}

// ---------------------------------------------------------------------------
// Deterministic CLI Tokenizer, `--set`, `@file`, and OpenCLI Command Runner
// ---------------------------------------------------------------------------

const CLI_BOOL_FLAGS: &[&str] = &[
    "compact",
    "help",
    "h",
    "dts",
    "linql",
    "schemas",
    "read-only",
    "read-only-only",
    "empty",
    "codemode",
    "code-mode",
    "no-codemode",
    "clear",
    "returning",
    "explain",
    "reverse",
    "dry-run",
    "forward-attachments",
    "include-schemas",
    "include-typescript",
    "include-linql-guide",
    "stop-on-error",
    "include-trace",
];

#[derive(Clone, Debug, Default)]
pub struct ParsedFlags {
    pub positionals: Vec<String>,
    pub options: BTreeMap<String, Vec<String>>,
    pub switches: BTreeMap<String, bool>,
}

impl ParsedFlags {
    #[must_use]
    pub fn first_opt(&self, keys: &[&str]) -> Option<&str> {
        for k in keys {
            if let Some(vals) = self.options.get(*k)
                && let Some(last) = vals.last()
            {
                return Some(last.as_str());
            }
        }
        None
    }

    #[must_use]
    pub fn all_opts(&self, keys: &[&str]) -> Vec<&str> {
        let mut out = Vec::new();
        for k in keys {
            if let Some(vals) = self.options.get(*k) {
                out.extend(vals.iter().map(String::as_str));
            }
        }
        out
    }

    #[must_use]
    pub fn flag(&self, keys: &[&str]) -> bool {
        keys.iter()
            .any(|k| self.switches.get(*k).copied().unwrap_or(false))
    }
}

pub fn tokenize_flags(raw: &[String], boolean_flags: &[&str]) -> Result<ParsedFlags, String> {
    let mut parsed = ParsedFlags::default();
    let mut idx = 0usize;
    let mut force_pos = false;
    while idx < raw.len() {
        let tok = &raw[idx];
        if force_pos {
            parsed.positionals.push(tok.clone());
            idx += 1;
            continue;
        }
        if tok == "--" {
            force_pos = true;
            idx += 1;
            continue;
        }
        if let Some(rest) = tok.strip_prefix("--") {
            idx += 1;
            parse_long_flag(rest, raw, &mut idx, boolean_flags, &mut parsed)?;
            continue;
        }
        if tok.starts_with('-') && tok.len() == 2 && !tok.as_bytes()[1].is_ascii_digit() {
            let short = &tok[1..];
            idx += 1;
            if boolean_flags.contains(&short) {
                parsed.switches.insert(short.to_owned(), true);
            } else {
                let val = raw
                    .get(idx)
                    .ok_or_else(|| format!("flag `-{short}` requires a value"))?;
                idx += 1;
                parsed
                    .options
                    .entry(short.to_owned())
                    .or_default()
                    .push(val.clone());
            }
            continue;
        }
        parsed.positionals.push(tok.clone());
        idx += 1;
    }
    Ok(parsed)
}

fn parse_long_flag(
    rest: &str,
    raw: &[String],
    idx: &mut usize,
    boolean_flags: &[&str],
    parsed: &mut ParsedFlags,
) -> Result<(), String> {
    if let Some((k, v)) = rest.split_once('=') {
        if boolean_flags.contains(&k) {
            let b = parse_bool_literal(v)?;
            parsed.switches.insert(k.to_owned(), b);
        } else {
            parsed
                .options
                .entry(k.to_owned())
                .or_default()
                .push(v.to_owned());
        }
        return Ok(());
    }
    if let Some(stripped) = rest.strip_prefix("no-")
        && boolean_flags.contains(&stripped)
    {
        parsed.switches.insert(stripped.to_owned(), false);
        return Ok(());
    }
    if boolean_flags.contains(&rest) {
        parsed.switches.insert(rest.to_owned(), true);
        return Ok(());
    }
    let val = raw
        .get(*idx)
        .ok_or_else(|| format!("flag `--{rest}` requires a value"))?;
    *idx += 1;
    parsed
        .options
        .entry(rest.to_owned())
        .or_default()
        .push(val.clone());
    Ok(())
}

fn parse_bool_literal(raw: &str) -> Result<bool, String> {
    match raw.trim() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        other => Err(format!("expected boolean literal, got `{other}`")),
    }
}

pub fn expand_value_token(raw: &str) -> Result<Value, String> {
    if let Some(path) = raw.strip_prefix("@json:") {
        let text = read_bounded_utf8(Path::new(path))?;
        return serde_json::from_str(&text).map_err(|e| format!("invalid JSON in `{path}`: {e}"));
    }
    if let Some(path) = raw.strip_prefix("@base64:") {
        let bytes = read_bounded_bytes(Path::new(path))?;
        return Ok(Value::String(base64_encode(&bytes)));
    }
    if let Some(path) = raw.strip_prefix('@')
        && !path.is_empty()
    {
        let text = read_bounded_utf8(Path::new(path))?;
        return Ok(Value::String(text));
    }
    if let Ok(parsed) = serde_json::from_str::<Value>(raw) {
        return Ok(parsed);
    }
    Ok(Value::String(raw.to_owned()))
}

fn expand_value_token_for_schema(raw: &str, schema_prop: Option<&Value>) -> Result<Value, String> {
    if raw.starts_with("@json:") || raw.starts_with("@base64:") || (raw.starts_with('@') && raw.len() > 1) {
        return expand_value_token(raw);
    }
    if let Some(prop) = schema_prop
        && prop.get("type").and_then(Value::as_str) == Some("string")
    {
        return Ok(Value::String(raw.to_owned()));
    }
    expand_value_token(raw)
}

fn schema_prop_at_path<'a>(schema: &'a Value, path: &[&str]) -> Option<&'a Value> {
    let mut cur = schema;
    for seg in path {
        cur = cur.get("properties")?.get(*seg)?;
    }
    Some(cur)
}

pub fn apply_dot_set(root: &mut Map<String, Value>, expr: &str) -> Result<(), String> {
    apply_dot_set_typed(root, expr, None)
}

fn apply_dot_set_typed(
    root: &mut Map<String, Value>,
    expr: &str,
    input_schema: Option<&Value>,
) -> Result<(), String> {
    let (raw_key, raw_val) = expr
        .split_once('=')
        .ok_or_else(|| format!("`--set` expects `path=value`, got `{expr}`"))?;
    let path: Vec<&str> = raw_key
        .split('.')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if path.is_empty() {
        return Err(format!("empty key path in `--set {expr}`"));
    }
    let prop_schema = input_schema.and_then(|s| schema_prop_at_path(s, &path));
    let val = expand_value_token_for_schema(raw_val, prop_schema)?;
    insert_at_path(root, &path, val)
}

fn insert_at_path(cur: &mut Map<String, Value>, segs: &[&str], val: Value) -> Result<(), String> {
    let head = segs[0];
    if segs.len() == 1 {
        cur.insert(head.to_owned(), val);
        return Ok(());
    }
    let entry = cur.entry(head.to_owned()).or_insert_with(|| json!({}));
    let Some(next_map) = entry.as_object_mut() else {
        return Err(format!("cannot traverse non-object field `{head}`"));
    };
    insert_at_path(next_map, &segs[1..], val)
}

fn read_bounded_bytes(path: &Path) -> Result<Vec<u8>, String> {
    use std::io::Read as _;
    let meta = fs::metadata(path).map_err(|e| format!("stat `{}`: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("`{}` is not a regular file", path.display()));
    }
    if meta.len() > MAX_ARG_FILE_BYTES {
        return Err(format!(
            "file `{}` ({} bytes) exceeds limit {MAX_ARG_FILE_BYTES}",
            path.display(),
            meta.len()
        ));
    }
    let f = fs::File::open(path).map_err(|e| format!("open `{}`: {e}", path.display()))?;
    let mut buf = Vec::with_capacity((meta.len() as usize).min(MAX_ARG_FILE_BYTES as usize));
    f.take(MAX_ARG_FILE_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("read `{}`: {e}", path.display()))?;
    if buf.len() as u64 > MAX_ARG_FILE_BYTES {
        return Err(format!(
            "file `{}` ({} bytes) exceeds limit {MAX_ARG_FILE_BYTES}",
            path.display(),
            buf.len()
        ));
    }
    Ok(buf)
}

fn read_bounded_utf8(path: &Path) -> Result<String, String> {
    let bytes = read_bounded_bytes(path)?;
    String::from_utf8(bytes).map_err(|e| format!("`{}` is not valid UTF-8: {e}", path.display()))
}

/// Run an OpenCLI subcommand (`opencli`/`spec`, `tools`, `call`, `rpc`, `codemode`/`exec`),
/// printing deterministic JSON and returning an exit code (`0` success, `1` execution error, `2` usage).
pub fn run_opencli_subcommand(
    subcommand: &str,
    args: &[String],
    base_opts: LinMcpOptions,
) -> u8 {
    let compact = args.iter().any(|a| a == "--compact");
    match dispatch_opencli_subcommand(subcommand, args, base_opts) {
        Ok(payload) => {
            emit_json(&payload, compact);
            0
        }
        Err((code, err_code, message)) => {
            let payload = json!({
                "ok": false,
                "error": {
                    "code": err_code,
                    "message": message,
                }
            });
            emit_json(&payload, compact);
            code
        }
    }
}

pub fn dispatch_opencli_subcommand(
    subcommand: &str,
    args: &[String],
    base_opts: LinMcpOptions,
) -> Result<Value, (u8, &'static str, String)> {
    match subcommand {
        "opencli" | "spec" => {
            let flags = parse_or_usage(args)?;
            run_spec_cmd(&flags).map_err(exec_err)
        }
        "tools" => {
            let flags = parse_or_usage(args)?;
            run_tools_cmd(&flags, base_opts).map_err(exec_err)
        }
        "call" => {
            let flags = parse_or_usage(args)?;
            run_call_cmd(&flags, base_opts).map_err(exec_err)
        }
        "rpc" => run_rpc_cmd(args, base_opts),
        "codemode" | "exec" => {
            let flags = parse_or_usage(args)?;
            run_codemode_cmd(&flags, base_opts).map_err(exec_err)
        }
        other => Err((
            2,
            "UNKNOWN_COMMAND",
            format!("unknown OpenCLI subcommand `{other}`"),
        )),
    }
}

fn run_spec_cmd(flags: &ParsedFlags) -> Result<Value, String> {
    let doc = build_lin_opencli_document();
    if let Some(check_path) = flags.first_opt(&["check"]) {
        let existing = fs::read_to_string(check_path)
            .map_err(|e| format!("read `{check_path}`: {e}"))?;
        let existing_val: Value = serde_json::from_str(&existing)
            .map_err(|e| format!("parse `{check_path}`: {e}"))?;
        let generated_val = serde_json::to_value(&doc).map_err(|e| e.to_string())?;
        if existing_val != generated_val {
            return Err(format!(
                "OpenCLI specification drift detected in `{check_path}`; regenerate with `lin opencli -o {check_path}`"
            ));
        }
        return Ok(json!({
            "ok": true,
            "verified": check_path,
            "opencli": doc.opencli_version,
            "commands": doc.commands.len(),
        }));
    }
    if let Some(out) = flags.first_opt(&["output", "o"]) {
        let path = Path::new(out);
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create dir `{}`: {e}", parent.display()))?;
        }
        let mut pretty = serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?;
        pretty.push('\n');
        fs::write(path, pretty).map_err(|e| format!("write `{}`: {e}", path.display()))?;
        return Ok(json!({
            "ok": true,
            "opencli": doc.opencli_version,
            "written": path.display().to_string(),
            "commands": doc.commands.len(),
            "totalMcpTools": doc.metadata.get("totalMcpTools"),
        }));
    }
    serde_json::to_value(&doc).map_err(|e| e.to_string())
}

fn open_cli_server(flags: &ParsedFlags, mut base: LinMcpOptions) -> Result<Arc<LinMcpServer>, String> {
    if let Some(d) = flags.first_opt(&["data"]) {
        base.data_dir = Some(PathBuf::from(d));
    }
    if flags.flag(&["read-only"]) {
        base.read_only = true;
    }
    if flags.flag(&["empty"]) {
        base.empty = true;
    }
    LinMcpServer::open(base)
        .map(Arc::new)
        .map_err(|e| format!("[{}] {}", e.code().as_str(), e.message))
}

fn run_tools_cmd(flags: &ParsedFlags, base_opts: LinMcpOptions) -> Result<Value, String> {
    let server = open_cli_server(flags, base_opts)?;
    let query = flags
        .positionals
        .first()
        .cloned()
        .or_else(|| flags.first_opt(&["query", "q"]).map(ToOwned::to_owned));
    let limit = flags
        .first_opt(&["limit"])
        .map(|s| s.parse::<usize>().map_err(|e| format!("invalid --limit: {e}")))
        .transpose()?
        .unwrap_or(50);
    let opts = SearchOptions {
        query,
        domain: flags.first_opt(&["domain", "d"]).map(ToOwned::to_owned),
        read_only_only: flags.flag(&["read-only"]),
        include_schemas: flags.flag(&["schemas"]),
        include_typescript: flags.flag(&["dts"]),
        include_linql_guide: flags.flag(&["linql"]),
        limit,
    };
    let res = search_catalog(server.as_ref(), &opts);
    let _ = server.close_cleanly();
    let mut payload = res?;
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("ok".to_owned(), Value::Bool(true));
    }
    Ok(payload)
}

fn run_call_cmd(flags: &ParsedFlags, base_opts: LinMcpOptions) -> Result<Value, String> {
    let raw_name = flags
        .positionals
        .first()
        .ok_or_else(|| "missing `<TOOL>` name for `lin call`".to_owned())?;
    let server = open_cli_server(flags, base_opts)?;
    let normalized = raw_name.replace('-', "_");
    let prefixed = format!("lin_{normalized}");
    let tool_def = server
        .list_tools()
        .into_iter()
        .find(|t| t.name == *raw_name || t.name == normalized || t.name == prefixed);
    let tool_name = tool_def
        .as_ref()
        .map(|t| t.name.clone())
        .unwrap_or_else(|| raw_name.clone());
    let tool_schema = tool_def.as_ref().map(|t| &t.input_schema);

    let mut args_map = build_base_args(flags)?;
    for expr in flags.all_opts(&["set", "s"]) {
        apply_dot_set_typed(&mut args_map, expr, tool_schema)?;
    }
    let ctx = RequestContext::standalone();
    let call_res = server.call_tool(&ctx, &tool_name, Value::Object(args_map));
    let close_res = server.close_cleanly();
    let out = finalize_tool_result(&tool_name, call_res?, flags.first_opt(&["output", "o"]))?;
    close_res?;
    Ok(out)
}

fn run_rpc_cmd(
    tail: &[String],
    base_opts: LinMcpOptions,
) -> Result<Value, (u8, &'static str, String)> {
    if tail.len() < 2 {
        return Err((
            2,
            "USAGE_ERROR",
            "`lin rpc` requires `<DOMAIN> <TOOL> [--flag value ...]`".to_owned(),
        ));
    }
    let domain = &tail[0];
    let short_or_full = &tail[1];
    let flags = parse_or_usage(&tail[2..])?;
    let run = (|| -> Result<Value, String> {
        let server = open_cli_server(&flags, base_opts)?;
        let normalized = short_or_full.replace('-', "_");
        let prefixed = format!("lin_{normalized}");
        let domain_prefixed = format!("lin_{domain}_{normalized}");
        let tool_def = server
            .list_tools()
            .into_iter()
            .find(|t| {
                infer_tool_domain(&t.name) == domain
                    && (t.name == *short_or_full
                        || t.name == normalized
                        || t.name == prefixed
                        || t.name == domain_prefixed)
            })
            .ok_or_else(|| format!("unknown RPC tool `{short_or_full}` in domain `{domain}`"))?;
        let tool_name = tool_def.name.clone();

        let mut args_map = Map::new();
        for (k, vals) in &flags.options {
            if matches!(k.as_str(), "data" | "output" | "o") {
                continue;
            }
            if let Some(last) = vals.last() {
                let key_name = k.replace('-', "_");
                let prop_schema =
                    schema_prop_at_path(&tool_def.input_schema, &[key_name.as_str()]);
                args_map.insert(
                    key_name,
                    expand_value_token_for_schema(last, prop_schema)?,
                );
            }
        }
        for (k, v) in &flags.switches {
            if matches!(k.as_str(), "compact" | "help" | "h" | "read-only" | "empty") {
                continue;
            }
            args_map.insert(k.replace('-', "_"), Value::Bool(*v));
        }
        let ctx = RequestContext::standalone();
        let res = server.call_tool(&ctx, &tool_name, Value::Object(args_map));
        let close_res = server.close_cleanly();
        let finalized = finalize_tool_result(&tool_name, res?, flags.first_opt(&["output", "o"]))?;
        close_res?;
        Ok(finalized)
    })();
    run.map_err(exec_err)
}

fn run_codemode_cmd(flags: &ParsedFlags, base_opts: LinMcpOptions) -> Result<Value, String> {
    let (code, inferred_lang) = load_codemode_source(flags)?;
    let language = match flags.first_opt(&["lang", "language"]) {
        Some("linql" | "lin") => CodeLanguage::Linql,
        Some("pipeline" | "json") => CodeLanguage::Pipeline,
        Some("ts" | "typescript") => CodeLanguage::Typescript,
        Some("js" | "javascript") => CodeLanguage::Javascript,
        None | Some("auto") => inferred_lang.unwrap_or(CodeLanguage::Auto),
        Some(other) => return Err(format!("unsupported `--lang {other}`")),
    };
    let input = match flags.first_opt(&["input", "i"]) {
        Some(raw) => expand_value_token(raw)?,
        None => json!({}),
    };
    if !input.is_object() {
        return Err("`--input` must evaluate to a JSON object".to_owned());
    }
    let timeout_ms = flags
        .first_opt(&["timeout-ms"])
        .map(|s| s.parse::<u64>().map_err(|e| format!("invalid `--timeout-ms`: {e}")))
        .transpose()?
        .unwrap_or(CODE_MODE_DEFAULT_TIMEOUT_MS);
    let max_tool_calls = flags
        .first_opt(&["max-calls"])
        .map(|s| s.parse::<usize>().map_err(|e| format!("invalid `--max-calls`: {e}")))
        .transpose()?
        .unwrap_or(CODE_MODE_DEFAULT_TOOL_CALLS);

    let server = open_cli_server(flags, base_opts)?;
    let cm = CodeModeHandler::new(Arc::clone(&server));
    let ctx = RequestContext::standalone();
    let exec_res = cm.execute(
        &ctx,
        &ExecuteOptions {
            code,
            steps_payload: None,
            language,
            input,
            timeout_ms,
            max_tool_calls,
            read_only: flags.flag(&["read-only"]),
            forward_attachments: true,
        },
    );
    let close_res = server.close_cleanly();
    let report = exec_res?;
    close_res?;
    let mut wire = report.to_wire_json();
    if let Some(obj) = wire.as_object_mut() {
        obj.insert("ok".to_owned(), Value::Bool(true));
    }
    Ok(wire)
}

fn load_codemode_source(flags: &ParsedFlags) -> Result<(String, Option<CodeLanguage>), String> {
    if let Some(inline) = flags.first_opt(&["eval", "e"]) {
        return Ok((inline.to_owned(), None));
    }
    if let Some(file) = flags.first_opt(&["file", "f"]) {
        let p = Path::new(file);
        let ext = p
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let lang = match ext.as_str() {
            "lin" | "linql" => Some(CodeLanguage::Linql),
            "json" => Some(CodeLanguage::Pipeline),
            "ts" => Some(CodeLanguage::Typescript),
            "js" | "mjs" => Some(CodeLanguage::Javascript),
            _ => None,
        };
        let code = read_bounded_utf8(p)?;
        return Ok((code, lang));
    }
    Err("`lin codemode` requires `-e <CODE>` or `-f <FILE>`".to_owned())
}

fn build_base_args(flags: &ParsedFlags) -> Result<Map<String, Value>, String> {
    if let Some(inline) = flags.first_opt(&["args", "a"]) {
        let val: Value =
            serde_json::from_str(inline).map_err(|e| format!("invalid `--args` JSON: {e}"))?;
        return val
            .as_object()
            .cloned()
            .ok_or_else(|| "`--args` must be a JSON object".to_owned());
    }
    if let Some(file) = flags.first_opt(&["args-file"]) {
        let text = read_bounded_utf8(Path::new(file))?;
        let val: Value =
            serde_json::from_str(&text).map_err(|e| format!("invalid JSON in `{file}`: {e}"))?;
        return val
            .as_object()
            .cloned()
            .ok_or_else(|| "`--args-file` must contain a JSON object".to_owned());
    }
    Ok(Map::new())
}

fn finalize_tool_result(
    tool_name: &str,
    result: CallToolResult,
    out_path: Option<&str>,
) -> Result<Value, String> {
    if result.is_error {
        let msg = result
            .content
            .iter()
            .find_map(|b| match b {
                ContentBlock::Text { text } => Some(text.clone()),
                _ => None,
            })
            .unwrap_or_else(|| format!("tool `{tool_name}` returned error"));
        return Err(msg);
    }
    let saved = save_first_attachment(&result.content, out_path)?;
    let data = result.structured_content.unwrap_or_else(|| {
        result
            .content
            .iter()
            .find_map(|b| match b {
                ContentBlock::Text { text } => {
                    Some(serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.clone())))
                }
                _ => None,
            })
            .unwrap_or(Value::Null)
    });
    let mut out = json!({
        "ok": true,
        "tool": tool_name,
        "data": data,
    });
    if let Some(saved_path) = saved
        && let Some(obj) = out.as_object_mut()
    {
        obj.insert("savedAttachment".to_owned(), Value::String(saved_path));
    }
    Ok(out)
}

fn save_first_attachment(
    blocks: &[ContentBlock],
    out_path: Option<&str>,
) -> Result<Option<String>, String> {
    let Some(out) = out_path else {
        return Ok(None);
    };
    for block in blocks {
        let b64 = match block {
            ContentBlock::Image { data, .. } | ContentBlock::Audio { data, .. } => {
                Some(data.as_str())
            }
            ContentBlock::Resource { resource } => resource.blob.as_deref(),
            _ => None,
        };
        if let Some(raw_b64) = b64 {
            let decoded = base64_decode(raw_b64)?;
            let path = Path::new(out);
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("create dir `{}`: {e}", parent.display()))?;
            }
            fs::write(path, decoded).map_err(|e| format!("save attachment `{}`: {e}", path.display()))?;
            return Ok(Some(path.display().to_string()));
        }
    }
    Ok(None)
}

fn parse_or_usage(tail: &[String]) -> Result<ParsedFlags, (u8, &'static str, String)> {
    tokenize_flags(tail, CLI_BOOL_FLAGS).map_err(|m| (2, "USAGE_ERROR", m))
}

fn exec_err(msg: String) -> (u8, &'static str, String) {
    (1, "EXECUTION_ERROR", msg)
}

fn emit_json(value: &Value, compact: bool) {
    let rendered = if compact {
        serde_json::to_string(value)
    } else {
        serde_json::to_string_pretty(value)
    };
    if let Ok(text) = rendered {
        println!("{text}");
    }
}
