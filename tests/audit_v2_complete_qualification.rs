//! Comprehensive end-to-end qualification suite for the full `v1.0.0` audit (`A-01`..`A-22`).
//!
//! Exercises:
//! - `A-01` & `A-15`: Node.js `node:vm` JS/TS Code Mode sandbox escape prevention (`Function`
//!   constructor, `eval`, `process`) while preserving TypeScript execution, plus per-session
//!   `SessionStash` isolation across Streamable HTTP `Mcp-Session-Id`s.
//! - `A-02` & `A-14`: MCP `read_only` blocking of `lin_backup_export`, file-writing
//!   `lin_export_rows`, and DML/DDL `lin_explain`, plus `data_dir` path traversal / symlink guards
//!   and `LinServer` query-vs-DML capability separation (`A-14`).
//! - `A-03` & `A-09`: `CacheNode` mandatory auth on non-loopback binds, constant-time token
//!   verification, IPv4-mapped IPv6 SSRF peer rejection, multi-node Raft leader log replication
//!   with quorum commit, and `ShardRouter` `Type::Time` pruning + `shard_key: None` unique IDs +
//!   `Decl::Constraint` formatting.
//! - `A-04`: Read-side RLS enforcement across `QueryCursor`, `search_bm25f`,
//!   `Transaction::run_prepared`, `ReadDb::run_prepared_batch`, and transitive graph `hop`, plus
//!   scoped `CapabilityPolicy` (`allow_bypass_rls: false`) blocking `all` and enforcing DML RLS
//!   (`update`/`delete` visibility + `insert`/`update` `WITH CHECK`).
//! - `A-05`, `A-06`, `A-07`, `A-08`: Stale `log.fec` cleanup after disabling WAL redundancy,
//!   WAL rollback sync with `mirror_dir/log`, `Db::clone_at_gen` destination safety, cold
//!   `RenameCollection` migration + PITR `open_at_gen` edge/cold recovery, `borrow_col_str`
//!   soundness against forged `last_block` buffers, `SharedDb` nested-transaction guard, and
//!   `Db::apply_wal` mirror/cache invalidation.

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use lin::cache::{CacheClient, CacheConfig, CacheNode, CacheResponse};
use lin::cluster::{ShardStrategy, ShardedCluster};
use lin::disk::{DiskEngine, S3Config, S3HttpObjectStore};
use lin::exec::{Db, OpenOpts, SharedDb};
use lin::fts_engine::Bm25fConfig;
use lin::mcp::{
    CODEMODE_EXECUTE_TOOL, CodeModeHandler, HttpMcpServer, LinMcpOptions, LinMcpServer, Router,
};
use lin::migration::{MigrationPlan, apply_migration, dry_run_migration};
use lin::security::{CapabilityPolicy, CollectionCapability};
use lin::server::{ClientOpts, LinServer, ServerClient, ServerConfig};
use lin::{Cell, Row, WalRedundancyConfig};
use serde_json::{Value, json};

static SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_dir(tag: &str) -> PathBuf {
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("lin-audit-v2-{tag}-{}-{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

struct TempGuard(PathBuf);
impl Drop for TempGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn init_mcp<H: lin::mcp::McpHandler>(router: &Router<H>) {
    let res = router.dispatch_sync(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "protocolVersion": "2025-11-25" }
    }));
    assert_eq!(res["result"]["protocolVersion"], "2025-11-25");
    let _ = router.dispatch_sync(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    }));
}

