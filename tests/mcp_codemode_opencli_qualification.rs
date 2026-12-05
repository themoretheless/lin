//! Qualification suite for Lin MCP (`2025-11-25` / `2025-06-18`), Code Mode
//! (`lin_code_search` + `lin_code_execute`), and OpenCLI (`1.0.0-alpha.16`).

use lin::mcp::{
    CATALOG_RESOURCE_URI, CODEMODE_EXECUTE_TOOL, CODEMODE_GUIDE_URI, CODEMODE_LINQL_URI,
    CODEMODE_PROMPT_NAME, CODEMODE_SEARCH_TOOL, CODEMODE_TYPES_URI, CodeModeHandler,
    HEALTH_RESOURCE_URI, HttpMcpServer, LANGUAGE_RESOURCE_URI, LinMcpOptions, LinMcpServer,
    McpHandler, OPENCLI_SPEC_VERSION, Router, STATS_RESOURCE_URI, build_lin_opencli_document,
    dispatch_opencli_subcommand, serve_streams,
};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Cursor, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_test_dir(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("lin-{prefix}-{}-{nanos}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

fn init_router<H: McpHandler>(router: &Router<H>) -> Value {
    let init = router.dispatch_sync(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": { "roots": { "listChanged": true } },
            "clientInfo": { "name": "lin-qual-test", "version": "1.0.0" }
        }
    }));
    assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
    let _ = router.dispatch_sync(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    }));
    init
}

fn call_tool_ok<H: McpHandler>(router: &Router<H>, id: i64, name: &str, args: Value) -> Value {
    let reply = router.dispatch_sync(&json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {
            "name": name,
            "arguments": args
        }
    }));
    assert!(
        reply.get("error").is_none(),
        "unexpected JSON-RPC error for `{name}`: {reply}"
    );
    let res = &reply["result"];
    assert_eq!(
        res["isError"], false,
        "unexpected tool error for `{name}`: {res}"
    );
    res["structuredContent"].clone()
}

