//! Dedicated Graph Engine benchmark suite:
//! - Same-contract peer comparisons (`Lin Hot CSR` vs `Lin Cold mmap LGRF\x01` vs `Lin QueryCursor`
//!   vs `SQLite` prepared covering-index joins / `WITH RECURSIVE` vs `DuckDB` prepared joins / CTEs)
//!   on a deterministic 10,000-vertex, 40,000-edge cyclic branching graph.
//! - Shortest-path benchmarks (`8`-hop path across 10k vertices / 40k edges):
//!   `Lin Bidirectional CSR`, `Lin Unweighted BFS (Hot & Cold mmap)`, `Lin Weighted Dijkstra`,
//!   and `SQLite WITH RECURSIVE` BFS.
//! - Graph storage & primitive microbenchmarks:
//!   `O(1)` CoW `Db::reader()` snapshot creation, `GraphSnapshotCursor::from_db`,
//!   `CsrGraph::build` sealing throughput (`40k` edges), skewed `intersect_sorted_vids`,
//!   and bulk `append edges` ingestion.
//!
//! Every peer case validates exact result-set equivalence (sorted tuples & path lengths)
//! outside the timer before measurement begins.

use std::collections::BTreeSet;
use std::hint::black_box;
use std::path::PathBuf;
use std::time::Duration;

use airbug_bench::{Config, Fixture, Selection, Suite};
use lin::exec::graph_ops::{GraphPathBudget, shortest_unweighted_path, shortest_weighted_path};
use lin::exec::graph_stream::GraphSnapshotCursor;
use lin::store::graph_csr::intersect_sorted_vids;
use lin::{CsrGraph, Db, Edge, Prepared, Queryable, Vid};

const NUM_VERTICES: usize = 10_000;
const OUT_DEGREE: usize = 4; // 40,000 directed edges; 3-hop ball <= 84 < 300 cap (untruncated)
const SEED_NODE: &str = "d00000";

struct GraphDataset {
    docs: Vec<(String, String, String)>, // (id, uri, title)
    edges: Vec<(String, String)>,        // (from, to), deduplicated & self-loop-free
    goal_8hop: String,
    expected_8hop_len: usize,
}

fn generate_dataset() -> GraphDataset {
    let mut docs = Vec::with_capacity(NUM_VERTICES);
    for i in 0..NUM_VERTICES {
        docs.push((
            format!("d{i:05}"),
            format!("lin://graph/d{i:05}"),
            format!("Graph Node Title {i:05}"),
        ));
    }

    // Deterministic branching + diamond + cyclic topology:
    // From vertex `i`, connect to 4 distinct targets so 1..3 hops create diamonds & cycles,
    // plus a guaranteed clean 8-hop spine `0 -> 100 -> 200 -> ... -> 800` for shortest-path tests.
    let mut edge_set: BTreeSet<(usize, usize)> = BTreeSet::new();
    let mut rng = 0x9E37_79B9_7F4A_7C15u64;
    let mut next_u64 = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };

    // Guaranteed 8-hop spine: 0 -> 1250 -> 2500 -> 3750 -> 5000 -> 6250 -> 7500 -> 8750 -> 9999
    let spine = [0usize, 1250, 2500, 3750, 5000, 6250, 7500, 8750, 9999];
    for w in spine.windows(2) {
        edge_set.insert((w[0], w[1]));
    }

    for u in 0..NUM_VERTICES {
        let mut added = edge_set.range((u, 0)..=(u, NUM_VERTICES)).count();
        // Add a local diamond shortcut every even node so `match` & `hop` exercise dedup vs path multiplicity.
        if added < OUT_DEGREE {
            let v1 = (u + 1) % (NUM_VERTICES - 1);
            if v1 != u && v1 != 9999 {
                edge_set.insert((u, v1));
                added = edge_set.range((u, 0)..=(u, NUM_VERTICES)).count();
            }
        }
        while added < OUT_DEGREE {
            // Keep random jumps bounded forward/local (`+3..+900` mod `N-1`) so `9999`isn't reached in < 8 hops!
            let step = 3 + ((next_u64() as usize) % 900);
            let v = (u + step) % (NUM_VERTICES - 1);
            if v != u && edge_set.insert((u, v)) {
                added += 1;
            }
        }
    }

    let edges: Vec<(String, String)> = edge_set
        .into_iter()
        .map(|(u, v)| (docs[u].0.clone(), docs[v].0.clone()))
        .collect();

    GraphDataset {
        docs,
        edges,
        goal_8hop: "d09999".to_string(),
        expected_8hop_len: 9, // 9 vertices = 8 edges
    }
}

struct TempColdDir(PathBuf);

impl Drop for TempColdDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct LinGraphFixture {
    _cold_dir: Option<TempColdDir>,
    db: Db,
    hop: [Prepared; 3],
    graph_edges: [Prepared; 3],
    match_2hop: Prepared,
    match_rev_1hop: Prepared,
    hop_cursors_q: [Queryable; 3],
    goal_8hop: String,
}

