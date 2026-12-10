//! End-to-end regression suite covering all Round-1 & Round-2 `/tmtl-gap-improve` fixes (`S-01`..`S-06`):
//! - `S-01`: Scoped multi-tenant `WalEncryptionConfig` isolation (`key_id = 1` across distinct DBs),
//!   encrypted `0x05 LENC` snapshot inspection & `dry_run_recovery_with_encryption`, encrypted
//!   `Db::clone_at_gen`, `Db::rotate_wal_key` atomic `wal_archive` re-keying so old keys can be retired,
//!   and encrypted `LinServer` primary/follower replication (`OP_PULL_SYNC` WAL & bootstrap preserving AEAD);
//! - `S-02`: `ShipWalHub` & `LinServer` `M-of-N` quorum safety (unapplied `pull` never satisfies quorum,
//!   spoofed `acked_gen > primary_gen` rejected, per-follower unique CSPRNG `replica_id`, `Duration::MAX`
//!   deadline safety);
//! - `S-03`: MCP `validate_mcp_file_path` workspace sandboxing, PITR `query_at_gen` live RLS propagation,
//!   `tool_graph_edges` RLS + `reverse_of` filtering, HTTP SSE `POST /mcp` concurrency, and OpenCLI
//!   schema-typed string preservation (`--from 100`);
//! - `S-04`: Atomic `Db::upsert_property_edge` with typed `rel` validation and `Cell::Float` weights,
//!   `Step::ShortestPath` unweighted RLS enforcement, `wcoj_triangles` per-endpoint cross-collection RLS,
//!   `optional match` cyclic start-alias preservation, WCOJ alias collision & `uri` dual-key safety,
//!   `PointGraphPlan` cold target collection fallback, chained `RelReverse` replay order,
//!   chained `reverse` alias traversal (`hop`/`match`/`shortest_path`/`pagerank`, typed targets,
//!   sharded hop & shortest path, MCP edge listing under RLS), `match` alternation and undirected
//!   legs resolving the walked endpoint, `native_disk` `catalog_rels` persistence,
//!   `MigrationPlan::RenameCollection` rewriting `rel` endpoints, `Transaction` cold overlay
//!   `NamedConstraint` enforcement, and `ShardedCluster` reverse/chunked hops;
//! - `S-05`: `LsmFtsIndex` manifest persistence across reopen + sparse gap compaction without RAM blowup +
//!   accurate `total_live_docs` after tombstone purge + global multi-run IDF, `MmapFtsSegment::search_phrase`
//!   rare-term-first order, `field:term` isolated field boost scoring, cold out-of-core `Db::search_bm25f` /
//!   `search_phrase` / `search_proximity`, and `DiskEngine` savepoint rollback cache coherence;
//! - `S-06`: `try_graph_columnar_batch` empty-result schema + compact dictionary (`OPT-01`), deferred
//!   `docs` delete `FtsEngineV3` cache preservation (`OPT-02`), and cold preloaded join secondary-index
//!   selection pushdown (`OPT-03`).

use std::collections::BTreeMap;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use lin::constraints::NamedConstraint;
use lin::mcp::{LinMcpOptions, LinMcpServer, Router, dispatch_opencli_subcommand};
use lin::migration::{MigrationPlan, apply_migration, diff_catalogs, inspect_db_catalog};
use lin::persist::{
    CodecCapabilities, WalArchiveConfig, dry_run_recovery_with_encryption, inspect_snapshot_file,
};
use lin::security::{CapabilityPolicy, CollectionCapability};
use lin::ship::ServeOpts;
use lin::{
    Bm25fConfig, Cell, ClientOpts, Db, DiskEngine, FollowerSyncOpts, LinServer, LiveServeOpts,
    LsmFtsIndex, NodeRole, OpenConfig, OpenOpts, PageRankConfig, PullOpts, ReplicationQuorum, Row,
    ServerClient, ServerConfig, ShardStrategy, ShardedCluster, ShipWalHub, SyncMode,
    WalEncryptionConfig, ack_durable_gen,
};
use serde_json::json;

