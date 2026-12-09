//! Comprehensive qualification suite covering all 13 gap-closure items (`G-01`..`G-13`):
//! - `G-01`..`G-04` & `G-11`..`G-13`: `native_disk` migration preserving untouched tables,
//!   deferred `docs` delete invalidating `FtsEngineV3`, `Transaction` point-update `CHECK`
//!   constraint enforcement, `PointGraphPlan` with `Step::Project`, and unordered `NEAR/k`
//!   duplicate-term distinct positions;
//! - `G-07` & `G-08`: Graph Engine 2.0 Waves 2, 3, and 5 (typed `rel` schema, inline edge
//!   properties in `append edges` / `update edge` / `delete edge`, `depth > 3`, `optional match`,
//!   `not match`, `-(r1|r2)->`, inline edge/node `where`, WCOJ triangle cycle `a -r-> b -r-> c -r-> a`,
//!   `shortest_path`, `graph_algo`, columnar `RecordBatch` `Column::Dict`, and 3-shard distributed
//!   frontier exchange in `ShardedCluster`);
//! - `G-09`: WAL & Snapshot ChaCha20-Poly1305 AEAD encryption (`LIN\x08` + `0x05 LENC`), live key
//!   rotation (`key_id 1 -> 2`), wrong-key / bit-tamper fail-closed rejection, and `ShipWalHub` /
//!   `LinServer` `2-of-3` synchronous `M-of-N` quorum commit & timeout;
//! - `G-10`: SIMD `StreamVByte` delta codecs (`streamvbyte_encode_u32` / `streamvbyte_decode_deltas`)
//!   and tiered `LsmFtsIndex` (`L0` flush, `O(1)` tombstone delete, `L0 -> L1` compaction while
//!   concurrent `Arc<MmapFtsSegment>` readers stay live, and BM25F / phrase search parity).

use std::collections::BTreeMap;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use lin::catalog::Type;
use lin::constraints::NamedConstraint;
use lin::error::ErrorCode;
use lin::migration::{MigrationPlan, apply_migration};
use lin::ship::ServeOpts;
use lin::{
    Bm25fConfig, Cell, ClientOpts, Column, Db, DiskEngine, FollowerSyncOpts, FtsEngineV3,
    LinServer, LiveServeOpts, LsmFtsIndex, NodeRole, OpenOpts, PullOpts, ReplicationQuorum, Row,
    ServerClient, ServerConfig, ShardStrategy, ShardedCluster, ShipWalHub, WalEncryptionConfig,
    ack_durable_gen, pull_apply_and_ack, streamvbyte_decode_deltas, streamvbyte_decode_u32,
    streamvbyte_encode_deltas, streamvbyte_encode_u32,
};

