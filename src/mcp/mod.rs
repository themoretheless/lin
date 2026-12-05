//! Lin Model Context Protocol (`2025-11-25` / `2025-06-18`) server, **Code Mode**
//! (`lin_code_search` + `lin_code_execute`), and **OpenCLI** (`1.0.0-alpha.16`) stack.
//!
//! Supports:
//! - Dual transport: `stdio` (default) and loopback-only `Streamable HTTP` + SSE (`127.0.0.1:<port>`)
//! - 31 typed Lin backend tools across `query`, `dml`, `search`, `schema`, `inspect`, and `ops`
//! - Code Mode progressive discovery (`.d.ts` + LinQL/Pipeline guides) and triple execution
//!   (isolated Node.js `node:vm` TypeScript/JavaScript, zero-subprocess `linql`, and structured JSON `pipeline`)
//! - OpenCLI `1.0.0-alpha.16` specification generation and deterministic JSON-first CLI execution

pub mod catalog_tools;
pub mod code_mode;
pub mod context;
pub mod db_server;
pub mod http;
pub mod opencli;
pub mod pagination;
pub mod router;
pub mod stdio;
pub mod types;

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

pub use catalog_tools::{build_backend_tool_catalog, infer_tool_domain};
pub use code_mode::{
    CODEMODE_EXECUTE_TOOL, CODEMODE_GUIDE_URI, CODEMODE_LINQL_URI, CODEMODE_PROMPT_NAME,
    CODEMODE_SEARCH_TOOL, CODEMODE_TYPES_URI, CodeLanguage, CodeModeHandler, ExecuteOptions,
    ExecuteReport, SearchOptions, SessionStash, execute_code, search_catalog,
};
pub use context::{NoopSink, NotificationScope, OutboundSink, RequestContext, SessionControls};
pub use db_server::{
    CATALOG_RESOURCE_URI, COLLECTION_TEMPLATE_URI, HEALTH_RESOURCE_URI, LANGUAGE_RESOURCE_URI,
    LINQL_REFERENCE_MARKDOWN, LinMcpOptions, LinMcpServer, ROWS_TEMPLATE_URI, STATS_RESOURCE_URI,
};
pub use http::{HttpMcpServer, serve_http};
pub use opencli::{
    OPENCLI_SPEC_VERSION, OpenCliArgument, OpenCliArity, OpenCliChoice, OpenCliCommand,
    OpenCliConventions, OpenCliDocument, OpenCliInfo, OpenCliOption, build_lin_opencli_document,
    build_opencli_document, dispatch_opencli_subcommand, run_opencli_subcommand,
    schema_to_opencli_options,
};
pub use router::{DispatchOutcome, McpHandler, Router, RpcError};
pub use stdio::{serve_stdio, serve_streams};
pub use types::{
    CallToolResult, CancelToken, CompleteParams, CompletionRef, CompletionValues, ContentBlock,
    DEFAULT_PAGE_SIZE, GetPromptResult, LATEST_PROTOCOL_VERSION, LogLevel, McpServerConfig,
    PromptArgument, PromptDef, PromptMessage, ResourceContents, ResourceDef, ResourceTemplateDef,
    Root, SUPPORTED_PROTOCOL_VERSIONS, ToolAnnotations, ToolDef, base64_decode, base64_encode,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpTransportMode {
    Stdio,
    Http(SocketAddr),
}

pub fn parse_mcp_transport_args<I, S>(args: I) -> Result<(McpTransportMode, bool, Vec<String>), String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let env_codemode = std::env::var("LIN_MCP_CODEMODE")
        .ok()
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"))
        || std::env::var("LIN_MCP_MODE")
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "code" | "codemode" | "code-mode"));
    let mut mode = McpTransportMode::Stdio;
    let mut codemode = env_codemode;
    let mut rest = Vec::new();
    let mut iter = args.into_iter().map(Into::into);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--codemode" | "--code-mode" => codemode = true,
            "--no-codemode" | "--legacy-tools" | "--all-tools" => codemode = false,
            "--http" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| "--http requires <127.0.0.1:port>".to_owned())?;
                let addr: SocketAddr = raw
                    .parse()
                    .map_err(|e| format!("invalid --http socket address `{raw}`: {e}"))?;
                if !addr.ip().is_loopback() {
                    return Err(format!("--http must bind a loopback address, got {addr}"));
                }
                mode = McpTransportMode::Http(addr);
            }
            "--http-port" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| "--http-port requires a TCP port number".to_owned())?;
                let port: u16 = raw
                    .parse()
                    .map_err(|e| format!("invalid --http-port `{raw}`: {e}"))?;
                mode = McpTransportMode::Http(SocketAddr::new(
                    IpAddr::V4(Ipv4Addr::LOCALHOST),
                    port,
                ));
            }
            _ => rest.push(arg),
        }
    }
    Ok((mode, codemode, rest))
}

pub fn serve_mcp<H: McpHandler + 'static>(
    handler: Arc<H>,
    mode: McpTransportMode,
    codemode: bool,
) -> io::Result<()> {
    if codemode {
        return serve_raw(Arc::new(CodeModeHandler::new(handler)), mode);
    }
    serve_raw(handler, mode)
}

fn serve_raw<H: McpHandler + 'static>(handler: Arc<H>, mode: McpTransportMode) -> io::Result<()> {
    match mode {
        McpTransportMode::Stdio => serve_stdio(handler),
        McpTransportMode::Http(addr) => {
            let server = HttpMcpServer::spawn(handler, addr)?;
            eprintln!("LIN_MCP_HTTP_LISTEN http://{}/mcp", server.addr());
            server.wait();
            Ok(())
        }
    }
}