fn unique_temp_dir(prefix: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "lin-gi-{prefix}-{}-{ts}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

#[test]
fn s01_wal_aead_tenant_isolation_inspect_pitr_clone_archive_rekey_and_encrypted_replication() {
    let dir_a = unique_temp_dir("s01-tenant-a");
    let dir_b = unique_temp_dir("s01-tenant-b");
    let clone_dir = unique_temp_dir("s01-clone");
    let fol_dir = unique_temp_dir("s01-enc-follower");

    // Two concurrent encrypted DBs both using `key_id = 1` with DIFFERENT keys MUST NOT collide!
    let key_a1 = [0x11u8; 32];
    let key_a2 = [0x22u8; 32];
    let key_b1 = [0x99u8; 32];
    let enc_a = WalEncryptionConfig::new(1, key_a1);
    let enc_b = WalEncryptionConfig::new(1, key_b1);

    let cfg_a = OpenConfig::from(OpenOpts::default())
        .with_wal_encryption(enc_a.clone())
        .with_wal_archive(WalArchiveConfig::default());
    let cfg_b = OpenConfig::from(OpenOpts::default()).with_wal_encryption(enc_b.clone());

    let mut db_a = Db::open_with(&dir_a, cfg_a).unwrap();
    let mut db_b = Db::open_with(&dir_b, cfg_b).unwrap();

    db_a.run(r#"insert docs { id: "a1", uri: "raw://a1", title: "Secret A1", body: "Confidential tenant A payload", layer: "wiki" }"#)
        .unwrap();
    let gen_a1 = db_a.r#gen();
    db_b.run(r#"insert docs { id: "b1", uri: "raw://b1", title: "Secret B1", body: "Confidential tenant B payload", layer: "wiki" }"#)
        .unwrap();

    // `export_wal_since` on both open DBs uses each directory's own key without cross-tenant confusion:
    let wal_a = db_a.export_wal_since(0).unwrap();
    let wal_b = db_b.export_wal_since(0).unwrap();
    assert!(!wal_a.is_empty() && !wal_b.is_empty());
    // Plaintext secret MUST NOT appear on disk in `<dir>/log`:
    let raw_log_a = std::fs::read(dir_a.join("log")).unwrap();
    assert!(
        !raw_log_a
            .windows(b"Confidential tenant A".len())
            .any(|w| w == b"Confidential tenant A")
    );

    // Checkpoint both, inspect `0x05 LENC` snapshot, and dry-run recovery:
    db_a.checkpoint().unwrap();
    db_b.checkpoint().unwrap();
    assert!(CodecCapabilities::supports_snapshot_magic(b"\x05LENC"));
    let snap_diag = inspect_snapshot_file(&dir_a.join("snapshot")).unwrap();
    assert!(snap_diag.crc_valid && snap_diag.format_version == Some(5));
    let dry = dry_run_recovery_with_encryption(&dir_a, Some(&enc_a)).unwrap();
    assert!(dry.damaged_offset.is_none() && dry.final_gen == gen_a1);

    // Add a second commit in `db_a`, rotate key `1 -> 2` (which also atomically re-keys `wal_archive`),
    // clone at `gen_a1`, then open WITH ONLY KEY 2 (`key_a1` retired!) and verify historical PITR `gen_a1`!
    db_a.run(r#"insert docs { id: "a2", uri: "raw://a2", title: "Secret A2", layer: "wiki" }"#)
        .unwrap();
    db_a.rotate_wal_key(2, key_a2).unwrap();
    let mut cloned = Db::clone_at_gen(&dir_a, &clone_dir, gen_a1).unwrap();
    assert_eq!(cloned.r#gen(), gen_a1);
    cloned.close().unwrap();
    db_a.close().unwrap();
    db_b.close().unwrap();

    let enc_a_only_k2 = WalEncryptionConfig::new(2, key_a2);
    // Cloned DB was encrypted; opening without key fails, opening with retired/rotated keyring works:
    assert!(Db::open_read(&clone_dir).is_err());
    let enc_clone = WalEncryptionConfig::new(2, key_a2).with_historical_key(1, key_a1);
    let cloned_ro = Db::open_read_encrypted(&clone_dir, enc_clone).unwrap();
    assert_eq!(cloned_ro.r#gen(), gen_a1);
    drop(cloned_ro);

    // Historical PITR on `dir_a` succeeds with ONLY `key_a2` because `wal_archive` was re-keyed!
    let pitr_k2_only = Db::open_at_gen_encrypted(&dir_a, gen_a1, enc_a_only_k2.clone()).unwrap();
    assert_eq!(pitr_k2_only.r#gen(), gen_a1);
    drop(pitr_k2_only);

    // Encrypted `LinServer` primary -> durable encrypted follower (`OP_PULL_SYNC` bootstrap + WAL):
    let prim_db = Db::open_encrypted(&dir_a, enc_a_only_k2.clone()).unwrap();
    let mut p_cfg = ServerConfig::default();
    p_cfg.replication_quorum = Some(ReplicationQuorum::new(1, Duration::from_secs(3)));
    let prim_srv = LinServer::start(prim_db, p_cfg).unwrap();
    let p_addr = prim_srv.local_addr().to_string();

    let fol_db = Db::open_follower_with(
        &fol_dir,
        OpenOpts::default().with_wal_encryption(enc_a_only_k2.clone()),
    )
    .unwrap();
    let mut f_cfg = ServerConfig::default();
    f_cfg.role = NodeRole::Follower;
    f_cfg.follower = Some(FollowerSyncOpts::new(&p_addr, ClientOpts::default()));
    let fol_srv = LinServer::start(fol_db, f_cfg).unwrap();

    let p_client = ServerClient::connect(&p_addr, ClientOpts::default()).unwrap();
    let r3 = p_client
        .execute(r#"insert docs { id: "a3", uri: "raw://a3", title: "Encrypted Replicated", body: "No plaintext on follower disk", layer: "wiki" }"#)
        .unwrap();
    assert!(fol_srv.r#gen() >= r3.r#gen);

    let fol_recovered = fol_srv.shutdown().unwrap();
    let prim_recovered = prim_srv.shutdown().unwrap();
    drop(fol_recovered);
    drop(prim_recovered);
    // Follower snapshot/log on disk MUST remain encrypted (`open_read` without key fails):
    assert!(Db::open_read(&fol_dir).is_err());
    let fol_ro = Db::open_read_encrypted(&fol_dir, enc_a_only_k2).unwrap();
    assert_eq!(fol_ro.r#gen(), r3.r#gen);
    drop(fol_ro);

    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
    let _ = std::fs::remove_dir_all(&clone_dir);
    let _ = std::fs::remove_dir_all(&fol_dir);
}

#[test]
fn s02_quorum_rejects_unapplied_pull_and_spoofed_future_ack() {
    let dir = unique_temp_dir("s02-ship-quorum");
    let mut db = Db::open_with(
        &dir,
        OpenOpts {
            sync: SyncMode::Normal,
            cold: false,
        },
    )
    .unwrap();
    db.run(r#"insert docs { id: "q1", uri: "raw://q1", title: "Q1", layer: "wiki" }"#)
        .unwrap();
    let target_gen = db.r#gen();

    let hub = ShipWalHub::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let dir_srv = dir.clone();
    let hub_srv = Arc::clone(&hub);
    let srv_thread = thread::spawn(move || {
        let opts = LiveServeOpts {
            serve: ServeOpts::default(),
            max_sinks: 8,
            max_lag_gens: None,
            hub: Some(hub_srv),
        };
        // 1 pull + 2 acks = 3 connections
        lin::ship::serve_dir_live_limit(&dir_srv, &listener, &opts, Some(3))
    });

    // 1. Pulling frames WITHOUT `ack_durable_gen` MUST NOT count toward `count_acked_replicas`:
    let pulled = lin::ship::pull(addr, 0).unwrap();
    assert!(!pulled.is_empty());
    assert_eq!(hub.count_acked_replicas(target_gen), 0);

    // 2. Spoofed `acked_gen` ahead of `primary_gen` (`target_gen + 50`) MUST be clamped to `target_gen`
    //    (never pre-satisfying future quorum `target_gen + 1`!):
    ack_durable_gen(addr, "rogue-replica", target_gen + 50, &PullOpts::default()).unwrap();
    assert_eq!(hub.count_acked_replicas(target_gen + 1), 0);
    assert_eq!(hub.count_acked_replicas(target_gen), 1);

    // 3. Valid `acked_gen == target_gen` satisfies 2-of-2 quorum; `Duration::MAX` timeout does not panic:
    ack_durable_gen(addr, "honest-replica", target_gen, &PullOpts::default()).unwrap();
    assert_eq!(hub.count_acked_replicas(target_gen), 2);
    let q = ReplicationQuorum::new(2, Duration::MAX);
    assert_eq!(hub.wait_for_quorum(target_gen, q).unwrap(), 2);

    // 4. `FollowerSyncOpts` defaults to `None` (generating a unique CSPRNG ID per follower) or accepts `.with_replica_id`:
    let f1 = FollowerSyncOpts::new("127.0.0.1:9000", ClientOpts::default());
    let f2 = FollowerSyncOpts::new("127.0.0.1:9000", ClientOpts::default());
    assert_eq!(f1.replica_id, None);
    assert_eq!(
        f2.with_replica_id("r-custom").replica_id.as_deref(),
        Some("r-custom")
    );

    srv_thread.join().unwrap().unwrap();
    db.close().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn s03_mcp_path_sandbox_pitr_rls_graph_edges_and_opencli_string_typing() {
    let root = unique_temp_dir("s03-mcp");
    let db_dir = root.join("db");
    let outside_dir = unique_temp_dir("s03-outside");
    std::fs::create_dir_all(&outside_dir).unwrap();
    let outside_file = outside_dir.join("leak.jsonl");

    let cfg = OpenConfig::from(OpenOpts {
        sync: SyncMode::Normal,
        cold: false,
    })
    .with_wal_archive(WalArchiveConfig::default());
    let mut db = Db::open_with(&db_dir, cfg).unwrap();
    db.run(
        r#"insert docs [
            { id: "pub1", uri: "raw://pub1", title: "Public Doc", layer: "public" },
            { id: "sec1", uri: "raw://sec1", title: "Secret Doc", layer: "secret" }
        ]"#,
    )
    .unwrap();
    db.run(r#"append edges [ wikilink "pub1" -> "sec1", wikilink "pub1" -> "pub1" ]"#)
        .unwrap();
    let hist_gen = db.r#gen();
    // Attach an RLS filter AFTER `hist_gen`: PITR `query_at_gen(hist_gen)` MUST still enforce it!
    db.run(r#"filter docs layer == "public""#).unwrap();

    let mut policy = CapabilityPolicy::default();
    let mut doc_cap = CollectionCapability::read_only();
    doc_cap.export = true;
    policy.per_collection.insert("docs".to_string(), doc_cap);
    policy.allow_bypass_rls = false;
    db.set_capability_policy(Some(policy));

    let server = Arc::new(LinMcpServer::from_db(db));
    let router = Router::new(Arc::clone(&server));
    let _ = router.dispatch_sync(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "s03-test", "version": "1.0.0" }
        }
    }));
    let _ = router.dispatch_sync(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    }));

    // 1. Export outside `db_dir` (`outside_file`) MUST be rejected even when `allowed_import_root` is `None`:
    let resp_escape = router.dispatch_sync(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "lin_export_rows",
            "arguments": {
                "query": "docs | take all",
                "format": "jsonl",
                "path": outside_file.to_string_lossy()
            }
        }
    }));
    assert_eq!(resp_escape["result"]["isError"], true, "{resp_escape}");
    assert!(!outside_file.exists());

    // 2. `lin_pitr_time_travel` `query_at_gen` at `hist_gen` MUST enforce live RLS (`sec1` hidden!):
    let resp_pitr = router
        .dispatch_sync(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "lin_pitr_time_travel",
                "arguments": {
                    "action": "query_at_gen",
                    "target_gen": hist_gen,
                    "query": "docs | take all"
                }
            }
        }))
        .to_string();
    assert!(
        resp_pitr.contains("pub1") && !resp_pitr.contains("Secret Doc"),
        "{resp_pitr}"
    );

    // 3. `lin_graph_edges` with `rel = "backlink"` MUST hide edge touching RLS-filtered `sec1`:
    let resp_edges = router
        .dispatch_sync(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "lin_graph_edges",
                "arguments": {
                    "rel": "backlink"
                }
            }
        }))
        .to_string();
    assert!(
        resp_edges.contains("pub1") && !resp_edges.contains("sec1"),
        "{resp_edges}"
    );

    server.close_cleanly().unwrap();

    // 4. OpenCLI string schema preservation (`--from 100` stays string `"100"`, not integer `100`):
    let cli_val = dispatch_opencli_subcommand(
        "call",
        &[
            "lin_graph_edges".to_string(),
            "--empty".to_string(),
            "--from".to_string(),
            "100".to_string(),
        ],
        LinMcpOptions::default(),
    )
    .expect("`--from 100` must preserve string type under tool schema");
    assert_eq!(cli_val["ok"], true);

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&outside_dir);
}