fn unique_temp_dir(prefix: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("lin-{prefix}-{}-{ts}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

#[test]
fn engine_audit_regressions_native_disk_migration_fts_tx_and_point_graph() {
    // 1. G-01: native_disk migration MUST preserve untouched multi-table data!
    let dir = unique_temp_dir("g01-native-mig");
    {
        let mut eng = DiskEngine::open(&dir, true).unwrap();
        let mut r_doc = Row::new();
        r_doc.insert("id", Cell::from("d1"));
        r_doc.insert("uri", Cell::from("raw://keep"));
        r_doc.insert("title", Cell::from("Keep Doc"));
        r_doc.insert("layer", Cell::from("wiki"));
        eng.write_bulk_segment("docs", &[r_doc]).unwrap();

        let mut r_usr = Row::new();
        r_usr.insert("id", Cell::from("u1"));
        r_usr.insert("name", Cell::from("Alice"));
        eng.write_bulk_segment("users", &[r_usr]).unwrap();
        eng.save_tombstones_and_manifest().unwrap();
    }
    {
        let mut db = Db::open(&dir).unwrap();
        let steps = vec![MigrationPlan::AddFieldWithDefault {
            collection: "users".to_string(),
            field: "role".to_string(),
            ty: Type::Text,
            default: Cell::from("member"),
        }];
        apply_migration(&mut db, &steps, &mut |_, _| {}).unwrap();
        db.close().unwrap();
    }
    {
        let mut reopened = Db::open(&dir).unwrap();
        assert_eq!(reopened.scalar("docs | count").unwrap(), Cell::Int(1));
        assert_eq!(reopened.scalar("users | count").unwrap(), Cell::Int(1));
    }
    let _ = std::fs::remove_dir_all(&dir);

    // 2. G-02 & G-12: deferred `docs` delete invalidates cached `FtsEngineV3`, and unordered NEAR
    //    with duplicate terms requires distinct positions.
    let mut db = Db::empty();
    db.run(r#"insert docs { id: "d1", uri: "raw://fts1", title: "quantum", body: "alpha quantum beta", layer: "wiki" }"#)
        .unwrap();
    db.run(r#"insert docs { id: "d2", uri: "raw://fts2", title: "other", body: "only once keyword", layer: "wiki" }"#)
        .unwrap();
    assert_eq!(
        db.search_bm25f("docs", "quantum", &Bm25fConfig::default(), 10)
            .unwrap()
            .len(),
        1
    );
    // Single occurrence of "keyword" in d2 MUST NOT satisfy duplicate unordered proximity `"keyword keyword"`:
    let eng = FtsEngineV3::build(
        db.store.collection("docs"),
        &["title".to_string(), "body".to_string()],
    );
    let dup_hits =
        eng.search_proximity("keyword keyword", 5, false, None, &Bm25fConfig::default(), 10);
    assert!(
        dup_hits.is_empty(),
        "single token must not match duplicate NEAR terms"
    );

    // Delete d1 (triggers deferred swap-remove on `docs`) and verify BM25F immediately drops d1!
    db.run(r#"delete docs[id == "d1"] cas each"#).unwrap();
    let after_del = db
        .search_bm25f("docs", "quantum", &Bm25fConfig::default(), 10)
        .unwrap();
    assert!(
        after_del.is_empty(),
        "deleted doc must not appear in search_bm25f: {after_del:?}"
    );
    assert_eq!(
        db.run(r#"docs | search bm25 "quantum""#)
            .unwrap()
            .rows
            .len(),
        0
    );

    // 3. G-13: Transaction point-update fast-path MUST enforce named CHECK constraints!
    let mut cdb = Db::empty();
    cdb.run("col accounts { balance: i64 }").unwrap();
    cdb.run(r#"insert accounts { id: "acc-1", balance: 100 }"#)
        .unwrap();
    cdb.add_constraint(
        NamedConstraint::check("positive_balance", "accounts", "balance >= 0").unwrap(),
    )
    .unwrap();
    {
        let mut tx = cdb.transaction().unwrap();
        let err = tx
            .run(r#"update accounts[id == "acc-1"] cas each { balance: -50 }"#)
            .expect_err("negative balance inside tx point-update must fail CHECK constraint");
        assert!(err.to_string().contains("positive_balance"), "{err}");
        tx.rollback().unwrap();
    }
    assert_eq!(
        cdb.run(r#"accounts | id == "acc-1""#).unwrap().rows[0].get("balance"),
        Some(&Cell::Int(100))
    );

    // 4. G-13: PointGraphPlan MUST honor trailing `pick { ... }` (`Step::Project`)!
    let mut gdb = Db::empty();
    gdb.run(r#"insert docs { id: "g1", uri: "raw://g1", title: "Root", wing: "rag", layer: "wiki" }"#)
        .unwrap();
    gdb.run(r#"insert docs { id: "g2", uri: "raw://g2", title: "Leaf", wing: "sys", layer: "wiki" }"#)
        .unwrap();
    gdb.run(r#"append edge wikilink "g1" -> "g2""#).unwrap();
    let prep = gdb
        .prepare(r#"docs | id == "g1" | hop wikilink depth=1 | pick { id, title }"#)
        .unwrap();
    let res = gdb.run_prepared(&prep).unwrap();
    assert_eq!(res.rows.len(), 1);
    assert_eq!(res.rows[0].get("id").and_then(Cell::text), Some("g2"));
    for r in &res.rows {
        assert!(r.get("title").is_some());
        assert!(
            r.get("wing").is_none(),
            "projected PointGraphPlan leaked unprojected field `wing`: {r:?}"
        );
    }
}

#[test]
fn graph_engine_2_waves_2_3_5_end_to_end_qualification() {
    let dir = unique_temp_dir("g07-g08-graph2");
    {
        let mut db = Db::open(&dir).unwrap();
        // Wave 2: Typed relation with declared property schema + non-`docs` target collection!
        db.run("col authors { name: text, org: text }").unwrap();
        db.run("rel authored_by: docs -> authors { role: text, weight: f64 }")
            .unwrap();
        db.run("rel cites: docs -> docs { weight: f64, note: text }")
            .unwrap();

        db.run(r#"insert authors { id: "au1", name: "Ada", org: "Lab" }"#)
            .unwrap();
        db.run(r#"insert docs { id: "p1", uri: "raw://p1", title: "Paper 1", wing: "rag", layer: "wiki" }"#)
            .unwrap();
        db.run(r#"insert docs { id: "p2", uri: "raw://p2", title: "Paper 2", wing: "rag", layer: "wiki" }"#)
            .unwrap();
        db.run(r#"insert docs { id: "p3", uri: "raw://p3", title: "Paper 3", wing: "sys", layer: "wiki" }"#)
            .unwrap();

        // Append edges with inline edge properties + update edge + delete edge:
        db.run(r#"append edge authored_by "p1" -> "au1" { role: "lead", weight: 1.0 }"#)
            .unwrap();
        db.run(
            r#"append edges [
                cites "p1" -> "p2" { weight: 0.9, note: "strong" },
                cites "p2" -> "p3" { weight: 0.8, note: "chain" },
                cites "p3" -> "p1" { weight: 0.7, note: "cycle" },
                wikilink "p1" -> "p3"
            ]"#,
        )
        .unwrap();

        // Typed target collection resolution in `match` (`b` resolves to `authors`, `e` exposes `role`):
        let au_rows = db
            .run(r#"docs | id == "p1" | match a -[e:authored_by]-> b | pick { a.title, e.role, b.name }"#)
            .unwrap()
            .rows
            .clone();
        assert_eq!(au_rows.len(), 1);
        assert_eq!(au_rows[0].get("e.role").and_then(Cell::text), Some("lead"));
        assert_eq!(au_rows[0].get("b.name").and_then(Cell::text), Some("Ada"));

        // `update edge` mutates edge properties atomically:
        db.run(r#"update edge cites "p1" -> "p2" { weight: 0.3, note: "revised" }"#)
            .unwrap();
        let (w_val, props) = db.get_edge_props("cites", "p1", "p2").unwrap();
        assert!((w_val - 0.3).abs() < 1e-9);
        assert_eq!(props.get("note").and_then(|v| v.as_str()), Some("revised"));

        // Inline edge `where` + target node `where`:
        db.run(r#"update edge cites "p1" -> "p2" { weight: 0.95, note: "restored" }"#)
            .unwrap();
        let filtered = db
            .run(r#"docs | id == "p1" | match -[e:cites where e.weight >= 0.9]-> (b where b.wing == "rag")"#)
            .unwrap()
            .rows
            .clone();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].get("b.id").and_then(Cell::text), Some("p2"));

        // Alternation `-(cites|wikilink)->`:
        let alt = db
            .run(r#"docs | id == "p1" | match -(cites|wikilink)-> b"#)
            .unwrap()
            .rows
            .clone();
        assert_eq!(alt.len(), 2);

        // WCOJ Triangle cycle `match a -cites-> b -cites-> c -cites-> a`:
        let tri = db
            .run(r#"docs | match a -cites-> b -cites-> c -cites-> a"#)
            .unwrap()
            .rows
            .clone();
        assert_eq!(tri.len(), 3, "3 directed rotations of triangle p1->p2->p3->p1");

        // `optional match` & `not match`:
        db.run(r#"insert docs { id: "p_isolated", uri: "raw://iso", title: "Iso", layer: "wiki" }"#)
            .unwrap();
        let opt_rows = db
            .run(r#"docs | id == "p_isolated" | optional match -cites-> b"#)
            .unwrap()
            .rows
            .clone();
        assert_eq!(opt_rows.len(), 1);
        assert_eq!(opt_rows[0].get("b.id"), Some(&Cell::Null));

        let anti_rows = db
            .run(r#"docs | not match -cites-> b"#)
            .unwrap()
            .rows
            .clone();
        assert_eq!(anti_rows.len(), 1);
        assert_eq!(anti_rows[0].get("id").and_then(Cell::text), Some("p_isolated"));

        // Arbitrary depth > 3 (`depth=5` chain):
        for i in 4..=6 {
            db.run(&format!(
                r#"insert docs {{ id: "p{i}", uri: "raw://p{i}", title: "Paper {i}", layer: "wiki" }}"#
            ))
            .unwrap();
            let prev = i - 1;
            db.run(&format!(r#"append edge cites "p{prev}" -> "p{i}" {{ weight: 1.0 }}"#))
                .unwrap();
        }
        let deep = db
            .run(r#"docs | id == "p1" | hop cites depth=5"#)
            .unwrap()
            .rows
            .clone();
        assert!(deep.iter().any(|r| r.get("id").and_then(Cell::text) == Some("p6")));

        // PipeQL `shortest_path` & `graph_algo pagerank`:
        let sp = db
            .run(r#"docs | id == "p1" | shortest_path cites to "p6" weight=weight"#)
            .unwrap()
            .rows
            .clone();
        assert_eq!(sp.len(), 1);
        assert_eq!(sp[0].get("hops"), Some(&Cell::Int(5)));
        assert_eq!(sp[0].get("path").and_then(Cell::text), Some("p1 -> p2 -> p3 -> p4 -> p5 -> p6"));
        let pr = db
            .run(r#"docs | graph_algo pagerank cites | take 3"#)
            .unwrap()
            .rows
            .clone();
        assert_eq!(pr.len(), 3);

        // Wave 5: Columnar `run_batch` emits `Column::Dict` directly from CSR `Vid`s!
        let batch = db.run_batch(r#"docs | id == "p1" | graph cites depth=2"#).unwrap();
        assert!(batch.n() >= 2);
        let from_col = &batch.cols[0];
        assert!(
            matches!(from_col, Column::Dict { .. }),
            "expected Column::Dict from vectorized CSR graph batch, got {from_col:?}"
        );

        // `delete edge` cleans up `_edge_props` too, and typed `rel` survives checkpoint + reopen:
        db.run(r#"delete edge authored_by "p1" -> "au1""#).unwrap();
        assert!(db.get_edge_props("authored_by", "p1", "au1").is_none());
        db.checkpoint().unwrap();
        db.close().unwrap();
    }
    {
        let db = Db::open(&dir).unwrap();
        let rel = db.catalog.rels.get("cites").expect("typed rel persisted");
        assert_eq!(rel.from_col.as_deref(), Some("docs"));
        assert_eq!(rel.to_col.as_deref(), Some("docs"));
        assert_eq!(rel.fields.len(), 2);
    }
    let _ = std::fs::remove_dir_all(&dir);

    // Wave 5: 3-shard distributed `ShardedCluster` multi-hop frontier exchange, shortest_path & PageRank!
    let mut shard_keys = BTreeMap::new();
    shard_keys.insert("docs".to_string(), "id".to_string());
    let cluster =
        ShardedCluster::start_in_memory(3, shard_keys, ShardStrategy::JumpConsistentHash).unwrap();
    for i in 1..=5 {
        cluster
            .router()
            .execute(&format!(
                r#"insert docs {{ id: "sd{i}", uri: "raw://sd{i}", title: "Shard Doc {i}", layer: "wiki" }}"#
            ))
            .unwrap();
    }
    cluster
        .router()
        .execute(
            r#"append edges [
                wikilink "sd1" -> "sd2",
                wikilink "sd2" -> "sd3",
                wikilink "sd3" -> "sd4",
                wikilink "sd4" -> "sd5"
            ]"#,
        )
        .unwrap();
    let (dist_hop, _) = cluster
        .router()
        .query_rows(r#"docs | id == "sd1" | hop wikilink depth=4"#)
        .unwrap();
    assert_eq!(dist_hop.len(), 4);
    assert!(dist_hop.iter().any(|r| r.get("id").and_then(Cell::text) == Some("sd5")));

    let (dist_sp, _) = cluster
        .router()
        .query_rows(r#"docs | id == "sd1" | shortest_path wikilink to "sd5""#)
        .unwrap();
    assert_eq!(dist_sp.len(), 1);
    assert_eq!(dist_sp[0].get("hops"), Some(&Cell::Int(4)));
    assert_eq!(dist_sp[0].get("path").and_then(Cell::text), Some("sd1 -> sd2 -> sd3 -> sd4 -> sd5"));

    let (dist_pr, _) = cluster
        .router()
        .query_rows(r#"docs | graph_algo pagerank wikilink | take 5"#)
        .unwrap();
    assert_eq!(dist_pr.len(), 5);
    let _ = cluster.shutdown().unwrap();
}

#[test]
fn wal_aead_encryption_key_rotation_and_tamper_rejection() {
    let dir = unique_temp_dir("g09-wal-crypto");
    let key1 = [0x11u8; 32];
    let key2 = [0x22u8; 32];
    let wrong_key = [0x99u8; 32];

    // 1. Open with key_id = 1, write WAL frames (without checkpoint), verify raw WAL on disk is `LIN\x08`
    //    and plaintext payload string does NOT appear in raw bytes!
    {
        let enc = WalEncryptionConfig::new(1, key1);
        let mut db = Db::open_with(&dir, OpenOpts::default().with_wal_encryption(enc)).unwrap();
        db.run(r#"insert docs { id: "sec-1", uri: "raw://top-secret-alpha", title: "Classified Payload Alpha", layer: "wiki" }"#)
            .unwrap();
        db.run(r#"insert docs { id: "sec-2", uri: "raw://top-secret-beta", title: "Classified Payload Beta", layer: "wiki" }"#)
            .unwrap();

        let raw_wal = std::fs::read(dir.join("log")).unwrap();
        assert_eq!(&raw_wal[..4], b"LIN\x08", "WAL must use LIN\\x08 AEAD framing");
        assert!(
            !raw_wal
                .windows(b"Classified Payload".len())
                .any(|w| w == b"Classified Payload"),
            "plaintext leaked into encrypted WAL!"
        );
        // Drop without `close()` so uncompacted encrypted WAL frames are replayed on next open!
    }

    // 2. Opening WITHOUT encryption key or WITH wrong key MUST fail closed with `PermissionDenied`!
    let no_key_err = match Db::open(&dir) {
        Ok(_) => panic!("opening encrypted WAL without key must fail"),
        Err(e) => e,
    };
    assert_eq!(no_key_err.code(), ErrorCode::PermissionDenied);

    let wrong_err = match Db::open_with(
        &dir,
        OpenOpts::default().with_wal_encryption(WalEncryptionConfig::new(1, wrong_key)),
    ) {
        Ok(_) => panic!("opening encrypted WAL with wrong key must fail"),
        Err(e) => e,
    };
    assert_eq!(wrong_err.code(), ErrorCode::PermissionDenied);

    // 3. Reopen with key_id = 1, verify WAL replay, rotate key to `(2, key2)`, append more WAL frames:
    {
        let mut db = Db::open_with(
            &dir,
            OpenOpts::default().with_wal_encryption(WalEncryptionConfig::new(1, key1)),
        )
        .unwrap();
        assert_eq!(db.scalar("docs | count").unwrap(), Cell::Int(2));

        // Rotate active key to key_id = 2 (rewrites encrypted `0x05 + LENC` snapshot under key 2):
        db.rotate_wal_key(2, key2).unwrap();
        let raw_snap = std::fs::read(dir.join("snapshot")).unwrap();
        assert_eq!(raw_snap[0], 0x05);
        assert_eq!(&raw_snap[1..5], b"LENC");
        assert!(
            !raw_snap
                .windows(b"Classified Payload".len())
                .any(|w| w == b"Classified Payload"),
            "plaintext leaked into encrypted snapshot!"
        );

        // Append post-rotation frame under key_id = 2:
        db.run(r#"insert docs { id: "sec-3", uri: "raw://top-secret-gamma", title: "Rotated Key Gamma", layer: "wiki" }"#)
            .unwrap();
    }

    // 4. Reopen with keyring containing active key 2 (+ historical key 1) and verify all 3 docs:
    {
        let keyring = WalEncryptionConfig::new(2, key2).with_historical_key(1, key1);
        let mut db =
            Db::open_with(&dir, OpenOpts::default().with_wal_encryption(keyring)).unwrap();
        assert_eq!(db.scalar("docs | count").unwrap(), Cell::Int(3));
    }

    // 5. Flip 1 bit inside the encrypted snapshot ciphertext -> Poly1305 / CRC32C MUST reject!
    {
        let snap_path = dir.join("snapshot");
        let mut bytes = std::fs::read(&snap_path).unwrap();
        let flip_idx = 24;
        bytes[flip_idx] ^= 0x01;
        // Recompute outer CRC32C so we specifically exercise the inner Poly1305 tag check too!
        let crc_off = bytes.len() - 4;
        let new_crc = lin::crc::hardware_crc32c(&bytes[..crc_off]);
        bytes[crc_off..].copy_from_slice(&new_crc.to_le_bytes());
        std::fs::write(&snap_path, &bytes).unwrap();

        let keyring = WalEncryptionConfig::new(2, key2).with_historical_key(1, key1);
        let tamper_err = match Db::open_with(&dir, OpenOpts::default().with_wal_encryption(keyring))
        {
            Ok(_) => panic!("tampered Poly1305 ciphertext must fail closed"),
            Err(e) => e,
        };
        assert_eq!(tamper_err.code(), ErrorCode::PermissionDenied);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn quorum_replication_2_of_3_ship_hub_and_lin_server() {
    // Part A: Standalone `ShipWalHub` + `serve_dir_live` `2-of-3` synchronous quorum + timeout!
    let dir = unique_temp_dir("g09-quorum-ship");
    let f1_dir = unique_temp_dir("g09-f1");
    let f2_dir = unique_temp_dir("g09-f2");
    let mut primary = Db::open(&dir).unwrap();
    primary
        .run(r#"insert docs { id: "q0", uri: "raw://q0", title: "Boot", layer: "wiki" }"#)
        .unwrap();
    let snap_bytes = {
        let p = dir.join("boot.bak");
        primary.export_backup(&p).unwrap();
        std::fs::read(&p).unwrap()
    };
    std::fs::write(dir.join("boot.snap"), &snap_bytes).unwrap();
    let mut f1 = Db::bootstrap_follower(&dir.join("boot.snap"), &f1_dir).unwrap();
    let mut f2 = Db::bootstrap_follower(&dir.join("boot.snap"), &f2_dir).unwrap();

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
        // 2 pulls + 2 acks = 4 connections
        lin::ship::serve_dir_live_limit(&dir_srv, &listener, &opts, Some(4))
    });

    primary
        .run(r#"insert docs { id: "q1", uri: "raw://q1", title: "Quorum Commit", layer: "wiki" }"#)
        .unwrap();
    let target_gen = primary.r#gen();
    hub.notify_commit(target_gen);

    // Spawn 2 of 3 followers pulling + durably applying + acking while primary waits on `2-of-3` quorum:
    let f1_handle = thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        pull_apply_and_ack(addr, &mut f1, 500, "replica-1", &PullOpts::default()).unwrap();
        f1
    });
    let f2_handle = thread::spawn(move || {
        thread::sleep(Duration::from_millis(35));
        pull_apply_and_ack(addr, &mut f2, 500, "replica-2", &PullOpts::default()).unwrap();
        f2
    });

    let acks = hub
        .wait_for_quorum(target_gen, ReplicationQuorum::new(2, Duration::from_secs(3)))
        .expect("2-of-3 quorum must succeed once replica-1 and replica-2 ack");
    assert!(acks >= 2);

    let f1 = f1_handle.join().unwrap();
    let f2 = f2_handle.join().unwrap();
    assert_eq!(f1.r#gen(), target_gen);
    assert_eq!(f2.r#gen(), target_gen);
    srv_thread.join().unwrap().unwrap();

    // Requiring 3-of-3 when replica-3 is offline MUST fail with `DeadlineExceeded`:
    let timeout_err = hub
        .wait_for_quorum(
            target_gen,
            ReplicationQuorum::new(3, Duration::from_millis(80)),
        )
        .expect_err("3-of-3 quorum with only 2 acked replicas must time out");
    assert_eq!(timeout_err.code(), ErrorCode::DeadlineExceeded);
    let _ = |a: std::net::SocketAddr| ack_durable_gen(a, "r", 0, &PullOpts::default());

    primary.close().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&f1_dir);
    let _ = std::fs::remove_dir_all(&f2_dir);

    // Part B: End-to-end `LinServer` Primary with `ServerConfig::replication_quorum = Some(2-of-3)`!
    let mut p_cfg = ServerConfig::default();
    p_cfg.replication_quorum = Some(ReplicationQuorum::new(2, Duration::from_secs(3)));
    let primary_srv = LinServer::start(Db::empty(), p_cfg).unwrap();
    let p_addr = primary_srv.local_addr().to_string();

    let make_follower = |p_addr: &str| {
        let mut f_cfg = ServerConfig::default();
        f_cfg.role = NodeRole::Follower;
        f_cfg.follower = Some(FollowerSyncOpts::new(p_addr, ClientOpts::default()));
        LinServer::start(Db::empty(), f_cfg).unwrap()
    };
    let fol_a = make_follower(&p_addr);
    let fol_b = make_follower(&p_addr);
    // Replica C is offline -> 2-of-3 quorum still commits!
    let client = ServerClient::connect(&p_addr, ClientOpts::default()).unwrap();
    let receipt = client
        .execute(r#"insert docs { id: "srv-q1", uri: "raw://srv-q1", title: "Quorum RPC", layer: "wiki" }"#)
        .expect("primary write with 2 live followers must satisfy 2-of-3 quorum");
    assert_eq!(receipt.affected, 1);
    assert!(fol_a.r#gen() >= receipt.r#gen || fol_b.r#gen() >= receipt.r#gen);

    // Shut down fol_b so only 1 of 3 followers remains -> next write MUST fail quorum timeout!
    let _ = fol_b.shutdown().unwrap();
    let mut strict_cfg = ServerConfig::default();
    strict_cfg.replication_quorum = Some(ReplicationQuorum::new(2, Duration::from_millis(120)));
    let _ = fol_a.shutdown().unwrap();
    let _ = primary_srv.shutdown().unwrap();

    let lone_primary = LinServer::start(Db::empty(), strict_cfg).unwrap();
    let lp_addr = lone_primary.local_addr().to_string();
    let lone_fol = make_follower(&lp_addr);
    let lp_client = ServerClient::connect(&lp_addr, ClientOpts::default()).unwrap();
    let q_err = lp_client
        .execute(r#"insert docs { id: "srv-q2", uri: "raw://srv-q2", title: "Insufficient Quorum", layer: "wiki" }"#)
        .expect_err("write with only 1 live follower must fail 2-of-3 quorum");
    assert!(q_err.to_string().contains("quorum_timeout"), "{q_err}");
    assert_eq!(
        q_err.code(),
        ErrorCode::DeadlineExceeded,
        "quorum timeout must be distinguishable from a generic runtime failure"
    );

    let _ = lone_fol.shutdown().unwrap();
    let _ = lone_primary.shutdown().unwrap();
}

#[test]
fn streamvbyte_simd_codec_and_lsm_fts_tiered_compaction() {
    // 1. StreamVByte raw u32 & delta roundtrip across 1-, 2-, 3-, and 4-byte widths + unaligned tails:
    let samples: Vec<u32> = (0..10_003u32)
        .map(|i| match i % 4 {
            0 => i & 0x7F,
            1 => 300 + (i * 17 & 0xFFFF),
            2 => 70_000 + (i * 131 & 0xFF_FFFF),
            _ => 20_000_000u32.wrapping_add(i * 9973),
        })
        .collect();
    let mut encoded = Vec::new();
    streamvbyte_encode_u32(&samples, &mut encoded);
    assert!(encoded.len() < samples.len() * 4);

    let mut decoded = Vec::new();
    let used = streamvbyte_decode_u32(&encoded, samples.len(), &mut decoded).unwrap();
    assert_eq!(used, encoded.len());
    assert_eq!(decoded, samples);

    // Sorted posting-list delta StreamVByte roundtrip:
    let mut sorted_docs = Vec::with_capacity(4099);
    let mut cur = 7u32;
    for i in 0..4099u32 {
        cur += 1 + (i % 300);
        sorted_docs.push(cur);
    }
    let mut delta_buf = Vec::new();
    streamvbyte_encode_deltas(&sorted_docs, &mut delta_buf);
    // Average delta ~150 fits in 1-2 bytes -> well under 50% of raw u32 array!
    assert!(delta_buf.len() < sorted_docs.len() * 2);
    let mut delta_out = Vec::new();
    let d_used = streamvbyte_decode_deltas(&delta_buf, sorted_docs.len(), &mut delta_out).unwrap();
    assert_eq!(d_used, delta_buf.len());
    assert_eq!(delta_out, sorted_docs);

    // 2. Tiered `LsmFtsIndex` (`L0` flushes, tombstone delete, concurrent reader safety across compaction):
    let dir = unique_temp_dir("g10-lsm-fts");
    let lsm = LsmFtsIndex::open(
        &dir,
        "docs",
        vec!["title".to_string(), "body".to_string()],
    )
    .unwrap()
    .with_max_runs_per_level(3);

    let make_doc = |id: &str, title: &str, body: &str| {
        let mut r = Row::new();
        r.insert("id", Cell::from(id));
        r.insert("title", Cell::from(title));
        r.insert("body", Cell::from(body));
        r
    };

    // Flush 3 separate L0 runs (stays at L0 since max_runs_per_level == 3):
    let (s0, _) = lsm
        .flush_run(&[
            make_doc("d0", "distributed consensus", "raft paxos quorum wal"),
            make_doc("d1", "vector search", "hnsw cosine quantization"),
        ])
        .unwrap();
    assert_eq!(s0, 0);
    lsm.flush_run(&[
        make_doc("d2", "streamvbyte compression", "simd neon posting lists"),
        make_doc("d3", "quorum replication", "semi synchronous wal commit"),
    ])
    .unwrap();
    lsm.flush_run(&[make_doc(
        "d4",
        "graph wcoj",
        "worst case optimal triangle join",
    )])
    .unwrap();
    assert_eq!(lsm.runs_at_level(0), 3);

    // Hold a concurrent snapshot of `Arc<MmapFtsSegment>` readers BEFORE compaction!
    let pre_compact_readers = lsm.snapshot_segments();
    assert_eq!(pre_compact_readers.len(), 3);

    // Tombstone doc_id 0 ("d0") without rewriting any L0 segment:
    assert!(lsm.mark_deleted(0).unwrap());
    let hits_before = lsm.search_bm25f("quorum", 10).unwrap();
    assert_eq!(hits_before.len(), 1);
    assert_eq!(hits_before[0].doc_id, 3, "deleted doc 0 must be filtered, doc 3 must match");

    // Flushing a 4th L0 run exceeds `max_runs_per_level = 3` and triggers automatic `L0 -> L1` compaction!
    lsm.flush_run(&[make_doc(
        "d5",
        "aead chacha20",
        "authenticated wal encryption poly1305",
    )])
    .unwrap();
    lsm.wait_for_compaction().unwrap();
    assert_eq!(lsm.runs_at_level(0), 0);
    assert_eq!(lsm.runs_at_level(1), 1);

    // Concurrent pre-compaction `Arc<MmapFtsSegment>` readers MUST still read cleanly after unlink!
    let old_reader_hits = pre_compact_readers[0].search_bm25f_wand("consensus", 5).unwrap();
    assert_eq!(old_reader_hits.len(), 1);
    drop(pre_compact_readers);

    // Post-compaction L1 segment physically purged tombstoned doc 0 and serves BM25F + exact phrase search:
    let hits_after = lsm.search_bm25f("quorum", 10).unwrap();
    assert_eq!(hits_after.len(), 1);
    assert_eq!(hits_after[0].doc_id, 3);

    let phrase_hits = lsm.search_phrase("posting lists", 10).unwrap();
    assert_eq!(phrase_hits.len(), 1);
    assert_eq!(phrase_hits[0].doc_id, 2);

    let _ = std::fs::remove_dir_all(&dir);
}