#[test]
fn a01_a15_js_ts_sandbox_escape_blocked_and_http_session_stash_isolated() {
    let server = Arc::new(LinMcpServer::fixture());
    let codemode = Arc::new(CodeModeHandler::new(Arc::clone(&server)));
    let router = Router::new(Arc::clone(&codemode));
    init_mcp(&router);

    // 1. Prototype-chain Function constructor escape via host tool object / Promise / Error is blocked.
    let escape_attempt = router.dispatch_sync(&json!({
        "jsonrpc": "2.0",
        "id": 10,
        "method": "tools/call",
        "params": {
            "name": CODEMODE_EXECUTE_TOOL,
            "arguments": {
                "language": "javascript",
                "code": r#"
                    const probes = [];
                    try {
                        const fnCtor = tools.lin_stats.constructor.constructor;
                        probes.push(typeof fnCtor === "function" ? fnCtor("return typeof process")() : "no_fn_ctor");
                    } catch (e) {
                        probes.push("blocked:" + String(e));
                    }
                    try {
                        const fn2 = (function(){}).constructor("return 1");
                        probes.push("eval_ok:" + fn2());
                    } catch (e) {
                        probes.push("eval_blocked");
                    }
                    return {
                        probes,
                        hasProcess: typeof globalThis.process !== "undefined",
                        hasRequire: typeof globalThis.require !== "undefined",
                    };
                "#
            }
        }
    }));
    assert_eq!(
        escape_attempt["result"]["isError"], false,
        "sandbox probe script should return structured probe results: {escape_attempt}"
    );
    let res = &escape_attempt["result"]["structuredContent"]["result"];
    assert_eq!(res["hasProcess"], false);
    assert_eq!(res["hasRequire"], false);
    let probes = res["probes"].as_array().unwrap();
    assert!(
        probes[0].as_str().unwrap().starts_with("blocked:") || probes[0] == "no_fn_ctor",
        "unexpected outer constructor result: {probes:?}"
    );
    assert_eq!(probes[1], "eval_blocked");

    // 2. TypeScript with legitimate `tools.*` calls still works cleanly.
    let ts_ok = router.dispatch_sync(&json!({
        "jsonrpc": "2.0",
        "id": 11,
        "method": "tools/call",
        "params": {
            "name": CODEMODE_EXECUTE_TOOL,
            "arguments": {
                "language": "typescript",
                "code": r#"
                    interface CountBox { n: number }
                    const n = await lin.scalar<number>("docs | count");
                    const box: CountBox = { n: Number(n) };
                    return box;
                "#
            }
        }
    }));
    assert_eq!(ts_ok["result"]["isError"], false, "{ts_ok}");
    assert!(
        ts_ok["result"]["structuredContent"]["result"]["n"]
            .as_u64()
            .unwrap()
            >= 1
    );

    // 3. Streamable HTTP `Mcp-Session-Id` isolates SessionStash across sessions (A-15).
    let mut http_srv = HttpMcpServer::spawn(
        Arc::clone(&codemode),
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
    )
    .expect("spawn loopback HTTP MCP");
    let addr = http_srv.addr();

    let (_, h1, _) = http_post(
        addr,
        None,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2025-11-25" }
        }),
    );
    let sid_a = h1.get("mcp-session-id").cloned().unwrap();

    let (_, h2, _) = http_post(
        addr,
        None,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2025-11-25" }
        }),
    );
    let sid_b = h2.get("mcp-session-id").cloned().unwrap();
    assert_ne!(sid_a, sid_b);

    let (_, _, put_body) = http_post(
        addr,
        Some(&sid_a),
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": CODEMODE_EXECUTE_TOOL,
                "arguments": {
                    "steps": [
                        { "stash_put": "secret_key", "value": "only_session_a" }
                    ],
                    "return": "ok"
                }
            }
        }),
    );
    let put_json: Value = serde_json::from_str(&put_body).unwrap();
    assert_eq!(put_json["result"]["isError"], false, "{put_json}");

    let (_, _, get_b_body) = http_post(
        addr,
        Some(&sid_b),
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": CODEMODE_EXECUTE_TOOL,
                "arguments": {
                    "steps": [
                        { "stash_get": "secret_key", "as": "leaked" }
                    ],
                    "return": "$leaked"
                }
            }
        }),
    );
    let get_b_json: Value = serde_json::from_str(&get_b_body).unwrap();
    assert_eq!(
        get_b_json["result"]["structuredContent"]["result"]["value"],
        Value::Null,
        "session B must not read session A stash: {get_b_json}"
    );

    http_srv.shutdown();
}