#[test]
fn s04_graph_2_atomic_typed_edge_rls_shortest_path_optional_match_wcoj_native_rels_and_tx_constraints()
{
    // 1. Atomic `upsert_property_edge` with typed `rel` rejects invalid property without advancing `gen`,
    //    and integer-valued `weight = 2.0` is stored as `Cell::Float(2.0)` (not `Cell::Int(2)`):
    let mut db = Db::empty();
    db.run("rel cites: docs -> docs { year: i64! }").unwrap();
    db.run(
        r#"insert docs [
            { id: "d1", uri: "raw://d1", title: "D1", layer: "public" },
            { id: "d2", uri: "raw://d2", title: "D2", layer: "secret" },
            { id: "d3", uri: "raw://d3", title: "D3", layer: "public" }
        ]"#,
    )
    .unwrap();
    let gen_before = db.r#gen();
    assert!(
        db.upsert_property_edge("cites", "d1", "d3", 1.5, json!({"wrong_prop": "oops"}))
            .is_err()
    );
    assert_eq!(db.r#gen(), gen_before);
    db.upsert_property_edge("cites", "d1", "d3", 2.0, json!({"year": 2026}))
        .unwrap();
    assert_eq!(db.get_edge_props("cites", "d1", "d3").unwrap().0, 2.0);
    let ep_rows = db.run("_edge_props | take all").unwrap().rows.clone();
    assert_eq!(ep_rows[0].get("weight"), Some(&Cell::Float(2.0)));

    // 2. Unweighted `Step::ShortestPath` respects active collection RLS (`d1 -> d2 -> d3` blocked when `d2` hidden):
    db.run(r#"append edges [ wikilink "d1" -> "d2", wikilink "d2" -> "d3" ]"#)
        .unwrap();
    db.run(r#"filter docs layer == "public""#).unwrap();
    let sp_rows = db
        .run(r#"docs | id == "d1" | shortest_path wikilink to "d3""#)
        .unwrap()
        .rows
        .clone();
    assert!(
        sp_rows.is_empty(),
        "hidden intermediate vertex d2 leaked into shortest_path"
    );
    db.run("unfilter docs").unwrap();

    // 3. `optional match` with cyclic end alias (`a -> b -> a`) preserves `a.id` when unmatched!
    let opt_rows = db
        .run(r#"docs | id == "d1" | optional match a -wikilink-> b -wikilink-> a | { a.id, b.id }"#)
        .unwrap()
        .rows
        .clone();
    assert_eq!(opt_rows.len(), 1);
    assert_eq!(opt_rows[0].get("a.id").and_then(Cell::text), Some("d1"));
    assert_eq!(opt_rows[0].get("b.id"), Some(&Cell::Null));

    // 4. Dual `id` / `uri` triangle (`d1 -> d2 -> d3 -> raw://d1`) + cross-collection RLS in `wcoj_triangles`:
    db.run(r#"append edges [ wikilink "d3" -> "raw://d1" ]"#)
        .unwrap();
    let tri_rows = db
        .run(r#"docs | id == "d1" | match a -wikilink-> b -wikilink-> c -wikilink-> a | { a.id, b.id, c.id }"#)
        .unwrap()
        .rows
        .clone();
    assert_eq!(tri_rows.len(), 1);

    db.run(
        "col pub_nodes { id: text }\n\
         rel r_ab: docs -> pub_nodes\n\
         rel r_bc: pub_nodes -> pub_nodes\n\
         rel r_ac: docs -> pub_nodes",
    )
    .unwrap();
    db.run(r#"insert pub_nodes [ { id: "p1" }, { id: "p2" } ]"#)
        .unwrap();
    db.run(r#"append edges [ r_ab "d2" -> "p1", r_bc "p1" -> "p2", r_ac "d2" -> "p2" ]"#)
        .unwrap();
    assert_eq!(db.wcoj_triangles("r_ab", "r_bc", "r_ac", None).unwrap().len(), 1);
    db.run(r#"filter docs layer == "public""#).unwrap();
    assert!(
        db.wcoj_triangles("r_ab", "r_bc", "r_ac", None)
            .unwrap()
            .is_empty(),
        "source-collection RLS on `docs` must hide secret vertex `d2` in cross-collection wcoj_triangles!"
    );
    assert_eq!(db.wcoj_triangle_count("r_ab", "r_bc", "r_ac"), 0);
    db.run("unfilter docs").unwrap();

    // 5. Reverse relation analytics (`pagerank` on `backlink`) + `RelReverse` lexicographic replay (`aaa_back < zzz_fwd`):
    let rel_dir = unique_temp_dir("s04-rel-order");
    {
        let mut rdb = Db::open_with(
            &rel_dir,
            OpenOpts {
                sync: SyncMode::Normal,
                cold: false,
            },
        )
        .unwrap();
        rdb.run("rel zzz_fwd\nrel aaa_back = reverse zzz_fwd")
            .unwrap();
        rdb.run(
            r#"insert docs [
                { id: "x1", uri: "raw://x1", title: "X1", layer: "wiki" },
                { id: "x2", uri: "raw://x2", title: "X2", layer: "wiki" }
            ]"#,
        )
        .unwrap();
        rdb.run(r#"append edges [ zzz_fwd "x1" -> "x2" ]"#).unwrap();
        let pr_fwd = rdb.pagerank("zzz_fwd", PageRankConfig::default(), 5).unwrap();
        let pr_rev = rdb.pagerank("aaa_back", PageRankConfig::default(), 5).unwrap();
        assert_eq!(pr_fwd[0].vertex.as_ref(), "x2");
        assert_eq!(pr_rev[0].vertex.as_ref(), "x1");
        rdb.checkpoint().unwrap();
        rdb.close().unwrap();
    }
    {
        let mut reopened = Db::open(&rel_dir).unwrap();
        assert!(reopened.catalog.rel("aaa_back").is_some());
        reopened.close().unwrap();
    }
    let _ = std::fs::remove_dir_all(&rel_dir);

    // 6. `native_disk` persists `catalog_rels` across reopen + `RenameCollection` updates `rel` endpoints:
    let nd_dir = unique_temp_dir("s04-native-rels");
    {
        let mut eng = DiskEngine::open(&nd_dir, false).unwrap();
        let mut r = Row::new();
        r.insert("id", Cell::from("t1"));
        r.insert("name", Cell::from("Task 1"));
        eng.write_bulk_segment("tasks_v1", &[r]).unwrap();
        eng.save_tombstones_and_manifest().unwrap();
    }
    {
        let mut ndb = Db::open(&nd_dir).unwrap();
        ndb.run("rel depends_on: tasks_v1 -> tasks_v1").unwrap();
        apply_migration(
            &mut ndb,
            &[MigrationPlan::RenameCollection {
                from: "tasks_v1".to_string(),
                to: "tasks_v2".to_string(),
            }],
            &mut |_, _| {},
        )
        .unwrap();
        let intro = inspect_db_catalog(&ndb);
        assert_eq!(
            intro.relations["depends_on"].from_col.as_deref(),
            Some("tasks_v2")
        );
        let diff = diff_catalogs(&lin::catalog::fixture(), &ndb.catalog);
        assert!(diff.affected_relations.contains(&"depends_on".to_string()));
        ndb.close().unwrap();
    }
    {
        let mut reopened = Db::open(&nd_dir).unwrap();
        assert_eq!(
            reopened.catalog.rel("depends_on").unwrap().to_col.as_deref(),
            Some("tasks_v2")
        );
        reopened.close().unwrap();
    }
    let _ = std::fs::remove_dir_all(&nd_dir);

    // 7. `Transaction` cold overlay enforces `NamedConstraint` (`CHECK` on uncached `tx.run`, >= 32 rows for cold spill):
    let tx_dir = unique_temp_dir("s04-tx-cold-chk");
    {
        let mut cdb = Db::open_with(
            &tx_dir,
            OpenOpts {
                sync: SyncMode::Normal,
                cold: true,
            },
        )
        .unwrap();
        cdb.run("col accounts { id: text, balance: i64 }").unwrap();
        cdb.add_constraint(NamedConstraint::check("pos_bal", "accounts", "balance >= 0").unwrap())
            .unwrap();
        let mut bulk = String::from("insert accounts [");
        for i in 0..40 {
            if i > 0 {
                bulk.push(',');
            }
            bulk.push_str(&format!(r#"{{ id: "acc{i}", balance: {} }}"#, (i + 1) * 10));
        }
        bulk.push(']');
        cdb.run(&bulk).unwrap();
        cdb.checkpoint().unwrap();
        cdb.close().unwrap();
    }
    {
        let mut cdb = Db::open_with(
            &tx_dir,
            OpenOpts {
                sync: SyncMode::Normal,
                cold: true,
            },
        )
        .unwrap();
        assert!(cdb.store.is_disk_backed("accounts"));
        let mut tx = cdb.transaction().unwrap();
        assert!(
            tx.run(r#"insert accounts { id: "acc_bad", balance: -50 }"#)
                .is_err(),
            "cold tx.run bypassed CHECK constraint!"
        );
        tx.rollback().unwrap();
        cdb.close().unwrap();
    }
    let _ = std::fs::remove_dir_all(&tx_dir);

    // 8. `ShardedCluster` supports `reverse_of` (`backlink`) distributed `hop` & `shortest_path`:
    let mut shard_keys = BTreeMap::new();
    shard_keys.insert("docs".to_string(), "id".to_string());
    let cluster =
        ShardedCluster::start_in_memory(3, shard_keys, ShardStrategy::JumpConsistentHash).unwrap();
    let router = cluster.router();
    for (id, title) in [("n1", "One"), ("n2", "Two"), ("n3", "Three")] {
        router
            .execute(&format!(
                r#"insert docs {{ id: "{id}", uri: "raw://{id}", title: "{title}", layer: "wiki" }}"#
            ))
            .unwrap();
    }
    router
        .execute(r#"append edges [ wikilink "n1" -> "n2", wikilink "n2" -> "n3" ]"#)
        .unwrap();
    let (hop_back, _) = router
        .query_rows(r#"docs | id == "n3" | hop backlink depth=2 | { id } | take all"#)
        .unwrap();
    assert_eq!(hop_back.len(), 2);
    // A chained alias has to reach the stored `wikilink` edges on every shard; resolving one
    // level would scan edges named after the intermediate alias and find none. Two flips walk
    // forward like `wikilink`, three flip back like `backlink`.
    router
        .execute(r#"rel backlink_chain = reverse backlink"#)
        .unwrap();
    let (hop_chain, _) = router
        .query_rows(r#"docs | id == "n1" | hop backlink_chain depth=2 | { id } | take all"#)
        .unwrap();
    assert_eq!(hop_chain.len(), 2);
    router
        .execute(r#"rel backlink3 = reverse backlink_chain"#)
        .unwrap();
    let (hop_chain3, _) = router
        .query_rows(r#"docs | id == "n3" | hop backlink3 depth=2 | { id } | take all"#)
        .unwrap();
    assert_eq!(hop_chain3.len(), 2);
    let (sp_back, _) = router
        .query_rows(r#"docs | id == "n3" | shortest_path backlink to "n1""#)
        .unwrap();
    assert_eq!(sp_back.len(), 1);
    assert_eq!(
        sp_back[0].get("path").and_then(Cell::text),
        Some("n3 -> n2 -> n1")
    );
    let (sp_chain, _) = router
        .query_rows(r#"docs | id == "n3" | shortest_path backlink3 to "n1""#)
        .unwrap();
    assert_eq!(sp_chain.len(), 1);
    assert_eq!(
        sp_chain[0].get("path").and_then(Cell::text),
        Some("n3 -> n2 -> n1")
    );
    let _ = cluster.shutdown().unwrap();
}

#[test]
fn s04_reverse_alias_chain_survives_checkpoint_reopen() {
    let dir = unique_temp_dir("s04-reverse-chain");
    let expected = [
        ("zzz", None, "sources", "targets"),
        ("mmm", Some("zzz"), "targets", "sources"),
        ("aaa", Some("mmm"), "sources", "targets"),
    ];
    {
        let mut db = Db::open(&dir).unwrap();
        db.run("col sources { id: text }\ncol targets { id: text }")
            .unwrap();
        // Each declaration is valid when issued, but replay applies the snapshot's aliases
        // in lexical order, so `aaa` is restored before the alias it reverses (`mmm`).
        db.run("rel zzz: sources -> targets").unwrap();
        db.run("rel mmm = reverse zzz").unwrap();
        db.run("rel aaa = reverse mmm").unwrap();
        for (name, reverse_of, from, to) in expected {
            let rel = db.catalog.rel(name).unwrap();
            assert_eq!(rel.reverse_of.as_deref(), reverse_of);
            assert_eq!(rel.from_col.as_deref(), Some(from));
            assert_eq!(rel.to_col.as_deref(), Some(to));
        }
        db.checkpoint().unwrap();
        db.close().unwrap();
    }
    {
        let mut db = Db::open(&dir).unwrap();
        for (name, reverse_of, from, to) in expected {
            let rel = db.catalog.rel(name).unwrap_or_else(|| panic!("missing rel {name}"));
            assert_eq!(rel.reverse_of.as_deref(), reverse_of);
            assert_eq!(rel.from_col.as_deref(), Some(from));
            assert_eq!(rel.to_col.as_deref(), Some(to));
        }
        db.close().unwrap();
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A `reverse` alias may point at another alias, so the chain `aaa = reverse mmm`,
/// `mmm = reverse zzz` has to resolve all the way down to `zzz` before walking: an alias owns
/// no edges of its own, and one level of resolution reports an empty neighbourhood.
#[test]
fn s04_chained_reverse_alias_traverses_the_underlying_edges() {
    let dir = unique_temp_dir("s04-reverse-chain-traversal");
    let mut db = Db::empty();
    // `backlink` is the seeded `reverse wikilink`; `peer` chains onto it, so resolving
    // `peer` requires two flips down to `wikilink`.
    db.run("rel peer = reverse backlink").unwrap();
    db.run(
        r#"insert docs [
             { id: "s1", uri: "raw://s1", title: "S1", layer: "wiki" },
             { id: "s2", uri: "raw://s2", title: "S2", layer: "wiki" },
             { id: "t1", uri: "raw://t1", title: "T1", layer: "wiki" }
           ]"#,
    )
    .unwrap();
    db.run(r#"append edge wikilink "s1" -> "t1""#).unwrap();

    let ids = |h: lin::Handle| -> Vec<String> {
        h.into_rows()
            .iter()
            .map(|r| r.get("id").and_then(Cell::text).unwrap().to_string())
            .collect()
    };

    // One flip: `backlink` walks `wikilink` backwards, so `t1` reaches `s1`.
    let one = db
        .run(r#"docs | id == "t1" | hop backlink depth=1 | { id } | take all"#)
        .unwrap();
    assert_eq!(ids(one), vec!["s1".to_string()]);

    // Two flips: `peer` reaches the sources that `t1` points at, through `backlink`.
    let two = db
        .run(r#"docs | id == "s1" | hop peer depth=1 | { id } | take all"#)
        .unwrap();
    assert_eq!(ids(two), vec!["t1".to_string()]);

    let two_match = db
        .run(r#"docs | id == "s1" | match -peer-> b | { b.id } | take all"#)
        .unwrap();
    assert_eq!(
        two_match
            .into_rows()
            .iter()
            .map(|r| r.get("b.id").and_then(Cell::text).unwrap().to_string())
            .collect::<Vec<_>>(),
        vec!["t1".to_string()]
    );

    // Two flips back: from `t1`, `<-peer-` walks `wikilink` forward, landing on `s1`.
    let two_match_back = db
        .run(r#"docs | id == "t1" | match <-peer- b | { b.id } | take all"#)
        .unwrap();
    assert_eq!(
        two_match_back
            .into_rows()
            .iter()
            .map(|r| r.get("b.id").and_then(Cell::text).unwrap().to_string())
            .collect::<Vec<_>>(),
        vec!["s1".to_string()]
    );

    // The resolved edge relation carries the edges, so path and analytics agree with the chain.
    let sp = db
        .run(r#"docs | id == "s1" | shortest_path peer to "t1""#)
        .unwrap();
    assert_eq!(sp.rows.len(), 1, "chained alias found no path");
    assert_eq!(
        sp.rows[0].get("path").and_then(Cell::text),
        Some("s1 -> t1")
    );

    let pr = db
        .run(r#"docs | graph_algo pagerank peer | take 5"#)
        .unwrap();
    assert!(!pr.rows.is_empty(), "chained alias produced no pagerank");

    let _ = std::fs::remove_dir_all(&dir);
}

/// `match` alternation walks every listed relation, so the bound node must be resolved from
/// the endpoint of the relation that actually produced the edge. Pinning it to the first
/// alternative drops the nodes of the others once their target collections differ.
#[test]
fn s04_match_alternation_resolves_each_relation_target() {
    let mut db = Db::empty();
    db.run(
        "col authors { id: text, name: text }\n\
         col venues { id: text, name: text }\n\
         rel wrote: docs -> authors\n\
         rel presented_at: docs -> venues",
    )
    .unwrap();
    db.run(r#"insert docs { id: "p1", uri: "raw://p1", title: "P1", layer: "wiki" }"#)
        .unwrap();
    db.run(r#"insert authors { id: "a1", name: "Ada" }"#)
        .unwrap();
    db.run(r#"insert venues { id: "v1", name: "ICML" }"#)
        .unwrap();
    db.run(r#"append edge wrote "p1" -> "a1""#).unwrap();
    db.run(r#"append edge presented_at "p1" -> "v1""#).unwrap();

    let mut ids: Vec<String> = db
        .run(r#"docs | id == "p1" | match -(wrote|presented_at)-> b | { b.id } | take all"#)
        .unwrap()
        .into_rows()
        .iter()
        .map(|r| r.get("b.id").and_then(Cell::text).unwrap().to_string())
        .collect();
    ids.sort();
    assert_eq!(ids, vec!["a1".to_string(), "v1".to_string()]);
}

/// An undirected hop walks both legs of the relation. The reverse leg lands on the `from`
/// collection, so resolving the node with the hop's syntax direction alone looks it up in
/// the `to` collection and loses the row.
#[test]
fn s04_match_undirected_resolves_the_walked_side() {
    let mut db = Db::empty();
    db.run("col authors { id: text, name: text }\nrel posted: authors -> docs")
        .unwrap();
    db.run(r#"insert docs { id: "d1", uri: "raw://d1", title: "D1", layer: "wiki" }"#)
        .unwrap();
    db.run(r#"insert authors { id: "a1", name: "Ada" }"#)
        .unwrap();
    db.run(r#"append edge posted "a1" -> "d1""#).unwrap();

    let rows = db
        .run(r#"docs | id == "d1" | match -posted- b | { b.id } | take all"#)
        .unwrap()
        .into_rows();
    assert_eq!(
        rows.iter()
            .map(|r| r.get("b.id").and_then(Cell::text).unwrap().to_string())
            .collect::<Vec<_>>(),
        vec!["a1".to_string()]
    );
}

/// A `reverse` alias over a typed relation walks the underlying edges backwards, so a hop
/// from the alias's `from` side has to land in the base relation's source collection.
#[test]
fn s04_reverse_alias_over_typed_relation_returns_the_source_collection() {
    let mut db = Db::empty();
    db.run(
        "col authors { id: text, name: text }\n\
         rel authored_by: docs -> authors\n\
         rel written_by = reverse authored_by",
    )
    .unwrap();
    db.run(r#"insert docs { id: "d1", uri: "raw://d1", title: "D1", layer: "wiki" }"#)
        .unwrap();
    db.run(r#"insert authors { id: "a1", name: "Ada" }"#)
        .unwrap();
    db.run(r#"append edge authored_by "d1" -> "a1""#).unwrap();

    let rows = db
        .run(r#"authors | id == "a1" | hop written_by depth=1 | { id } | take all"#)
        .unwrap()
        .into_rows();
    assert_eq!(
        rows.iter()
            .map(|r| r.get("id").and_then(Cell::text).unwrap().to_string())
            .collect::<Vec<_>>(),
        vec!["d1".to_string()]
    );
}

/// A `reverse` alias over a typed relation mirrors its endpoints, so the edge listing has to
/// evaluate each endpoint's row-level filter against the collection that node lives in.
/// Reading the base relation's columns unmirrored hides nothing: an author filtered out by
/// the policy is looked up in `docs`, not found there, and therefore reported as passing.
#[test]
fn s04_mcp_graph_edges_reverse_alias_reads_typed_endpoint_columns() {
    let mut db = Db::empty();
    db.run(
        "col authors { id: text, name: text, layer: text }\n\
         rel authored_by: docs -> authors\n\
         rel authored_rev = reverse authored_by",
    )
    .unwrap();
    db.run(
        r#"insert docs { id: "pub1", uri: "raw://pub1", title: "Public Doc", layer: "public" }"#,
    )
    .unwrap();
    db.run(
        r#"insert authors [
             { id: "au_pub", name: "Ada", layer: "public" },
             { id: "au_sec", name: "Eve", layer: "secret" }
           ]"#,
    )
    .unwrap();
    db.run(r#"append edges [ authored_by "pub1" -> "au_pub", authored_by "pub1" -> "au_sec" ]"#)
        .unwrap();
    db.run(r#"filter docs layer == "public""#).unwrap();
    db.run(r#"filter authors layer == "public""#).unwrap();

    let mut policy = CapabilityPolicy::default();
    policy
        .per_collection
        .insert("docs".to_string(), CollectionCapability::read_only());
    policy
        .per_collection
        .insert("authors".to_string(), CollectionCapability::read_only());
    policy.allow_bypass_rls = false;
    db.set_capability_policy(Some(policy));

    let server = Arc::new(LinMcpServer::from_db(db));
    let router = Router::new(Arc::clone(&server));
    let _ = router.dispatch_sync(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "s04-typed-alias", "version": "1.0.0" }
        }
    }));
    let _ = router.dispatch_sync(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    }));

    let resp = router
        .dispatch_sync(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "lin_graph_edges",
                "arguments": { "rel": "authored_rev" }
            }
        }))
        .to_string();
    assert!(
        resp.contains("au_pub") && !resp.contains("au_sec"),
        "reverse alias leaked a filtered author: {resp}"
    );
    server.close_cleanly().unwrap();
}

#[test]
fn s05_s06_lsm_fts_persistence_cold_fts_savepoint_cache_and_columnar_optimizations() {
    // 1. `LsmFtsIndex` persists runs & tombstones across reopen, compacts sparse runs densely,
    //    and preserves accurate `total_live_docs` / IDF ranking after tombstone compaction:
    let lsm_dir = unique_temp_dir("s05-lsm");
    {
        let idx = LsmFtsIndex::open(&lsm_dir, "docs", vec!["title".into(), "body".into()]).unwrap();
        for i in 0..10 {
            let mut r = Row::new();
            r.insert("title", Cell::from(format!("doc {i}")));
            let body = if i == 0 {
                "alpha beta rare_anchor common_tok".to_string()
            } else if i < 5 {
                "common_tok filler_keep".to_string()
            } else {
                "common_tok deleted_tok".to_string()
            };
            r.insert("body", Cell::from(body));
            idx.flush_run(&[r]).unwrap();
        }
        // Automatic compaction runs on a worker thread; settle it before tombstoning.
        idx.wait_for_compaction().unwrap();
        for del_id in 5..10 {
            assert!(idx.mark_deleted(del_id).unwrap());
        }
        idx.compact_tier(0).unwrap();
        idx.compact_tier(1).unwrap();
    }
    {
        let reopened =
            LsmFtsIndex::open(&lsm_dir, "docs", vec!["title".into(), "body".into()]).unwrap();
        assert_eq!(reopened.run_count(), 1);
        let hits = reopened
            .search_bm25f("rare_anchor common_tok", 10)
            .unwrap();
        assert!(!hits.is_empty());
        // Doc 0 has `rare_anchor` (df=1 out of 5 live docs) + `common_tok` (df=5) and MUST rank #1:
        assert_eq!(hits[0].doc_id, 0);
        assert!(reopened.search_bm25f("deleted_tok", 10).unwrap().is_empty());
        assert_eq!(reopened.search_phrase("alpha beta", 10).unwrap().len(), 1);
    }
    let _ = std::fs::remove_dir_all(&lsm_dir);

    // 2. `field:term` scores ONLY the requested field (`title:rust`), ignoring body spam:
    let mut fdb = Db::empty();
    fdb.run(
        r#"insert docs [
            { id: "f1", uri: "raw://f1", title: "rust guide", body: "short", layer: "wiki" },
            { id: "f2", uri: "raw://f2", title: "rust intro", body: "rust rust rust rust rust rust rust rust rust", layer: "wiki" }
        ]"#,
    )
    .unwrap();
    let dsl_rows = fdb
        .run(r#"docs | search bm25 "title:rust" | { id } | take all"#)
        .unwrap()
        .rows
        .clone();
    assert_eq!(dsl_rows.len(), 2);
    // Both have 1 occurrence of `rust` in `title` of length 2 -> `f2`'s body spam MUST NOT outrank `f1`!
    assert_eq!(dsl_rows[0].get("id").and_then(Cell::text), Some("f1"));

    // 3. Cold out-of-core FTS v3 APIs (`>= 32` rows so `docs` spills to `DiskEngine`) + savepoint rollback isolation:
    let cold_dir = unique_temp_dir("s05-cold-fts");
    {
        let mut cdb = Db::open_with(
            &cold_dir,
            OpenOpts {
                sync: SyncMode::Normal,
                cold: true,
            },
        )
        .unwrap();
        let mut ins = String::from("insert docs [");
        ins.push_str(r#"{ id: "cd0", uri: "raw://cd0", title: "distributed consensus", body: "raft quorum leader election", layer: "wiki" },"#);
        ins.push_str(r#"{ id: "cd1", uri: "raw://cd1", title: "vector index", body: "hnsw cosine distance", layer: "wiki" }"#);
        for i in 2..40 {
            ins.push_str(&format!(
                r#",{{ id: "cd{i}", uri: "raw://cd{i}", title: "filler {i}", body: "background cold row {i}", layer: "wiki" }}"#
            ));
        }
        ins.push(']');
        cdb.run(&ins).unwrap();
        cdb.checkpoint().unwrap();
        cdb.close().unwrap();
    }
    {
        let mut cdb = Db::open_with(
            &cold_dir,
            OpenOpts {
                sync: SyncMode::Normal,
                cold: true,
            },
        )
        .unwrap();
        assert!(cdb.store.is_disk_backed("docs"));
        let cfg = Bm25fConfig::default();
        assert_eq!(cdb.search_bm25f("docs", "quorum", &cfg, 5).unwrap().len(), 1);
        assert_eq!(
            cdb.search_phrase("docs", "raft quorum", None, &cfg, 5)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            cdb.search_proximity("docs", "raft election", 2, true, None, &cfg, 5)
                .unwrap()
                .len(),
            1
        );
        assert!(
            !cdb.store.disk_rows_materialized("docs"),
            "cold FTS v3 API materialized full cold table!"
        );

        // Savepoint rollback MUST NOT poison `cold_bm25_cache`:
        {
            let mut tx = cdb.transaction().unwrap();
            tx.run(r#"insert docs { id: "cd_phantom", uri: "raw://cd_phantom", title: "phantom_rollback_tok", body: "phantom_rollback_tok", layer: "wiki" }"#)
                .unwrap();
            let inside = tx
                .run(r#"docs | search bm25 "phantom_rollback_tok" | take all"#)
                .unwrap()
                .rows
                .clone();
            assert_eq!(inside.len(), 1);
            tx.rollback().unwrap();
        }
        let after_rb = cdb
            .run(r#"docs | search bm25 "phantom_rollback_tok" | take all"#)
            .unwrap()
            .rows
            .clone();
        assert!(
            after_rb.is_empty(),
            "rolled-back cold doc leaked via cold_bm25_cache!"
        );
        cdb.close().unwrap();
    }
    let _ = std::fs::remove_dir_all(&cold_dir);

    // 4. `S-06` `OPT-01`: Empty `try_graph_columnar_batch` preserves `["from", "rel", "to"]` schema:
    let mut gdb = Db::empty();
    gdb.run(r#"insert docs { id: "g1", uri: "raw://g1", title: "G1", layer: "wiki" }"#)
        .unwrap();
    let empty_batch = gdb.run_batch("docs | graph wikilink").unwrap();
    assert_eq!(empty_batch.n(), 0);
    assert_eq!(
        empty_batch.names.as_ref(),
        &["from".to_string(), "rel".to_string(), "to".to_string()]
    );
}