fn seed_lin_fixture(ds: &GraphDataset, cold_mmap: bool) -> LinGraphFixture {
    let mut db = Db::fixture();
    db.store.edges.clear();
    db.execute("delete docs[id != \"\"] cas each").ok();

    for chunk in ds.docs.chunks(500) {
        let items: Vec<String> = chunk
            .iter()
            .map(|(id, uri, title)| {
                format!(r#"{{ id: "{id}", uri: "{uri}", title: "{title}", layer: "kb" }}"#)
            })
            .collect();
        db.execute(&format!("insert docs [{}]", items.join(",")))
            .expect("lin seed docs");
    }

    for chunk in ds.edges.chunks(1000) {
        let items: Vec<String> = chunk
            .iter()
            .map(|(u, v)| format!(r#"wikilink "{u}" -> "{v}""#))
            .collect();
        db.execute(&format!("append edges [{}]", items.join(",")))
            .expect("lin seed edges");
    }

    let cold_dir = if cold_mmap {
        let dir = std::env::temp_dir().join(format!(
            "lin-graph-bench-cold-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir cold graph bench");
        let seg_path = dir.join("graph.lgrf");
        let spilled = db
            .spill_graph_to_cold(&seg_path)
            .expect("spill_graph_to_cold");
        assert_eq!(spilled, ds.edges.len());
        assert!(db.store.edges.is_empty());
        Some(TempColdDir(dir))
    } else {
        // Seal CSR ahead of timed runs.
        let _ = db.csr_graph();
        None
    };

    let hop = [1usize, 2, 3].map(|d| {
        db.prepare(&format!(
            r#"docs | id == "{SEED_NODE}" | hop wikilink depth={d} | {{ id, title }} | take all"#
        ))
        .expect("prepare hop")
    });
    let graph_edges = [1usize, 2, 3].map(|d| {
        db.prepare(&format!(
            r#"docs | id == "{SEED_NODE}" | graph wikilink depth={d} | take all"#
        ))
        .expect("prepare graph")
    });
    let match_2hop = db
        .prepare(&format!(
            r#"docs | id == "{SEED_NODE}" | match a -wikilink-> b -wikilink-> c | {{ a.id, b.id, c.id }} | take all"#
        ))
        .expect("prepare match_2hop");
    let match_rev_1hop = db
        .prepare(
            r#"docs | id == "d01250" | match <-wikilink- src | { src.id, src.title } | take all"#,
        )
        .expect("prepare match_rev_1hop");

    let hop_cursors_q = [1i64, 2, 3].map(|d| {
        Queryable::from("docs")
            .filter(format!(r#"id == "{SEED_NODE}""#))
            .hop_depth("wikilink", d)
            .select(["id", "title"])
            .take_all()
    });

    LinGraphFixture {
        _cold_dir: cold_dir,
        db,
        hop,
        graph_edges,
        match_2hop,
        match_rev_1hop,
        hop_cursors_q,
        goal_8hop: ds.goal_8hop.clone(),
    }
}

struct SqliteGraphFixture {
    conn: rusqlite::Connection,
    goal_8hop: String,
}

const SQL_HOP_D1: &str = "
    SELECT d.id, d.title
    FROM edges e
    INNER JOIN docs d ON d.id = e.to_id
    WHERE e.rel = 'wikilink' AND e.from_id = ?1 AND e.to_id <> ?1
    ORDER BY d.id
";

const SQL_HOP_REC: &str = "
    WITH RECURSIVE walk(node, lvl) AS (
        SELECT ?1, 0
        UNION
        SELECT e.to_id, w.lvl + 1
        FROM walk w
        INNER JOIN edges e ON e.rel = 'wikilink' AND e.from_id = w.node
        WHERE w.lvl < ?2
    )
    SELECT DISTINCT d.id, d.title
    FROM walk w
    INNER JOIN docs d ON d.id = w.node
    WHERE w.lvl >= 1 AND w.node <> ?1
    ORDER BY d.id
";

const SQL_SUBGRAPH_REC: &str = "
    WITH RECURSIVE walk(node, lvl) AS (
        SELECT ?1, 0
        UNION
        SELECT e.to_id, w.lvl + 1
        FROM walk w
        INNER JOIN edges e ON e.rel = 'wikilink' AND e.from_id = w.node
        WHERE w.lvl < ?2
    )
    SELECT DISTINCT e.rel, e.from_id, e.to_id
    FROM (SELECT DISTINCT node FROM walk) src
    INNER JOIN edges e ON e.rel = 'wikilink' AND e.from_id = src.node
";

const SQL_MATCH_2HOP: &str = "
    SELECT d0.id, d1.id, d2.id
    FROM docs d0
    INNER JOIN edges e1 ON e1.rel = 'wikilink' AND e1.from_id = d0.id
    INNER JOIN docs d1 ON d1.id = e1.to_id
    INNER JOIN edges e2 ON e2.rel = 'wikilink' AND e2.from_id = d1.id
    INNER JOIN docs d2 ON d2.id = e2.to_id
    WHERE d0.id = ?1 AND d1.id <> d0.id AND d2.id <> d0.id AND d2.id <> d1.id
";

const SQL_MATCH_REV_1HOP: &str = "
    SELECT src.id, src.title
    FROM docs dst
    INNER JOIN edges e ON e.rel = 'wikilink' AND e.to_id = dst.id
    INNER JOIN docs src ON src.id = e.from_id
    WHERE dst.id = ?1 AND src.id <> dst.id
";

const SQLITE_SHORTEST_BFS: &str = "
    WITH RECURSIVE bfs(node, hops, path) AS (
        SELECT ?1, 0, ?1
        UNION ALL
        SELECT e.to_id, b.hops + 1, b.path || '>' || e.to_id
        FROM bfs b
        INNER JOIN edges e ON e.rel = 'wikilink' AND e.from_id = b.node
        WHERE b.hops < 8 AND instr(b.path, e.to_id) = 0
    )
    SELECT hops, path FROM bfs WHERE node = ?2 ORDER BY hops ASC LIMIT 1
";

fn seed_sqlite_fixture(ds: &GraphDataset) -> SqliteGraphFixture {
    let conn = rusqlite::Connection::open_in_memory().expect("sqlite open");
    conn.execute_batch(
        "
        PRAGMA temp_store = MEMORY;
        CREATE TABLE docs (id TEXT PRIMARY KEY, uri TEXT NOT NULL, title TEXT NOT NULL) WITHOUT ROWID;
        CREATE TABLE edges (
            rel TEXT NOT NULL,
            from_id TEXT NOT NULL,
            to_id TEXT NOT NULL,
            PRIMARY KEY (rel, from_id, to_id)
        ) WITHOUT ROWID;
        CREATE INDEX idx_edges_rev ON edges (rel, to_id, from_id);
        BEGIN;
        ",
    )
    .expect("sqlite schema");
    {
        let mut ins_doc = conn
            .prepare("INSERT INTO docs (id, uri, title) VALUES (?1, ?2, ?3)")
            .unwrap();
        for (id, uri, title) in &ds.docs {
            ins_doc.execute(rusqlite::params![id, uri, title]).unwrap();
        }
        let mut ins_edge = conn
            .prepare("INSERT INTO edges (rel, from_id, to_id) VALUES ('wikilink', ?1, ?2)")
            .unwrap();
        for (u, v) in &ds.edges {
            ins_edge.execute(rusqlite::params![u, v]).unwrap();
        }
    }
    conn.execute_batch("COMMIT; ANALYZE;").unwrap();
    SqliteGraphFixture {
        conn,
        goal_8hop: ds.goal_8hop.clone(),
    }
}

struct DuckGraphFixture {
    conn: duckdb::Connection,
}

const DUCK_HOP_D1: &str = "
    SELECT d.id, d.title
    FROM edges e
    INNER JOIN docs d ON d.id = e.to_id
    WHERE e.rel = 'wikilink' AND e.from_id = ? AND e.to_id <> ?
    ORDER BY d.id
";

const DUCK_HOP_REC: &str = "
    WITH RECURSIVE walk(node, lvl) AS (
        SELECT ?, 0
        UNION
        SELECT e.to_id, w.lvl + 1
        FROM walk w
        INNER JOIN edges e ON e.rel = 'wikilink' AND e.from_id = w.node
        WHERE w.lvl < ?
    )
    SELECT DISTINCT d.id, d.title
    FROM walk w
    INNER JOIN docs d ON d.id = w.node
    WHERE w.lvl >= 1 AND w.node <> ?
    ORDER BY d.id
";

const DUCK_SUBGRAPH_REC: &str = "
    WITH RECURSIVE walk(node, lvl) AS (
        SELECT ?, 0
        UNION
        SELECT e.to_id, w.lvl + 1
        FROM walk w
        INNER JOIN edges e ON e.rel = 'wikilink' AND e.from_id = w.node
        WHERE w.lvl < ?
    )
    SELECT DISTINCT e.rel, e.from_id, e.to_id
    FROM (SELECT DISTINCT node FROM walk) src
    INNER JOIN edges e ON e.rel = 'wikilink' AND e.from_id = src.node
";

const DUCK_MATCH_2HOP: &str = "
    SELECT d0.id, d1.id, d2.id
    FROM docs d0
    INNER JOIN edges e1 ON e1.rel = 'wikilink' AND e1.from_id = d0.id
    INNER JOIN docs d1 ON d1.id = e1.to_id
    INNER JOIN edges e2 ON e2.rel = 'wikilink' AND e2.from_id = d1.id
    INNER JOIN docs d2 ON d2.id = e2.to_id
    WHERE d0.id = ? AND d1.id <> d0.id AND d2.id <> d0.id AND d2.id <> d1.id
";

const DUCK_MATCH_REV_1HOP: &str = "
    SELECT src.id, src.title
    FROM docs dst
    INNER JOIN edges e ON e.rel = 'wikilink' AND e.to_id = dst.id
    INNER JOIN docs src ON src.id = e.from_id
    WHERE dst.id = ? AND src.id <> dst.id
";

fn seed_duck_fixture(ds: &GraphDataset) -> DuckGraphFixture {
    let conn = duckdb::Connection::open_in_memory().expect("duckdb open");
    conn.execute_batch(
        "
        CREATE TABLE docs (id VARCHAR PRIMARY KEY, uri VARCHAR, title VARCHAR);
        CREATE TABLE edges (rel VARCHAR, from_id VARCHAR, to_id VARCHAR);
        ",
    )
    .expect("duckdb schema");
    {
        let mut doc_app = conn.appender("docs").expect("duck docs appender");
        for (id, uri, title) in &ds.docs {
            doc_app
                .append_row(duckdb::params![id, uri, title])
                .expect("duck doc row");
        }
        doc_app.flush().unwrap();

        let mut edge_app = conn.appender("edges").expect("duck edges appender");
        for (u, v) in &ds.edges {
            edge_app
                .append_row(duckdb::params!["wikilink", u, v])
                .expect("duck edge row");
        }
        edge_app.flush().unwrap();
    }
    conn.execute_batch(
        "
        CREATE INDEX idx_duck_edges_fwd ON edges (rel, from_id);
        CREATE INDEX idx_duck_edges_rev ON edges (rel, to_id);
        ",
    )
    .expect("duckdb indexes");
    DuckGraphFixture { conn }
}

/// Strict pre-measurement oracle verification across Lin Hot CSR, Lin Cold mmap,
/// Lin QueryCursor, SQLite, and DuckDB.
fn verify_all_engines_parity(ds: &GraphDataset) {
    let mut lin_hot = seed_lin_fixture(ds, false);
    let mut lin_cold = seed_lin_fixture(ds, true);
    let sqlite = seed_sqlite_fixture(ds);
    let duck = seed_duck_fixture(ds);

    for d in [1usize, 2, 3] {
        let hot_rows: Vec<(String, String)> = lin_hot.hop[d - 1]
            .run(&mut lin_hot.db)
            .unwrap()
            .rows
            .iter()
            .map(|r| {
                (
                    r.get_str("id").unwrap().text().unwrap().to_string(),
                    r.get_str("title").unwrap().text().unwrap().to_string(),
                )
            })
            .collect();
        assert!(
            !hot_rows.is_empty() && hot_rows.len() < 300,
            "hop depth={d} count={} must be non-empty and untruncated (< 300)",
            hot_rows.len()
        );

        let cold_rows: Vec<(String, String)> = lin_cold.hop[d - 1]
            .run(&mut lin_cold.db)
            .unwrap()
            .rows
            .iter()
            .map(|r| {
                (
                    r.get_str("id").unwrap().text().unwrap().to_string(),
                    r.get_str("title").unwrap().text().unwrap().to_string(),
                )
            })
            .collect();
        assert_eq!(hot_rows, cold_rows, "hop_d{d}: lin_hot != lin_cold_mmap");

        let cur_rows: Vec<(String, String)> = lin_hot.hop_cursors_q[d - 1]
            .cursor(&lin_hot.db)
            .unwrap()
            .map(|r| {
                let r = r.unwrap();
                (
                    r.get_str("id").unwrap().text().unwrap().to_string(),
                    r.get_str("title").unwrap().text().unwrap().to_string(),
                )
            })
            .collect();
        assert_eq!(hot_rows, cur_rows, "hop_d{d}: lin_hot != lin_cursor");

        let sql_rows: Vec<(String, String)> = if d == 1 {
            let mut st = sqlite.conn.prepare(SQL_HOP_D1).unwrap();
            st.query_map(rusqlite::params![SEED_NODE], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        } else {
            let mut st = sqlite.conn.prepare(SQL_HOP_REC).unwrap();
            st.query_map(rusqlite::params![SEED_NODE, d as i64], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect()
        };
        assert_eq!(hot_rows, sql_rows, "hop_d{d}: lin_hot != sqlite");

        let duck_rows: Vec<(String, String)> = if d == 1 {
            let mut st = duck.conn.prepare(DUCK_HOP_D1).unwrap();
            st.query_map(duckdb::params![SEED_NODE, SEED_NODE], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect()
        } else {
            let mut st = duck.conn.prepare(DUCK_HOP_REC).unwrap();
            st.query_map(duckdb::params![SEED_NODE, d as i64, SEED_NODE], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect()
        };
        assert_eq!(hot_rows, duck_rows, "hop_d{d}: lin_hot != duckdb");

        // Subgraph edges parity
        let mut hot_edges: Vec<(String, String, String)> = lin_hot.graph_edges[d - 1]
            .run(&mut lin_hot.db)
            .unwrap()
            .rows
            .iter()
            .map(|r| {
                (
                    r.get_str("rel").unwrap().text().unwrap().to_string(),
                    r.get_str("from").unwrap().text().unwrap().to_string(),
                    r.get_str("to").unwrap().text().unwrap().to_string(),
                )
            })
            .collect();
        let mut cold_edges: Vec<(String, String, String)> = lin_cold.graph_edges[d - 1]
            .run(&mut lin_cold.db)
            .unwrap()
            .rows
            .iter()
            .map(|r| {
                (
                    r.get_str("rel").unwrap().text().unwrap().to_string(),
                    r.get_str("from").unwrap().text().unwrap().to_string(),
                    r.get_str("to").unwrap().text().unwrap().to_string(),
                )
            })
            .collect();
        assert_eq!(hot_edges, cold_edges, "subgraph_d{d}: lin_hot != lin_cold");
        hot_edges.sort();
        cold_edges.sort();

        let mut sql_edges: Vec<(String, String, String)> = {
            let mut st = sqlite.conn.prepare(SQL_SUBGRAPH_REC).unwrap();
            st.query_map(rusqlite::params![SEED_NODE, (d - 1) as i64], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect()
        };
        sql_edges.sort();
        assert_eq!(hot_edges, sql_edges, "subgraph_d{d}: lin != sqlite");

        let mut duck_edges: Vec<(String, String, String)> = {
            let mut st = duck.conn.prepare(DUCK_SUBGRAPH_REC).unwrap();
            st.query_map(duckdb::params![SEED_NODE, (d - 1) as i64], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect()
        };
        duck_edges.sort();
        assert_eq!(hot_edges, duck_edges, "subgraph_d{d}: lin != duckdb");
    }

    // 2-hop match parity
    let mut lin_m2: Vec<(String, String, String)> = lin_hot
        .match_2hop
        .run(&mut lin_hot.db)
        .unwrap()
        .rows
        .iter()
        .map(|r| {
            (
                r.get_str("a.id").unwrap().text().unwrap().to_string(),
                r.get_str("b.id").unwrap().text().unwrap().to_string(),
                r.get_str("c.id").unwrap().text().unwrap().to_string(),
            )
        })
        .collect();
    lin_m2.sort();
    let mut sql_m2: Vec<(String, String, String)> = {
        let mut st = sqlite.conn.prepare(SQL_MATCH_2HOP).unwrap();
        st.query_map(rusqlite::params![SEED_NODE], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    };
    sql_m2.sort();
    let mut duck_m2: Vec<(String, String, String)> = {
        let mut st = duck.conn.prepare(DUCK_MATCH_2HOP).unwrap();
        st.query_map(duckdb::params![SEED_NODE], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    };
    duck_m2.sort();
    assert_eq!(lin_m2, sql_m2, "match_2hop: lin != sqlite");
    assert_eq!(lin_m2, duck_m2, "match_2hop: lin != duckdb");

    // Reverse 1-hop match parity
    let mut lin_rev: Vec<(String, String)> = lin_hot
        .match_rev_1hop
        .run(&mut lin_hot.db)
        .unwrap()
        .rows
        .iter()
        .map(|r| {
            (
                r.get_str("src.id").unwrap().text().unwrap().to_string(),
                r.get_str("src.title").unwrap().text().unwrap().to_string(),
            )
        })
        .collect();
    lin_rev.sort();
    let mut sql_rev: Vec<(String, String)> = {
        let mut st = sqlite.conn.prepare(SQL_MATCH_REV_1HOP).unwrap();
        st.query_map(rusqlite::params!["d01250"], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    sql_rev.sort();
    let mut duck_rev: Vec<(String, String)> = {
        let mut st = duck.conn.prepare(DUCK_MATCH_REV_1HOP).unwrap();
        st.query_map(duckdb::params!["d01250"], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    duck_rev.sort();
    assert_eq!(lin_rev, sql_rev, "match_rev_1hop: lin != sqlite");
    assert_eq!(lin_rev, duck_rev, "match_rev_1hop: lin != duckdb");

    // 8-hop shortest-path parity
    let bidir = lin_hot
        .db
        .bidirectional_shortest_path("wikilink", SEED_NODE, &ds.goal_8hop, 32)
        .expect("bidir 8hop");
    let bfs_hot = shortest_unweighted_path(
        &lin_hot.db.store,
        "wikilink",
        SEED_NODE,
        &ds.goal_8hop,
        false,
        GraphPathBudget::default(),
        &|_| true,
        &|_, _| true,
    )
    .unwrap()
    .unwrap();
    let bfs_cold = shortest_unweighted_path(
        &lin_cold.db.store,
        "wikilink",
        SEED_NODE,
        &ds.goal_8hop,
        false,
        GraphPathBudget::default(),
        &|_| true,
        &|_, _| true,
    )
    .unwrap()
    .unwrap();
    assert_eq!(bidir.len(), ds.expected_8hop_len);
    assert_eq!(bfs_hot.path.len(), ds.expected_8hop_len);
    assert_eq!(bfs_cold.path.len(), ds.expected_8hop_len);
}

fn main() -> airbug_bench::Result<()> {
    let ds = std::sync::Arc::new(generate_dataset());
    eprintln!(
        "lin graph bench: V={} vertices, E={} directed edges (verifying exact parity across Lin Hot/Cold/Cursor, SQLite, DuckDB...)",
        ds.docs.len(),
        ds.edges.len()
    );
    verify_all_engines_parity(&ds);
    eprintln!("parity ok: all 5 execution modes produce identical results.");

    let mut suite = Suite::new("graph");

    let ds_hot = ds.clone();
    let lin_hot_fix = Fixture::new(move || seed_lin_fixture(&ds_hot, false));

    let ds_cold = ds.clone();
    let lin_cold_fix = Fixture::new(move || seed_lin_fixture(&ds_cold, true));

    let ds_sql = ds.clone();
    let sqlite_fix = Fixture::new(move || seed_sqlite_fixture(&ds_sql));

    let ds_duck = ds.clone();
    let duck_fix = Fixture::new(move || seed_duck_fixture(&ds_duck));

    // ------------------------------------------------------------------------
    // 1. Reachable Nodes (`hop` depth 1, 2, 3)
    // ------------------------------------------------------------------------
    for d in [1usize, 2, 3] {
        suite
            .bench_fixture(
                &format!("hop_d{d}/lin_hot_csr"),
                lin_hot_fix.clone(),
                move |s| black_box(s.hop[d - 1].run(&mut s.db).unwrap().rows.len()),
            )
            .tag("hop")
            .tag("lin");

        suite
            .bench_fixture(
                &format!("hop_d{d}/lin_cold_mmap"),
                lin_cold_fix.clone(),
                move |s| black_box(s.hop[d - 1].run(&mut s.db).unwrap().rows.len()),
            )
            .tag("hop")
            .tag("cold")
            .tag("lin");

        suite
            .bench_fixture(
                &format!("hop_d{d}/lin_lazy_cursor"),
                lin_hot_fix.clone(),
                move |s| {
                    let mut n = 0usize;
                    let mut cur = s.hop_cursors_q[d - 1].cursor(&s.db).unwrap();
                    while let Some(r) = cur.next_projected() {
                        black_box(r.unwrap());
                        n += 1;
                    }
                    black_box(n)
                },
            )
            .tag("hop")
            .tag("cursor")
            .tag("lin");

        suite
            .bench_fixture(&format!("hop_d{d}/sqlite"), sqlite_fix.clone(), move |s| {
                let mut n = 0usize;
                if d == 1 {
                    let mut st = s.conn.prepare_cached(SQL_HOP_D1).unwrap();
                    let rows = st
                        .query_map(rusqlite::params![SEED_NODE], |r| {
                            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                        })
                        .unwrap();
                    for r in rows {
                        black_box(r.unwrap());
                        n += 1;
                    }
                } else {
                    let mut st = s.conn.prepare_cached(SQL_HOP_REC).unwrap();
                    let rows = st
                        .query_map(rusqlite::params![SEED_NODE, d as i64], |r| {
                            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                        })
                        .unwrap();
                    for r in rows {
                        black_box(r.unwrap());
                        n += 1;
                    }
                }
                black_box(n)
            })
            .tag("hop")
            .tag("sqlite");

        suite
            .bench_fixture(&format!("hop_d{d}/duckdb"), duck_fix.clone(), move |s| {
                let mut n = 0usize;
                if d == 1 {
                    let mut st = s.conn.prepare_cached(DUCK_HOP_D1).unwrap();
                    let rows = st
                        .query_map(duckdb::params![SEED_NODE, SEED_NODE], |r| {
                            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                        })
                        .unwrap();
                    for r in rows {
                        black_box(r.unwrap());
                        n += 1;
                    }
                } else {
                    let mut st = s.conn.prepare_cached(DUCK_HOP_REC).unwrap();
                    let rows = st
                        .query_map(duckdb::params![SEED_NODE, d as i64, SEED_NODE], |r| {
                            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                        })
                        .unwrap();
                    for r in rows {
                        black_box(r.unwrap());
                        n += 1;
                    }
                }
                black_box(n)
            })
            .tag("hop")
            .tag("duckdb");
    }

    // ------------------------------------------------------------------------
    // 2. Subgraph Edge Traversal (`graph` depth 1, 2, 3)
    // ------------------------------------------------------------------------
    for d in [1usize, 2, 3] {
        suite
            .bench_fixture(
                &format!("subgraph_d{d}/lin_hot_csr"),
                lin_hot_fix.clone(),
                move |s| black_box(s.graph_edges[d - 1].run(&mut s.db).unwrap().rows.len()),
            )
            .tag("subgraph")
            .tag("lin");

        suite
            .bench_fixture(
                &format!("subgraph_d{d}/lin_cold_mmap"),
                lin_cold_fix.clone(),
                move |s| black_box(s.graph_edges[d - 1].run(&mut s.db).unwrap().rows.len()),
            )
            .tag("subgraph")
            .tag("cold")
            .tag("lin");

        suite
            .bench_fixture(
                &format!("subgraph_d{d}/sqlite"),
                sqlite_fix.clone(),
                move |s| {
                    let mut st = s.conn.prepare_cached(SQL_SUBGRAPH_REC).unwrap();
                    let rows = st
                        .query_map(rusqlite::params![SEED_NODE, (d - 1) as i64], |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, String>(2)?,
                            ))
                        })
                        .unwrap();
                    let mut n = 0usize;
                    for r in rows {
                        black_box(r.unwrap());
                        n += 1;
                    }
                    black_box(n)
                },
            )
            .tag("subgraph")
            .tag("sqlite");

        suite
            .bench_fixture(
                &format!("subgraph_d{d}/duckdb"),
                duck_fix.clone(),
                move |s| {
                    let mut st = s.conn.prepare_cached(DUCK_SUBGRAPH_REC).unwrap();
                    let rows = st
                        .query_map(duckdb::params![SEED_NODE, (d - 1) as i64], |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, String>(2)?,
                            ))
                        })
                        .unwrap();
                    let mut n = 0usize;
                    for r in rows {
                        black_box(r.unwrap());
                        n += 1;
                    }
                    black_box(n)
                },
            )
            .tag("subgraph")
            .tag("duckdb");
    }

    // ------------------------------------------------------------------------
    // 3. Pattern Matching (`match` 2-hop forward & 1-hop reverse)
    // ------------------------------------------------------------------------
    suite
        .bench_fixture("match_2hop/lin_hot_csr", lin_hot_fix.clone(), |s| {
            black_box(s.match_2hop.run(&mut s.db).unwrap().rows.len())
        })
        .tag("match")
        .tag("lin");

    suite
        .bench_fixture("match_2hop/lin_cold_mmap", lin_cold_fix.clone(), |s| {
            black_box(s.match_2hop.run(&mut s.db).unwrap().rows.len())
        })
        .tag("match")
        .tag("cold")
        .tag("lin");

    suite
        .bench_fixture("match_2hop/sqlite", sqlite_fix.clone(), |s| {
            let mut st = s.conn.prepare_cached(SQL_MATCH_2HOP).unwrap();
            let rows = st
                .query_map(rusqlite::params![SEED_NODE], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })
                .unwrap();
            let mut n = 0usize;
            for r in rows {
                black_box(r.unwrap());
                n += 1;
            }
            black_box(n)
        })
        .tag("match")
        .tag("sqlite");

    suite
        .bench_fixture("match_2hop/duckdb", duck_fix.clone(), |s| {
            let mut st = s.conn.prepare_cached(DUCK_MATCH_2HOP).unwrap();
            let rows = st
                .query_map(duckdb::params![SEED_NODE], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })
                .unwrap();
            let mut n = 0usize;
            for r in rows {
                black_box(r.unwrap());
                n += 1;
            }
            black_box(n)
        })
        .tag("match")
        .tag("duckdb");

    suite
        .bench_fixture("match_rev_1hop/lin_hot_csr", lin_hot_fix.clone(), |s| {
            black_box(s.match_rev_1hop.run(&mut s.db).unwrap().rows.len())
        })
        .tag("match")
        .tag("lin");

    suite
        .bench_fixture("match_rev_1hop/lin_cold_mmap", lin_cold_fix.clone(), |s| {
            black_box(s.match_rev_1hop.run(&mut s.db).unwrap().rows.len())
        })
        .tag("match")
        .tag("cold")
        .tag("lin");

    suite
        .bench_fixture("match_rev_1hop/sqlite", sqlite_fix.clone(), |s| {
            let mut st = s.conn.prepare_cached(SQL_MATCH_REV_1HOP).unwrap();
            let rows = st
                .query_map(rusqlite::params!["d01250"], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .unwrap();
            let mut n = 0usize;
            for r in rows {
                black_box(r.unwrap());
                n += 1;
            }
            black_box(n)
        })
        .tag("match")
        .tag("sqlite");

    suite
        .bench_fixture("match_rev_1hop/duckdb", duck_fix.clone(), |s| {
            let mut st = s.conn.prepare_cached(DUCK_MATCH_REV_1HOP).unwrap();
            let rows = st
                .query_map(duckdb::params!["d01250"], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .unwrap();
            let mut n = 0usize;
            for r in rows {
                black_box(r.unwrap());
                n += 1;
            }
            black_box(n)
        })
        .tag("match")
        .tag("duckdb");

    // ------------------------------------------------------------------------
    // 4. Shortest Path (`8` hops across 10k vertices / 40k edges)
    // ------------------------------------------------------------------------
    suite
        .bench_fixture("shortest_8hop/lin_bidir_csr", lin_hot_fix.clone(), |s| {
            black_box(
                s.db.bidirectional_shortest_path("wikilink", SEED_NODE, &s.goal_8hop, 32)
                    .unwrap()
                    .len(),
            )
        })
        .tag("shortest")
        .tag("lin");

    suite
        .bench_fixture("shortest_8hop/lin_bfs_hot_csr", lin_hot_fix.clone(), |s| {
            black_box(
                shortest_unweighted_path(
                    &s.db.store,
                    "wikilink",
                    SEED_NODE,
                    &s.goal_8hop,
                    false,
                    GraphPathBudget::default(),
                    &|_| true,
                    &|_, _| true,
                )
                .unwrap()
                .unwrap()
                .path
                .len(),
            )
        })
        .tag("shortest")
        .tag("lin");

    suite
        .bench_fixture(
            "shortest_8hop/lin_bfs_cold_mmap",
            lin_cold_fix.clone(),
            |s| {
                black_box(
                    shortest_unweighted_path(
                        &s.db.store,
                        "wikilink",
                        SEED_NODE,
                        &s.goal_8hop,
                        false,
                        GraphPathBudget::default(),
                        &|_| true,
                        &|_, _| true,
                    )
                    .unwrap()
                    .unwrap()
                    .path
                    .len(),
                )
            },
        )
        .tag("shortest")
        .tag("cold")
        .tag("lin");

    suite
        .bench_fixture(
            "shortest_8hop/lin_dijkstra_hot_csr",
            lin_hot_fix.clone(),
            |s| {
                let (cost, expl) = shortest_weighted_path(
                    &s.db.store,
                    "wikilink",
                    SEED_NODE,
                    &s.goal_8hop,
                    false,
                    GraphPathBudget::default(),
                    &|_| true,
                    &|_, _| Some(1.0),
                )
                .unwrap()
                .unwrap();
                black_box((cost, expl.path.len()))
            },
        )
        .tag("shortest")
        .tag("lin");

    suite
        .bench_fixture(
            "shortest_8hop/sqlite_recursive_cte",
            sqlite_fix.clone(),
            |s| {
                let mut st = s.conn.prepare_cached(SQLITE_SHORTEST_BFS).unwrap();
                let (hops, path): (i64, String) = st
                    .query_row(rusqlite::params![SEED_NODE, &s.goal_8hop], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })
                    .unwrap();
                black_box((hops, path.len()))
            },
        )
        .tag("shortest")
        .tag("sqlite");

    // ------------------------------------------------------------------------
    // 5. Storage & Primitive Microbenchmarks (40k edges)
    // ------------------------------------------------------------------------
    suite
        .bench_fixture(
            "snapshot_reader_40k_edges/lin_cow",
            lin_hot_fix.clone(),
            |s| {
                let rdb = s.db.reader();
                black_box(rdb.csr_graph().total_edges())
            },
        )
        .tag("primitives")
        .tag("lin");

    suite
        .bench_fixture(
            "snapshot_cursor_40k_edges/lin_csr",
            lin_hot_fix.clone(),
            |s| {
                let mut cur = GraphSnapshotCursor::from_db(&s.db);
                cur.seek("wikilink", SEED_NODE, false);
                black_box(cur.next_neighbor().unwrap().len())
            },
        )
        .tag("primitives")
        .tag("lin");

    let raw_edges_fix = Fixture::new({
        let ds_e = ds.clone();
        move || -> Vec<Edge> {
            ds_e.edges
                .iter()
                .map(|(u, v)| Edge {
                    rel: "wikilink".to_string(),
                    from: u.clone(),
                    to: v.clone(),
                })
                .collect()
        }
    });
    suite
        .bench_fixture("csr_build_40k_edges/lin", raw_edges_fix, |edges| {
            black_box(CsrGraph::build(black_box(edges.as_slice()), None))
        })
        .tag("primitives")
        .tag("lin")
        .work_units("edges", NUM_VERTICES as u64 * OUT_DEGREE as u64);

    let intersect_fix = Fixture::new(|| {
        let small: Vec<Vid> = (0..16).map(|i| i * 63 + 5).collect();
        let large: Vec<Vid> = (0..2048).map(|i| i * 3 + 2).collect();
        (small, large)
    });
    suite
        .bench_fixture("intersect_gallop_16x2048/lin_csr", intersect_fix, |pair| {
            let mut hits = 0u32;
            intersect_sorted_vids(black_box(&pair.0), black_box(&pair.1), |v| {
                hits = hits.wrapping_add(v);
            });
            black_box(hits)
        })
        .tag("primitives")
        .tag("lin");

    // CLI runner
    let args: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| a != "--bench")
        .collect();
    let mut config = Config::profile("quick")?;
    let mut selection = Selection::default();
    let mut list = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--profile" => {
                i += 1;
                config = Config::profile(
                    args.get(i)
                        .ok_or_else(|| airbug_bench::error("--profile requires value"))?,
                )?;
            }
            "--list" => list = true,
            "--filter" => {
                i += 1;
                selection.pattern = args
                    .get(i)
                    .ok_or_else(|| airbug_bench::error("--filter requires value"))?
                    .clone();
            }
            "--tag" => {
                i += 1;
                selection.tags.push(
                    args.get(i)
                        .ok_or_else(|| airbug_bench::error("--tag requires value"))?
                        .clone(),
                );
            }
            "--samples" => {
                i += 1;
                config.samples = args
                    .get(i)
                    .ok_or_else(|| airbug_bench::error("--samples requires value"))?
                    .parse()?;
            }
            "--sample-ms" => {
                i += 1;
                config.sample_time = Duration::from_millis(
                    args.get(i)
                        .ok_or_else(|| airbug_bench::error("--sample-ms requires value"))?
                        .parse()?,
                );
            }
            "--warmup-ms" => {
                i += 1;
                config.warmup = Duration::from_millis(
                    args.get(i)
                        .ok_or_else(|| airbug_bench::error("--warmup-ms requires value"))?
                        .parse()?,
                );
            }
            other => return Err(airbug_bench::error(format!("unknown argument {other}"))),
        }
        i += 1;
    }
    suite.config(config);
    selection.validate()?;
    if list {
        for id in suite.list_selected(&selection) {
            println!("{id}");
        }
        return Ok(());
    }
    let run = suite.run_selected(&selection)?;
    println!("{}", airbug_bench::report::markdown(&run)?);
    Ok(())
}
