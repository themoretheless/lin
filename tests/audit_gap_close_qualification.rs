//! Regression suite for the 2026-12 audit gap-close wave (N-01..N-03).
//!
//! These tests fail on the tree as audited:
//! - graph analytics ignored `filter docs` RLS and returned hidden vertices;
//! - `match` over a `rel ... = reverse ...` alias dropped every row;
//! - point-plan `hop` materialized typed targets in the source collection.

use lin::Db;

fn text<'a>(row: &'a lin::Row, key: &str) -> Option<&'a str> {
    row.get_str(key).and_then(|c| c.text())
}

fn tmp(tag: &str) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!("lin-audit-close-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    p
}

#[test]
fn rls_filters_graph_analytics_not_only_traversals() {
    let mut db = Db::empty();
    for (id, wing, title) in [
        ("pub1", "public", "Public One"),
        ("pub2", "public", "Public Two"),
        ("hid", "secret", "Hidden"),
    ] {
        db.run(&format!(
            r#"insert docs {{ id: "{id}", uri: "raw://{id}", title: "{title}", body: "{title}", layer: "wiki", wing: "{wing}" }}"#
        ))
        .unwrap();
    }
    db.run(r#"append edge wikilink "pub1" -> "pub2""#).unwrap();
    db.run(r#"append edge wikilink "pub2" -> "hid""#).unwrap();
    db.run(r#"append edge wikilink "pub1" -> "hid""#).unwrap();
    db.run(r#"filter docs wing == "public""#).unwrap();

    let pagerank = db.run("docs | graph_algo pagerank wikilink").unwrap();
    assert!(!pagerank.rows.is_empty(), "visible component must survive");
    for row in &pagerank.rows {
        assert_ne!(
            text(row, "id").or_else(|| text(row, "vertex")),
            Some("hid"),
            "pagerank leaked an RLS-hidden vertex: {row:?}"
        );
    }

    let cc = db
        .run("docs | graph_algo connected_components wikilink")
        .unwrap();
    for row in &cc.rows {
        let id = text(row, "id")
            .or_else(|| text(row, "vertex"))
            .unwrap_or_default();
        assert_ne!(
            id, "hid",
            "connected_components leaked hidden vertex: {row:?}"
        );
    }
    assert!(
        cc.rows
            .iter()
            .any(|r| text(r, "id").or_else(|| text(r, "vertex")) == Some("pub1")),
        "visible component disappeared: {:?}",
        cc.rows
    );
}

#[test]
fn typed_reverse_relation_match_keeps_rows() {
    let mut db = Db::empty();
    db.run("col authors { id: text, name: text }").unwrap();
    db.run(
        r#"insert docs { id: "p1", uri: "raw://p1", title: "P1", body: "body", layer: "wiki" }"#,
    )
    .unwrap();
    db.run(r#"insert authors { id: "au1", name: "Ada" }"#)
        .unwrap();
    db.run(r#"rel authored_by: docs -> authors { role: text }"#)
        .unwrap();
    db.run("rel authored_rev = reverse authored_by").unwrap();
    db.run(r#"append edge authored_by "p1" -> "au1""#).unwrap();

    let hop = db
        .run(r#"authors | id == "au1" | hop authored_rev"#)
        .unwrap();
    assert_eq!(hop.rows.len(), 1, "{:?}", hop.rows);

    let matched = db
        .run(r#"authors | id == "au1" | match a -authored_rev-> b | pick {a.id, b.id}"#)
        .unwrap();
    assert_eq!(matched.rows.len(), 1, "reverse alias match dropped the row");
    assert_eq!(text(&matched.rows[0], "b.id"), Some("p1"));
}

#[test]
fn point_plan_typed_hop_uses_target_collection() {
    let mut db = Db::empty();
    db.run("col authors { id: text, name: text }").unwrap();
    db.run(
        r#"insert docs { id: "p1", uri: "raw://p1", title: "P1", body: "body", layer: "wiki" }"#,
    )
    .unwrap();
    // Same key exists in `docs`: the point plan must not resolve the author key there.
    db.run(r#"insert docs { id: "au1", uri: "raw://au1", title: "Doc au1", body: "body", layer: "wiki" }"#)
        .unwrap();
    db.run(r#"insert authors { id: "au1", name: "Ada" }"#)
        .unwrap();
    db.run(r#"rel authored_by: docs -> authors { role: text }"#)
        .unwrap();
    db.run(r#"append edge authored_by "p1" -> "au1""#).unwrap();

    let point = db.run(r#"docs | id == "p1" | hop authored_by"#).unwrap();
    assert_eq!(point.rows.len(), 1, "point hop returned no typed target");
    assert_eq!(
        text(&point.rows[0], "name"),
        Some("Ada"),
        "point hop resolved the key in the source collection instead of the typed target"
    );
}

#[test]
fn pitr_refuses_generations_it_cannot_reconstruct() {
    let dir = tmp("pitr");
    let mut db = Db::open(&dir).unwrap();
    db.run(
        r#"insert docs { id: "p1", uri: "raw://p1", title: "P1", body: "body", layer: "wiki" }"#,
    )
    .unwrap();
    db.checkpoint().unwrap();
    let generation = db.r#gen();
    db.close().unwrap();

    assert!(
        Db::open_at_gen(&dir, generation).is_ok(),
        "the checkpoint generation must remain reconstructible"
    );
    let err = match Db::open_at_gen(&dir, generation + 1) {
        Ok(_) => panic!("future generation must be refused"),
        Err(e) => e,
    };
    assert!(
        err.message.contains("PITR requested generation"),
        "unexpected error: {}",
        err.message
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cold_checkpoint_snapshot_is_encrypted() {
    use lin::{OpenOpts, SyncMode, WalEncryptionConfig};

    let dir = tmp("cold-enc");
    let key = [0x5au8; 32];
    let cfg = WalEncryptionConfig::new(1, key);
    {
        let mut db = Db::open_with(
            &dir,
            OpenOpts {
                sync: SyncMode::Full,
                cold: true,
            }
            .with_wal_encryption(cfg.clone()),
        )
        .unwrap();
        for i in 0..40 {
            db.run(&format!(
                r#"insert docs {{ id: "d{i:03}", uri: "raw://SECRETURI{i:03}", title: "SECRETTITLE{i:03}", body: "body {i}", layer: "wiki" }}"#
            ))
            .unwrap();
        }
        db.checkpoint().unwrap();
        db.close().unwrap();
    }

    let snap = std::fs::read(dir.join("snapshot")).unwrap();
    assert_eq!(
        &snap[..5],
        &[0x05, b'L', b'E', b'N', b'C'],
        "cold snapshot must use the LENC envelope"
    );
    assert!(
        !snap
            .windows(b"SECRETTITLE".len())
            .any(|w| w == b"SECRETTITLE"),
        "plaintext leaked into the cold snapshot"
    );
    assert!(
        Db::open(&dir).is_err(),
        "an encrypted cold database must not open without the key"
    );

    let mut db = Db::open_with(
        &dir,
        OpenOpts {
            sync: SyncMode::Full,
            cold: true,
        }
        .with_wal_encryption(cfg),
    )
    .unwrap();
    assert_eq!(db.scalar("docs | count").unwrap(), lin::Cell::Int(40));
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn enabling_redundancy_on_legacy_wal_keeps_chain_valid() {
    use lin::WalRedundancyConfig;

    let dir = tmp("legacy-wal");
    let mut db = Db::open(&dir).unwrap();
    db.run(r#"insert docs { id: "l1", uri: "raw://l1", title: "L1", body: "b", layer: "wiki" }"#)
        .unwrap();
    db.run(r#"insert docs { id: "l2", uri: "raw://l2", title: "L2", body: "b", layer: "wiki" }"#)
        .unwrap();
    // Snapshot the dir while the WAL still holds legacy `LIN\x06` frames (no checkpoint).
    let copy = tmp("legacy-wal-copy");
    std::fs::create_dir_all(&copy).unwrap();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_file() && entry.file_name() != "LOCK" {
            std::fs::copy(entry.path(), copy.join(entry.file_name())).unwrap();
        }
    }
    drop(db);

    let mut rdb = Db::open_with_redundancy(&copy, WalRedundancyConfig::default()).unwrap();
    rdb.run(r#"insert docs { id: "l3", uri: "raw://l3", title: "L3", body: "b", layer: "wiki" }"#)
        .unwrap();
    let report = rdb.verify_wal_chain().unwrap();
    assert!(
        report.valid,
        "first chained frame got an LSN the verifier rejects: {report:?}"
    );
    assert!(report.v7_chained_frames > 0, "{report:?}");
    drop(rdb);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&copy);
}

#[test]
fn cold_bm25_indexes_the_same_snippet_field_as_warm() {
    use lin::{OpenOpts, SyncMode};

    let dir = tmp("cold-snippet");
    let mut db = Db::open_with(
        &dir,
        OpenOpts {
            sync: SyncMode::Full,
            cold: true,
        },
    )
    .unwrap();
    for i in 0..40 {
        let snippet = if i == 7 { "zebraword" } else { "ordinary" };
        db.run(&format!(
            r#"insert docs {{ id: "d{i:03}", uri: "raw://d{i:03}", title: "Title {i}", body: "body {i}", snippet: "{snippet}", layer: "wiki" }}"#
        ))
        .unwrap();
    }
    let warm = db
        .run(r#"docs | search bm25 "zebraword" | { id } | take 5"#)
        .unwrap();
    assert_eq!(
        warm.rows.len(),
        1,
        "warm BM25 must index snippet: {:?}",
        warm.rows
    );

    db.checkpoint().unwrap();
    let cold = db
        .run(r#"docs | search bm25 "zebraword" | { id } | take 5"#)
        .unwrap();
    assert_eq!(
        cold.rows.len(),
        1,
        "cold BM25 dropped a snippet-only hit: {:?}",
        cold.rows
    );
    // Second query must hit the per-generation engine cache and return the same result.
    let cold_again = db
        .run(r#"docs | search bm25 "zebraword" | { id } | take 5"#)
        .unwrap();
    assert_eq!(cold_again.rows.len(), 1, "{:?}", cold_again.rows);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn connected_components_without_rel_is_an_explicit_error() {
    let mut db = Db::empty();
    db.run(r#"insert docs { id: "a", uri: "raw://a", title: "A", body: "b", layer: "wiki" }"#)
        .unwrap();
    db.run(r#"insert docs { id: "b", uri: "raw://b", title: "B", body: "b", layer: "wiki" }"#)
        .unwrap();
    db.run(r#"append edge wikilink "a" -> "b""#).unwrap();

    let err = match db.run("docs | graph_algo connected_components") {
        Ok(h) => panic!("missing rel must be rejected, got {:?}", h.rows),
        Err(e) => e,
    };
    assert!(
        err.message.contains("requires a relation name"),
        "unexpected error: {}",
        err.message
    );
    assert_eq!(
        db.run("docs | graph_algo connected_components wikilink")
            .unwrap()
            .rows
            .len(),
        2
    );
}

#[test]
fn unbounded_match_depth_syntax_parses() {
    let mut db = Db::empty();
    for id in ["a", "b", "c"] {
        db.run(&format!(
            r#"insert docs {{ id: "{id}", uri: "raw://{id}", title: "{id}", body: "b", layer: "wiki" }}"#
        ))
        .unwrap();
    }
    db.run(r#"append edge wikilink "a" -> "b""#).unwrap();
    db.run(r#"append edge wikilink "b" -> "c""#).unwrap();

    let any = db
        .run("docs | id == \"a\" | match x -wikilink*-> y | pick {y.id} | take 10")
        .unwrap();
    assert!(
        any.rows.len() >= 2,
        "`*` did not parse/traverse: {:?}",
        any.rows
    );

    let from_one = db
        .run("docs | id == \"a\" | match x -wikilink*1..-> y | pick {y.id} | take 10")
        .unwrap();
    assert!(
        from_one.rows.len() >= 2,
        "`*1..` did not parse/traverse: {:?}",
        from_one.rows
    );
}

#[test]
fn ship_hub_clamps_future_follower_acks() {
    use lin::ShipWalHub;

    let hub = ShipWalHub::new();
    hub.notify_commit(10);
    // A restored/newer follower reports a generation this primary never published.
    hub.record_ack("follower-a", 10_000);
    assert_eq!(
        hub.count_acked_replicas(11),
        0,
        "future ack must not satisfy a target above the published generation"
    );
    assert_eq!(hub.count_acked_replicas(10), 1);
}

#[test]
fn typed_edge_time_properties_round_trip() {
    let mut db = Db::empty();
    db.run(r#"insert docs { id: "a", uri: "raw://a", title: "A", body: "b", layer: "wiki" }"#)
        .unwrap();
    db.run(r#"insert docs { id: "b", uri: "raw://b", title: "B", body: "b", layer: "wiki" }"#)
        .unwrap();
    db.run("rel timed: docs -> docs { ts: time }").unwrap();
    db.run(r#"append edges [timed "a" -> "b" { ts: now }]"#)
        .unwrap();

    let hits = db
        .run(r#"docs | id == "a" | match -[e:timed]-> b | where e.ts > now - 1h | pick {e.ts}"#)
        .unwrap();
    assert_eq!(hits.rows.len(), 1, "time property did not compare as time");
    assert!(
        matches!(hits.rows[0].get("e.ts"), Some(lin::Cell::Time(_))),
        "time property degraded to {:?}",
        hits.rows[0].get("e.ts")
    );
}

#[test]
fn update_edge_sees_cold_spilled_edges() {
    let dir = tmp("cold-edge");
    std::fs::create_dir_all(&dir).unwrap();
    let mut db = Db::empty();
    db.run(r#"insert docs { id: "a", uri: "raw://a", title: "A", body: "b", layer: "wiki" }"#)
        .unwrap();
    db.run(r#"insert docs { id: "b", uri: "raw://b", title: "B", body: "b", layer: "wiki" }"#)
        .unwrap();
    db.run(r#"append edge wikilink "a" -> "b""#).unwrap();
    db.spill_graph_to_cold(dir.join("graph.seg")).unwrap();
    db.run(r#"update edge wikilink "a" -> "b" { weight: 2.5 }"#)
        .unwrap_or_else(|e| panic!("cold edge not found by update: {}", e.message));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rollback_marker_prevents_mirror_resurrection() {
    use lin::{WalRedundancyConfig, heal_wal_dir};

    let src = tmp("rollback-src");
    let primary = tmp("rollback-primary");
    let mirror = tmp("rollback-mirror");
    std::fs::create_dir_all(&primary).unwrap();
    std::fs::create_dir_all(&mirror).unwrap();
    let mut db = Db::open(&src).unwrap();
    db.run(r#"insert docs { id: "r1", uri: "raw://r1", title: "R1", body: "b", layer: "wiki" }"#)
        .unwrap();
    db.run(r#"insert docs { id: "r2", uri: "raw://r2", title: "R2", body: "b", layer: "wiki" }"#)
        .unwrap();
    let copy_dir = |from: &std::path::Path, to: &std::path::Path| {
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_file() && entry.file_name() != "LOCK" {
                std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
            }
        }
    };
    copy_dir(&src, &primary);
    copy_dir(&src, &mirror);
    let committed_len = std::fs::metadata(primary.join("log")).unwrap().len();
    // Simulate the crash window: the mirror still has a stale, longer tail.
    let mut mlog = std::fs::OpenOptions::new()
        .append(true)
        .open(mirror.join("log"))
        .unwrap();
    use std::io::Write as _;
    mlog.write_all(&std::fs::read(primary.join("log")).unwrap()).unwrap();
    drop(mlog);
    let stale_len = std::fs::metadata(mirror.join("log")).unwrap().len();
    assert!(stale_len > committed_len);
    std::fs::write(
        lin::persist::wal_redundant::rollback_marker_path(&primary),
        committed_len.to_le_bytes(),
    )
    .unwrap();

    heal_wal_dir(
        &primary,
        &WalRedundancyConfig {
            mirror_dir: Some(mirror.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        std::fs::metadata(mirror.join("log")).unwrap().len(),
        committed_len,
        "heal restored the rolled-back mirror tail"
    );
    assert!(!lin::persist::wal_redundant::rollback_marker_path(&primary).exists());
    drop(db);
    let _ = std::fs::remove_dir_all(&src);
    let _ = std::fs::remove_dir_all(&primary);
    let _ = std::fs::remove_dir_all(&mirror);
}