#[test]
fn mcp_router_protocol_pagination_resources_prompts_and_all_backend_domains_work() {
    let dir = temp_test_dir("mcp-full");
    let data_dir = dir.join("db");
    let backup_file = dir.join("backup.lin");
    let export_jsonl = dir.join("exported.jsonl");

    let server = Arc::new(
        LinMcpServer::open(LinMcpOptions {
            data_dir: Some(data_dir.clone()),
            cold: true,
            page_size: Some(10),
            ..LinMcpOptions::default()
        })
        .expect("open durable cold LinMcpServer"),
    );
    let router = Router::new(Arc::clone(&server));

    // Rejects uninitialized calls before `initialize`.
    let pre = router.dispatch_sync(&json!({
        "jsonrpc": "2.0",
        "id": 0,
        "method": "tools/list"
    }));
    assert_eq!(pre["error"]["code"], -32000);

    let init = init_router(&router);
    assert_eq!(init["result"]["serverInfo"]["name"], "lin");

    // Paginate through all 31 tools (page_size = 10 -> 10 + 10 + 10 + 1).
    let mut collected_tools = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let params = match &cursor {
            Some(c) => json!({ "cursor": c }),
            None => json!({}),
        };
        let page = router.dispatch_sync(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": params
        }));
        let items = page["result"]["tools"]
            .as_array()
            .expect("tools array")
            .clone();
        collected_tools.extend(items);
        cursor = page["result"]
            .get("nextCursor")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(collected_tools.len(), 31);

    // Schema & DDL + DML + Transaction + Query + Search + Graph + Batch + Ops.
    let ddl = call_tool_ok(
        &router,
        10,
        "lin_execute",
        json!({
            "statement": "col items { id: id, category: text, price: f64 }; index items[category]"
        }),
    );
    assert!(ddl["gen"].as_u64().unwrap() >= 1);

    let inserted = call_tool_ok(
        &router,
        11,
        "lin_insert_rows",
        json!({
            "collection": "items",
            "rows": [
                { "id": "i1", "category": "hw", "price": 120.5 },
                { "id": "i2", "category": "hw", "price": 80.0 },
                { "id": "i3", "category": "sw", "price": 45.0 }
            ]
        }),
    );
    assert_eq!(inserted["inserted"], 3);

    // Parameterized read-only query + explain.
    let queried = call_tool_ok(
        &router,
        12,
        "lin_query",
        json!({
            "query": "items | category == :cat | sort price desc | { id, price }",
            "params": { "cat": "hw" },
            "explain": true
        }),
    );
    assert_eq!(queried["returned_rows"], 2);
    assert_eq!(queried["rows"][0]["id"], "i1");
    assert!(queried["plan"].as_str().unwrap().contains("items"));

    // Scalar & Batch.
    let scalar = call_tool_ok(
        &router,
        13,
        "lin_scalar",
        json!({ "query": "items | count" }),
    );
    assert_eq!(scalar["value"], 3);

    let batch = call_tool_ok(
        &router,
        14,
        "lin_batch",
        json!({ "query": "items | { id, category, price } | sort id asc" }),
    );
    assert_eq!(batch["row_count"], 3);
    assert_eq!(batch["columns"].as_array().unwrap().len(), 3);

    // Syntax check (valid + invalid).
    let chk_ok = call_tool_ok(
        &router,
        15,
        "lin_check_syntax",
        json!({ "source": "items | price > 10.0 | { id }" }),
    );
    assert_eq!(chk_ok["valid"], true);
    assert_eq!(chk_ok["read_only"], true);

    let chk_bad = call_tool_ok(
        &router,
        16,
        "lin_check_syntax",
        json!({ "source": "no_such_col | bad == 1" }),
    );
    assert_eq!(chk_bad["valid"], false);

    // Transaction dry_run rolls back; real transaction commits; graph + search work.
    let dry = call_tool_ok(
        &router,
        17,
        "lin_transaction",
        json!({
            "dry_run": true,
            "statements": [
                "insert items [{ id: \"i_temp\", category: \"tmp\", price: 1.0 }]"
            ]
        }),
    );
    assert_eq!(dry["committed"], false);
    assert_eq!(
        call_tool_ok(&router, 18, "lin_scalar", json!({ "query": "items | count" }))["value"],
        3
    );

    let tx_ok = call_tool_ok(
        &router,
        19,
        "lin_transaction",
        json!({
            "statements": [
                "insert docs [{ id: \"doc_a\", uri: \"lin://a\", title: \"WAL Checksum Guide\", wing: \"storage\", layer: \"raw\", body: \"Castagnoli CRC32C protects frames\" }]",
                "insert docs [{ id: \"doc_b\", uri: \"lin://b\", title: \"Cold Tier Compaction\", wing: \"storage\", layer: \"raw\", body: \"Zone maps accelerate mmap scans\" }]",
                "append edge wikilink \"doc_a\" -> \"doc_b\""
            ]
        }),
    );
    assert_eq!(tx_ok["committed"], true);

    let search = call_tool_ok(
        &router,
        20,
        "lin_search",
        json!({
            "collection": "docs",
            "query": "CRC32C frames",
            "mode": "hybrid",
            "fields": ["id", "title"],
            "limit": 5
        }),
    );
    assert!(search["returned_rows"].as_u64().unwrap() >= 1);

    let hop = call_tool_ok(
        &router,
        21,
        "lin_graph_hop",
        json!({
            "collection": "docs",
            "start_id": "doc_a",
            "rel": "wikilink",
            "depth": 1,
            "fields": ["id", "title"]
        }),
    );
    assert_eq!(hop["rows"][0]["id"], "doc_b");

    let rev_hop = call_tool_ok(
        &router,
        210,
        "lin_graph_hop",
        json!({
            "collection": "docs",
            "start_id": "doc_b",
            "rel": "wikilink",
            "depth": 1,
            "reverse": true,
            "fields": ["id", "title"]
        }),
    );
    assert_eq!(rev_hop["rows"][0]["id"], "doc_a");

    let edges = call_tool_ok(
        &router,
        22,
        "lin_graph_edges",
        json!({ "rel": "wikilink", "from": "doc_a" }),
    );
    assert_eq!(edges["returned"], 1);

    // Import >= 32 rows so `items` spills to the cold disk tier on checkpoint, then export.
    let mut bulk_jsonl = String::new();
    for idx in 4..44 {
        bulk_jsonl.push_str(&format!(
            "{{\"id\":\"i{idx}\",\"category\":\"cloud\",\"price\":{}.0}}\n",
            100 + idx
        ));
    }
    let imported = call_tool_ok(
        &router,
        23,
        "lin_import_rows",
        json!({
            "collection": "items",
            "format": "jsonl",
            "content": bulk_jsonl
        }),
    );
    assert_eq!(imported["imported_rows"], 40);

    let exported = call_tool_ok(
        &router,
        24,
        "lin_export_rows",
        json!({
            "query": "items | sort id asc | { id, category, price }",
            "format": "jsonl",
            "path": export_jsonl.display().to_string()
        }),
    );
    assert_eq!(exported["rows_exported"], 43);

    let wal_rep = call_tool_ok(&router, 25, "lin_inspect_wal", json!({}));
    assert_eq!(wal_rep["exists"], true);

    let _ = call_tool_ok(&router, 28, "lin_checkpoint", json!({}));

    let storage_rep = call_tool_ok(&router, 29, "lin_inspect_storage", json!({}));
    assert_eq!(storage_rep["snapshot"]["exists"], true);
    assert_eq!(storage_rep["snapshot"]["crc_valid"], true);

    let bak = call_tool_ok(
        &router,
        30,
        "lin_backup_export",
        json!({ "path": backup_file.display().to_string() }),
    );
    assert_eq!(bak["exported"], true);

    let ver = call_tool_ok(
        &router,
        31,
        "lin_backup_verify",
        json!({ "path": backup_file.display().to_string() }),
    );
    assert_eq!(ver["valid"], true);

    // Resources, templates, prompts, and completions.
    for uri in [
        LANGUAGE_RESOURCE_URI,
        CATALOG_RESOURCE_URI,
        STATS_RESOURCE_URI,
        HEALTH_RESOURCE_URI,
        "lin://collections/items",
        "lin://collections/items/rows",
    ] {
        let rr = router.dispatch_sync(&json!({
            "jsonrpc": "2.0",
            "id": 40,
            "method": "resources/read",
            "params": { "uri": uri }
        }));
        assert!(
            rr["result"]["contents"][0]["text"]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
            "empty resource `{uri}`: {rr}"
        );
    }

    let prompt = router.dispatch_sync(&json!({
        "jsonrpc": "2.0",
        "id": 41,
        "method": "prompts/get",
        "params": {
            "name": "lin_write_query",
            "arguments": { "question": "top items by price", "collection": "items" }
        }
    }));
    assert!(
        prompt["result"]["messages"][0]["content"]["text"]
            .as_str()
            .unwrap()
            .contains("items")
    );

    let comp = router.dispatch_sync(&json!({
        "jsonrpc": "2.0",
        "id": 42,
        "method": "completion/complete",
        "params": {
            "ref": { "type": "ref/resource", "uri": "lin://collections/{name}" },
            "argument": { "name": "name", "value": "it" }
        }
    }));
    assert!(
        comp["result"]["completion"]["values"]
            .as_array()
            .unwrap()
            .contains(&json!("items"))
    );

    server.close_cleanly().expect("close server");
    drop(router);
    drop(server);

    // Reopen durable cold store to verify cold disk tier cluster-key & compaction tools.
    let reopened = Arc::new(
        LinMcpServer::open(LinMcpOptions {
            data_dir: Some(data_dir.clone()),
            cold: true,
            ..LinMcpOptions::default()
        })
        .expect("reopen durable cold LinMcpServer"),
    );
    let router2 = Router::new(Arc::clone(&reopened));
    let _ = init_router(&router2);

    let clustered = call_tool_ok(
        &router2,
        50,
        "lin_cold_cluster",
        json!({ "collection": "items", "field": "price" }),
    );
    assert_eq!(clustered["disk_backed"], true);
    assert_eq!(clustered["cluster_key"], "price");

    let compacted = call_tool_ok(
        &router2,
        51,
        "lin_cold_compact",
        json!({ "collection": "items" }),
    );
    assert_eq!(compacted["compacted"], true);
    assert_eq!(
        call_tool_ok(&router2, 52, "lin_scalar", json!({ "query": "items | count" }))["value"],
        43
    );

    reopened.close_cleanly().expect("close reopened server");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn codemode_progressive_search_linql_pipeline_typescript_stash_and_budgets_work() {
    let backend = Arc::new(LinMcpServer::fixture());
    let codemode = Arc::new(CodeModeHandler::new(backend));
    let router = Router::new(Arc::clone(&codemode));
    let init = init_router(&router);
    assert_eq!(init["result"]["serverInfo"]["name"], "lin-codemode");

    // Code Mode exposes exactly 2 meta-tools on `tools/list`.
    let listed = router.dispatch_sync(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/list"
    }));
    let tools = listed["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["name"], CODEMODE_SEARCH_TOOL);
    assert_eq!(tools[1]["name"], CODEMODE_EXECUTE_TOOL);

    // Search returns compact `.d.ts` declarations and LinQL/Pipeline guide.
    let search_out = call_tool_ok(
        &router,
        3,
        CODEMODE_SEARCH_TOOL,
        json!({
            "query": "search",
            "include_typescript": true,
            "include_linql_guide": true
        }),
    );
    assert_eq!(search_out["total_tools"], 31);
    assert!(
        search_out["typescript"]
            .as_str()
            .unwrap()
            .contains("function lin_search")
    );
    assert!(
        search_out["linql_guide"]
            .as_str()
            .unwrap()
            .contains("language: \"linql\"")
    );

    // Code Mode built-in resources and prompt.
    for uri in [CODEMODE_GUIDE_URI, CODEMODE_TYPES_URI, CODEMODE_LINQL_URI] {
        let rr = router.dispatch_sync(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "resources/read",
            "params": { "uri": uri }
        }));
        assert!(rr["result"]["contents"][0]["text"].as_str().is_some());
    }
    let pr = router.dispatch_sync(&json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "prompts/get",
        "params": { "name": CODEMODE_PROMPT_NAME, "arguments": { "goal": "audit schema" } }
    }));
    assert!(
        pr["result"]["messages"][0]["content"]["text"]
            .as_str()
            .unwrap()
            .contains("audit schema")
    );

    // 1. Zero-subprocess in-process `linql` execution with `input` parameter binding.
    let linql_exec = call_tool_ok(
        &router,
        10,
        CODEMODE_EXECUTE_TOOL,
        json!({
            "language": "linql",
            "input": { "target_wing": "rag", "unused_extra": 42 },
            "code": "// @linql\ndocs | wing == :target_wing | { id, title } | take 2"
        }),
    );
    assert_eq!(linql_exec["language"], "linql");
    assert_eq!(linql_exec["result"]["returned_rows"], 2);

    // 2. Zero-subprocess in-process `pipeline` (`steps`) with `$var`, `${...}`, `stash_put`, `op`, `if`, `for_each`, `assert`.
    let pipe_exec = call_tool_ok(
        &router,
        11,
        CODEMODE_EXECUTE_TOOL,
        json!({
            "includeTrace": true,
            "vars": { "tag": "audit" },
            "steps": [
                { "tool": "lin_stats", "as": "st" },
                { "tool": "lin_query", "args": { "query": "docs | { id, title } | take 3" }, "as": "q" },
                { "stash_put": "saved_docs", "value": "$q.rows", "as": "stash_meta" },
                { "op": "map", "input": "$q.rows", "select": { "key": "${tag}:${item.id}" }, "as": "mapped" },
                { "op": "len", "input": "$mapped", "as": "count" },
                { "if": { "path": "$count", "eq": 3 }, "then": [
                    { "log": "verified ${count} docs at gen ${st.gen}" }
                ]},
                { "assert": { "path": "$count", "eq": 3 }, "message": "expected 3 docs" }
            ],
            "return": {
                "gen": "$st.gen",
                "count": "$count",
                "firstMapped": "$mapped[0].key",
                "stashedBytes": "$stash_meta.byte_length"
            }
        }),
    );
    assert_eq!(pipe_exec["language"], "pipeline");
    assert_eq!(pipe_exec["result"]["value"]["count"], 3);
    assert!(pipe_exec["result"]["value"]["stashedBytes"].as_u64().unwrap() > 10);
    assert_eq!(pipe_exec["logs"].as_array().unwrap().len(), 1);

    // 3. Isolated Node.js `node:vm` async TypeScript execution reading back from SessionStash!
    let ts_exec = call_tool_ok(
        &router,
        12,
        CODEMODE_EXECUTE_TOOL,
        json!({
            "language": "typescript",
            "input": { "multiplier": 2 },
            "code": r#"
                interface Summary { cachedCount: number; totalDocs: number; scaled: number; hasProcess: boolean; }
                const cached = (await lin.stash.get<Array<Record<string, unknown>>>("saved_docs")) ?? [];
                const totalDocs = await lin.scalar<number>("docs | count");
                console.log("ts sandbox read cached:", cached.length);
                const out: Summary = {
                    cachedCount: cached.length,
                    totalDocs: Number(totalDocs),
                    scaled: cached.length * Number(input.multiplier),
                    hasProcess: typeof (globalThis as Record<string, unknown>).process !== "undefined",
                };
                return out;
            "#
        }),
    );
    assert_eq!(ts_exec["language"], "typescript");
    assert_eq!(ts_exec["result"]["cachedCount"], 3);
    assert_eq!(ts_exec["result"]["scaled"], 6);
    assert_eq!(ts_exec["result"]["hasProcess"], false);
    assert!(ts_exec["result"]["totalDocs"].as_u64().unwrap() >= 3);

    // 4. Negative / security boundary: `read_only: true` blocks DML mutations & stash writes,
    //    and `max_tool_calls` enforces call budget.
    let ro_blocked = router.dispatch_sync(&json!({
        "jsonrpc": "2.0",
        "id": 13,
        "method": "tools/call",
        "params": {
            "name": CODEMODE_EXECUTE_TOOL,
            "arguments": {
                "read_only": true,
                "steps": [
                    { "tool": "lin_execute", "args": { "statement": "insert docs [{ id: \"blocked\", title: \"no\", body: \"no\" }]" } }
                ]
            }
        }
    }));
    assert_eq!(ro_blocked["result"]["isError"], true);
    assert!(
        ro_blocked["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("read_only mode blocked")
    );

    let budget_blocked = router.dispatch_sync(&json!({
        "jsonrpc": "2.0",
        "id": 14,
        "method": "tools/call",
        "params": {
            "name": CODEMODE_EXECUTE_TOOL,
            "arguments": {
                "max_tool_calls": 1,
                "steps": [
                    { "tool": "lin_stats" },
                    { "tool": "lin_health" }
                ]
            }
        }
    }));
    assert_eq!(budget_blocked["result"]["isError"], true);
    assert!(
        budget_blocked["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("budget (1) exceeded")
    );
}

#[test]
fn stdio_streams_and_loopback_streamable_http_transports_work_end_to_end() {
    // 1. Stdio stream round-trip (JSON-RPC batch + single requests).
    let server = Arc::new(LinMcpServer::fixture());
    let codemode = Arc::new(CodeModeHandler::new(server));
    let input_lines = [
        serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2025-11-25" }
        }))
        .unwrap(),
        serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }))
        .unwrap(),
        serde_json::to_string(&json!([
            { "jsonrpc": "2.0", "id": 2, "method": "ping" },
            {
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": CODEMODE_EXECUTE_TOOL,
                    "arguments": {
                        "language": "linql",
                        "code": "docs | count"
                    }
                }
            }
        ]))
        .unwrap(),
    ]
    .join("\n")
        + "\n";

    let out_buf: Arc<std::sync::Mutex<Vec<u8>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    struct SharedVecWriter(Arc<std::sync::Mutex<Vec<u8>>>);
    impl Write for SharedVecWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    serve_streams(
        Arc::clone(&codemode),
        Cursor::new(input_lines.into_bytes()),
        SharedVecWriter(Arc::clone(&out_buf)),
    )
    .expect("serve_streams succeeds");

    let written = String::from_utf8(out_buf.lock().unwrap().clone()).unwrap();
    let replies: Vec<Value> = written
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("valid JSON line"))
        .collect();
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0]["id"], 1);
    assert!(replies[1].is_array());
    assert_eq!(
        replies[1][1]["result"]["structuredContent"]["language"],
        "linql"
    );

    // 2. Loopback Streamable HTTP transport (`POST /mcp` + `Mcp-Session-Id` + non-loopback rejection + `DELETE /mcp`).
    let non_loopback = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0)), 0);
    assert!(
        HttpMcpServer::spawn(Arc::clone(&codemode), non_loopback).is_err(),
        "must refuse non-loopback HTTP bind"
    );

    let loopback = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
    let mut http_srv =
        HttpMcpServer::spawn(Arc::clone(&codemode), loopback).expect("spawn loopback HTTP MCP");
    let addr = http_srv.addr();

    let (status_init, headers_init, body_init) = raw_http_post(
        addr,
        None,
        Some("http://127.0.0.1:3000"),
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2025-11-25" }
        }),
    );
    assert!(status_init.starts_with("HTTP/1.1 200"));
    let session_id = headers_init
        .get("mcp-session-id")
        .cloned()
        .expect("Mcp-Session-Id header returned");
    let init_json: Value = serde_json::from_str(&body_init).unwrap();
    assert_eq!(init_json["result"]["protocolVersion"], "2025-11-25");

    // Non-loopback Origin header is rejected with 403 Forbidden.
    let (status_evil, _, _) = raw_http_post(
        addr,
        Some(&session_id),
        Some("https://evil.example.com"),
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }),
    );
    assert!(status_evil.starts_with("HTTP/1.1 403"));

    // Session-bound `tools/list` succeeds.
    let (status_list, _, body_list) = raw_http_post(
        addr,
        Some(&session_id),
        None,
        &json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list" }),
    );
    assert!(status_list.starts_with("HTTP/1.1 200"));
    let list_json: Value = serde_json::from_str(&body_list).unwrap();
    assert_eq!(list_json["result"]["tools"].as_array().unwrap().len(), 2);

    // DELETE session terminates it; subsequent POST gets 404.
    let status_del = raw_http_delete(addr, &session_id);
    assert!(status_del.starts_with("HTTP/1.1 200"));
    let (status_after, _, _) = raw_http_post(
        addr,
        Some(&session_id),
        None,
        &json!({ "jsonrpc": "2.0", "id": 4, "method": "ping" }),
    );
    assert!(status_after.starts_with("HTTP/1.1 404"));

    http_srv.shutdown();
}

