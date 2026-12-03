//! End-to-end qualification suite across all 4 major expansion tracks:
//! 1. **Graph Audit P0/P1 Hardening**:
//!    - `cold/graph.seg` persistence across `checkpoint` + `close` + `Db::open`;
//!    - `native_disk` edge persistence & ACID `tx.commit()` / `tx.rollback()` edge safety;
//!    - Catalog RLS (`filter`) & `CapabilityPolicy` enforcement on `page`, `hop` (including 2-hop bridges), `match`, and `spill_graph_to_cold`.
//! 2. **FTS v3 Pipe DSL + Segmented WAL Archive & Time-Travel PITR**:
//!    - `search bm25` & structured FTS DSL (`+must`, `-must_not`, `"phrase"`, `"phrase"~slop`, `field:term`) in PipeQL;
//!    - `Db::open_with_pitr`, `Db::open_at_gen`, `Db::clone_at_gen`, and `export_wal_since` across multiple compacted checkpoints.
//! 3. **Graph Engine 2.0**:
//!    - ACID Property Graph (`upsert_property_edge`, `get_edge_props`, `shortest_property_path`),
//!    - `hop_uncapped` (`depth = 8`), `wcoj_triangles` / `wcoj_triangle_count`,
//!    - `pagerank`, `personalized_pagerank`, `connected_components`, and tri-modal `graph_rag`.
//! 4. **In-Memory Cache 2.0**:
//!    - `S3FifoCache` `100%` scan-pollution immunity + `Ghost` promotion,
//!    - `SortedSet` (`ZSET`), `BloomFilter`, and `HyperLogLog`.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use lin::exec::graph_ops::GraphPathBudget;
use lin::security::{CapabilityPolicy, CollectionCapability};
use lin::{
    BloomFilter, Db, DiskEngine, GraphRagConfig, HyperLogLog, OpenOpts, PageRankConfig,
    S3FifoCache, SortedSet, SyncMode,
};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn tmp_dir(tag: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let p = std::env::temp_dir().join(format!("lin-all4-{tag}-{}-{ts}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

#[test]
fn track1_graph_audit_p0_p1_cold_checkpoint_native_disk_and_rls_security() {
    // 1A. Cold graph (`spill_graph_to_cold`) survives `checkpoint` + `close` + `Db::open`!
    let cold_dir = tmp_dir("cold-graph-ckpt");
    let seg_path = cold_dir.join("manual_graph.seg");
    {
        let mut db = Db::open_with(
            &cold_dir,
            OpenOpts {
                sync: SyncMode::Normal,
                cold: true,
            },
        )
        .unwrap();
        db.run(
            r#"insert docs [
                { id: "n0", uri: "raw://g/0", title: "N0", layer: "raw" },
                { id: "n1", uri: "raw://g/1", title: "N1", layer: "raw" },
                { id: "n2", uri: "raw://g/2", title: "N2", layer: "raw" }
            ]"#,
        )
        .unwrap();
        db.run(r#"append edges [ wikilink "n0" -> "n1", wikilink "n1" -> "n2" ]"#)
            .unwrap();
        assert_eq!(db.spill_graph_to_cold(&seg_path).unwrap(), 2);
        db.checkpoint().unwrap();
        db.close().unwrap();
    }
    {
        let mut reopened = Db::open(&cold_dir).unwrap();
        let reached = reopened
            .run(r#"docs | id == "n0" | hop wikilink depth=2 | { id } | take all"#)
            .unwrap()
            .rows
            .len();
        assert_eq!(
            reached, 2,
            "cold graph edges must survive checkpoint & reopen"
        );
        reopened.close().unwrap();
    }

    // 1B. `native_disk` persists edges & preserves `tx.commit()` / `tx.rollback()` edge semantics!
    let nd_dir = tmp_dir("native-disk-edges");
    {
        let mut eng = DiskEngine::open(&nd_dir, false).unwrap();
        eng.checkpoint().unwrap();
        drop(eng);

        let mut db = Db::open(&nd_dir).unwrap();
        assert!(db.store.is_native_disk());
        db.run("col nodes { id: text, label: text }\nrel road")
            .unwrap();
        db.run(r#"insert nodes [{ id: "a", label: "A" }, { id: "b", label: "B" }, { id: "c", label: "C" }]"#)
            .unwrap();

        let mut tx = db.transaction().unwrap();
        tx.run(r#"append edges [ road "a" -> "b", road "b" -> "c" ]"#)
            .unwrap();
        tx.commit().unwrap();

        // Rolled-back tx must NOT leak or delete committed edges:
        let mut bad_tx = db.transaction().unwrap();
        bad_tx.run(r#"delete edge road "a" -> "b""#).unwrap();
        bad_tx.rollback().unwrap();

        assert_eq!(
            db.run(r#"nodes | id == "a" | hop road depth=2 | { id } | take all"#)
                .unwrap()
                .rows
                .len(),
            2
        );
        db.close().unwrap();
    }
    {
        let mut reopened = Db::open(&nd_dir).unwrap();
        assert_eq!(
            reopened
                .run(r#"nodes | id == "a" | hop road depth=2 | { id } | take all"#)
                .unwrap()
                .rows
                .len(),
            2,
            "native_disk edges must survive reopen"
        );
        reopened.close().unwrap();
    }

    // 1C. Catalog RLS `filter` blocks `page` AND blocks 2-hop traversal through hidden secret bridge nodes,
    // and `CapabilityPolicy` blocks unauthorized `spill_graph_to_cold` / `page`!
    {
        let mut db = Db::empty();
        db.run(
            r#"insert docs [
                { id: "pub1", uri: "raw://s/pub1", title: "Public Start", layer: "wiki" },
                { id: "sec",  uri: "raw://s/sec",  title: "Secret Bridge", layer: "secret" },
                { id: "pub2", uri: "raw://s/pub2", title: "Public Target", layer: "wiki" }
            ]"#,
        )
        .unwrap();
        db.run(r#"append edges [ wikilink "pub1" -> "sec", wikilink "sec" -> "pub2" ]"#)
            .unwrap();
        db.run(r#"filter docs layer == "wiki""#).unwrap();

        // Direct `page` on secret URI is hidden by RLS:
        assert!(
            db.run(r#"page "raw://s/sec" | { id }"#)
                .unwrap()
                .rows
                .is_empty()
        );
        // 2-hop walk from `pub1` MUST NOT traverse through RLS-filtered `sec` to reach `pub2`!
        assert!(
            db.run(r#"docs | id == "pub1" | hop wikilink depth=2 | { id } | take all"#)
                .unwrap()
                .rows
                .is_empty()
        );
        assert!(
            db.run(r#"docs | id == "pub1" | match -wikilink*1..2-> x | { x.id } | take all"#)
                .unwrap()
                .rows
                .is_empty()
        );

        // Strict read-only `CapabilityPolicy` with zero `"docs"` read capability rejects `page` and `spill_graph_to_cold`:
        let pol = CapabilityPolicy::strict_read_only()
            .with_collection_capability("other_col", CollectionCapability::read_only());
        db.set_capability_policy(Some(pol));
        assert!(db.spill_graph_to_cold(cold_dir.join("denied.seg")).is_err());
        assert!(db.run(r#"page "raw://s/pub1" | { id }"#).is_err());
    }

    let _ = fs::remove_dir_all(cold_dir);
    let _ = fs::remove_dir_all(nd_dir);
}

#[test]
fn track2_fts_pipe_dsl_and_segmented_wal_pitr_time_travel() {
    // 2A. Pipe `search bm25` + FTS Query DSL 2.0 (`+must`, `-must_not`, `"phrase"`, `"phrase"~slop`, `field:term`):
    let mut mem = Db::empty();
    mem.run(
        r#"insert docs [
            { uri: "raw://p/1", title: "Quorum Spec", layer: "wiki", body: "write ahead log ensures strict durability" },
            { uri: "raw://p/2", title: "Quorum Draft", layer: "raw", body: "write ahead log with experimental corrupt flag" },
            { uri: "raw://p/3", title: "Notes", layer: "raw", body: "write fast durable log with quorum" }
        ]"#,
    )
    .unwrap();

    let bm25_rows = mem
        .run(r#"docs | search bm25 "quorum durability" | { uri } | take 5"#)
        .unwrap();
    assert_eq!(
        bm25_rows.rows[0].get("uri").and_then(|c| c.text()),
        Some("raw://p/1")
    );

    // Structured DSL inside `search lex` / `search bm25`:
    let dsl_rows = mem
        .run(
            r#"docs | search bm25 "+title:quorum \"write ahead log\" -corrupt" | { uri } | take all"#,
        )
        .unwrap();
    assert_eq!(dsl_rows.rows.len(), 1);
    assert_eq!(
        dsl_rows.rows[0].get("uri").and_then(|c| c.text()),
        Some("raw://p/1")
    );

    let slop_rows = mem
        .run(r#"docs | search lex "\"write log\"~3 +quorum -corrupt" | { uri } | take all"#)
        .unwrap();
    assert_eq!(slop_rows.rows.len(), 2); // matches p/1 ("write ahead log") and p/3 ("write fast durable log")!

    // 2B. Segmented WAL Archive & Time-Travel Point-in-Time Recovery across multiple checkpoints!
    let pitr_dir = tmp_dir("pitr");
    let branch_dir = tmp_dir("pitr-branch");
    let (gen_after_v1, gen_after_v2, gen_after_v3);
    {
        let mut db = Db::open_with_pitr(&pitr_dir).unwrap();
        db.run("col kv { id: text, v: i64 }").unwrap();
        db.run(r#"insert kv { id: "k1", v: 10 }"#).unwrap();
        gen_after_v1 = db.r#gen();
        db.checkpoint().unwrap(); // Truncates live `log` -> archives `seg-000001.wal`!

        db.run(r#"insert kv { id: "k2", v: 20 }"#).unwrap();
        db.run(r#"update kv[id == "k1"] cas each { v: 100 }"#)
            .unwrap();
        gen_after_v2 = db.r#gen();
        db.checkpoint().unwrap(); // Truncates live `log` -> archives `seg-000002.wal`!

        db.run(r#"delete kv[id == "k2"] cas each"#).unwrap();
        gen_after_v3 = db.r#gen();

        // `export_wal_since(gen_after_v1)` still serves frames across compacted checkpoints via `seg.idx`!
        let shipped = db.export_wal_since(gen_after_v1).unwrap();
        assert!(!shipped.is_empty());
        db.close().unwrap();
    }

    // Time-travel read at `gen_after_v1` (k1 == 10, k2 absent):
    let mut snap_v1 = Db::open_at_gen(&pitr_dir, gen_after_v1).unwrap();
    let r1 = snap_v1
        .run("kv | sort id asc | { id, v } | take all")
        .unwrap();
    assert_eq!(r1.rows.len(), 1);
    assert_eq!(r1.rows[0].get("v").and_then(|c| c.as_f64()), Some(10.0));

    // Time-travel read at `gen_after_v2` (k1 == 100, k2 == 20, before k2 was deleted in v3!):
    let mut snap_v2 = Db::open_at_gen(&pitr_dir, gen_after_v2).unwrap();
    let r2 = snap_v2
        .run("kv | sort id asc | { id, v } | take all")
        .unwrap();
    assert_eq!(r2.rows.len(), 2);
    assert_eq!(r2.rows[0].get("v").and_then(|c| c.as_f64()), Some(100.0));
    assert_eq!(r2.rows[1].get("v").and_then(|c| c.as_f64()), Some(20.0));

    // Latest `gen_after_v3` has only k1 == 100:
    let mut snap_v3 = Db::open_at_gen(&pitr_dir, gen_after_v3).unwrap();
    assert_eq!(snap_v3.run("kv | { id } | take all").unwrap().rows.len(), 1);

    // Clone writable branch at `gen_after_v2` and continue independent timeline!
    {
        let mut branched = Db::clone_at_gen(&pitr_dir, &branch_dir, gen_after_v2).unwrap();
        branched.run(r#"insert kv { id: "k3", v: 300 }"#).unwrap();
        assert_eq!(
            branched.run("kv | { id } | take all").unwrap().rows.len(),
            3
        );
        branched.close().unwrap();
    }

    let _ = fs::remove_dir_all(pitr_dir);
    let _ = fs::remove_dir_all(branch_dir);
}

#[test]
fn track3_graph_engine_2_property_edges_wcoj_pagerank_and_graphrag() {
    let dir = tmp_dir("graph2");
    {
        let mut db = Db::open(&dir).unwrap();
        db.run(
            r#"insert docs [
                { id: "a", uri: "raw://g2/a", title: "Consensus Entry", layer: "wiki", body: "raft quorum consensus protocol leader election" },
                { id: "b", uri: "raw://g2/b", title: "Log Replication", layer: "wiki", body: "raft quorum append entries commit index" },
                { id: "c", uri: "raw://g2/c", title: "Storage Hub", layer: "wiki", body: "central architectural blueprint referenced by every node" },
                { id: "d", uri: "raw://g2/d", title: "Detour 1", layer: "raw", body: "lightweight hop one" },
                { id: "e", uri: "raw://g2/e", title: "Detour 2", layer: "raw", body: "lightweight hop two" }
            ]"#,
        )
        .unwrap();

        // Property edges: direct `a -> c` costs `50.0`, while `a -> d -> e -> c` costs `1.5 + 1.5 + 1.5 = 4.5`!
        db.upsert_property_edge(
            "wikilink",
            "a",
            "c",
            50.0,
            serde_json::json!({"kind": "slow_link"}),
        )
        .unwrap();
        db.upsert_property_edge(
            "wikilink",
            "a",
            "b",
            1.0,
            serde_json::json!({"kind": "peer"}),
        )
        .unwrap();
        db.upsert_property_edge(
            "wikilink",
            "b",
            "c",
            1.0,
            serde_json::json!({"kind": "cite"}),
        )
        .unwrap();
        db.upsert_property_edge("wikilink", "a", "d", 1.5, serde_json::json!({}))
            .unwrap();
        db.upsert_property_edge("wikilink", "d", "e", 1.5, serde_json::json!({}))
            .unwrap();
        db.upsert_property_edge("wikilink", "e", "c", 1.5, serde_json::json!({}))
            .unwrap();

        // Note: `a -> b -> c` costs `1.0 + 1.0 = 2.0`! Let's make `b -> c` cost `10.0` so `a -> d -> e -> c` (4.5) wins!
        db.upsert_property_edge(
            "wikilink",
            "b",
            "c",
            10.0,
            serde_json::json!({"kind": "cite"}),
        )
        .unwrap();
        db.close().unwrap();
    }

    let mut db = Db::open(&dir).unwrap();
    let (w_ac, meta_ac) = db.get_edge_props("wikilink", "a", "c").unwrap();
    assert_eq!(w_ac, 50.0);
    assert_eq!(meta_ac["kind"], "slow_link");

    // 1. Weighted shortest path picks `a -> d -> e -> c` (`cost = 4.5`) over `a -> b -> c` (`11.0`) and `a -> c` (`50.0`)!
    let best = db
        .shortest_property_path("docs", "wikilink", "a", "c", GraphPathBudget::default())
        .unwrap()
        .unwrap();
    assert!((best.total_cost - 4.5).abs() < 1e-9);
    let nodes: Vec<&str> = best.nodes.iter().map(|s| s.as_ref()).collect();
    assert_eq!(nodes, vec!["a", "d", "e", "c"]);

    // 2. WCOJ Triangle (`a -> b`, `b -> c`, `a -> c`) found via galloping CSR intersection:
    let tris = db
        .wcoj_triangles("wikilink", "wikilink", "wikilink", None)
        .unwrap();
    assert_eq!(tris.len(), 1);
    assert_eq!(
        (tris[0].0.as_ref(), tris[0].1.as_ref(), tris[0].2.as_ref()),
        ("a", "b", "c")
    );
    assert_eq!(
        db.wcoj_triangle_count("wikilink", "wikilink", "wikilink"),
        1
    );

    // 3. PageRank & Connected Components:
    let pr = db
        .pagerank("wikilink", PageRankConfig::default(), 5)
        .unwrap();
    assert_eq!(
        pr[0].vertex.as_ref(),
        "c",
        "sink hub `c` must have highest PageRank: {pr:?}"
    );
    let wcc = db.connected_components("wikilink").unwrap();
    assert_eq!(wcc.num_components, 1);
    assert_eq!(wcc.largest_component_size, 5);

    // 4. Uncapped multi-hop (`depth = 6` > legacy `3` cap):
    for i in 0..6 {
        let cur = format!("chain_{i}");
        let nxt = format!("chain_{}", i + 1);
        db.run(&format!(
            r#"insert docs {{ id: "{nxt}", uri: "raw://ch/{nxt}", title: "C{i}", layer: "raw" }}"#
        ))
        .unwrap();
        if i == 0 {
            db.run(&format!(
                r#"insert docs {{ id: "{cur}", uri: "raw://ch/{cur}", title: "Start", layer: "raw" }}"#
            ))
            .unwrap();
        }
        db.run(&format!(r#"append edges [ wikilink "{cur}" -> "{nxt}" ]"#))
            .unwrap();
    }
    let uncapped = db
        .hop_uncapped("docs", &["chain_0"], "wikilink", 6, None)
        .unwrap();
    assert_eq!(uncapped.len(), 6);

    // 5. Tri-modal `GraphRAG`: query `"raft quorum leader"` matches `a` and `b` lexically,
    // and Personalized PageRank surfaces `c` ("Storage Hub" — zero query keyword overlap!) in top-3!
    let rag_hits = db
        .graph_rag(
            "docs",
            "raft quorum leader",
            "wikilink",
            &GraphRagConfig::default(),
            4,
        )
        .unwrap();
    let rag_uris: Vec<&str> = rag_hits.iter().map(|h| h.key.as_str()).collect();
    assert!(rag_uris.contains(&"raw://g2/a"));
    assert!(rag_uris.contains(&"raw://g2/b"));
    assert!(
        rag_uris.contains(&"raw://g2/c"),
        "GraphRAG PPR must surface cited hub `c`: {rag_uris:?}"
    );
    assert!(rag_hits[0].highlighted_snippet.contains("<mark>"));

    db.close().unwrap();
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn track4_cache_2_s3_fifo_scan_immunity_zset_bloom_and_hll() {
    // 4A. S3-FIFO 100% scan-pollution immunity:
    let mut cache = S3FifoCache::new(100); // Small = 10, Main = 90, Ghost = 90
    // Insert 85 hot items and touch each once so they promote into `Main`:
    for i in 0..85 {
        cache.insert(format!("hot_{i}"), i);
        assert_eq!(cache.get(&format!("hot_{i}")), Some(&i));
    }
    // Stream 5,000 one-hit cold scan items (`freq == 0`) through the cache:
    for scan_i in 0..5_000 {
        cache.insert(format!("scan_{scan_i}"), scan_i);
    }
    // Every single one of the 85 hot working-set items MUST still be resident in `Main`!
    let mut survived = 0usize;
    for i in 0..85 {
        if cache.get(&format!("hot_{i}")) == Some(&i) {
            survived += 1;
        }
    }
    assert_eq!(
        survived, 85,
        "S3-FIFO must protect 100% of hot Main items from one-hit scans"
    );
    // Re-inserting an evicted ghost key (`scan_4950`) admits it directly via `ghost_admissions`!
    cache.insert("scan_4950".to_string(), 4950);
    assert!(cache.stats().ghost_admissions >= 1);

    // 4B. SortedSet (`ZSET`):
    let mut zset = SortedSet::new();
    assert!(zset.zadd("alice", 10.0));
    assert!(zset.zadd("bob", 30.0));
    assert!(zset.zadd("carol", 20.0));
    assert_eq!(zset.zincrby("alice", 15.0), 25.0); // bob=30, alice=25, carol=20
    assert_eq!(zset.zrevrank("bob"), Some(0));
    assert_eq!(zset.zrevrank("alice"), Some(1));
    assert_eq!(zset.zrank("carol"), Some(0));
    let top2 = zset.zrevrange(0, 1);
    assert_eq!(top2[0].0.as_ref(), "bob");
    assert_eq!(top2[1].0.as_ref(), "alice");
    let by_score = zset.zrangebyscore(21.0, 35.0, None);
    assert_eq!(by_score.len(), 2);
    assert!(zset.zrem("bob"));
    assert_eq!(zset.zcard(), 2);

    // 4C. BloomFilter:
    let mut bf_a = BloomFilter::with_rate(4_000, 0.01);
    let mut bf_b = BloomFilter::with_rate(4_000, 0.01);
    for i in 0..2_000 {
        bf_a.insert(format!("item_a_{i}").as_bytes());
        bf_b.insert(format!("item_b_{i}").as_bytes());
    }
    assert!(bf_a.merge_or(&bf_b));
    for i in 0..2_000 {
        assert!(bf_a.contains(format!("item_a_{i}").as_bytes()));
        assert!(bf_a.contains(format!("item_b_{i}").as_bytes()));
    }
    let mut fp = 0usize;
    for i in 0..10_000 {
        if bf_a.contains(format!("absent_key_{i}").as_bytes()) {
            fp += 1;
        }
    }
    assert!(fp < 250, "false positives {fp}/10000 exceeded 2.5% bound");

    // 4D. HyperLogLog (`p = 14`):
    let mut hll_1 = HyperLogLog::new();
    let mut hll_2 = HyperLogLog::new();
    for i in 0..6_000 {
        hll_1.insert(format!("user_{i}").as_bytes());
    }
    for i in 4_000..10_000 {
        hll_2.insert(format!("user_{i}").as_bytes());
    }
    hll_1.merge(&hll_2); // Exact union cardinality = 10,000!
    let est = hll_1.count();
    let rel_err = ((est as f64) - 10_000.0).abs() / 10_000.0;
    assert!(
        rel_err < 0.025,
        "HyperLogLog estimate {est} drifted > 2.5% from 10,000"
    );
}
