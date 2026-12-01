//! Qualification suite for Wave 1 of Lin Graph Engine 2.0:
//! - `O(1)` Copy-on-Write `EdgeList` & `GraphAdjIndex` + lock-free `Arc<CsrGraph>` sharing across `ReadDb`
//! - Lexicographical `Vid` invariant, `VisitedBitset::iter_ones`, and `intersect_sorted_vids` (merge + gallop)
//! - `bidirectional_shortest_path` equivalence against `shortest_unweighted_path` on cyclic graphs
//! - Zero-copy `mmap` `DiskGraphSegment` (`LGRF\x01` + `LCRC` CRC32C): pure cold queries, hybrid hot+cold
//!   mutations, cold edge deletion promotion, transaction rollback, and bit-flip corruption detection.

use std::collections::BTreeSet;
use std::sync::Arc;

use lin::exec::graph_ops::{GraphPathBudget, shortest_unweighted_path, shortest_weighted_path};
use lin::exec::graph_stream::GraphSnapshotCursor;
use lin::store::graph_csr::intersect_sorted_vids;
use lin::{Cell, Db, DiskGraphSegment, Queryable, Vid, VisitedBitset};

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("lin-graph-csr-cold-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn cow_snapshots_share_csr_zero_copy_and_isolate_writer_mutations() {
    let mut db = Db::empty();
    db.run("rel link stub").unwrap();
    for i in 0..64 {
        db.execute(&format!(
            r#"insert docs {{ id: "d{i:03}", uri: "lin://d{i:03}", title: "Doc {i}", layer: "kb" }}"#
        ))
        .unwrap();
    }
    for i in 0..500 {
        let u = i % 64;
        let v = (i * 7 + 3) % 64;
        db.store
            .append_edge_parts("link", &format!("d{u:03}"), &format!("d{v:03}"));
    }

    let csr_main = db.csr_graph();
    let rdb1 = db.reader();
    let rdb2 = db.reader();
    let cur = GraphSnapshotCursor::from_read_db(&rdb1);

    // Writer, ReadDb snapshots, and GraphSnapshotCursor share the exact same `Arc<CsrGraph>` allocation!
    assert!(Arc::ptr_eq(&csr_main, &rdb1.csr_graph()));
    assert!(Arc::ptr_eq(&csr_main, &rdb2.csr_graph()));
    assert!(Arc::ptr_eq(&csr_main, cur.csr()));

    let before_hop = rdb1
        .run(r#"docs | id == "d000" | hop link depth=2 | { id } | take all"#)
        .unwrap()
        .into_rows();

    // Rolled-back transaction on writer must restore edges and keep reader snapshots untouched.
    {
        let mut tx = db.transaction().unwrap();
        tx.execute(r#"append edges [ link "d000" -> "d063" ]"#)
            .unwrap();
        tx.rollback().unwrap();
    }
    assert!(!db.store.has_edge("link", "d000", "d063"));

    // Committed writer mutation detaches CoW while `rdb1` keeps seeing the frozen graph.
    db.execute(r#"append edges [ link "d000" -> "d063" ]"#)
        .unwrap();
    assert!(!Arc::ptr_eq(&csr_main, &db.csr_graph()));
    let after_reader_hop = rdb1
        .run(r#"docs | id == "d000" | hop link depth=2 | { id } | take all"#)
        .unwrap()
        .into_rows();
    assert_eq!(before_hop, after_reader_hop);
    assert!(db.store.has_edge("link", "d000", "d063"));
}

#[test]
fn lexicographical_vid_bitset_and_sorted_intersection_merge_and_gallop() {
    let mut bs = VisitedBitset::with_vertices(300);
    for v in [299u32, 0, 63, 64, 65, 128, 7, 64] {
        bs.insert(v);
    }
    assert_eq!(bs.len(), 7);
    let collected: Vec<Vid> = bs.iter_ones().collect();
    assert_eq!(collected, vec![0, 7, 63, 64, 65, 128, 299]);

    // Balanced merge (`1:1`) and skewed galloping (`1:32`) against BTreeSet oracle.
    let small: Vec<Vid> = vec![3, 17, 64, 255, 999];
    let balanced: Vec<Vid> = vec![1, 3, 18, 64, 500, 999, 1024];
    let skewed: Vec<Vid> = (0..500).map(|x| x * 2 + 1).collect(); // odd numbers 1..999

    let check = |a: &[Vid], b: &[Vid]| {
        let sa: BTreeSet<Vid> = a.iter().copied().collect();
        let sb: BTreeSet<Vid> = b.iter().copied().collect();
        let expected: Vec<Vid> = sa.intersection(&sb).copied().collect();
        let mut got1 = Vec::new();
        intersect_sorted_vids(a, b, |x| got1.push(x));
        let mut got2 = Vec::new();
        intersect_sorted_vids(b, a, |x| got2.push(x));
        assert_eq!(got1, expected);
        assert_eq!(got2, expected);
    };
    check(&small, &balanced);
    check(&small, &skewed);
}

#[test]
fn bidirectional_bfs_matches_unweighted_shortest_path_oracle() {
    let mut db = Db::fixture();
    db.store.edges.clear();

    let n = 45usize;
    let mut state = 0xCAFE_BABE_1234_5678u64;
    let mut rng = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    for _ in 0..160 {
        let u = (rng() as usize) % (n - 3); // keep last 3 nodes isolated/sparse
        let v = (rng() as usize) % (n - 3);
        db.store
            .append_edge_parts("wikilink", &format!("v{u:02}"), &format!("v{v:02}"));
    }
    // Self-loop and isolated component
    db.store.append_edge_parts("wikilink", "v05", "v05");
    db.store.append_edge_parts("wikilink", "v43", "v44");

    for rel in ["wikilink", "backlink"] {
        for s in [0usize, 3, 5, 11, 27, 41, 43] {
            for g in [0usize, 5, 14, 29, 38, 41, 44] {
                let start = format!("v{s:02}");
                let goal = format!("v{g:02}");
                let ref_ans = db
                    .shortest_unweighted_path(
                        rel,
                        &start,
                        &goal,
                        GraphPathBudget::default(),
                        &|_| true,
                        &|_, _| true,
                    )
                    .unwrap();
                let bidir = db.bidirectional_shortest_path(rel, &start, &goal, 64);
                match (ref_ans, bidir) {
                    (None, None) => {}
                    (Some(expl), Some(bpath)) => {
                        assert_eq!(
                            bpath.len(),
                            expl.path.len(),
                            "shortest path length mismatch on {rel} {start}->{goal}: bidir={bpath:?}, bfs={:?}",
                            expl.path
                        );
                        assert_eq!(bpath.first().map(|x| x.as_ref()), Some(start.as_str()));
                        assert_eq!(bpath.last().map(|x| x.as_ref()), Some(goal.as_str()));
                        // Verify every step in `bpath` is a valid edge!
                        for w in bpath.windows(2) {
                            let ok = if rel == "wikilink" {
                                db.store.has_edge("wikilink", &w[0], &w[1])
                            } else {
                                db.store.has_edge("wikilink", &w[1], &w[0])
                            };
                            assert!(ok, "invalid edge in bidir path: {} -> {}", w[0], w[1]);
                        }
                    }
                    (l, r) => {
                        panic!("reachability mismatch on {rel} {start}->{goal}: {l:?} vs {r:?}")
                    }
                }
            }
        }
    }
}

#[test]
fn cold_mmap_graph_segment_queries_hybrid_mutations_and_crc_corruption() {
    let dir = temp_dir("lgrf");
    let seg_path = dir.join("graph.lgrf");

    let mut db = Db::fixture();
    for i in 0..20 {
        db.execute(&format!(
            r#"insert docs {{ id: "c{i:02}", uri: "raw://c{i:02}", title: "ColdNode {i}", layer: "wiki" }}"#
        ))
        .unwrap();
    }
    for (u, v) in [
        ("c00", "c01"),
        ("c00", "c02"),
        ("c01", "c03"),
        ("c02", "c03"),
        ("c03", "c04"),
        ("c04", "c05"),
        ("c01", "c06"),
        ("c06", "c05"),
    ] {
        db.store.append_edge_parts("wikilink", u, v);
    }

    let queries = [
        r#"docs | id == "c00" | hop wikilink depth=3 | { id, title } | take all"#,
        r#"docs | id == "c05" | hop backlink depth=2 | { id, title } | take all"#,
        r#"docs | id == "c00" | graph wikilink depth=3 | take all"#,
        r#"docs | id == "c00" | match a -wikilink*1..3-> b | { a.id, b.id, b.title } | take all"#,
        r#"docs | id == "c00" | match -[e:wikilink]-> b | { e.from, e.to, b.id } | take all"#,
    ];
    let hot_expected: Vec<_> = queries
        .iter()
        .map(|q| db.run(q).unwrap().into_rows())
        .collect();
    let hot_deg = db.graph_degree_stats(Some("wikilink"));
    let hot_cons = db.inspect_graph_consistency();
    assert!(hot_cons.valid);
    let total_before = db.stats().edges;

    // Spill all edges to `LGRF\x01` cold mmap segment — hot `store.edges` must become empty!
    let spilled = db.spill_graph_to_cold(&seg_path).unwrap();
    assert_eq!(spilled, total_before);
    assert!(db.store.edges.is_empty());
    assert_eq!(db.stats().edges, total_before);

    // Every query, degree report, consistency check, lazy cursor, and Dijkstra/BFS must match identically!
    for (q, want) in queries.iter().zip(&hot_expected) {
        let got = db.run(q).unwrap().into_rows();
        assert_eq!(&got, want, "cold mmap mismatch on query: {q}");
    }
    assert_eq!(db.graph_degree_stats(Some("wikilink")), hot_deg);
    assert_eq!(db.inspect_graph_consistency(), hot_cons);

    let lazy_cur = Queryable::from("docs")
        .filter(r#"id == "c00""#)
        .hop_depth("wikilink", 2)
        .select(["id", "title"])
        .take_all()
        .cursor(&db)
        .unwrap();
    assert!(lazy_cur.is_lazy());
    let cur_rows: Vec<_> = lazy_cur.collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(cur_rows.len(), 4); // c01, c02, c03, c06

    let bfs_cold = shortest_unweighted_path(
        &db.store,
        "wikilink",
        "c00",
        "c05",
        false,
        GraphPathBudget::default(),
        &|_| true,
        &|_, _| true,
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        bfs_cold.path,
        vec![
            Cell::from_text("c00"),
            Cell::from_text("c01"),
            Cell::from_text("c06"),
            Cell::from_text("c05"),
        ]
    );

    let (w_cost, w_cold) = shortest_weighted_path(
        &db.store,
        "wikilink",
        "c00",
        "c05",
        false,
        GraphPathBudget::default(),
        &|_| true,
        &|u, v| match (u, v) {
            ("c01", "c06") => Some(50.0),
            _ => Some(1.0),
        },
    )
    .unwrap()
    .unwrap();
    assert!((w_cost - 4.0).abs() < 1e-9);
    assert_eq!(w_cold.path.len(), 5);

    // Hybrid hot + cold: duplicate cold edge is idempotent; new hot edge merges seamlessly!
    assert!(!db.store.append_edge_parts("wikilink", "c00", "c01"));
    assert!(db.store.append_edge_parts("wikilink", "c05", "c19"));
    assert_eq!(db.stats().edges, total_before + 1);
    let reach_c19 = db
        .bidirectional_shortest_path("wikilink", "c00", "c19", 10)
        .unwrap();
    assert_eq!(reach_c19.len(), 5);

    // Removing a cold edge promotes and removes cleanly.
    assert!(db.store.remove_edge("wikilink", "c01", "c06"));
    assert!(!db.store.has_edge("wikilink", "c01", "c06"));

    // Corruption detection: flip 1 bit in the segment payload and verify `open_mmap` rejects it!
    let mut raw = std::fs::read(&seg_path).unwrap();
    let mid = raw.len() / 2;
    raw[mid] ^= 0x04;
    let corrupt_path = dir.join("corrupt.lgrf");
    std::fs::write(&corrupt_path, &raw).unwrap();
    let err = DiskGraphSegment::open_mmap(&corrupt_path).unwrap_err();
    assert!(
        err.to_string().contains("CRC32C mismatch"),
        "expected CRC32C error, got: {err}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