#[test]
fn opencli_spec_manifest_drift_check_and_cli_subcommands_work() {
    let doc = build_lin_opencli_document();
    assert_eq!(doc.opencli_version, OPENCLI_SPEC_VERSION);
    assert_eq!(doc.metadata.get("totalMcpTools"), Some(&json!(31)));

    // Verify committed `integrations/opencli/opencli.json` has zero drift.
    let repo_spec = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("integrations")
        .join("opencli")
        .join("opencli.json");
    let check_res = dispatch_opencli_subcommand(
        "opencli",
        &[
            "--check".to_owned(),
            repo_spec.display().to_string(),
        ],
        LinMcpOptions::default(),
    )
    .expect("integrations/opencli/opencli.json matches generated spec");
    assert_eq!(check_res["ok"], true);

    // `tools`, `call`, `rpc`, and `codemode` subcommands.
    let tools_res = dispatch_opencli_subcommand(
        "tools",
        &["graph".to_owned(), "--dts".to_owned()],
        LinMcpOptions::default(),
    )
    .expect("tools discovery");
    assert_eq!(tools_res["ok"], true);
    assert!(
        tools_res["typescript"]
            .as_str()
            .unwrap()
            .contains("lin_graph_hop")
    );

    let call_res = dispatch_opencli_subcommand(
        "call",
        &[
            "lin_query".to_owned(),
            "--set".to_owned(),
            "query=docs | { id, title } | take 2".to_owned(),
        ],
        LinMcpOptions::default(),
    )
    .expect("direct call");
    assert_eq!(call_res["ok"], true);
    assert_eq!(call_res["data"]["returned_rows"], 2);

    let rpc_res = dispatch_opencli_subcommand(
        "rpc",
        &[
            "query".to_owned(),
            "scalar".to_owned(),
            "--query".to_owned(),
            "docs | count".to_owned(),
        ],
        LinMcpOptions::default(),
    )
    .expect("domain rpc call");
    assert_eq!(rpc_res["ok"], true);
    assert!(rpc_res["data"]["value"].as_u64().unwrap() >= 1);

    let cm_res = dispatch_opencli_subcommand(
        "codemode",
        &[
            "--lang".to_owned(),
            "linql".to_owned(),
            "-e".to_owned(),
            "docs | { id } | take 3".to_owned(),
        ],
        LinMcpOptions::default(),
    )
    .expect("codemode cli");
    assert_eq!(cm_res["ok"], true);
    assert_eq!(cm_res["result"]["returned_rows"], 3);
}