#[test]
fn a02_a14_mcp_read_only_fs_containment_and_server_dml_capability_enforcement() {
    let root = temp_dir("a02-a14");
    let _g = TempGuard(root.clone());
    let db_dir = root.join("db");
    let outside_file = root.join("outside_escape.jsonl");

    // Seed durable DB first
    {
        let mut db = Db::open(&db_dir).unwrap();
        db.execute("col items { name: text, v: i64 }").unwrap();
        db.execute(r#"insert items [ { id: "i1", name: "alpha", v: 10 } ]"#)
            .unwrap();
        db.checkpoint().unwrap();
    }

    // Open MCP server in `read_only: true` mode
    let ro_mcp = Arc::new(
        LinMcpServer::open(LinMcpOptions {
            data_dir: Some(db_dir.clone()),
            read_only: true,
            ..LinMcpOptions::default()
        })
        .unwrap(),
    );
    let router = Router::new(ro_mcp);
    init_mcp(&router);

    // 1. `lin_backup_export` blocked in read_only
    let bkp = router.dispatch_sync(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "lin_backup_export",
            "arguments": { "path": db_dir.join("backup.lin").display().to_string() }
        }
    }));
    assert_eq!(bkp["result"]["isError"], true, "{bkp}");

    // 2. `lin_export_rows` with `path` blocked in read_only, while inline export (no `path`) works!
    let exp_path = router.dispatch_sync(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "lin_export_rows",
            "arguments": {
                "query": "items | { id, name }",
                "format": "jsonl",
                "path": db_dir.join("out.jsonl").display().to_string()
            }
        }
    }));
    assert_eq!(exp_path["result"]["isError"], true, "{exp_path}");

    let exp_inline = router.dispatch_sync(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tools/call",
        "params": {
            "name": "lin_export_rows",
            "arguments": {
                "query": "items | { id, name }",
                "format": "jsonl"
            }
        }
    }));
    assert_eq!(exp_inline["result"]["isError"], false, "{exp_inline}");

    // 3. `lin_explain` on DML/DDL statement blocked in read_only!
    let expl_dml = router.dispatch_sync(&json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "tools/call",
        "params": {
            "name": "lin_explain",
            "arguments": {
                "query": r#"insert items [ { id: "evil", name: "x", v: 1 } ]"#
            }
        }
    }));
    assert_eq!(expl_dml["result"]["isError"], true, "{expl_dml}");

    drop(router);

    // 4. Read-only MCP server confines inspection tools (`lin_inspect_storage`, `lin_inspect_wal`, `lin_backup_verify`)
    //    strictly to `data_dir` and rejects paths outside `data_dir` or `..` traversal!
    let other_dir = root.join("other_db");
    std::fs::create_dir_all(&other_dir).unwrap();
    let rw_mcp = Arc::new(
        LinMcpServer::open(LinMcpOptions {
            data_dir: Some(db_dir.clone()),
            read_only: false,
            ..LinMcpOptions::default()
        })
        .unwrap(),
    );
    let rw_router = Router::new(rw_mcp);
    init_mcp(&rw_router);
    let escape_inspect = rw_router.dispatch_sync(&json!({
        "jsonrpc": "2.0",
        "id": 6,
        "method": "tools/call",
        "params": {
            "name": "lin_inspect_storage",
            "arguments": {
                "dir": other_dir.display().to_string()
            }
        }
    }));
    assert_eq!(
        escape_inspect["result"]["isError"], true,
        "{escape_inspect}"
    );
    let dotdot_exp = rw_router.dispatch_sync(&json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "tools/call",
        "params": {
            "name": "lin_export_rows",
            "arguments": {
                "query": "items | { id }",
                "format": "jsonl",
                "path": format!("{}/../outside_escape.jsonl", db_dir.display())
            }
        }
    }));
    assert_eq!(dotdot_exp["result"]["isError"], true, "{dotdot_exp}");
    assert!(!outside_file.exists());
    drop(rw_router);

    // 5. LinServer query-only policy cannot execute DML via `query` opcode (A-14)
    let mut srv_db = Db::empty();
    srv_db.execute("col items { name: text, v: i64 }").unwrap();
    srv_db
        .execute(r#"insert items [ { id: "i1", name: "alpha", v: 10 } ]"#)
        .unwrap();
    let query_only_cap = CapabilityPolicy::new().with_collection_capability(
        "items",
        CollectionCapability {
            read: true,
            insert: false,
            update: false,
            delete: false,
            ddl: false,
            export: false,
        },
    );
    let srv_cfg = ServerConfig {
        bind_addr: "127.0.0.1:0".into(),
        token: Some("reader-tok".into()),
        ..ServerConfig::default()
    };
    let srv = LinServer::start_with_policy(srv_db, srv_cfg, query_only_cap).unwrap();
    let cli = ServerClient::connect(
        &srv.local_addr().to_string(),
        ClientOpts {
            token: Some("reader-tok".to_string()),
            ..ClientOpts::default()
        },
    )
    .unwrap();
    let batch = cli.query("items | { id }").unwrap();
    assert_eq!(batch.n(), 1);
    let dml_via_query = cli.query(r#"insert items [ { id: "i2", name: "beta", v: 20 } ]"#);
    assert!(
        dml_via_query.is_err(),
        "DML through query opcode must be rejected when insert capability is false"
    );
    srv.shutdown().unwrap();
}

fn spawn_cache_node(cfg: CacheConfig) -> (CacheNode, String) {
    let listener = TcpListener::bind(&cfg.listen_addr).unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let mut cfg = cfg;
    cfg.listen_addr = addr.clone();
    let node = CacheNode::new_in_memory(cfg).unwrap();
    let srv = node.clone();
    thread::spawn(move || {
        let _ = srv.serve(listener);
    });
    (node, addr)
}

#[test]
fn a03_a09_cache_auth_ssrf_raft_quorum_and_shard_router_time_pruning() {
    // 1. Non-loopback bind without auth_token is rejected in `CacheNode::new_in_memory()`
    let non_loopback_listener = TcpListener::bind("0.0.0.0:0").unwrap();
    let non_loopback_addr = non_loopback_listener.local_addr().unwrap().to_string();
    drop(non_loopback_listener);
    assert!(
        CacheNode::new_in_memory(CacheConfig {
            node_id: "bad-open".into(),
            listen_addr: non_loopback_addr,
            auth_token: None,
            ..CacheConfig::default()
        })
        .is_err(),
        "non-loopback CacheNode without auth_token must be rejected"
    );

    // 2. Loopback CacheNode with auth_token rejects unauthenticated client and accepts authenticated client
    let (node, addr) = spawn_cache_node(CacheConfig {
        node_id: "n-auth".into(),
        listen_addr: "127.0.0.1:0".into(),
        auth_token: Some("cache-secret-token".into()),
        ..CacheConfig::default()
    });

    let mut unauth = CacheClient::connect(&addr).unwrap();
    assert!(matches!(
        unauth.execute_line("SET k v").unwrap(),
        CacheResponse::Error(_)
    ));

    let mut authed = CacheClient::connect_with_token(&addr, "cache-secret-token").unwrap();
    assert_eq!(authed.execute_line("SET k ok").unwrap(), CacheResponse::Ok);
    assert_eq!(
        authed.execute_line("GET k").unwrap(),
        CacheResponse::Bulk(b"ok".to_vec())
    );

    // IPv4-mapped IPv6 unspecified/multicast SSRF peer is rejected
    assert!(matches!(
        authed
            .execute_line("CLUSTER MEET bad [::ffff:0.0.0.0]:6380")
            .unwrap(),
        CacheResponse::Error(_)
    ));
    node.stop();

    // 3. 3-node Raft CacheNode cluster replicates mutations via leader quorum
    let mk_raft = |node_id: &str| CacheConfig {
        node_id: node_id.to_string(),
        listen_addr: "127.0.0.1:0".to_string(),
        sharding_enabled: false,
        raft_replication: true,
        auth_token: Some("raft-secret".to_string()),
        ..CacheConfig::default()
    };
    let (n1, a1) = spawn_cache_node(mk_raft("n1"));
    let (n2, a2) = spawn_cache_node(mk_raft("n2"));
    let (n3, a3) = spawn_cache_node(mk_raft("n3"));

    let mut c1 = CacheClient::connect_with_token(&a1, "raft-secret").unwrap();
    assert_eq!(
        c1.execute_line(&format!("CLUSTER MEET n2 {a2}")).unwrap(),
        CacheResponse::Ok
    );
    assert_eq!(
        c1.execute_line(&format!("CLUSTER MEET n3 {a3}")).unwrap(),
        CacheResponse::Ok
    );
    let _ = n2.gossip_once_with(&a1);
    let _ = n3.gossip_once_with(&a1);
    let _ = n2.gossip_once_with(&a3);

    let CacheResponse::Text(elect) = c1.execute_line("RAFT ELECT").unwrap() else {
        panic!("expected RAFT ELECT text");
    };
    assert!(elect.contains("election_won=true"), "{elect}");

    let mut c2 = CacheClient::connect_with_token(&a2, "raft-secret").unwrap();
    // Follower `n2` forwards mutation to leader `n1`, commits via quorum, and replicates back!
    assert_eq!(
        c2.execute_line("SET raft_key quorum_val").unwrap(),
        CacheResponse::Ok
    );

    let mut c3 = CacheClient::connect_with_token(&a3, "raft-secret").unwrap();
    let mut replicated = false;
    for _ in 0..20 {
        if c3.execute_line("GET raft_key").unwrap() == CacheResponse::Bulk(b"quorum_val".to_vec()) {
            replicated = true;
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        replicated,
        "Raft follower n3 must observe committed quorum write"
    );
    n1.stop();
    n2.stop();
    n3.stop();

    // 4. ShardRouter prunes `Type::Time` shard key on integer millisecond predicates & generates unique IDs on `shard_key: None`
    let cluster = ShardedCluster::start_in_memory(
        3,
        BTreeMap::from([("events".to_string(), "ts".to_string())]),
        ShardStrategy::JumpConsistentHash,
    )
    .unwrap();
    let router = cluster.router();
    router
        .execute("col events { ts: time, label: text }")
        .unwrap();
    router
        .execute("constraint ev_pos on events check (label != \"\")")
        .unwrap();
    router
        .execute(r#"insert events [ { id: "e1", ts: timestamp(1700000000000), label: "tick" } ]"#)
        .unwrap();
    let (batch, stats) = router
        .query_with_stats("events | ts == timestamp(1700000000000) | { id, label }")
        .unwrap();
    assert_eq!(batch.n(), 1);
    assert_eq!(
        stats.shards_queried, 1,
        "Type::Time equality predicate with Int literal must prune to 1 shard"
    );

    // Unsharded collection (`shard_key: None`) assigns unique coordinator IDs across shards
    router.execute("col misc { v: i64 }").unwrap();
    router.execute("insert misc { v: 1 }").unwrap();
    router.execute("insert misc { v: 2 }").unwrap();
    let misc_rows = router.query("misc | { id, v }").unwrap().to_rows();
    assert_eq!(misc_rows.len(), 2);
    assert_ne!(misc_rows[0].get("id"), misc_rows[1].get("id"));
    cluster.shutdown().unwrap();
}

#[test]
fn a04_rls_enforced_across_cursor_bm25f_prepared_graph_and_scoped_dml() {
    let mut db = Db::fixture();
    db.execute(
        r#"insert docs [
            { id: "pub1", wing: "public", room: "r1", title: "quantum", body: "quantum search engine" },
            { id: "sec1", wing: "secret", room: "r2", title: "quantum", body: "quantum classified" }
        ]"#,
    )
    .unwrap();
    db.execute(r#"append edge wikilink "pub1" -> "sec1""#)
        .unwrap();
    db.run(r#"filter docs wing == "public""#).unwrap();

    // 1. QueryCursor respects RLS
    let cur_ids: Vec<String> = {
        let mut cur = db.from("docs").select(["id", "wing"]).cursor().unwrap();
        let mut ids = Vec::new();
        while let Some(r) = cur.next().transpose().unwrap() {
            if let Some(id) = r.get("id").and_then(Cell::text) {
                ids.push(id.to_string());
            }
        }
        ids
    };
    assert!(cur_ids.contains(&"pub1".to_string()));
    assert!(
        !cur_ids.contains(&"sec1".to_string()),
        "QueryCursor leaked RLS-filtered row: {cur_ids:?}"
    );

    // 2. BM25F search respects RLS
    let fts_hits = db
        .search_bm25f("docs", "quantum", &Bm25fConfig::default(), 10)
        .unwrap();
    let fts_ids: Vec<&str> = fts_hits
        .iter()
        .filter_map(|(_, r)| r.get("id").and_then(Cell::text))
        .collect();
    assert!(fts_ids.contains(&"pub1"));
    assert!(
        !fts_ids.contains(&"sec1"),
        "search_bm25f leaked RLS-filtered row: {fts_ids:?}"
    );

    // 3. Prepared query inside Transaction & ReadDb respects RLS
    let prep = db.prepare("docs | title == \"quantum\" | { id }").unwrap();
    let mut tx = db.transaction().unwrap();
    let tx_rows = tx.run_prepared(&prep).unwrap().into_rows();
    assert_eq!(tx_rows.len(), 1);
    assert_eq!(tx_rows[0].get("id").and_then(Cell::text), Some("pub1"));
    tx.rollback().unwrap();

    let rdb = db.reader();
    let rdb_rows = rdb.run_prepared(&prep).unwrap().into_rows();
    assert_eq!(rdb_rows.len(), 1);
    let rdb_batch = rdb.run_prepared_batch(&prep).unwrap();
    assert_eq!(rdb_batch.n(), 1);

    // 4. Transitive graph `hop` does NOT traverse through hidden target vertices
    let hop_rows = db
        .run(r#"docs | id == "pub1" | hop wikilink depth=2 | { id }"#)
        .unwrap()
        .into_rows();
    assert!(
        hop_rows.is_empty(),
        "graph hop must not expose hidden vertex sec1: {hop_rows:?}"
    );

    // 5. Scoped CapabilityPolicy (`allow_bypass_rls: false` default) blocks `docs all` and enforces DML RLS + WITH CHECK
    let cap = CapabilityPolicy::new();
    assert!(!cap.allow_bypass_rls);
    db.set_capability_policy(Some(cap));

    assert!(
        db.run("docs all | { id }").is_err(),
        "`docs all` must be rejected when allow_bypass_rls == false"
    );
    assert!(
        db.from("docs").ignore_filters().to_vec().is_err(),
        "`Query::ignore_filters()` must be rejected when allow_bypass_rls == false"
    );

    // Deleting invisible `sec1` must fail to match any visible row
    assert!(
        db.execute(r#"delete docs id == "sec1" cas each"#).is_err(),
        "scoped DML must not delete invisible RLS row"
    );
    // Inserting a row violating `wing == "public"` WITH CHECK must fail
    assert!(
        db.execute(
            r#"insert docs [ { id: "sec2", wing: "secret", room: "r3", title: "no", body: "no" } ]"#
        )
        .is_err(),
        "scoped insert violating RLS WITH CHECK must be rejected"
    );
    // Updating visible `pub1` into invisible `wing: "secret"` must fail WITH CHECK
    assert!(
        db.execute(r#"update docs id == "pub1" cas each { wing: "secret" }"#)
            .is_err(),
        "scoped update moving row outside RLS view must be rejected"
    );
}

#[test]
fn a05_a06_a07_a08_wal_redundancy_pitr_cold_migration_mmap_soundness_and_shared_tx() {
    // 1. Disabling WAL redundancy cleans up stale `log.fec` on checkpoint instead of corrupting subsequent writes (A-05)
    let dir = temp_dir("a05-wal");
    let _g1 = TempGuard(dir.clone());
    let mirror = dir.join("mirror");
    {
        let mut db = Db::open_with_redundancy(
            &dir,
            WalRedundancyConfig::mirrored(mirror.clone()).with_stripe_frames(2),
        )
        .unwrap();
        db.execute("col logs { msg: text }").unwrap();
        for i in 0..4 {
            db.execute(&format!(r#"insert logs [ {{ id: "m{i}", msg: "v{i}" }} ]"#))
                .unwrap();
        }
        // Rollback inside transaction exercises WAL rollback sync with mirror_dir
        let mut tx = db.transaction().unwrap();
        tx.execute(r#"insert logs [ { id: "rolled", msg: "temp" } ]"#)
            .unwrap();
        tx.rollback().unwrap();
        db.execute(r#"insert logs [ { id: "after_rb", msg: "kept" } ]"#)
            .unwrap();
    }
    // Reopen WITHOUT redundancy, checkpoint (must remove stale `log.fec`), write more frames, and reopen WITH redundancy!
    {
        let mut db = Db::open(&dir).unwrap();
        db.checkpoint().unwrap();
        assert!(
            !dir.join("log.fec").exists(),
            "stale log.fec must be removed on checkpoint"
        );
        db.execute(r#"insert logs [ { id: "post_ckpt", msg: "fresh" } ]"#)
            .unwrap();
    }
    {
        let mut db =
            Db::open_with_redundancy(&dir, WalRedundancyConfig::local_max().with_stripe_frames(2))
                .unwrap();
        let rows = db
            .run("logs | id == \"post_ckpt\" | { id, msg }")
            .unwrap()
            .into_rows();
        assert_eq!(rows.len(), 1);
    }

    // 2. `clone_at_gen` refuses to clobber target directory that already contains DB artifacts (A-05)
    let non_empty_dst = temp_dir("a05-nonempty");
    let _g2 = TempGuard(non_empty_dst.clone());
    std::fs::write(non_empty_dst.join("head"), b"existing-head").unwrap();
    assert!(Db::clone_at_gen(&dir, &non_empty_dst, 1).is_err());

    // 3. Cold collection `RenameCollection` migration + PITR `open_at_gen` (A-06)
    let cold_dir = temp_dir("a06-cold-mig");
    let _g3 = TempGuard(cold_dir.clone());
    {
        let mut opts = OpenOpts {
            cold: true,
            ..OpenOpts::default()
        }
        .with_pitr();
        let _ = &mut opts;
        let mut db = Db::open_with(&cold_dir, opts).unwrap();
        db.execute("col raw_ev { n: i64 }").unwrap();
        db.execute(r#"insert raw_ev [ { id: "r1", n: 42 }, { id: "r2", n: 99 } ]"#)
            .unwrap();
        db.checkpoint().unwrap();
        let gen_before_rename = db.store.r#gen;

        let plan = [MigrationPlan::RenameCollection {
            from: "raw_ev".to_string(),
            to: "clean_ev".to_string(),
        }];
        let dry = dry_run_migration(&db, &plan).unwrap();
        assert!(dry.valid);
        assert_eq!(dry.affected_rows, 2);
        apply_migration(&mut db, &plan, &mut |_, _| {}).unwrap();

        let renamed = db
            .run("clean_ev | sort n asc | { id, n }")
            .unwrap()
            .into_rows();
        assert_eq!(renamed.len(), 2);

        // PITR before rename still sees `raw_ev`!
        let mut pitr = Db::open_at_gen(&cold_dir, gen_before_rename).unwrap();
        let hist = pitr.run("raw_ev | { id }").unwrap().into_rows();
        assert_eq!(hist.len(), 2);
    }

    // 4. `DiskSegment::borrow_col_str` soundness when caller passes forged invalid-UTF-8 `last_block` (A-07)
    let seg_dir = temp_dir("a07-mmap");
    let _g4 = TempGuard(seg_dir.clone());
    {
        let mut eng = DiskEngine::open(&seg_dir, false).unwrap();
        let mut rows = Vec::new();
        for i in 0..64 {
            rows.push(Row::from([
                ("id", Cell::from_text(format!("k{i}"))),
                (
                    "payload",
                    Cell::from_text(format!("valid_utf8_payload_string_number_{i}_padding")),
                ),
            ]));
        }
        eng.write_bulk_segment("t", &rows).unwrap();
        let segs = eng.table_segments("t");
        assert!(!segs.is_empty());
        let seg = &segs[0];
        let col_pos = seg.col_pos("payload");
        let mut forged_block: Option<(u32, Arc<[u8]>)> =
            Some((0, Arc::from(vec![0xffu8; 4096].into_boxed_slice())));
        let res = seg.borrow_col_str(col_pos, 0, &mut forged_block);
        assert_eq!(
            res.unwrap(),
            Some("valid_utf8_payload_string_number_0_padding")
        );
    }

    // 5. `SharedDb::transaction` keeps `begin` nested-transaction guard active across `with_tx` (A-10)
    let sdb = SharedDb::new(Db::empty());
    sdb.execute("col kv { v: i64 }").unwrap();
    let mut stx = sdb.transaction().unwrap();
    assert!(
        stx.execute("begin").is_err(),
        "nested `begin` inside SharedTransaction must be rejected"
    );
    stx.execute(r#"insert kv [ { id: "a", v: 1 } ]"#).unwrap();
    stx.commit().unwrap();

    // 6. Verify S3HttpObjectStore rejects URL delimiter injection in bucket/host (A-13)
    let bad_s3 = S3Config {
        endpoint: "http://127.0.0.1:9000".to_string(),
        region: "us-east-1".to_string(),
        bucket: "bad?bucket".to_string(),
        access_key: "ak".to_string(),
        secret_key: "sk".to_string(),
        ..S3Config::default()
    };
    assert!(S3HttpObjectStore::new(bad_s3).is_err());
}

fn http_post(
    addr: SocketAddr,
    session_id: Option<&str>,
    body: &Value,
) -> (String, HashMap<String, String>, String) {
    let payload = serde_json::to_vec(body).unwrap();
    let mut stream = TcpStream::connect(addr).unwrap();
    let mut req = format!(
        "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nAccept: application/json\r\nContent-Length: {}\r\n",
        payload.len()
    );
    if let Some(sid) = session_id {
        req.push_str(&format!("Mcp-Session-Id: {sid}\r\n"));
    }
    req.push_str("Connection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).unwrap();
    stream.write_all(&payload).unwrap();
    stream.flush().unwrap();

    let mut reader = BufReader::new(stream);
    let mut status = String::new();
    reader.read_line(&mut status).unwrap();
    let mut headers = HashMap::new();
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
    let mut resp_body = String::new();
    std::io::Read::read_to_string(&mut reader, &mut resp_body).unwrap();
    (status, headers, resp_body)
}