fn raw_http_post(
    addr: SocketAddr,
    session_id: Option<&str>,
    origin: Option<&str>,
    body: &Value,
) -> (String, std::collections::HashMap<String, String>, String) {
    let payload = serde_json::to_vec(body).unwrap();
    let mut stream = TcpStream::connect(addr).expect("connect loopback HTTP");
    let mut req = format!(
        "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nAccept: application/json\r\nContent-Length: {}\r\n",
        payload.len()
    );
    if let Some(sid) = session_id {
        req.push_str(&format!("Mcp-Session-Id: {sid}\r\n"));
    }
    if let Some(orig) = origin {
        req.push_str(&format!("Origin: {orig}\r\n"));
    }
    req.push_str("Connection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).unwrap();
    stream.write_all(&payload).unwrap();
    stream.flush().unwrap();
    read_raw_http_response(stream)
}

fn raw_http_delete(addr: SocketAddr, session_id: &str) -> String {
    let mut stream = TcpStream::connect(addr).expect("connect loopback HTTP");
    let req = format!(
        "DELETE /mcp HTTP/1.1\r\nHost: {addr}\r\nMcp-Session-Id: {session_id}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).unwrap();
    stream.flush().unwrap();
    read_raw_http_response(stream).0
}

fn read_raw_http_response(
    stream: TcpStream,
) -> (String, std::collections::HashMap<String, String>, String) {
    let mut reader = BufReader::new(stream);
    let mut status = String::new();
    reader.read_line(&mut status).unwrap();
    let mut headers = std::collections::HashMap::new();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).unwrap();
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    let mut body = String::new();
    std::io::Read::read_to_string(&mut reader, &mut body).unwrap();
    (status, headers, body)
}
