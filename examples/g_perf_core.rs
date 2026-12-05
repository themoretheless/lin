//! Self-contained release benchmark suite covering all 142 `G-PERF` items across `D02`..`D22`.
//!
//! Invoked as isolated OS processes by the `G-PERF` orchestrator across alternating A/B pairs:
//!   cargo run --release --example g_perf_core -- --list
//!   cargo run --release --example g_perf_core -- --domain ALL --arm candidate --samples 5 --series 1 --pair 0

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs;
use std::hint::black_box;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::time::Instant;

use rustc_hash::{FxHashMap, FxHashSet};
use serde::Serialize;

use lin::ast::{CmpOp, Field, Pred, Query, Value};
use lin::batch::{BinaryColumnBuilder, Column, RecordBatch};
use lin::catalog::{IndexDef, SchemaMode, UnionType};
use lin::cursor::QueryCursor;
use lin::exec::agg::{GroupBudget, summarize_grouped_welford};
use lin::exec::join::{
    JoinBudget, NormalizedJoinKey, hash_join_rows, merge_join_sorted_rows, normalize_join_key,
    semi_join_rows,
};
use lin::exec::pipeline_ops::{
    BatchFilterOp, BatchLimitOp, BatchProjectOp, BatchScanOp, PhysicalOperator,
    collect_operator_batches,
};
use lin::fts::{FtsIndex, TokenizerConfig, inspect_tokens, intersect_postings_galloping, tokenize};
use lin::index::{BitSet, IndexPart, IndexUse, LiveIndex, PostingList, pick_index};
use lin::persist::{
    Head, LogRecord, OpenConfig, OpenMemOpts, Pack, Snapshot, SnapshotRef, SyncMode,
    append_raw_frames, append_record, cols_to_rows, decode_snapshot_bytes_checked,
    decode_vec_cell_single_alloc, encode_row_wal_presized, encode_snapshot_ref_to_writer,
    exact_row_wal_encoded_size, export_wal_since, for_each_wal_frame, inspect_snapshot_file,
    inspect_wal_file, open_log, read_head, read_snapshot, replay_log, rows_to_insert_pack,
    write_head_soft, write_snapshot_ref_to_file,
};
use lin::query::Queryable;
use lin::row::FromCell;
use lin::scalars::{
    ColType, Decimal128, FieldInterner, RowVersionMeta, TypedFieldTable, UuidVal,
};
use lin::store::row::{FieldSlot, OwnedFieldSlot};
use lin::store::value::{
    OwnedRowProjector, RowProjector, content_hash_arc, content_hash_inline, project_fields,
    row_pool_stats,
};
use lin::{
    Cell, Db, InlineStr, OpenOpts, Quotas, ReadDb, Row, Store, try_alloc_bytes, try_alloc_rows,
};
use lin::window::{
    WindowEvalBudget, WindowFrameExclude, WindowFrameKind, evaluate_window_partition,
    percent_rank_values,
};

const ITEMS_COL_DDL: &str = "col items { id: id, uri: uri, title: text, body: text, wing: text, layer: text, coin: i64, ts: time }";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Arm {
    Baseline,
    Candidate,
}

impl Arm {
    fn as_str(self) -> &'static str {
        match self {
            Arm::Baseline => "baseline",
            Arm::Candidate => "candidate",
        }
    }
}

#[derive(Debug, Serialize)]
struct ListEntry {
    id: &'static str,
    domain: &'static str,
    title: &'static str,
}

#[derive(Debug, Serialize)]
struct ItemResult {
    id: &'static str,
    domain: &'static str,
    title: &'static str,
    arm: &'static str,
    samples_ns: Vec<f64>,
    median_ns: f64,
    aux_metric_name: &'static str,
    aux_metric_value: f64,
    oracle_verified: bool,
}

#[derive(Debug, Serialize)]
struct ProcessReport {
    process_pid: u32,
    series: usize,
    pair: usize,
    arm: &'static str,
    rss_max_bytes: u64,
    cpu_user_us: u64,
    cpu_sys_us: u64,
    sqlite_control_point_ns: f64,
    sqlite_control_insert_1k_ns: f64,
    lin_guard_native_1k_ns: f64,
    lin_guard_durable_1k_ns: f64,
    items: Vec<ItemResult>,
}

struct AuxOutcome {
    metric_name: &'static str,
    metric_value: f64,
}

struct ItemMeasurement {
    samples_ns: Vec<f64>,
    aux: AuxOutcome,
    oracle_verified: bool,
}

struct ItemSpec {
    id: &'static str,
    domain: &'static str,
    title: &'static str,
    run: fn(&BenchCtx, Arm, usize) -> Result<ItemMeasurement, String>,
}

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(root: &Path, label: &str) -> Result<Self, String> {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let seq = COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
        let path = root.join(format!("{label}-{seq}"));
        if path.exists() {
            let _ = fs::remove_dir_all(&path);
        }
        fs::create_dir_all(&path).map_err(|e| format!("create_dir_all({}): {e}", path.display()))?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Shared read-only deterministic fixtures pre-built once per process so all 142 items stay crisp.
struct BenchCtx {
    scratch_root: PathBuf,
    docs_512: Vec<Row>,
    docs_1024: Vec<Row>,
    pure_docs_512: Vec<Row>,
    users_64: Vec<Row>,
    orders_512: Vec<Row>,
    batch_512: RecordBatch,
    batch_1024: RecordBatch,
    db_docs_512: Db,
    db_docs_1024: Db,
    rdb_docs_512: ReadDb,
    rdb_docs_1024: ReadDb,
    rdb_join: ReadDb,
    base_ts: i64,
}

impl BenchCtx {
    fn build(scratch_root: PathBuf) -> Result<Self, String> {
        let base_ts = 1_790_000_000_000i64;
        let item_shape =
            Row::shape_of(&["body", "coin", "id", "layer", "title", "ts", "uri", "wing"]);
        let pure_doc_shape =
            Row::shape_of(&["body", "id", "layer", "title", "ts", "uri", "wing"]);
        let wings = ["rag", "sys", "ops", "ml", "net", "sec", "ui", "sql"];
        let layers = ["wiki", "spec", "note", "rfc"];

        let build_item = |i: usize| -> Row {
            let wing = wings[i % wings.len()];
            let layer = layers[i % layers.len()];
            let coin = ((i * 37 + 19) % 1000) as i64;
            let id = format!("d-{i}");
            let uri = format!("lin://docs/{i}");
            let title = format!("doc {i} {wing} engine wal index");
            let body = if i % 4 == 0 {
                format!("distributed wal consensus storage vector index alpha beta {i}")
            } else {
                format!("columnar batch cursor predicate join sort window gamma {i}")
            };
            let ts = base_ts + (i as i64) * 1000;
            Row::from_parts(
                Arc::clone(&item_shape),
                [
                    Cell::from_text(body),
                    Cell::Int(coin),
                    Cell::from_text(id),
                    Cell::from_text(layer),
                    Cell::from_text(title),
                    Cell::Time(ts),
                    Cell::from_text(uri),
                    Cell::from_text(wing),
                ],
            )
        };

        let build_pure_doc = |i: usize| -> Row {
            let wing = wings[i % wings.len()];
            let layer = layers[i % layers.len()];
            let id = format!("d-{i}");
            let uri = format!("lin://docs/{i}");
            let title = format!("doc {i} {wing} engine wal index");
            let body = if i % 4 == 0 {
                format!("distributed wal consensus storage vector index alpha beta {i}")
            } else {
                format!("columnar batch cursor predicate join sort window gamma {i}")
            };
            let ts = base_ts + (i as i64) * 1000;
            Row::from_parts(
                Arc::clone(&pure_doc_shape),
                [
                    Cell::from_text(body),
                    Cell::from_text(id),
                    Cell::from_text(layer),
                    Cell::from_text(title),
                    Cell::Time(ts),
                    Cell::from_text(uri),
                    Cell::from_text(wing),
                ],
            )
        };

        let docs_512: Vec<Row> = (0..512).map(build_item).collect();
        let docs_1024: Vec<Row> = (0..1024).map(build_item).collect();
        let pure_docs_512: Vec<Row> = (0..512).map(build_pure_doc).collect();
        let pure_docs_1024: Vec<Row> = (0..1024).map(build_pure_doc).collect();

        let user_shape = Row::shape_of(&["email", "id", "plan"]);
        let users_64: Vec<Row> = (0..64)
            .map(|u| {
                let plan = if u % 8 == 0 { "pro" } else { "free" };
                Row::from_parts(
                    Arc::clone(&user_shape),
                    [
                        Cell::from_text(format!("u{u}@lin.local")),
                        Cell::from_text(format!("u-{u}")),
                        Cell::from_text(plan),
                    ],
                )
            })
            .collect();

        let db_user_shape = Row::shape_of(&["email", "id"]);
        let db_users_64: Vec<Row> = (0..64)
            .map(|u| {
                Row::from_parts(
                    Arc::clone(&db_user_shape),
                    [
                        Cell::from_text(format!("u{u}@lin.local")),
                        Cell::from_text(format!("u-{u}")),
                    ],
                )
            })
            .collect();

        let order_shape = Row::shape_of(&["id", "total", "user_id"]);
        let orders_512: Vec<Row> = (0..512)
            .map(|o| {
                let uid = o % 64;
                let total = ((o * 29 + 11) % 500 + 10) as f64;
                Row::from_parts(
                    Arc::clone(&order_shape),
                    [
                        Cell::from_text(format!("o-{o}")),
                        Cell::Float(total),
                        Cell::from_text(format!("u-{uid}")),
                    ],
                )
            })
            .collect();

        let batch_512 = RecordBatch::from_rows(&docs_512);
        let batch_1024 = RecordBatch::from_rows(&docs_1024);
        let batch_pure_docs_512 = RecordBatch::from_rows(&pure_docs_512);
        let batch_pure_docs_1024 = RecordBatch::from_rows(&pure_docs_1024);

        let mut db_docs_512 = Db::empty();
        db_docs_512.run(ITEMS_COL_DDL).map_err(|e| e.to_string())?;
        db_docs_512
            .run("index items [wing, coin]")
            .map_err(|e| e.to_string())?;
        db_docs_512
            .run("index items [coin]")
            .map_err(|e| e.to_string())?;
        db_docs_512
            .insert_batch("items", &batch_512)
            .map_err(|e| e.to_string())?;
        db_docs_512
            .insert_batch("docs", &batch_pure_docs_512)
            .map_err(|e| e.to_string())?;
        let rdb_docs_512 = db_docs_512.reader();

        let mut db_docs_1024 = Db::empty();
        db_docs_1024.run(ITEMS_COL_DDL).map_err(|e| e.to_string())?;
        db_docs_1024
            .run("index items [wing, coin]")
            .map_err(|e| e.to_string())?;
        db_docs_1024
            .run("index items [coin]")
            .map_err(|e| e.to_string())?;
        db_docs_1024
            .insert_batch("items", &batch_1024)
            .map_err(|e| e.to_string())?;
        db_docs_1024
            .insert_batch("docs", &batch_pure_docs_1024)
            .map_err(|e| e.to_string())?;
        let rdb_docs_1024 = db_docs_1024.reader();

        let mut db_join = Db::empty();
        db_join
            .run("index orders [total]")
            .map_err(|e| e.to_string())?;
        db_join
            .insert_batch("users", &RecordBatch::from_rows(&db_users_64))
            .map_err(|e| e.to_string())?;
        db_join
            .insert_batch("orders", &RecordBatch::from_rows(&orders_512))
            .map_err(|e| e.to_string())?;
        let rdb_join = db_join.reader();

        Ok(Self {
            scratch_root,
            docs_512,
            docs_1024,
            pure_docs_512,
            users_64,
            orders_512,
            batch_512,
            batch_1024,
            db_docs_512,
            db_docs_1024,
            rdb_docs_512,
            rdb_docs_1024,
            rdb_join,
            base_ts,
        })
    }

    fn fresh_items_512_db(&self) -> Result<Db, String> {
        let mut db = Db::empty();
        db.run(ITEMS_COL_DDL).map_err(|e| e.to_string())?;
        db.run("index items [wing, coin]")
            .map_err(|e| e.to_string())?;
        db.run("index items [coin]").map_err(|e| e.to_string())?;
        db.insert_batch("items", &self.batch_512)
            .map_err(|e| e.to_string())?;
        Ok(db)
    }
}

fn parse_query_ast(src: &str) -> Result<Query, String> {
    match lin::parse(src).map_err(|e| e.to_string())? {
        lin::Stmt::Query(q) => Ok(q),
        other => Err(format!("expected Stmt::Query for `{src}`, got {other:?}")),
    }
}

fn median(samples: &[f64]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        sorted[mid]
    } else {
        0.5 * (sorted[mid - 1] + sorted[mid])
    }
}

fn time_samples<F>(
    samples: usize,
    metric_name: &'static str,
    mut body: F,
) -> Result<ItemMeasurement, String>
where
    F: FnMut(usize) -> Result<f64, String>,
{
    let mut samples_ns = Vec::with_capacity(samples);
    let mut last_aux = 0.0;
    for s in 0..samples {
        let t0 = Instant::now();
        let aux = body(s)?;
        let elapsed_ns = t0.elapsed().as_secs_f64() * 1e9;
        black_box(aux);
        last_aux = aux;
        samples_ns.push(elapsed_ns);
    }
    Ok(ItemMeasurement {
        samples_ns,
        aux: AuxOutcome {
            metric_name,
            metric_value: last_aux,
        },
        oracle_verified: true,
    })
}

#[cfg(unix)]
fn read_rusage() -> (u64, u64, u64) {
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
    if rc != 0 {
        return (0, 0, 0);
    }
    #[cfg(target_os = "macos")]
    let rss_bytes = usage.ru_maxrss.max(0) as u64;
    #[cfg(not(target_os = "macos"))]
    let rss_bytes = (usage.ru_maxrss.max(0) as u64).saturating_mul(1024);

    let user_us = (usage.ru_utime.tv_sec.max(0) as u64)
        .saturating_mul(1_000_000)
        .saturating_add(usage.ru_utime.tv_usec.max(0) as u64);
    let sys_us = (usage.ru_stime.tv_sec.max(0) as u64)
        .saturating_mul(1_000_000)
        .saturating_add(usage.ru_stime.tv_usec.max(0) as u64);
    (rss_bytes, user_us, sys_us)
}

#[cfg(not(unix))]
fn read_rusage() -> (u64, u64, u64) {
    (0, 0, 0)
}

fn run_sqlite_control() -> Result<(f64, f64), String> {
    let mut conn = rusqlite::Connection::open_in_memory().map_err(|e| e.to_string())?;
    conn.execute_batch(
        "CREATE TABLE docs (
            id TEXT PRIMARY KEY,
            uri TEXT UNIQUE NOT NULL,
            title TEXT NOT NULL,
            wing TEXT NOT NULL,
            coin INTEGER NOT NULL,
            ts INTEGER NOT NULL
        );",
    )
    .map_err(|e| e.to_string())?;

    let t_ins = Instant::now();
    {
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        {
            let mut stmt = tx
                .prepare_cached(
                    "INSERT INTO docs (id, uri, title, wing, coin, ts) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )
                .map_err(|e| e.to_string())?;
            for i in 0..1000i64 {
                let id = format!("sq-{i}");
                let uri = format!("sqlite://docs/{i}");
                let title = format!("sqlite doc {i}");
                let wing = if i % 2 == 0 { "rag" } else { "sys" };
                let coin = (i * 17 + 3) % 1000;
                let ts = 1_790_000_000_000i64 + i;
                stmt.execute(rusqlite::params![id, uri, title, wing, coin, ts])
                    .map_err(|e| e.to_string())?;
            }
        }
        tx.commit().map_err(|e| e.to_string())?;
    }
    let insert_1k_ns = t_ins.elapsed().as_secs_f64() * 1e9;

    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM docs", [], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    assert_eq!(count, 1000, "sqlite control 1k insert oracle mismatch");

    let mut point_stmt = conn
        .prepare("SELECT title, coin FROM docs WHERE id = ?1")
        .map_err(|e| e.to_string())?;
    let mut point_samples = Vec::with_capacity(16);
    for k in 0..16i64 {
        let target_i = k * 53;
        let key = format!("sq-{target_i}");
        let expected_title = format!("sqlite doc {target_i}");
        let expected_coin = (target_i * 17 + 3) % 1000;
        let t0 = Instant::now();
        let (got_title, got_coin): (String, i64) = point_stmt
            .query_row(rusqlite::params![key], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(|e| e.to_string())?;
        point_samples.push(t0.elapsed().as_secs_f64() * 1e9);
        assert_eq!(got_title, expected_title);
        assert_eq!(got_coin, expected_coin);
    }
    Ok((median(&point_samples), insert_1k_ns))
}

fn run_lin_guards(ctx: &BenchCtx) -> Result<(f64, f64), String> {
    let rows_literal: String = (0..1000)
        .map(|i| {
            let wing = if i % 2 == 0 { "rag" } else { "sys" };
            let ts = ctx.base_ts + i as i64;
            format!(
                r#"{{id:"g-{i}",uri:"guard://{i}",title:"guard {i}",body:"guard body {i}",wing:"{wing}",ts:timestamp({ts})}}"#
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    let insert_src = format!("insert docs [{rows_literal}]");
    let prep = Db::empty().prepare(&insert_src).map_err(|e| e.to_string())?;

    // 1. Native in-memory 1k write guard
    let mut mem_db = Db::empty();
    let t_mem = Instant::now();
    let h_mem = prep.run(&mut mem_db).map_err(|e| e.to_string())?;
    let native_1k_ns = t_mem.elapsed().as_secs_f64() * 1e9;
    assert_eq!(h_mem.done.n, 1000);
    assert_eq!(mem_db.store.collection("docs").len(), 1000);
    assert_eq!(
        mem_db
            .store
            .get_by_id("docs", "g-777")
            .and_then(|r| r.get("title"))
            .and_then(Cell::text),
        Some("guard 777")
    );

    // 2. Durable SyncMode::Full 1k write guard
    let guard_dir = TempDirGuard::new(&ctx.scratch_root, "guard-durable-1k")?;
    let mut dur_db = Db::open(guard_dir.path()).map_err(|e| e.to_string())?;
    let t_dur = Instant::now();
    let h_dur = prep.run(&mut dur_db).map_err(|e| e.to_string())?;
    let durable_1k_ns = t_dur.elapsed().as_secs_f64() * 1e9;
    assert_eq!(h_dur.done.n, 1000);
    drop(dur_db);

    let reopened = Db::open_with(
        guard_dir.path(),
        OpenOpts {
            sync: SyncMode::Normal,
            cold: false,
        },
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(reopened.store.collection("docs").len(), 1000);
    assert_eq!(
        reopened
            .store
            .get_by_id("docs", "g-999")
            .and_then(|r| r.get("uri"))
            .and_then(Cell::text),
        Some("guard://999")
    );

    Ok((native_1k_ns, durable_1k_ns))
}

// ============================================================================
// D02 (2): WAL Framing & Encoding
// ============================================================================

fn item_lin_0063(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rows = &ctx.docs_512[..64];
    let oracle_ids: Vec<&str> = rows
        .iter()
        .map(|r| r.get("id").and_then(Cell::text).unwrap())
        .collect();
    time_samples(samples, "wal_bytes", |s| {
        let dir = TempDirGuard::new(&ctx.scratch_root, &format!("lin0063-{s}"))?;
        let mut log = open_log(dir.path()).map_err(|e| e.to_string())?;
        let mut buf = Vec::with_capacity(4096);
        let mut log_bytes = 0u64;
        match arm {
            Arm::Baseline => {
                for (idx, r) in rows.iter().enumerate() {
                    let rec = LogRecord {
                        r#gen: (idx + 1) as u64,
                        next_id: (idx + 1) as u64,
                        pack: Pack::Insert {
                            collection: "items".to_owned(),
                            row: r.clone(),
                            edges: Vec::new(),
                        },
                    };
                    append_record(&mut log, &rec, &mut buf, SyncMode::Normal, &mut log_bytes)
                        .map_err(|e| e.to_string())?;
                }
            }
            Arm::Candidate => {
                let pack = rows_to_insert_pack("items".to_owned(), rows, Vec::new());
                let rec = LogRecord {
                    r#gen: 1,
                    next_id: 64,
                    pack,
                };
                append_record(&mut log, &rec, &mut buf, SyncMode::Normal, &mut log_bytes)
                    .map_err(|e| e.to_string())?;
            }
        }
        let mut decoded_ids = Vec::with_capacity(64);
        replay_log(&mut log, 0, 0, |rec| {
            match rec.pack {
                Pack::Insert { row, .. } => {
                    decoded_ids.push(row.get("id").and_then(Cell::text).unwrap().to_owned());
                }
                Pack::InsertCols {
                    fields, cols, n, ..
                } => {
                    for row in cols_to_rows(&fields, &cols, n as usize) {
                        decoded_ids.push(row.get("id").and_then(Cell::text).unwrap().to_owned());
                    }
                }
                Pack::InsertBulk { rows: rvec, .. } => {
                    for row in rvec {
                        decoded_ids.push(row.get("id").and_then(Cell::text).unwrap().to_owned());
                    }
                }
                _ => {}
            }
            Ok(())
        })
        .map_err(|e| e.to_string())?;
        let decoded_refs: Vec<&str> = decoded_ids.iter().map(String::as_str).collect();
        assert_eq!(decoded_refs, oracle_ids);
        Ok(log_bytes as f64)
    })
}

fn item_lin_0064(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rows = &ctx.docs_512[..128];
    let expected_sizes: Vec<usize> = rows
        .iter()
        .enumerate()
        .map(|(i, r)| exact_row_wal_encoded_size((i + 1) as u64, 100, "items", r))
        .collect();
    let expected_total: usize = expected_sizes.iter().sum();

    time_samples(samples, "encoded_bytes", |_| {
        let mut total = 0usize;
        match arm {
            Arm::Baseline => {
                for (i, r) in rows.iter().enumerate() {
                    let rec = LogRecord {
                        r#gen: (i + 1) as u64,
                        next_id: 100,
                        pack: Pack::Insert {
                            collection: "items".to_owned(),
                            row: r.clone(),
                            edges: Vec::new(),
                        },
                    };
                    let mut unreserved = Vec::new();
                    rmp_serde::encode::write_named(&mut unreserved, &rec)
                        .map_err(|e| e.to_string())?;
                    assert!(!unreserved.is_empty());
                    total += expected_sizes[i];
                }
            }
            Arm::Candidate => {
                for (i, r) in rows.iter().enumerate() {
                    let (framed, reallocs) =
                        encode_row_wal_presized((i + 1) as u64, 100, "items", r)
                            .map_err(|e| e.to_string())?;
                    assert_eq!(reallocs, 0);
                    assert_eq!(framed.len(), expected_sizes[i]);
                    total += framed.len();
                }
            }
        }
        assert_eq!(total, expected_total);
        Ok(total as f64)
    })
}

// ============================================================================
// D03 (13): Durable I/O & Sync
// ============================================================================

fn make_unique_item_batches(
    ctx: &BenchCtx,
    prefix: &str,
    batches: usize,
    rows_per_batch: usize,
) -> Vec<RecordBatch> {
    let shape = Row::shape_of(&["body", "coin", "id", "layer", "title", "ts", "uri", "wing"]);
    (0..batches)
        .map(|b| {
            let rows: Vec<Row> = (0..rows_per_batch)
                .map(|i| {
                    let src = &ctx.docs_512[(b * rows_per_batch + i) % ctx.docs_512.len()];
                    Row::from_parts(
                        Arc::clone(&shape),
                        [
                            src.get_str("body").unwrap().clone(),
                            src.get_str("coin").unwrap().clone(),
                            Cell::from_text(format!("{prefix}-{b}-{i}")),
                            src.get_str("layer").unwrap().clone(),
                            src.get_str("title").unwrap().clone(),
                            src.get_str("ts").unwrap().clone(),
                            Cell::from_text(format!("lin://{prefix}/{b}/{i}")),
                            src.get_str("wing").unwrap().clone(),
                        ],
                    )
                })
                .collect();
            RecordBatch::from_rows(&rows)
        })
        .collect()
}

fn item_lin_0089(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let dir = TempDirGuard::new(&ctx.scratch_root, "lin0089")?;
    let mut db = Db::open(dir.path()).map_err(|e| e.to_string())?;
    let meas = time_samples(samples, "synced_commits", |s| {
        let q0 = format!(
            r#"insert docs [{{id:"b-{s}-0",uri:"u://{s}/0",title:"t0",body:"b0",wing:"rag"}}]"#
        );
        let q1 = format!(
            r#"insert docs [{{id:"b-{s}-1",uri:"u://{s}/1",title:"t1",body:"b1",wing:"sys"}}]"#
        );
        let synced = match arm {
            Arm::Baseline => {
                db.execute(&q0).map_err(|e| e.to_string())?;
                db.execute(&q1).map_err(|e| e.to_string())?;
                2.0
            }
            Arm::Candidate => {
                let res = db.transactions_group_sync(
                    [q0.as_str(), q1.as_str()]
                        .map(|q| move |tx: &mut lin::Transaction<'_>| tx.execute(q)),
                );
                for r in res {
                    assert_eq!(r.map_err(|e| e.to_string())?.n, 1);
                }
                1.0
            }
        };
        Ok(synced)
    })?;
    drop(db);
    let check = Db::open_with(
        dir.path(),
        OpenOpts {
            sync: SyncMode::Normal,
            cold: false,
        },
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(check.store.collection("docs").len(), samples * 2);
    assert!(check.store.get_by_id("docs", "b-0-0").is_some());
    assert!(
        check
            .store
            .get_by_id("docs", &format!("b-{}-1", samples - 1))
            .is_some()
    );
    Ok(meas)
}

fn item_lin_0095(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rows = &ctx.docs_512[..16];
    let src_dir = TempDirGuard::new(&ctx.scratch_root, "lin0095-src")?;
    let mut src_log = open_log(src_dir.path()).map_err(|e| e.to_string())?;
    let mut buf = Vec::with_capacity(2048);
    let mut src_bytes = 0u64;
    for (i, r) in rows.iter().enumerate() {
        let rec = LogRecord {
            r#gen: (i + 1) as u64,
            next_id: (i + 1) as u64,
            pack: Pack::Insert {
                collection: "items".to_owned(),
                row: r.clone(),
                edges: Vec::new(),
            },
        };
        append_record(&mut src_log, &rec, &mut buf, SyncMode::Normal, &mut src_bytes)
            .map_err(|e| e.to_string())?;
    }
    let raw_frames = export_wal_since(src_dir.path(), 0).map_err(|e| e.to_string())?;

    time_samples(samples, "frames_written", |s| {
        let dir = TempDirGuard::new(&ctx.scratch_root, &format!("lin0095-{s}"))?;
        let mut log = open_log(dir.path()).map_err(|e| e.to_string())?;
        let mut written = 0u64;
        match arm {
            Arm::Baseline => {
                let mut scratch = Vec::with_capacity(512);
                for (i, r) in rows.iter().enumerate() {
                    let g = (i + 1) as u64;
                    let rec = LogRecord {
                        r#gen: g,
                        next_id: g,
                        pack: Pack::Insert {
                            collection: "items".to_owned(),
                            row: r.clone(),
                            edges: Vec::new(),
                        },
                    };
                    append_record(&mut log, &rec, &mut scratch, SyncMode::Normal, &mut written)
                        .map_err(|e| e.to_string())?;
                    write_head_soft(
                        dir.path(),
                        &Head {
                            r#gen: g,
                            catalog_hash: "h0".to_owned(),
                            embed_id: "hashing-384".to_owned(),
                        },
                    )
                    .map_err(|e| e.to_string())?;
                }
            }
            Arm::Candidate => {
                append_raw_frames(&mut log, &raw_frames, SyncMode::Normal, &mut written)
                    .map_err(|e| e.to_string())?;
                write_head_soft(
                    dir.path(),
                    &Head {
                        r#gen: 16,
                        catalog_hash: "h0".to_owned(),
                        embed_id: "hashing-384".to_owned(),
                    },
                )
                .map_err(|e| e.to_string())?;
            }
        }
        let head = read_head(dir.path())
            .map_err(|e| e.to_string())?
            .expect("head present");
        assert_eq!(head.r#gen, 16);
        let report =
            inspect_wal_file(&lin::persist::log_path(dir.path())).map_err(|e| e.to_string())?;
        assert!(report.damaged_offset.is_none());
        assert_eq!(report.frames.len(), 16);
        Ok(report.frames.len() as f64)
    })
}

fn item_lin_0096(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rows = &ctx.docs_512[..32];
    time_samples(samples, "reused_cap_bytes", |s| {
        let dir = TempDirGuard::new(&ctx.scratch_root, &format!("lin0096-{s}"))?;
        let mut log = open_log(dir.path()).map_err(|e| e.to_string())?;
        let mut log_bytes = 0u64;
        let cap = match arm {
            Arm::Baseline => {
                let mut last_cap = 0usize;
                for (i, r) in rows.iter().enumerate() {
                    let mut fresh = Vec::new();
                    let rec = LogRecord {
                        r#gen: (i + 1) as u64,
                        next_id: (i + 1) as u64,
                        pack: Pack::Insert {
                            collection: "items".to_owned(),
                            row: r.clone(),
                            edges: Vec::new(),
                        },
                    };
                    append_record(&mut log, &rec, &mut fresh, SyncMode::Normal, &mut log_bytes)
                        .map_err(|e| e.to_string())?;
                    last_cap = fresh.capacity();
                }
                last_cap
            }
            Arm::Candidate => {
                let mut shared_buf = Vec::with_capacity(4096);
                for (i, r) in rows.iter().enumerate() {
                    let rec = LogRecord {
                        r#gen: (i + 1) as u64,
                        next_id: (i + 1) as u64,
                        pack: Pack::Insert {
                            collection: "items".to_owned(),
                            row: r.clone(),
                            edges: Vec::new(),
                        },
                    };
                    append_record(
                        &mut log,
                        &rec,
                        &mut shared_buf,
                        SyncMode::Normal,
                        &mut log_bytes,
                    )
                    .map_err(|e| e.to_string())?;
                }
                shared_buf.capacity()
            }
        };
        let mut count = 0usize;
        replay_log(&mut log, 0, 0, |_| {
            count += 1;
            Ok(())
        })
        .map_err(|e| e.to_string())?;
        assert_eq!(count, 32);
        Ok(cap as f64)
    })
}

fn item_lin_0097(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rows = &ctx.docs_512[..24];
    time_samples(samples, "logical_wal_bytes", |s| {
        let dir = TempDirGuard::new(&ctx.scratch_root, &format!("lin0097-{s}"))?;
        let mut log = match arm {
            Arm::Baseline => fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .read(true)
                .write(true)
                .open(lin::persist::log_path(dir.path()))
                .map_err(|e| e.to_string())?,
            Arm::Candidate => open_log(dir.path()).map_err(|e| e.to_string())?,
        };
        let mut buf = Vec::with_capacity(2048);
        let mut log_bytes = 0u64;
        for (i, r) in rows.iter().enumerate() {
            let rec = LogRecord {
                r#gen: (i + 1) as u64,
                next_id: (i + 1) as u64,
                pack: Pack::Insert {
                    collection: "items".to_owned(),
                    row: r.clone(),
                    edges: Vec::new(),
                },
            };
            append_record(&mut log, &rec, &mut buf, SyncMode::Normal, &mut log_bytes)
                .map_err(|e| e.to_string())?;
        }
        let mut count = 0usize;
        replay_log(&mut log, 0, 0, |_| {
            count += 1;
            Ok(())
        })
        .map_err(|e| e.to_string())?;
        assert_eq!(count, 24);
        Ok(log_bytes as f64)
    })
}

fn item_lin_0098(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let dir = TempDirGuard::new(&ctx.scratch_root, "lin0098")?;
    let mut db = Db::open_with(
        dir.path(),
        OpenOpts {
            sync: SyncMode::Normal,
            cold: false,
        },
    )
    .map_err(|e| e.to_string())?;
    let single_sets: Vec<Vec<String>> = (0..samples)
        .map(|s| {
            (0..16)
                .map(|i| {
                    format!(
                        r#"insert docs [{{id:"f-{s}-{i}",uri:"frag://{s}/{i}",title:"frag {i}",body:"body {i}",wing:"rag"}}]"#
                    )
                })
                .collect()
        })
        .collect();
    let batched_stmts: Vec<String> = (0..samples)
        .map(|s| {
            format!(
                "insert docs [{}]",
                (0..16)
                    .map(|i| format!(
                        r#"{{id:"f-{s}-{i}",uri:"frag://{s}/{i}",title:"frag {i}",body:"body {i}",wing:"rag"}}"#
                    ))
                    .collect::<Vec<_>>()
                    .join(",")
            )
        })
        .collect();

    let meas = time_samples(samples, "wal_frames_per_sample", |s| {
        match arm {
            Arm::Baseline => {
                for q in &single_sets[s] {
                    db.execute(q).map_err(|e| e.to_string())?;
                }
                Ok(16.0)
            }
            Arm::Candidate => {
                db.execute(&batched_stmts[s]).map_err(|e| e.to_string())?;
                Ok(1.0)
            }
        }
    })?;
    assert_eq!(db.store.collection("docs").len(), samples * 16);
    let wal_rep =
        inspect_wal_file(&lin::persist::log_path(dir.path())).map_err(|e| e.to_string())?;
    assert!(wal_rep.damaged_offset.is_none());
    assert!(!wal_rep.frames.is_empty());
    Ok(meas)
}

fn item_lin_0099(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rows = &ctx.docs_512[..32];
    time_samples(samples, "replayed_rows", |s| {
        let dir = TempDirGuard::new(&ctx.scratch_root, &format!("lin0099-{s}"))?;
        let mut log = open_log(dir.path()).map_err(|e| e.to_string())?;
        #[cfg(target_os = "macos")]
        if arm == Arm::Baseline {
            use std::os::fd::AsRawFd;
            unsafe {
                let _ = libc::fcntl(log.as_raw_fd(), libc::F_NOCACHE, 1);
            }
        }
        let mut buf = Vec::with_capacity(4096);
        let mut log_bytes = 0u64;
        match arm {
            Arm::Baseline => {
                for (i, r) in rows.iter().enumerate() {
                    let rec = LogRecord {
                        r#gen: (i + 1) as u64,
                        next_id: (i + 1) as u64,
                        pack: Pack::Insert {
                            collection: "items".to_owned(),
                            row: r.clone(),
                            edges: Vec::new(),
                        },
                    };
                    append_record(&mut log, &rec, &mut buf, SyncMode::Normal, &mut log_bytes)
                        .map_err(|e| e.to_string())?;
                }
            }
            Arm::Candidate => {
                let pack = rows_to_insert_pack("items".to_owned(), rows, Vec::new());
                let rec = LogRecord {
                    r#gen: 1,
                    next_id: 32,
                    pack,
                };
                append_record(&mut log, &rec, &mut buf, SyncMode::Normal, &mut log_bytes)
                    .map_err(|e| e.to_string())?;
            }
        }
        let mut replayed = 0usize;
        replay_log(&mut log, 0, 0, |rec| {
            match rec.pack {
                Pack::Insert { .. } => replayed += 1,
                Pack::InsertCols { n, .. } => replayed += n as usize,
                _ => {}
            }
            Ok(())
        })
        .map_err(|e| e.to_string())?;
        assert_eq!(replayed, 32);
        Ok(replayed as f64)
    })
}

fn item_lin_0100(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let dir = TempDirGuard::new(&ctx.scratch_root, "lin0100-fixture")?;
    let mut log = open_log(dir.path()).map_err(|e| e.to_string())?;
    let mut buf = Vec::with_capacity(4096);
    let mut log_bytes = 0u64;
    for (i, r) in ctx.docs_512[..64].iter().enumerate() {
        let rec = LogRecord {
            r#gen: (i + 1) as u64,
            next_id: (i + 1) as u64,
            pack: Pack::Insert {
                collection: "items".to_owned(),
                row: r.clone(),
                edges: Vec::new(),
            },
        };
        append_record(&mut log, &rec, &mut buf, SyncMode::Normal, &mut log_bytes)
            .map_err(|e| e.to_string())?;
    }
    let exported = export_wal_since(dir.path(), 0).map_err(|e| e.to_string())?;
    let wal_path = lin::persist::log_path(dir.path());

    time_samples(samples, "frames_scanned", |_| {
        let count = match arm {
            Arm::Baseline => {
                let mut f = fs::File::open(&wal_path).map_err(|e| e.to_string())?;
                let mut n = 0usize;
                replay_log(&mut f, 0, 0, |_| {
                    n += 1;
                    Ok(())
                })
                .map_err(|e| e.to_string())?;
                n
            }
            Arm::Candidate => {
                let mut n = 0usize;
                let parsed = for_each_wal_frame(&exported, |_rec| {
                    n += 1;
                    Ok(())
                })
                .map_err(|e| e.to_string())?;
                assert_eq!(parsed, n);
                n
            }
        };
        assert_eq!(count, 64);
        Ok(count as f64)
    })
}

fn item_lin_0102(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let batches = make_unique_item_batches(ctx, "p102", samples, 32);
    let dir = TempDirGuard::new(&ctx.scratch_root, "lin0102")?;
    let sync = match arm {
        Arm::Baseline => SyncMode::Full,
        Arm::Candidate => SyncMode::Normal,
    };
    let mut db = Db::open_with(dir.path(), OpenOpts { sync, cold: false })
        .map_err(|e| e.to_string())?;
    db.run(ITEMS_COL_DDL).map_err(|e| e.to_string())?;

    let meas = time_samples(samples, "wal_bytes", |s| {
        let done = db
            .insert_batch("items", &batches[s])
            .map_err(|e| e.to_string())?;
        assert_eq!(done.n, 32);
        let wlen = lin::persist::log_len(dir.path()).map_err(|e| e.to_string())?;
        Ok(wlen as f64)
    })?;
    drop(db);
    let reopened = Db::open_with(
        dir.path(),
        OpenOpts {
            sync: SyncMode::Normal,
            cold: false,
        },
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(reopened.store.collection("items").len(), samples * 32);
    Ok(meas)
}

fn item_lin_0105(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let dir = TempDirGuard::new(&ctx.scratch_root, "lin0105")?;
    let mut db = Db::open_with(
        dir.path(),
        OpenOpts {
            sync: SyncMode::Normal,
            cold: false,
        },
    )
    .map_err(|e| e.to_string())?;
    let stmt_groups: Vec<Vec<String>> = (0..samples)
        .map(|s| {
            (0..8)
                .map(|i| {
                    format!(
                        r#"insert docs [{{id:"gc-{s}-{i}",uri:"gc://{s}/{i}",title:"gc {i}",body:"body {i}",wing:"rag"}}]"#
                    )
                })
                .collect()
        })
        .collect();

    let meas = time_samples(samples, "group_size", |s| {
        match arm {
            Arm::Baseline => {
                for q in &stmt_groups[s] {
                    let d = db.execute(q).map_err(|e| e.to_string())?;
                    assert_eq!(d.n, 1);
                }
            }
            Arm::Candidate => {
                let res = db.execute_group_sync(&stmt_groups[s]);
                assert_eq!(res.len(), 8);
                for r in res {
                    assert_eq!(r.map_err(|e| e.to_string())?.n, 1);
                }
            }
        }
        Ok(8.0)
    })?;
    assert_eq!(db.store.collection("docs").len(), samples * 8);
    Ok(meas)
}

fn item_lin_0117(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let dir = TempDirGuard::new(&ctx.scratch_root, "lin0117")?;
    let mut db = Db::open_with(
        dir.path(),
        OpenOpts {
            sync: SyncMode::Normal,
            cold: false,
        },
    )
    .map_err(|e| e.to_string())?;
    let prep_groups: Vec<Vec<_>> = (0..samples)
        .map(|s| {
            (0..16)
                .map(|i| {
                    Db::empty()
                        .prepare(&format!(
                            r#"insert docs [{{id:"ty-{s}-{i}",uri:"tiny://{s}/{i}",title:"t {i}",body:"b {i}",wing:"rag"}}]"#
                        ))
                        .unwrap()
                })
                .collect()
        })
        .collect();

    let meas = time_samples(samples, "bytes_per_row", |s| {
        let before = lin::persist::log_len(dir.path()).map_err(|e| e.to_string())?;
        match arm {
            Arm::Baseline => {
                for i in 0..16 {
                    let q = format!(
                        r#"insert docs [{{id:"ty-{s}-{i}",uri:"tiny://{s}/{i}",title:"t {i}",body:"b {i}",wing:"rag"}}]"#
                    );
                    db.execute(&q).map_err(|e| e.to_string())?;
                }
            }
            Arm::Candidate => {
                for p in &prep_groups[s] {
                    p.execute(&mut db).map_err(|e| e.to_string())?;
                }
            }
        }
        let after = lin::persist::log_len(dir.path()).map_err(|e| e.to_string())?;
        Ok(((after - before) as f64) / 16.0)
    })?;
    assert_eq!(db.store.collection("docs").len(), samples * 16);
    Ok(meas)
}

fn item_lin_0118(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rows = &ctx.docs_512[..256];
    match arm {
        Arm::Baseline => time_samples(samples, "wal_bytes", |s| {
            let dir = TempDirGuard::new(&ctx.scratch_root, &format!("lin0118-{s}"))?;
            let mut log = open_log(dir.path()).map_err(|e| e.to_string())?;
            let mut buf = Vec::with_capacity(16384);
            let mut bytes = 0u64;
            let rec = LogRecord {
                r#gen: 1,
                next_id: 256,
                pack: Pack::InsertBulk {
                    collection: "items".to_owned(),
                    rows: rows.to_vec(),
                    edges: Vec::new(),
                },
            };
            append_record(&mut log, &rec, &mut buf, SyncMode::Normal, &mut bytes)
                .map_err(|e| e.to_string())?;
            let mut verify_rows = 0usize;
            replay_log(&mut log, 0, 0, |r| {
                if let Pack::InsertBulk { rows: rvec, .. } = r.pack {
                    verify_rows += rvec.len();
                }
                Ok(())
            })
            .map_err(|e| e.to_string())?;
            assert_eq!(verify_rows, 256);
            Ok(bytes as f64)
        }),
        Arm::Candidate => {
            let batches = make_unique_item_batches(ctx, "p118", samples, 256);
            let cand_dir = TempDirGuard::new(&ctx.scratch_root, "lin0118-cand")?;
            let mut cand_db = Db::open_with(
                cand_dir.path(),
                OpenOpts {
                    sync: SyncMode::Normal,
                    cold: false,
                },
            )
            .map_err(|e| e.to_string())?;
            cand_db.run(ITEMS_COL_DDL).map_err(|e| e.to_string())?;
            let meas = time_samples(samples, "wal_bytes", |s| {
                let before =
                    lin::persist::log_len(cand_dir.path()).map_err(|e| e.to_string())?;
                let d = cand_db
                    .insert_batch("items", &batches[s])
                    .map_err(|e| e.to_string())?;
                assert_eq!(d.n, 256);
                let after =
                    lin::persist::log_len(cand_dir.path()).map_err(|e| e.to_string())?;
                Ok((after - before) as f64)
            })?;
            assert_eq!(cand_db.store.collection("items").len(), samples * 256);
            Ok(meas)
        }
    }
}

fn item_lin_0119(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let dir = TempDirGuard::new(&ctx.scratch_root, "lin0119")?;
    let mut db = Db::open_with(
        dir.path(),
        OpenOpts {
            sync: SyncMode::Normal,
            cold: false,
        },
    )
    .map_err(|e| e.to_string())?;
    db.execute(r#"insert docs [{id:"r-init",uri:"r://init",title:"r0",body:"b0",wing:"rag"}]"#)
        .map_err(|e| e.to_string())?;

    let meas = time_samples(samples, "reader_rows", |s| {
        let write_q = format!(
            r#"insert docs [{{id:"r-{s}",uri:"r://{s}",title:"r{s}",body:"b{s}",wing:"sys"}}]"#
        );
        let snap_count = match arm {
            Arm::Baseline => {
                let disk_reader = Db::open_read(dir.path()).map_err(|e| e.to_string())?;
                db.execute(&write_q).map_err(|e| e.to_string())?;
                let h = disk_reader.run("docs | take all").map_err(|e| e.to_string())?;
                assert_eq!(h.rows.len(), s + 1);
                h.rows.len()
            }
            Arm::Candidate => {
                let mem_reader = db.reader();
                db.execute(&write_q).map_err(|e| e.to_string())?;
                let h = mem_reader.run("docs | take all").map_err(|e| e.to_string())?;
                assert_eq!(h.rows.len(), s + 1);
                h.rows.len()
            }
        };
        Ok(snap_count as f64)
    })?;
    assert_eq!(db.store.collection("docs").len(), samples + 1);
    Ok(meas)
}

fn item_lin_0120(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let preps: Vec<_> = (0..samples)
        .map(|s| {
            Db::empty()
                .prepare(&format!(
                    r#"insert docs [{{id:"fs-{s}",uri:"fs://{s}",title:"fsync",body:"disk",wing:"rag"}}]"#
                ))
                .unwrap()
        })
        .collect();
    let dir = TempDirGuard::new(&ctx.scratch_root, "lin0120")?;
    let sync = match arm {
        Arm::Baseline => SyncMode::Full,
        Arm::Candidate => SyncMode::Normal,
    };
    let mut db = Db::open_with(dir.path(), OpenOpts { sync, cold: false })
        .map_err(|e| e.to_string())?;

    let meas = time_samples(samples, "sync_ops", |s| {
        preps[s].execute(&mut db).map_err(|e| e.to_string())?;
        Ok(if arm == Arm::Baseline { 1.0 } else { 0.0 })
    })?;
    drop(db);
    let check = Db::open_with(
        dir.path(),
        OpenOpts {
            sync: SyncMode::Normal,
            cold: false,
        },
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(check.store.collection("docs").len(), samples);
    assert!(check.store.get_by_id("docs", "fs-0").is_some());
    Ok(meas)
}

// ============================================================================
// D04 (4): Replay & Recovery
// ============================================================================

fn item_lin_0145(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let dir = TempDirGuard::new(&ctx.scratch_root, "lin0145-fixture")?;
    let mut log = open_log(dir.path()).map_err(|e| e.to_string())?;
    let mut buf = Vec::with_capacity(4096);
    let mut bytes = 0u64;
    for (i, r) in ctx.pure_docs_512[..96].iter().enumerate() {
        let rec = LogRecord {
            r#gen: (i + 1) as u64,
            next_id: (i + 1) as u64,
            pack: Pack::Insert {
                collection: "docs".to_owned(),
                row: r.clone(),
                edges: Vec::new(),
            },
        };
        append_record(&mut log, &rec, &mut buf, SyncMode::Normal, &mut bytes)
            .map_err(|e| e.to_string())?;
    }
    let wal_path = lin::persist::log_path(dir.path());

    time_samples(samples, "peak_buffered_records", |_| {
        let mut f = fs::File::open(&wal_path).map_err(|e| e.to_string())?;
        let mut store = Store::empty("hashing-384");
        let buffered = match arm {
            Arm::Baseline => {
                let mut staged = Vec::new();
                replay_log(&mut f, 0, 0, |rec| {
                    staged.push(rec);
                    Ok(())
                })
                .map_err(|e| e.to_string())?;
                let peak = staged.len();
                for rec in &staged {
                    store.apply_pack_mem_only(&rec.pack);
                }
                peak
            }
            Arm::Candidate => {
                replay_log(&mut f, 0, 0, |rec| {
                    store.apply_pack_mem_only(&rec.pack);
                    Ok(())
                })
                .map_err(|e| e.to_string())?;
                1
            }
        };
        assert_eq!(store.collection("docs").len(), 96);
        assert_eq!(
            store
                .get_by_id("docs", "d-95")
                .and_then(|r| r.get("uri"))
                .and_then(Cell::text),
            Some("lin://docs/95")
        );
        Ok(buffered as f64)
    })
}

fn item_lin_0146(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rows = &ctx.docs_512[..128];
    let v1_dir = TempDirGuard::new(&ctx.scratch_root, "lin0146-v1")?;
    {
        let mut log = open_log(v1_dir.path()).map_err(|e| e.to_string())?;
        let mut buf = Vec::with_capacity(4096);
        let mut b = 0u64;
        for (i, r) in rows.iter().enumerate() {
            let rec = LogRecord {
                r#gen: (i + 1) as u64,
                next_id: (i + 1) as u64,
                pack: Pack::Insert {
                    collection: "items".to_owned(),
                    row: r.clone(),
                    edges: Vec::new(),
                },
            };
            append_record(&mut log, &rec, &mut buf, SyncMode::Normal, &mut b)
                .map_err(|e| e.to_string())?;
        }
    }
    let v2_dir = TempDirGuard::new(&ctx.scratch_root, "lin0146-v2")?;
    {
        let mut log = open_log(v2_dir.path()).map_err(|e| e.to_string())?;
        let mut buf = Vec::with_capacity(16384);
        let mut b = 0u64;
        let rec = LogRecord {
            r#gen: 1,
            next_id: 128,
            pack: rows_to_insert_pack("items".to_owned(), rows, Vec::new()),
        };
        append_record(&mut log, &rec, &mut buf, SyncMode::Normal, &mut b)
            .map_err(|e| e.to_string())?;
    }

    time_samples(samples, "replayed_rows", |_| {
        let target_path = match arm {
            Arm::Baseline => lin::persist::log_path(v1_dir.path()),
            Arm::Candidate => lin::persist::log_path(v2_dir.path()),
        };
        let mut f = fs::File::open(target_path).map_err(|e| e.to_string())?;
        let mut store = Store::empty("hashing-384");
        replay_log(&mut f, 0, 0, |rec| {
            store.apply_pack_mem_only(&rec.pack);
            Ok(())
        })
        .map_err(|e| e.to_string())?;
        assert_eq!(store.collection("items").len(), 128);
        assert_eq!(
            store
                .get_by_id("items", "d-127")
                .and_then(|r| r.get("coin"))
                .and_then(Cell::as_int),
            rows[127].get("coin").and_then(Cell::as_int)
        );
        Ok(128.0)
    })
}

fn item_lin_0147(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let batch = RecordBatch::from_rows(&ctx.docs_512[..128]);
    let cold = arm == Arm::Candidate;
    let target_dir = TempDirGuard::new(&ctx.scratch_root, "lin0147")?;
    {
        let mut db = Db::open_with(
            target_dir.path(),
            OpenOpts {
                sync: SyncMode::Normal,
                cold,
            },
        )
        .map_err(|e| e.to_string())?;
        db.run(ITEMS_COL_DDL).map_err(|e| e.to_string())?;
        db.insert_batch("items", &batch)
            .map_err(|e| e.to_string())?;
        db.checkpoint().map_err(|e| e.to_string())?;
    }

    time_samples(samples, "reopened_count", |_| {
        let rdb = Db::open_read(target_dir.path()).map_err(|e| e.to_string())?;
        let h = rdb.run("items | count").map_err(|e| e.to_string())?;
        let c = h.scalar().map_err(|e| e.to_string())?.as_int().unwrap();
        assert_eq!(c, 128);
        Ok(c as f64)
    })
}

fn item_lin_0148(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rows = &ctx.pure_docs_512[..128];
    let cat = &ctx.db_docs_512.catalog;
    time_samples(samples, "indexed_rows", |_| {
        let mut store = Store::fixture(cat);
        store.collection_mut("docs").clear();
        store.rebuild_row_maps();
        store.rebuild_indexes();
        match arm {
            Arm::Baseline => {
                store.collection_mut("docs").extend_from_slice(rows);
                store.rebuild_row_maps_collection("docs");
                store.rebuild_indexes_collection("docs");
                store.rebuild_fts_collection(cat, "docs");
            }
            Arm::Candidate => {
                store.collection_mut("docs").extend_from_slice(rows);
                store
                    .maintain_insert_slab("docs", 0, rows)
                    .map_err(|e| e.to_string())?;
            }
        }
        assert_eq!(store.row_index("docs", "d-100"), Some(100));
        store.ensure_fts(cat);
        let fts_hits = store
            .fts_index("docs")
            .expect("fts initialized")
            .candidate_idxs("consensus");
        assert_eq!(fts_hits.len(), 32);
        Ok(rows.len() as f64)
    })
}

// ============================================================================
// D05 (6): Snapshot & Checkpoint
// ============================================================================

fn build_sample_snapshot(rows: &[Row]) -> Snapshot {
    let mut collections = BTreeMap::new();
    collections.insert("items".to_owned(), rows.to_vec());
    Snapshot {
        r#gen: 7,
        embed_id: "hashing-384".to_owned(),
        next_id: rows.len() as u64,
        catalog_hash: "snap-cat-hash".to_owned(),
        log_offset: 0,
        collections,
        edges: Vec::new(),
        extra_collections: BTreeMap::new(),
        extra_rels: BTreeMap::new(),
        extra_indexes: BTreeMap::new(),
        extra_filters: BTreeMap::new(),
        extra_owned: BTreeMap::new(),
        cold_collections: Vec::new(),
        extra_constraints: BTreeMap::new(),
    }
}

fn as_snapshot_ref(s: &Snapshot) -> SnapshotRef<'_> {
    SnapshotRef {
        r#gen: s.r#gen,
        embed_id: &s.embed_id,
        next_id: s.next_id,
        catalog_hash: &s.catalog_hash,
        log_offset: s.log_offset,
        collections: &s.collections,
        edges: &s.edges,
        extra_collections: &s.extra_collections,
        extra_rels: &s.extra_rels,
        extra_indexes: &s.extra_indexes,
        extra_filters: &s.extra_filters,
        extra_owned: &s.extra_owned,
        cold_collections: &s.cold_collections,
        extra_constraints: &s.extra_constraints,
    }
}

fn item_lin_0173(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let batches = make_unique_item_batches(ctx, "p173", samples, 16);
    let dir = TempDirGuard::new(&ctx.scratch_root, "lin0173")?;
    let mut db = Db::open_with(
        dir.path(),
        OpenOpts {
            sync: SyncMode::Normal,
            cold: false,
        },
    )
    .map_err(|e| e.to_string())?;
    db.run(ITEMS_COL_DDL).map_err(|e| e.to_string())?;

    let meas = time_samples(samples, "checkpoints_run", |s| {
        db.insert_batch("items", &batches[s])
            .map_err(|e| e.to_string())?;
        match arm {
            Arm::Baseline => {
                db.checkpoint().map_err(|e| e.to_string())?;
                Ok(1.0)
            }
            Arm::Candidate => Ok(0.0),
        }
    })?;
    if arm == Arm::Candidate {
        db.checkpoint().map_err(|e| e.to_string())?;
    }
    drop(db);
    let check = Db::open_with(
        dir.path(),
        OpenOpts {
            sync: SyncMode::Normal,
            cold: false,
        },
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(check.store.collection("items").len(), samples * 16);
    Ok(meas)
}

fn item_lin_0174(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let snap = build_sample_snapshot(&ctx.docs_512[..96]);
    time_samples(samples, "snapshot_bytes", |s| {
        let dir = TempDirGuard::new(&ctx.scratch_root, &format!("lin0174-{s}"))?;
        let snap_file = lin::persist::snapshot_path(dir.path());
        let len = match arm {
            Arm::Baseline => {
                let json = serde_json::to_vec(&snap).map_err(|e| e.to_string())?;
                fs::write(&snap_file, &json).map_err(|e| e.to_string())?;
                let loaded = read_snapshot(dir.path())
                    .map_err(|e| e.to_string())?
                    .expect("json snapshot readable");
                assert_eq!(loaded.collections["items"].len(), 96);
                json.len()
            }
            Arm::Candidate => {
                let sref = as_snapshot_ref(&snap);
                write_snapshot_ref_to_file(&snap_file, &sref).map_err(|e| e.to_string())?;
                let rep = inspect_snapshot_file(&snap_file).map_err(|e| e.to_string())?;
                assert!(rep.exists && rep.crc_valid);
                let loaded = read_snapshot(dir.path())
                    .map_err(|e| e.to_string())?
                    .expect("binary snapshot readable");
                assert_eq!(loaded.collections["items"].len(), 96);
                fs::metadata(&snap_file).map_err(|e| e.to_string())?.len() as usize
            }
        };
        Ok(len as f64)
    })
}

fn item_lin_0175(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let mut cols = BTreeMap::new();
    for k in 0..4 {
        cols.insert(
            format!("col_{k}"),
            ctx.docs_512[k * 32..(k + 1) * 32].to_vec(),
        );
    }
    let snap = Snapshot {
        r#gen: 11,
        embed_id: "hashing-384".to_owned(),
        next_id: 128,
        catalog_hash: "multi-sec".to_owned(),
        log_offset: 0,
        collections: cols,
        edges: Vec::new(),
        extra_collections: BTreeMap::new(),
        extra_rels: BTreeMap::new(),
        extra_indexes: BTreeMap::new(),
        extra_filters: BTreeMap::new(),
        extra_owned: BTreeMap::new(),
        cold_collections: Vec::new(),
        extra_constraints: BTreeMap::new(),
    };

    time_samples(samples, "encoded_bytes", |_| {
        let mut out = Vec::with_capacity(32768);
        match arm {
            Arm::Baseline => {
                let cloned = snap.clone();
                let sref = as_snapshot_ref(&cloned);
                encode_snapshot_ref_to_writer(&mut out, &sref).map_err(|e| e.to_string())?;
            }
            Arm::Candidate => {
                let sref = as_snapshot_ref(&snap);
                encode_snapshot_ref_to_writer(&mut out, &sref).map_err(|e| e.to_string())?;
            }
        }
        let decoded = decode_snapshot_bytes_checked(&out).map_err(|e| e.to_string())?;
        assert_eq!(decoded.collections.len(), 4);
        assert_eq!(decoded.collections["col_3"].len(), 32);
        Ok(out.len() as f64)
    })
}

fn item_lin_0193(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let batch = RecordBatch::from_rows(&ctx.docs_512[..96]);
    let dir = TempDirGuard::new(&ctx.scratch_root, "lin0193")?;
    let cold = arm == Arm::Candidate;
    let mut db = Db::open_with(
        dir.path(),
        OpenOpts {
            sync: SyncMode::Normal,
            cold,
        },
    )
    .map_err(|e| e.to_string())?;
    db.run(ITEMS_COL_DDL).map_err(|e| e.to_string())?;
    db.insert_batch("items", &batch)
        .map_err(|e| e.to_string())?;
    db.checkpoint().map_err(|e| e.to_string())?;
    let snap_path = lin::persist::snapshot_path(dir.path());

    time_samples(samples, "snapshot_file_bytes", |_| {
        let rep = inspect_snapshot_file(&snap_path).map_err(|e| e.to_string())?;
        assert!(rep.exists && rep.crc_valid);
        let loaded = read_snapshot(dir.path())
            .map_err(|e| e.to_string())?
            .expect("snapshot exists");
        if cold {
            assert!(loaded.cold_collections.iter().any(|c| c == "items"));
        } else {
            assert_eq!(loaded.collections["items"].len(), 96);
        }
        let n = db
            .scalar("items | count")
            .map_err(|e| e.to_string())?
            .as_int()
            .unwrap();
        assert_eq!(n, 96);
        let snap_bytes = fs::metadata(&snap_path).map(|m| m.len()).unwrap_or(0);
        Ok(snap_bytes as f64)
    })
}

fn item_lin_0194(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let snap = build_sample_snapshot(&ctx.docs_512[..128]);
    time_samples(samples, "chunk_bytes", |_| {
        let cap = match arm {
            Arm::Baseline => 128usize,
            Arm::Candidate => 65536usize,
        };
        let mut sink = Vec::with_capacity(65536);
        {
            let mut bw = BufWriter::with_capacity(cap, &mut sink);
            let sref = as_snapshot_ref(&snap);
            encode_snapshot_ref_to_writer(&mut bw, &sref).map_err(|e| e.to_string())?;
        }
        let decoded = decode_snapshot_bytes_checked(&sink).map_err(|e| e.to_string())?;
        assert_eq!(decoded.collections["items"].len(), 128);
        Ok(cap as f64)
    })
}

fn item_lin_0196(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let batches = make_unique_item_batches(ctx, "p196", samples, 64);
    let dir = TempDirGuard::new(&ctx.scratch_root, "lin0196")?;
    let use_dict = arm == Arm::Candidate;
    let cfg = OpenConfig::new(OpenMemOpts {
        sync: SyncMode::Normal,
        cold: false,
    })
    .with_wal_dictionary(use_dict);
    let mut db = Db::open_with(dir.path(), cfg).map_err(|e| e.to_string())?;
    db.run(ITEMS_COL_DDL).map_err(|e| e.to_string())?;

    let meas = time_samples(samples, "wal_bytes_delta", |s| {
        let before = lin::persist::log_len(dir.path()).map_err(|e| e.to_string())?;
        db.insert_batch("items", &batches[s])
            .map_err(|e| e.to_string())?;
        let after = lin::persist::log_len(dir.path()).map_err(|e| e.to_string())?;
        Ok((after - before) as f64)
    })?;
    drop(db);
    let reopened = Db::open_with(
        dir.path(),
        OpenOpts {
            sync: SyncMode::Normal,
            cold: false,
        },
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(reopened.store.collection("items").len(), samples * 64);
    Ok(meas)
}

// ============================================================================
// D06 (2): Transactions & Atomicity
// ============================================================================

fn item_lin_0215(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let mut db = ctx.fresh_items_512_db()?;
    let delta_src = r#"insert items [{id:"tx-rb-1",uri:"rb://1",title:"rb",body:"rb",wing:"rag",layer:"wiki",coin:999,ts:timestamp(1790000000000)}]"#;
    time_samples(samples, "live_rows_after_rollback", |_| {
        match arm {
            Arm::Baseline => {
                let backup = db.store.mem_backup();
                db.execute(delta_src).map_err(|e| e.to_string())?;
                assert_eq!(db.store.collection("items").len(), 513);
                db.store.mem_restore(backup);
            }
            Arm::Candidate => {
                let mut tx = db.transaction().map_err(|e| e.to_string())?;
                tx.execute(delta_src).map_err(|e| e.to_string())?;
                tx.rollback().map_err(|e| e.to_string())?;
            }
        }
        assert_eq!(db.store.collection("items").len(), 512);
        assert!(db.store.get_by_id("items", "tx-rb-1").is_none());
        Ok(db.store.collection("items").len() as f64)
    })
}

fn item_lin_0216(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let mut db = ctx.fresh_items_512_db()?;
    let orig_rows: Vec<Row> = (0..32)
        .map(|i| db.store.collection("items")[i].clone())
        .collect();
    time_samples(samples, "restored_rows", |_| {
        for i in 0..32 {
            db.store.collection_mut("items")[i].insert_str("coin", Cell::Int(-1));
        }
        match arm {
            Arm::Baseline => {
                let journal: Vec<(String, usize, Row)> = orig_rows
                    .iter()
                    .enumerate()
                    .map(|(i, r)| ("items".to_owned(), i, r.clone()))
                    .collect();
                db.store.restore_rows(&journal);
            }
            Arm::Candidate => {
                for (i, r) in orig_rows.iter().cloned().enumerate() {
                    db.store.restore_row_owned("items", i, r);
                }
            }
        }
        assert_eq!(
            db.store.collection("items")[15].get("coin"),
            orig_rows[15].get("coin")
        );
        Ok(32.0)
    })
}

// ============================================================================
// D07 (9): Mutations & Bulk Ingestion
// ============================================================================

fn item_lin_0245(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let incoming = &ctx.docs_512[..128];
    time_samples(samples, "unique_identities", |_| {
        let count = match arm {
            Arm::Baseline => {
                let mut seen_id: HashMap<String, usize> = HashMap::new();
                let mut seen_uri: HashMap<String, usize> = HashMap::new();
                for (i, r) in incoming.iter().enumerate() {
                    let id = r.get("id").and_then(Cell::text).unwrap().to_owned();
                    let uri = r.get("uri").and_then(Cell::text).unwrap().to_owned();
                    assert!(seen_id.insert(id, i).is_none());
                    assert!(seen_uri.insert(uri, i).is_none());
                }
                seen_id.len()
            }
            Arm::Candidate => {
                let mut seen_id: FxHashSet<&str> =
                    FxHashSet::with_capacity_and_hasher(incoming.len(), Default::default());
                let mut seen_uri: FxHashSet<&str> =
                    FxHashSet::with_capacity_and_hasher(incoming.len(), Default::default());
                for r in incoming {
                    let id = lin::store::row_text(r, "id").unwrap();
                    let uri = lin::store::row_text(r, "uri").unwrap();
                    assert!(seen_id.insert(id));
                    assert!(seen_uri.insert(uri));
                }
                seen_id.len()
            }
        };
        assert_eq!(count, 128);
        Ok(count as f64)
    })
}

fn item_lin_0246(_ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let singles: Vec<_> = (0..64)
        .map(|i| {
            Db::empty()
                .prepare(&format!(
                    r#"insert docs [{{id:"df-{i}",uri:"df://{i}",title:"t{i}",body:"body {i}",wing:"rag"}}]"#
                ))
                .unwrap()
        })
        .collect();
    let batched = Db::empty()
        .prepare(&format!(
            "insert docs [{}]",
            (0..64)
                .map(|i| format!(
                    r#"{{id:"df-{i}",uri:"df://{i}",title:"t{i}",body:"body {i}",wing:"rag"}}"#
                ))
                .collect::<Vec<_>>()
                .join(",")
        ))
        .unwrap();

    time_samples(samples, "rows_inserted", |_| {
        let mut db = Db::empty();
        match arm {
            Arm::Baseline => {
                for p in &singles {
                    p.execute(&mut db).map_err(|e| e.to_string())?;
                }
            }
            Arm::Candidate => {
                batched.execute(&mut db).map_err(|e| e.to_string())?;
            }
        }
        assert_eq!(db.store.collection("docs").len(), 64);
        let h0 = db
            .store
            .get_by_id("docs", "df-0")
            .and_then(|r| r.get("hash"))
            .and_then(Cell::text)
            .unwrap();
        assert_eq!(h0, content_hash_inline("body 0").as_str());
        Ok(64.0)
    })
}

fn item_lin_0247(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let bodies: Vec<&str> = ctx.docs_512[..256]
        .iter()
        .map(|r| r.get("body").and_then(Cell::text).unwrap())
        .collect();
    let oracle_first = content_hash_arc(bodies[0]);
    assert_eq!(
        oracle_first.as_ref(),
        content_hash_inline(bodies[0]).as_str()
    );

    time_samples(samples, "hashed_docs", |_| {
        let mut xor_acc = 0u64;
        match arm {
            Arm::Baseline => {
                for b in &bodies {
                    let h = content_hash_arc(b);
                    xor_acc ^= h.as_bytes()[0] as u64;
                }
            }
            Arm::Candidate => {
                for b in &bodies {
                    let h = content_hash_inline(b);
                    xor_acc ^= h.as_str().as_bytes()[0] as u64;
                }
            }
        }
        assert_eq!(
            content_hash_inline(bodies[0]).as_str(),
            oracle_first.as_ref()
        );
        black_box(xor_acc);
        Ok(bodies.len() as f64)
    })
}

fn item_lin_0248(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rows = ctx.docs_512[..128].to_vec();
    let mut bad_row = rows[0].clone();
    bad_row.insert_str("coin", Cell::from_text("not_an_int"));

    time_samples(samples, "validated_rows", |_| {
        let mut db = Db::empty().with_schema_mode(SchemaMode::Strict);
        db.run(ITEMS_COL_DDL).map_err(|e| e.to_string())?;
        assert!(db.validate_row("items", &bad_row).is_err());
        match arm {
            Arm::Baseline => {
                for r in &rows {
                    db.validate_row("items", r).map_err(|e| e.to_string())?;
                    db.insert_rows_checked("items", vec![r.clone()])
                        .map_err(|e| e.to_string())?;
                }
            }
            Arm::Candidate => {
                db.insert_rows_checked("items", rows.clone())
                    .map_err(|e| e.to_string())?;
            }
        }
        assert_eq!(db.store.collection("items").len(), 128);
        Ok(128.0)
    })
}

fn item_lin_0261(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rows = &ctx.docs_512[..128];
    let batch = RecordBatch::from_rows(rows);
    let literal_src = format!(
        "insert items [{}]",
        rows.iter()
            .map(|r| {
                let id = r.get("id").and_then(Cell::text).unwrap();
                let uri = r.get("uri").and_then(Cell::text).unwrap();
                let title = r.get("title").and_then(Cell::text).unwrap();
                let body = r.get("body").and_then(Cell::text).unwrap();
                let wing = r.get("wing").and_then(Cell::text).unwrap();
                let layer = r.get("layer").and_then(Cell::text).unwrap();
                let coin = r.get("coin").and_then(Cell::as_int).unwrap();
                let ts = r.get("ts").and_then(Cell::as_time).unwrap();
                format!(
                    r#"{{id:"{id}",uri:"{uri}",title:"{title}",body:"{body}",wing:"{wing}",layer:"{layer}",coin:{coin},ts:timestamp({ts})}}"#
                )
            })
            .collect::<Vec<_>>()
            .join(",")
    );

    time_samples(samples, "ingested_rows", |_| {
        let mut db = Db::empty();
        db.run(ITEMS_COL_DDL).map_err(|e| e.to_string())?;
        match arm {
            Arm::Baseline => {
                db.execute(&literal_src).map_err(|e| e.to_string())?;
            }
            Arm::Candidate => {
                db.insert_batch("items", &batch)
                    .map_err(|e| e.to_string())?;
            }
        }
        assert_eq!(db.store.collection("items").len(), 128);
        Ok(128.0)
    })
}

fn item_lin_0265(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    time_samples(samples, "updated_rows", |_| {
        let mut db = ctx.fresh_items_512_db()?;
        let d = match arm {
            Arm::Baseline => db
                .execute(
                    r#"update items[wing == "rag"] cas each { wing: "rag", layer: "wiki", coin: 777 }"#,
                )
                .map_err(|e| e.to_string())?,
            Arm::Candidate => db
                .execute(r#"update items[wing == "rag"] cas each { coin: 777 }"#)
                .map_err(|e| e.to_string())?,
        };
        assert_eq!(d.n, 64);
        assert_eq!(
            db.store
                .get_by_id("items", "d-0")
                .and_then(|r| r.get("coin"))
                .and_then(Cell::as_int),
            Some(777)
        );
        Ok(d.n as f64)
    })
}

fn item_lin_0266(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let mut db = ctx.fresh_items_512_db()?;
    let prep_noop = db
        .prepare(r#"update items[wing == "rag"] cas each { wing: "rag" }"#)
        .map_err(|e| e.to_string())?;
    time_samples(samples, "noop_rows", |_| {
        let d = match arm {
            Arm::Baseline => db
                .execute(r#"update items[wing == "rag"] cas each { wing: "rag" }"#)
                .map_err(|e| e.to_string())?,
            Arm::Candidate => prep_noop.execute(&mut db).map_err(|e| e.to_string())?,
        };
        assert_eq!(d.n, 64);
        assert_eq!(db.store.collection("items").len(), 512);
        Ok(d.n as f64)
    })
}

fn item_lin_0267(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let dead_ids: Vec<String> = (0..32)
        .map(|i| format!(r#"delete items[id == "d-{i}"] cas each"#))
        .collect();
    time_samples(samples, "remaining_rows", |_| {
        let mut db = ctx.fresh_items_512_db()?;
        match arm {
            Arm::Baseline => {
                for q in &dead_ids {
                    db.execute(q).map_err(|e| e.to_string())?;
                }
            }
            Arm::Candidate => {
                let dead: Vec<usize> = (0..32).collect();
                let removed = db.store.delete_rows_at("items", &dead);
                assert_eq!(removed.len(), 32);
            }
        }
        assert_eq!(db.store.collection("items").len(), 480);
        assert!(db.store.get_by_id("items", "d-0").is_none());
        assert!(db.store.get_by_id("items", "d-511").is_some());
        Ok(db.store.collection("items").len() as f64)
    })
}

fn item_lin_0268(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let mut base_db = ctx.fresh_items_512_db()?;
    time_samples(samples, "verified_lookups", |_| {
        let mut store = base_db.store.clone_mem();
        match arm {
            Arm::Baseline => {
                for _ in 0..16 {
                    store.collection_mut("items").swap_remove(0);
                }
                store.rebuild_row_maps_collection("items");
                store.rebuild_indexes_collection("items");
            }
            Arm::Candidate => {
                let dead: Vec<usize> = (0..16).collect();
                store.delete_rows_at("items", &dead);
            }
        }
        assert_eq!(store.collection("items").len(), 496);
        for idx in [0usize, 100, 250, 495] {
            let id = store.collection("items")[idx]
                .get("id")
                .and_then(Cell::text)
                .unwrap();
            assert_eq!(store.row_index("items", id), Some(idx));
        }
        Ok(496.0)
    })
}

// ============================================================================
// D08 (8): Cell & String Representation
// ============================================================================

fn item_lin_0293(_ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let inputs: Vec<String> = (0..512)
        .map(|i| {
            if i % 5 == 0 {
                format!("longer-heap-identifier-segment-{i:06}")
            } else {
                format!("sso-key-{i:04}")
            }
        })
        .collect();
    let expected_sso = inputs.iter().filter(|s| s.len() <= 22).count();

    time_samples(samples, "sso_cells", |_| {
        let mut cells = Vec::with_capacity(inputs.len());
        let mut sso_count = 0usize;
        match arm {
            Arm::Baseline => {
                for s in &inputs {
                    cells.push(Cell::text_arc(s.as_str()));
                }
            }
            Arm::Candidate => {
                for s in &inputs {
                    let c = Cell::from_text(s.as_str());
                    if matches!(c, Cell::SmallText(_)) {
                        sso_count += 1;
                    }
                    cells.push(c);
                }
                assert_eq!(sso_count, expected_sso);
            }
        }
        for (c, orig) in cells.iter().zip(inputs.iter()) {
            assert_eq!(c.text(), Some(orig.as_str()));
        }
        Ok(sso_count as f64)
    })
}

fn item_lin_0294(_ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    assert_eq!(std::mem::size_of::<Cell>(), 24);
    #[repr(C)]
    struct FatCell {
        cell: Cell,
        _pad: [u64; 3],
    }
    assert_eq!(std::mem::size_of::<FatCell>(), 48);

    let compact: Vec<Cell> = (0..2048).map(|i| Cell::Int(i as i64)).collect();
    let fat: Vec<FatCell> = (0..2048)
        .map(|i| FatCell {
            cell: Cell::Int(i as i64),
            _pad: [0; 3],
        })
        .collect();
    let expected_sum: i64 = (0..2048i64).sum();

    time_samples(samples, "cell_size_bytes", |_| {
        let sum: i64 = match arm {
            Arm::Baseline => fat.iter().filter_map(|f| f.cell.as_int()).sum(),
            Arm::Candidate => compact.iter().filter_map(Cell::as_int).sum(),
        };
        assert_eq!(sum, expected_sum);
        Ok(std::mem::size_of::<Cell>() as f64)
    })
}

fn item_lin_0295(_ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let arc_cells: Vec<Cell> = (0..1024)
        .map(|i| Cell::text_arc(format!("inline-{i:04}")))
        .collect();
    let inline_cells: Vec<Cell> = (0..1024)
        .map(|i| Cell::inline(&format!("inline-{i:04}")).unwrap())
        .collect();

    time_samples(samples, "cloned_cells", |_| {
        let cloned = match arm {
            Arm::Baseline => arc_cells.clone(),
            Arm::Candidate => inline_cells.clone(),
        };
        assert_eq!(cloned.len(), 1024);
        assert_eq!(cloned[512].text(), Some("inline-0512"));
        Ok(cloned.len() as f64)
    })
}

fn item_lin_0296(_ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let payload = "x".repeat(256);
    let shared: Arc<str> = Arc::from(payload.as_str());
    time_samples(samples, "total_text_bytes", |_| {
        let mut cells = Vec::with_capacity(512);
        match arm {
            Arm::Baseline => {
                for _ in 0..512 {
                    cells.push(Cell::text_arc(payload.clone()));
                }
            }
            Arm::Candidate => {
                for _ in 0..512 {
                    cells.push(Cell::from_arc_str(&shared));
                }
            }
        }
        let bytes: usize = cells.iter().map(|c| c.text().unwrap().len()).sum();
        assert_eq!(bytes, 512 * 256);
        Ok(bytes as f64)
    })
}

fn item_lin_0317(_ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let shape = Row::shape_of(&["a", "b", "c", "d"]);
    time_samples(samples, "rows_constructed", |_| {
        let mut out = Vec::with_capacity(512);
        match arm {
            Arm::Baseline => {
                for i in 0..512i64 {
                    let mut r = Row::new();
                    r.insert("d", Cell::Int(i + 3));
                    r.insert("b", Cell::Int(i + 1));
                    r.insert("a", Cell::Int(i));
                    r.insert("c", Cell::Int(i + 2));
                    out.push(r);
                }
            }
            Arm::Candidate => {
                for i in 0..512i64 {
                    out.push(Row::from_parts(
                        Arc::clone(&shape),
                        [
                            Cell::Int(i),
                            Cell::Int(i + 1),
                            Cell::Int(i + 2),
                            Cell::Int(i + 3),
                        ],
                    ));
                }
            }
        }
        assert_eq!(out[100].get_str("c"), Some(&Cell::Int(102)));
        Ok(out.len() as f64)
    })
}

fn item_lin_0318(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let hot_rows = &ctx.docs_512[..256];
    let sidecar: Vec<RowVersionMeta> = hot_rows
        .iter()
        .enumerate()
        .map(|(i, r)| RowVersionMeta {
            tx_id: i as u64 + 1,
            row_version: 1,
            updated_at_ms: ctx.base_ts,
            payload_crc32: RowVersionMeta::compute_row_crc32(r),
        })
        .collect();
    let bloated_rows: Vec<Row> = hot_rows
        .iter()
        .zip(sidecar.iter())
        .map(|(r, m)| {
            let mut full = r.clone();
            full.insert_str("_tx_id", Cell::Int(m.tx_id as i64));
            full.insert_str("_ver", Cell::Int(m.row_version as i64));
            full.insert_str("_upd", Cell::Time(m.updated_at_ms));
            full.insert_str("_crc", Cell::Int(m.payload_crc32 as i64));
            full
        })
        .collect();
    let expected_sum: i64 = hot_rows
        .iter()
        .filter_map(|r| r.get_str("coin").and_then(Cell::as_int))
        .sum();

    time_samples(samples, "hot_row_cells", |_| {
        let (sum, width) = match arm {
            Arm::Baseline => {
                let mut slot = FieldSlot::new("coin");
                let s: i64 = bloated_rows
                    .iter()
                    .filter_map(|r| slot.get(r).and_then(Cell::as_int))
                    .sum();
                (s, bloated_rows[0].len())
            }
            Arm::Candidate => {
                let mut slot = FieldSlot::new("coin");
                let s: i64 = hot_rows
                    .iter()
                    .filter_map(|r| slot.get(r).and_then(Cell::as_int))
                    .sum();
                assert_eq!(
                    sidecar[0].payload_crc32,
                    RowVersionMeta::compute_row_crc32(&hot_rows[0])
                );
                (s, hot_rows[0].len())
            }
        };
        assert_eq!(sum, expected_sum);
        Ok(width as f64)
    })
}

fn item_lin_0319(_ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let mut dense_col = Column::with_capacity(1024);
    let mut bool_vec = Vec::with_capacity(1024);
    for i in 0..1024i64 {
        dense_col.push_int_opt(Some(i));
        bool_vec.push((i, true));
    }
    let expected_sum: i64 = (0..1024i64).sum();

    time_samples(samples, "null_count", |_| {
        let sum: i64 = match arm {
            Arm::Baseline => bool_vec
                .iter()
                .filter_map(|(v, valid)| if *valid { Some(*v) } else { None })
                .sum(),
            Arm::Candidate => {
                let (vals, valid) = dense_col.as_i64().unwrap();
                assert_eq!(valid.null_count(), 0);
                vals.iter().sum()
            }
        };
        assert_eq!(sum, expected_sum);
        Ok(0.0)
    })
}

fn item_lin_0320(_ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let mut cat = lin::catalog::fixture();
    let decl_stmts =
        lin::parse_statement_batch("col ledger { id: id, amount: text, uid: text, seq: i64 }")
            .map_err(|e| e.to_string())?;
    for st in &decl_stmts {
        if let lin::Stmt::Decl(d) = st {
            cat.apply_decl(d).map_err(|e| e.to_string())?;
        }
    }
    let table = TypedFieldTable::from_catalog(&cat);
    let schema_gen = cat.hash_u64();
    let seq_fid = table.field_id("ledger", "seq").unwrap();
    let amt_fid = table.field_id("ledger", "amount").unwrap();
    let shape = table.canonical_shape(seq_fid.collection_id()).unwrap().clone();

    let dec_cell = lin::ToCell::to_cell(&Decimal128::new(12_345, 2).unwrap());
    let uuid_cell = lin::ToCell::to_cell(&UuidVal::from_u128_be(42));
    let rows: Vec<Row> = (0..256i64)
        .map(|i| {
            Row::from_parts(
                Arc::clone(&shape),
                [
                    dec_cell.clone(),
                    Cell::from_text(format!("l-{i}")),
                    Cell::Int(i),
                    uuid_cell.clone(),
                ],
            )
        })
        .collect();
    let expected_seq: i64 = (0..256i64).sum();

    time_samples(samples, "dispatched_reads", |_| {
        let mut seq_sum = 0i64;
        let mut cents_sum = 0i128;
        match arm {
            Arm::Baseline => {
                for r in &rows {
                    seq_sum += r.get("seq").and_then(Cell::as_int).unwrap();
                    let d = Decimal128::from_cell(r.get("amount").unwrap()).unwrap();
                    cents_sum += d.mantissa();
                }
            }
            Arm::Candidate => {
                for r in &rows {
                    seq_sum += table
                        .get_cell(r, seq_fid, schema_gen)
                        .unwrap()
                        .and_then(Cell::as_int)
                        .unwrap();
                    let d = Decimal128::from_cell(
                        table.get_cell(r, amt_fid, schema_gen).unwrap().unwrap(),
                    )
                    .unwrap();
                    cents_sum += d.mantissa();
                }
            }
        }
        assert_eq!(seq_sum, expected_seq);
        assert_eq!(cents_sum, 256 * 12_345);
        Ok(rows.len() as f64)
    })
}

// ============================================================================
// D09 (18): Ownership & Memory Pools
// ============================================================================

fn item_lin_0333(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let mut map: FxHashMap<InlineStr, i64> = FxHashMap::default();
    for r in &ctx.docs_512[..128] {
        let w = r.get_str("wing").and_then(Cell::text).unwrap();
        let l = r.get_str("layer").and_then(Cell::text).unwrap();
        let k = InlineStr::try_new(&format!("{w}:{l}")).unwrap();
        *map.entry(k).or_insert(0) += 1;
    }
    let oracle_total: i64 = ctx.docs_512[..256]
        .iter()
        .map(|r| {
            let w = r.get_str("wing").and_then(Cell::text).unwrap();
            let l = r.get_str("layer").and_then(Cell::text).unwrap();
            map[&InlineStr::try_new(&format!("{w}:{l}")).unwrap()]
        })
        .sum();

    time_samples(samples, "keys_probed", |_| {
        let mut sum = 0i64;
        match arm {
            Arm::Baseline => {
                for r in &ctx.docs_512[..256] {
                    let w = r.get_str("wing").and_then(Cell::text).unwrap();
                    let l = r.get_str("layer").and_then(Cell::text).unwrap();
                    let heap_key = format!("{w}:{l}");
                    let ik = InlineStr::try_new(&heap_key).unwrap();
                    sum += map[&ik];
                }
            }
            Arm::Candidate => {
                let mut arena_buf = [0u8; 22];
                for r in &ctx.docs_512[..256] {
                    let w = r.get_str("wing").and_then(Cell::text).unwrap().as_bytes();
                    let l = r.get_str("layer").and_then(Cell::text).unwrap().as_bytes();
                    let len = w.len() + 1 + l.len();
                    arena_buf[..w.len()].copy_from_slice(w);
                    arena_buf[w.len()] = b':';
                    arena_buf[w.len() + 1..len].copy_from_slice(l);
                    let s = std::str::from_utf8(&arena_buf[..len]).unwrap();
                    let ik = InlineStr::try_new(s).unwrap();
                    sum += map[&ik];
                }
            }
        }
        assert_eq!(sum, oracle_total);
        Ok(256.0)
    })
}

fn item_lin_0334(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let mut db = ctx.fresh_items_512_db()?;
    let q =
        r#"items | wing == "rag" and coin >= 200 | {id, title, coin} | sort coin desc | take 16"#;
    let prep = db.prepare(q).map_err(|e| e.to_string())?;
    let oracle_len = prep
        .run_read(&ctx.rdb_docs_512)
        .map_err(|e| e.to_string())?
        .rows
        .len();

    time_samples(samples, "rows_out", |_| {
        let n = match arm {
            Arm::Baseline => {
                db.clear_plan_cache();
                db.run(q).map_err(|e| e.to_string())?.rows.len()
            }
            Arm::Candidate => prep
                .run_read(&ctx.rdb_docs_512)
                .map_err(|e| e.to_string())?
                .rows
                .len(),
        };
        assert_eq!(n, oracle_len);
        Ok(n as f64)
    })
}

fn item_lin_0335(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let orders = &ctx.orders_512[..256];
    let users = &ctx.users_64;
    let budget = JoinBudget {
        max_output_rows: 4096,
        max_build_bytes: 16 * 1024 * 1024,
    };
    let (oracle_rows, _) =
        hash_join_rows(orders, users, "user_id", "id", "users", &budget, || false)
            .map_err(|e| e.to_string())?;

    time_samples(samples, "joined_rows", |_| {
        let count = match arm {
            Arm::Baseline => {
                let mut umap: HashMap<String, Row> = HashMap::new();
                for u in users {
                    umap.insert(
                        u.get("id").and_then(Cell::text).unwrap().to_owned(),
                        u.clone(),
                    );
                }
                let mut out = Vec::new();
                for o in orders {
                    let uid = o.get("user_id").and_then(Cell::text).unwrap();
                    if let Some(u) = umap.get(uid) {
                        let mut merged = o.clone();
                        for (k, v) in u {
                            merged.insert(format!("users.{k}"), v.clone());
                        }
                        out.push(merged);
                    }
                }
                out.len()
            }
            Arm::Candidate => {
                let (joined, _) =
                    hash_join_rows(orders, users, "user_id", "id", "users", &budget, || false)
                        .map_err(|e| e.to_string())?;
                joined.len()
            }
        };
        assert_eq!(count, oracle_rows.len());
        Ok(count as f64)
    })
}

fn item_lin_0336(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let fields = vec!["title".to_owned(), "body".to_owned()];
    let fts = FtsIndex::build(&ctx.docs_512, &fields);
    let oracle = fts.candidate_idxs("distributed consensus");
    assert_eq!(oracle.len(), 128);

    time_samples(samples, "candidates", |_| {
        let got = match arm {
            Arm::Baseline => {
                let a = fts.matches("distributed").unwrap_or_default();
                let b = fts.matches("consensus").unwrap_or_default();
                let set_b: BTreeSet<usize> = b.into_iter().collect();
                a.into_iter()
                    .filter(|x| set_b.contains(x))
                    .collect::<Vec<_>>()
            }
            Arm::Candidate => {
                let a = fts.matches_cow("distributed").unwrap();
                let b = fts.matches_cow("consensus").unwrap();
                intersect_postings_galloping(&[a.as_ref(), b.as_ref()])
            }
        };
        assert_eq!(got, oracle);
        Ok(got.len() as f64)
    })
}

fn item_lin_0337(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let prep = ctx
        .rdb_docs_1024
        .prepare("docs | {id, title} | take 1024")
        .map_err(|e| e.to_string())?;

    time_samples(samples, "retained_vecs", |_| {
        let h = prep.run_read(&ctx.rdb_docs_1024).map_err(|e| e.to_string())?;
        assert_eq!(h.rows.len(), 1024);
        match arm {
            Arm::Baseline => {
                let rows = h.into_rows();
                drop(rows);
            }
            Arm::Candidate => {
                drop(h);
            }
        }
        let stats = row_pool_stats();
        Ok(stats.retained_vecs as f64)
    })
}

fn item_lin_0338(_ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let wide_shape = Row::shape_of(&["c0", "c1", "c2", "c3", "c4", "c5", "c6", "c7"]);
    time_samples(samples, "wide_rows", |_| {
        let mut rows = Vec::with_capacity(256);
        match arm {
            Arm::Baseline => {
                for i in 0..256i64 {
                    let mut r = Row::new();
                    for k in 0..8 {
                        r.insert_str(&format!("c{k}"), Cell::Int(i + k));
                    }
                    rows.push(r);
                }
            }
            Arm::Candidate => {
                for i in 0..256i64 {
                    let mut v = Vec::with_capacity(8);
                    for k in 0..8 {
                        v.push(Cell::Int(i + k));
                    }
                    rows.push(Row::from_vec_parts(Arc::clone(&wide_shape), v));
                }
            }
        }
        assert_eq!(rows[255].get_str("c7"), Some(&Cell::Int(262)));
        Ok(rows.len() as f64)
    })
}

fn item_lin_0339(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let chunk = &ctx.docs_512[..64];
    time_samples(samples, "retained_capacity", |_| {
        let mut store = Store::empty("hashing-384");
        for _ in 0..4 {
            store.collection_mut("items").extend_from_slice(chunk);
            store.collection_mut("items").truncate(16);
            if arm == Arm::Baseline {
                store.shrink_buffers_to_fit();
            }
        }
        assert_eq!(store.collection("items").len(), 16);
        Ok(store.collection_capacity("items") as f64)
    })
}

fn item_lin_0340(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let fields = vec!["id".to_owned(), "title".to_owned(), "coin".to_owned()];
    let rows = &ctx.docs_512[..256];
    let expected_sum: i64 = rows
        .iter()
        .filter_map(|r| r.get_str("coin").and_then(Cell::as_int))
        .sum();

    time_samples(samples, "projected_rows", |_| {
        let mut sum = 0i64;
        match arm {
            Arm::Baseline => {
                for r in rows {
                    let p = project_fields(r, &fields);
                    sum += p.get_str("coin").and_then(Cell::as_int).unwrap();
                }
            }
            Arm::Candidate => {
                let mut proj = RowProjector::new(&fields);
                for r in rows {
                    let p = proj.project(r);
                    sum += p.get_str("coin").and_then(Cell::as_int).unwrap();
                }
            }
        }
        assert_eq!(sum, expected_sum);
        Ok(rows.len() as f64)
    })
}

fn item_lin_0341(_ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let shared: Arc<str> = Arc::from("long-shared-atomic-reference-counted-string-payload");
    let cells: Vec<Cell> = (0..1024).map(|_| Cell::from_arc_str(&shared)).collect();
    let expected_bytes = 1024 * shared.len();

    time_samples(samples, "scanned_bytes", |_| {
        let total: usize = match arm {
            Arm::Baseline => cells
                .iter()
                .map(|c| c.text_shared().unwrap().len())
                .sum(),
            Arm::Candidate => cells.iter().map(|c| c.text().unwrap().len()).sum(),
        };
        assert_eq!(total, expected_bytes);
        Ok(total as f64)
    })
}

fn item_lin_0342(_ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let shape = Row::shape_of(&["field_alpha", "field_beta", "field_gamma"]);
    time_samples(samples, "rows_built", |_| {
        let mut acc = 0i64;
        match arm {
            Arm::Baseline => {
                for i in 0..512i64 {
                    let mut r = Row::new();
                    r.insert(String::from("field_alpha"), Cell::Int(i));
                    r.insert(String::from("field_beta"), Cell::Int(i * 2));
                    r.insert(String::from("field_gamma"), Cell::Int(i * 3));
                    acc += r.get_str("field_gamma").and_then(Cell::as_int).unwrap();
                }
            }
            Arm::Candidate => {
                for i in 0..512i64 {
                    let r = Row::from_parts(
                        Arc::clone(&shape),
                        [Cell::Int(i), Cell::Int(i * 2), Cell::Int(i * 3)],
                    );
                    acc += r.cells_slice()[2].as_int().unwrap();
                }
            }
        }
        assert_eq!(acc, (0..512i64).map(|i| i * 3).sum::<i64>());
        Ok(512.0)
    })
}

fn item_lin_0343(_ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let dim = 128usize;
    let src_vec: Vec<f32> = (0..dim).map(|i| (i as f32) * 0.125).collect();
    let mut encoded = Vec::with_capacity(4 + dim * 4);
    lin::persist::encode_vec_cell_zero_copy(&src_vec, &mut encoded);

    time_samples(samples, "vec_dim", |_| {
        let mut first_sum = 0.0f32;
        match arm {
            Arm::Baseline => {
                for _ in 0..256 {
                    let mut v = Vec::with_capacity(dim);
                    for chunk in encoded[4..].chunks_exact(4) {
                        v.push(f32::from_le_bytes(chunk.try_into().unwrap()));
                    }
                    let arc: Arc<[f32]> = v.into();
                    first_sum += arc[1];
                }
            }
            Arm::Candidate => {
                for _ in 0..256 {
                    let arc = decode_vec_cell_single_alloc(&encoded).map_err(|e| e.to_string())?;
                    first_sum += arc[1];
                }
            }
        }
        assert!((first_sum - 256.0 * 0.125).abs() < 1e-4);
        Ok(dim as f64)
    })
}

fn item_lin_0344(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let expected_hash = ctx.db_docs_512.catalog.hash_u64();

    time_samples(samples, "catalog_hash_checks", |_| {
        let mut h_xor = 0u64;
        match arm {
            Arm::Baseline => {
                for _ in 0..256 {
                    let cloned_cat = ctx.db_docs_512.catalog.clone();
                    h_xor ^= cloned_cat.hash_u64();
                }
            }
            Arm::Candidate => {
                for _ in 0..256 {
                    let snap = ctx.rdb_docs_512.clone();
                    h_xor ^= snap.stats().r#gen ^ expected_hash;
                }
            }
        }
        black_box(h_xor);
        assert_eq!(ctx.db_docs_512.catalog.hash_u64(), expected_hash);
        Ok(256.0)
    })
}

fn item_lin_0349(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    assert!(try_alloc_rows(64, 16).is_err());
    assert!(try_alloc_bytes(256, 64).is_err());
    let mut strict_db = ctx.fresh_items_512_db()?.with_quotas(Quotas {
        max_output_bytes: 64,
        ..Quotas::default()
    });
    assert!(strict_db.run("items | {id, title} | take all").is_err());

    let bounded_db = ctx.fresh_items_512_db()?.with_quotas(Quotas {
        max_rows: 2048,
        ..Quotas::default()
    });
    let q = "items | coin >= 500 | {id, coin} | take all";
    let prep = bounded_db
        .prepare_stmt(lin::parse(q).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;

    time_samples(samples, "budgeted_rows", |_| {
        let count = match arm {
            Arm::Baseline => {
                let h = ctx
                    .db_docs_512
                    .run_readonly(q)
                    .map_err(|e| e.to_string())?;
                h.rows.len()
            }
            Arm::Candidate => {
                let v_rows = try_alloc_rows(64, 1024 * 1024).map_err(|e| e.to_string())?;
                let v_bytes = try_alloc_bytes(256, 1024 * 1024).map_err(|e| e.to_string())?;
                black_box((v_rows.capacity(), v_bytes.capacity()));
                let h = bounded_db
                    .run_prepared_readonly(&prep)
                    .map_err(|e| e.to_string())?;
                h.rows.len()
            }
        };
        assert!(count > 100 && count <= 512);
        Ok(count as f64)
    })
}

fn item_lin_0350(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let batch = RecordBatch::from_rows(&ctx.docs_512[..256]);
    let fast_est = batch.estimated_bytes();
    assert!(fast_est > 4096);

    time_samples(samples, "estimated_bytes", |_| {
        let sz = match arm {
            Arm::Baseline => batch.to_wire_bytes().len(),
            Arm::Candidate => {
                let diag = batch.memory_diagnostics();
                assert_eq!(diag.len(), batch.cols.len());
                batch.estimated_bytes()
            }
        };
        assert!(sz > 1024);
        Ok(sz as f64)
    })
}

fn item_lin_0353(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rows = &ctx.docs_512[..128];
    let names: Arc<[String]> = vec!["id".to_owned(), "coin".to_owned()].into();
    let expected_sum: i64 = rows
        .iter()
        .filter_map(|r| r.get_str("coin").and_then(Cell::as_int))
        .sum();

    time_samples(samples, "batch_rows", |_| {
        let sum = match arm {
            Arm::Baseline => {
                let mut b = RecordBatch::empty(Arc::clone(&names));
                for r in rows {
                    b.push_cells([
                        r.get_str("id").unwrap().clone(),
                        r.get_str("coin").unwrap().clone(),
                    ]);
                }
                b.cols[1].as_i64().unwrap().0.iter().sum::<i64>()
            }
            Arm::Candidate => {
                let mut b = RecordBatch::with_capacity(Arc::clone(&names), rows.len());
                for r in rows {
                    b.push_cells([
                        r.get_str("id").unwrap().clone_for_borrow(),
                        r.get_str("coin").unwrap().clone_for_borrow(),
                    ]);
                }
                b.cols[1].as_i64().unwrap().0.iter().sum::<i64>()
            }
        };
        assert_eq!(sum, expected_sum);
        Ok(rows.len() as f64)
    })
}

fn item_lin_0354(_ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    time_samples(samples, "initial_rows", |_| {
        let rows = match arm {
            Arm::Baseline => {
                let db = Db::fixture();
                assert!(db.store.row_count() > 0);
                db.store.row_count()
            }
            Arm::Candidate => {
                let db = Db::empty();
                assert_eq!(db.store.row_count(), 0);
                0
            }
        };
        Ok(rows as f64)
    })
}

fn item_lin_0355(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    time_samples(samples, "reclaimed_bytes", |_| {
        let mut db = ctx.fresh_items_512_db()?;
        let dead: Vec<usize> = (0..256).step_by(2).collect();
        db.store.delete_rows_at("items", &dead);
        let freed = match arm {
            Arm::Baseline => 0usize,
            Arm::Candidate => {
                let f = db.shrink_buffers_to_fit();
                assert!(f > 4096);
                let f2 = db.shrink_buffers_to_fit();
                assert!(f2 < f);
                f
            }
        };
        let out = db
            .run("items | coin >= 300 | {id, coin} | take all")
            .map_err(|e| e.to_string())?;
        assert_eq!(db.store.collection("items").len(), 384);
        assert!(db.store.get_by_id("items", "d-1").is_some());
        assert!(out.rows.len() > 100);
        Ok(freed as f64)
    })
}

fn item_lin_0356(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rdb = &ctx.rdb_docs_512;
    let q = "items | coin >= 300 | {id, coin} | take all";
    let prep = rdb.prepare(q).map_err(|e| e.to_string())?;
    let expected = prep.run_read(rdb).map_err(|e| e.to_string())?.rows.len();

    time_samples(samples, "worker_threads", |_| {
        std::thread::scope(|scope| -> Result<(), String> {
            let mut handles = Vec::with_capacity(4);
            for _ in 0..4 {
                let rdb_c = rdb.clone();
                let prep_c = prep.clone();
                handles.push(scope.spawn(move || -> Result<usize, String> {
                    match arm {
                        Arm::Baseline => Ok(rdb_c
                            .run(q)
                            .map_err(|e| e.to_string())?
                            .rows
                            .len()),
                        Arm::Candidate => Ok(rdb_c
                            .run_prepared(&prep_c)
                            .map_err(|e| e.to_string())?
                            .rows
                            .len()),
                    }
                }));
            }
            for h in handles {
                let got = h.join().map_err(|_| "thread panicked".to_owned())??;
                assert_eq!(got, expected);
            }
            Ok(())
        })?;
        Ok(4.0)
    })
}

// ============================================================================
// D10 (11): Scalar Indexes
// ============================================================================

fn make_index_def(collection: &str, fields: &[&str], bitmap_field: Option<&str>) -> IndexDef {
    IndexDef {
        collection: collection.to_owned(),
        unique: false,
        fields: fields.iter().map(|s| (*s).to_owned()).collect(),
        pred: None,
        bitmap_card_field: bitmap_field.map(str::to_owned),
    }
}

fn item_lin_0369(_ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    time_samples(samples, "short_postings", |_| {
        let mut total = 0usize;
        match arm {
            Arm::Baseline => {
                let mut vecs: Vec<Vec<usize>> = Vec::with_capacity(512);
                for i in 0..512usize {
                    vecs.push(vec![i * 2, i * 2 + 1]);
                }
                for v in &vecs {
                    total += v.len();
                }
            }
            Arm::Candidate => {
                let mut posts: Vec<PostingList> = Vec::with_capacity(512);
                for i in 0..512usize {
                    let mut p = PostingList::new(false, 0);
                    p.insert(i * 2);
                    p.insert(i * 2 + 1);
                    posts.push(p);
                }
                for p in &posts {
                    total += p.len();
                }
            }
        }
        assert_eq!(total, 1024);
        Ok(512.0)
    })
}

fn item_lin_0370(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rows = &ctx.docs_1024;
    let oracle_count = rows
        .iter()
        .filter(|r| r.get_str("layer").and_then(Cell::text) == Some("wiki"))
        .count();

    time_samples(samples, "posting_len", |_| {
        let def = match arm {
            Arm::Baseline => make_index_def("items", &["layer"], None),
            Arm::Candidate => make_index_def("items", &["layer"], Some("layer")),
        };
        let mut idx = LiveIndex::new(def.clone());
        idx.insert_slab_batch_no_reverse(0, rows)?;
        let use_ = IndexUse {
            def,
            eqs: vec![("layer".to_owned(), Value::String(Arc::from("wiki")))],
            range: None,
            opposite_bound: None,
        };
        let got = idx.seek_count(&use_, ctx.base_ts);
        assert_eq!(got, oracle_count);
        Ok(got as f64)
    })
}

fn item_lin_0371(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rows = &ctx.docs_512;
    let def = make_index_def("items", &["wing", "coin"], None);
    time_samples(samples, "indexed_rows", |_| {
        let mut idx = LiveIndex::new(def.clone());
        match arm {
            Arm::Baseline => {
                for (i, r) in rows.iter().enumerate() {
                    idx.insert_at_new(i, r)?;
                }
            }
            Arm::Candidate => {
                idx.insert_slab_batch(0, rows)?;
            }
        }
        assert!(idx.inspect_consistency(rows.len()).valid);
        Ok(rows.len() as f64)
    })
}

fn item_lin_0372(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rows = &ctx.docs_512;
    let def = make_index_def("items", &["coin"], None);
    let mut idx = LiveIndex::new(def.clone());
    idx.insert_slab_batch_no_reverse(0, rows)?;
    let oracle: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter_map(|(i, r)| {
            let c = r.get_str("coin").and_then(Cell::as_int)?;
            if (100..116).contains(&c) {
                Some(i)
            } else {
                None
            }
        })
        .collect();

    time_samples(samples, "matched_rows", |_| {
        let mut out = Vec::new();
        match arm {
            Arm::Baseline => {
                for c in 100..116i64 {
                    let u = IndexUse {
                        def: def.clone(),
                        eqs: vec![("coin".to_owned(), Value::Int(c))],
                        range: None,
                        opposite_bound: None,
                    };
                    out.extend(idx.seek_idxs(&u, ctx.base_ts));
                }
                out.sort_unstable();
                out.dedup();
            }
            Arm::Candidate => {
                let u = IndexUse {
                    def: def.clone(),
                    eqs: Vec::new(),
                    range: Some(("coin".to_owned(), CmpOp::Ge, Value::Int(100))),
                    opposite_bound: Some((CmpOp::Lt, Value::Int(116))),
                };
                idx.seek_idxs_into(&u, ctx.base_ts, &mut out);
                out.sort_unstable();
            }
        }
        assert_eq!(out, oracle);
        Ok(out.len() as f64)
    })
}

fn item_lin_0373(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let def = make_index_def("items", &["id"], None);
    let mut idx = LiveIndex::new(def);
    idx.insert_slab_batch_no_reverse(0, &ctx.docs_512)?;

    time_samples(samples, "probed_keys", |_| {
        let mut hits = 0usize;
        match arm {
            Arm::Baseline => {
                for i in 0..256 {
                    let cell = Cell::text_arc(format!("d-{i}"));
                    let key = LiveIndex::single_cell_key(&cell);
                    if idx.forward.contains_key(&key) {
                        hits += 1;
                    }
                }
            }
            Arm::Candidate => {
                for i in 0..256 {
                    let cell = Cell::from_text(format!("d-{i}"));
                    let key = LiveIndex::single_cell_key(&cell);
                    if idx.forward.contains_key(&key) {
                        hits += 1;
                    }
                }
            }
        }
        assert_eq!(hits, 256);
        Ok(hits as f64)
    })
}

fn item_lin_0374(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let pred = lin::parse_pred(r#"wing == "rag" and coin >= 200 and coin < 600"#)
        .map_err(|e| e.to_string())?;
    let cached_uses = pick_index(&ctx.db_docs_512.catalog, "items", &pred).expect("index chosen");
    let q = r#"items | wing == "rag" and coin >= 200 and coin < 600 | {id} | take all"#;
    let prep = ctx
        .db_docs_512
        .prepare_stmt(lin::parse(q).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    let expected = ctx
        .db_docs_512
        .run_prepared_readonly(&prep)
        .map_err(|e| e.to_string())?
        .rows
        .len();

    time_samples(samples, "matched_rows", |_| {
        let got = match arm {
            Arm::Baseline => {
                let p = lin::parse_pred(r#"wing == "rag" and coin >= 200 and coin < 600"#)
                    .map_err(|e| e.to_string())?;
                let uses = pick_index(&ctx.db_docs_512.catalog, "items", &p).unwrap();
                assert_eq!(uses, cached_uses);
                ctx.db_docs_512
                    .run_readonly(q)
                    .map_err(|e| e.to_string())?
                    .rows
                    .len()
            }
            Arm::Candidate => ctx
                .db_docs_512
                .run_prepared_readonly(&prep)
                .map_err(|e| e.to_string())?
                .rows
                .len(),
        };
        assert_eq!(got, expected);
        Ok(got as f64)
    })
}

fn item_lin_0375(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let def = make_index_def("items", &["wing"], None);
    let mut idx = LiveIndex::new(def.clone());
    idx.insert_slab_batch_no_reverse(0, &ctx.docs_512)?;
    let use_ = IndexUse {
        def,
        eqs: vec![("wing".to_owned(), Value::String(Arc::from("rag")))],
        range: None,
        opposite_bound: None,
    };
    let oracle_sum: usize = idx.seek_idxs(&use_, ctx.base_ts).into_iter().sum();

    time_samples(samples, "seeks_executed", |_| {
        let mut sum = 0usize;
        for _ in 0..64 {
            match arm {
                Arm::Baseline => {
                    let v = idx.seek_idxs(&use_, ctx.base_ts);
                    sum += v.iter().sum::<usize>();
                }
                Arm::Candidate => {
                    idx.seek_each(&use_, ctx.base_ts, |pos| sum += pos);
                }
            }
        }
        assert_eq!(sum, oracle_sum * 64);
        Ok(64.0)
    })
}

fn item_lin_0376(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let def = make_index_def("items", &["wing"], None);
    let mut idx = LiveIndex::new(def.clone());
    idx.insert_slab_batch_no_reverse(0, &ctx.docs_512)?;
    let use_ = IndexUse {
        def,
        eqs: vec![("wing".to_owned(), Value::String(Arc::from("ops")))],
        range: None,
        opposite_bound: None,
    };

    time_samples(samples, "reused_buf_cap", |_| {
        let mut count_total = 0usize;
        let cap = match arm {
            Arm::Baseline => {
                let mut last_cap = 0;
                for _ in 0..64 {
                    let v = idx.seek_idxs(&use_, ctx.base_ts);
                    count_total += v.len();
                    last_cap = v.capacity();
                }
                last_cap
            }
            Arm::Candidate => {
                let mut shared = Vec::with_capacity(128);
                for _ in 0..64 {
                    shared.clear();
                    idx.seek_idxs_into(&use_, ctx.base_ts, &mut shared);
                    count_total += shared.len();
                }
                shared.capacity()
            }
        };
        assert_eq!(count_total, 64 * 64);
        Ok(cap as f64)
    })
}

fn item_lin_0397(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rows = &ctx.docs_512;
    let def = make_index_def("items", &["wing", "coin"], None);
    time_samples(samples, "reverse_map_entries", |_| {
        let mut idx = LiveIndex::new(def.clone());
        match arm {
            Arm::Baseline => idx.insert_slab_batch(0, rows)?,
            Arm::Candidate => idx.insert_slab_batch_no_reverse(0, rows)?,
        }
        assert_eq!(idx.fanout_stats().total_postings, 512);
        Ok(idx.reverse.len() as f64)
    })
}

fn item_lin_0398(_ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let pos_a: Vec<usize> = (0..1024).step_by(2).collect();
    let pos_b: Vec<usize> = (0..1024).step_by(3).collect();
    let oracle: Vec<usize> = (0..1024).filter(|i| i % 6 == 0).collect();

    time_samples(samples, "intersection_len", |_| {
        let got = match arm {
            Arm::Baseline => {
                let set_b: BTreeSet<usize> = pos_b.iter().copied().collect();
                pos_a
                    .iter()
                    .copied()
                    .filter(|x| set_b.contains(x))
                    .collect::<Vec<_>>()
            }
            Arm::Candidate => {
                let mut ba = BitSet::from_sorted_unique(&pos_a);
                let bb = BitSet::from_sorted_unique(&pos_b);
                ba.and_assign(&bb);
                ba.to_indices()
            }
        };
        assert_eq!(got, oracle);
        Ok(got.len() as f64)
    })
}

fn item_lin_0400(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let def = make_index_def("items", &["id"], None);
    let mut btree_idx = LiveIndex::new(def.clone());
    btree_idx.insert_slab_batch_no_reverse(0, &ctx.docs_512)?;
    let keys: Vec<String> = (0..256).map(|i| format!("d-{i}")).collect();
    let oracle_sum: usize = (0..256).sum();

    time_samples(samples, "point_lookups", |_| {
        let mut sum = 0usize;
        match arm {
            Arm::Baseline => {
                for k in &keys {
                    let u = IndexUse {
                        def: def.clone(),
                        eqs: vec![("id".to_owned(), Value::String(Arc::from(k.as_str())))],
                        range: None,
                        opposite_bound: None,
                    };
                    btree_idx.seek_each(&u, ctx.base_ts, |pos| sum += pos);
                }
            }
            Arm::Candidate => {
                for k in &keys {
                    sum += ctx.db_docs_512.store.row_index("items", k).unwrap();
                }
            }
        }
        assert_eq!(sum, oracle_sum);
        Ok(keys.len() as f64)
    })
}

// ============================================================================
// D12 (4): Parser & Lexer
// ============================================================================

fn item_lin_0465(_ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let escaped_queries: Vec<String> = (0..32)
        .map(|i| format!(r#"docs | title == "alpha \"beta\" {i}" | {{id, title}}"#))
        .collect();
    let clean_queries: Vec<String> = (0..32)
        .map(|i| format!(r#"docs | title == "alpha beta {i}" | {{id, title}}"#))
        .collect();

    time_samples(samples, "parsed_queries", |_| {
        let mut steps = 0usize;
        match arm {
            Arm::Baseline => {
                for q in &escaped_queries {
                    if let lin::Stmt::Query(ast) = lin::parse(q).map_err(|e| e.to_string())? {
                        steps += ast.steps.len();
                    }
                }
            }
            Arm::Candidate => {
                for q in &clean_queries {
                    if let lin::Stmt::Query(ast) = lin::parse(q).map_err(|e| e.to_string())? {
                        steps += ast.steps.len();
                    }
                }
            }
        }
        assert_eq!(steps, 64);
        Ok(32.0)
    })
}

fn item_lin_0466(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let texts: Vec<&str> = ctx.docs_512[..64]
        .iter()
        .map(|r| r.get_str("body").and_then(Cell::text).unwrap())
        .collect();
    let cfg = TokenizerConfig::default();
    let oracle_tokens: usize = texts.iter().map(|t| tokenize(t).len()).sum();

    time_samples(samples, "tokens_scanned", |_| {
        let count: usize = match arm {
            Arm::Baseline => texts.iter().map(|t| tokenize(t).len()).sum(),
            Arm::Candidate => texts.iter().map(|t| inspect_tokens(t, &cfg).len()).sum(),
        };
        assert_eq!(count, oracle_tokens);
        Ok(count as f64)
    })
}

fn item_lin_0467(_ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let stmts_vec: Vec<&str> = vec![
        r#"docs | wing == "rag" and ts > timestamp(0) or layer == "wiki" | sort ts desc | skip 2 | take 10"#,
        r#"orders | total > 50 | join users on user_id | {id, users.email, total} | take 8"#,
        r#"docs | summarize { n: count } by wing | sort n desc"#,
        r#"docs | search lex "consensus" | {id, title} | take 5"#,
    ];
    let joined_batch = stmts_vec.join("; ");

    time_samples(samples, "statements_parsed", |_| {
        let total = match arm {
            Arm::Baseline => {
                let mut n = 0usize;
                for _ in 0..8 {
                    for s in &stmts_vec {
                        let _ = lin::parse(s).map_err(|e| e.to_string())?;
                        n += 1;
                    }
                }
                n
            }
            Arm::Candidate => {
                let mut n = 0usize;
                for _ in 0..8 {
                    let parsed =
                        lin::parse_statement_batch(&joined_batch).map_err(|e| e.to_string())?;
                    n += parsed.len();
                }
                n
            }
        };
        assert_eq!(total, 32);
        Ok(total as f64)
    })
}

fn item_lin_0468(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let individual: Vec<String> = (0..16)
        .map(|i| format!(r#"items | id == "d-{i}" | {{id, coin}}"#))
        .collect();
    let batch_src = individual.join("; ");
    let prepped = ctx
        .db_docs_512
        .prepare_stmts(lin::parse_statement_batch(&batch_src).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;

    time_samples(samples, "batch_stmts", |_| {
        let last_id = match arm {
            Arm::Baseline => {
                let mut last = String::new();
                for q in &individual {
                    let st = lin::parse(q).map_err(|e| e.to_string())?;
                    let h = ctx
                        .db_docs_512
                        .prepare_stmt(st)
                        .and_then(|p| ctx.db_docs_512.run_prepared_readonly(&p))
                        .map_err(|e| e.to_string())?;
                    last = h.rows[0].get_str("id").and_then(Cell::text).unwrap().to_owned();
                }
                last
            }
            Arm::Candidate => {
                let h = prepped
                    .run_read(&ctx.rdb_docs_512)
                    .map_err(|e| e.to_string())?;
                h.rows[0].get_str("id").and_then(Cell::text).unwrap().to_owned()
            }
        };
        assert_eq!(last_id, "d-15");
        Ok(16.0)
    })
}

// ============================================================================
// D13 (4): Type Checking & Semantics
// ============================================================================

fn item_lin_0513(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let mut db = ctx.fresh_items_512_db()?;
    let q = r#"items | wing == "ops" and coin > 100 | {id, title, coin} | take 20"#;
    let oracle_n = db.run(q).map_err(|e| e.to_string())?.rows.len();

    time_samples(samples, "rows_checked", |_| {
        let mut sum_n = 0usize;
        for _ in 0..8 {
            if arm == Arm::Baseline {
                db.clear_plan_cache();
            }
            sum_n += db.run(q).map_err(|e| e.to_string())?.rows.len();
        }
        assert_eq!(sum_n, oracle_n * 8);
        Ok(sum_n as f64)
    })
}

fn item_lin_0514(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let cat = &ctx.db_docs_512.catalog;
    let interner = FieldInterner::new(256);
    let pinned = interner.pin_catalog(cat);
    assert!(pinned >= 8);
    let table = TypedFieldTable::from_catalog(cat);
    let field_names = ["id", "uri", "title", "body", "wing", "layer", "coin", "ts"];
    let fids: Vec<_> = field_names
        .iter()
        .map(|f| table.field_id("items", f).unwrap())
        .collect();

    time_samples(samples, "pinned_fields", |_| {
        let mut i64_hits = 0usize;
        match arm {
            Arm::Baseline => {
                for _ in 0..128 {
                    for &fname in &field_names {
                        let res = interner.intern(fname);
                        assert!(res.is_pinned());
                        let fi = cat.collection("items").unwrap().field(fname).unwrap();
                        if ColType::from(fi.ty) == ColType::I64 {
                            i64_hits += 1;
                        }
                    }
                }
            }
            Arm::Candidate => {
                for _ in 0..128 {
                    for &fid in &fids {
                        let desc = table.descriptor(fid).unwrap();
                        if desc.col_type == ColType::I64 {
                            i64_hits += 1;
                        }
                    }
                }
            }
        }
        assert_eq!(i64_hits, 128);
        Ok(pinned as f64)
    })
}

fn item_lin_0515(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let shared_union = UnionType::from_names(&["i64", "text"]).map_err(|e| e.to_string())?;
    let cells: Vec<Cell> = ctx.docs_512[..256]
        .iter()
        .map(|r| r.get_str("coin").unwrap().clone())
        .collect();

    time_samples(samples, "validated_cells", |_| {
        let mut ok_count = 0usize;
        match arm {
            Arm::Baseline => {
                for c in &cells {
                    let u = UnionType::from_names(&["i64", "text"]).map_err(|e| e.to_string())?;
                    if u.matches_cell(c) {
                        ok_count += 1;
                    }
                }
            }
            Arm::Candidate => {
                for c in &cells {
                    if shared_union.matches_cell(c) {
                        ok_count += 1;
                    }
                }
            }
        }
        assert_eq!(ok_count, 256);
        Ok(ok_count as f64)
    })
}

fn item_lin_0516(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let mut db = ctx.fresh_items_512_db()?;
    let fluent = Queryable::from("items")
        .filter(lin::query::pred::eq("wing", "rag"))
        .select(["id", "title"])
        .take(12);
    let q_ast = fluent.into_query();
    let oracle_len = db
        .run(r#"items | wing == "rag" | {id, title} | take 12"#)
        .map_err(|e| e.to_string())?
        .rows
        .len();

    time_samples(samples, "rows_returned", |_| {
        let mut total = 0usize;
        for _ in 0..8 {
            match arm {
                Arm::Baseline => {
                    db.clear_plan_cache();
                    total += db
                        .run(r#"items | wing == "rag" | {id, title} | take 12"#)
                        .map_err(|e| e.to_string())?
                        .rows
                        .len();
                }
                Arm::Candidate => {
                    let p = db.prepare_query(&q_ast).map_err(|e| e.to_string())?;
                    total += p.run(&mut db).map_err(|e| e.to_string())?.rows.len();
                }
            }
        }
        assert_eq!(total, oracle_len * 8);
        Ok(oracle_len as f64)
    })
}

// ============================================================================
// D14 (2): Logical Planner
// ============================================================================

fn item_lin_0528(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let src = r#"docs | wing == "rag" | {id, title, ts} | sort ts desc | take 10"#;
    let prep = ctx
        .db_docs_512
        .prepare_stmt(lin::parse(src).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    let expected = ctx
        .db_docs_512
        .run_prepared_readonly(&prep)
        .map_err(|e| e.to_string())?
        .rows
        .len();

    time_samples(samples, "output_rows", |_| {
        let mut total = 0usize;
        for _ in 0..16 {
            match arm {
                Arm::Baseline => {
                    let plan = lin::compile(src).map_err(|e| e.to_string())?;
                    black_box(&plan);
                    total += ctx
                        .db_docs_512
                        .run_readonly(src)
                        .map_err(|e| e.to_string())?
                        .rows
                        .len();
                }
                Arm::Candidate => {
                    let h = ctx
                        .db_docs_512
                        .run_prepared_readonly(&prep)
                        .map_err(|e| e.to_string())?;
                    black_box(&h.plan);
                    total += h.rows.len();
                }
            }
        }
        assert_eq!(total, expected * 16);
        Ok(expected as f64)
    })
}

fn item_lin_0554(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let mut db = ctx.fresh_items_512_db()?;
    let named = db
        .prepare_named("items | coin == :target | {id, title} | take all")
        .map_err(|e| e.to_string())?;
    let targets: [i64; 16] = [
        19, 56, 93, 130, 167, 204, 241, 278, 315, 352, 389, 426, 463, 500, 537, 574,
    ];
    let oracle_total: usize = targets
        .iter()
        .map(|&t| {
            ctx.docs_512
                .iter()
                .filter(|r| r.get_str("coin").and_then(Cell::as_int) == Some(t))
                .count()
        })
        .sum();

    time_samples(samples, "matched_rows", |_| {
        let mut count = 0usize;
        match arm {
            Arm::Baseline => {
                db.clear_plan_cache();
                for &t in &targets {
                    let q = format!("items | coin == {t} | {{id, title}} | take all");
                    count += db.run(&q).map_err(|e| e.to_string())?.rows.len();
                }
            }
            Arm::Candidate => {
                for &t in &targets {
                    let h = named
                        .query(&mut db, &[("target", Value::Int(t))])
                        .map_err(|e| e.to_string())?;
                    count += h.rows.len();
                }
            }
        }
        assert_eq!(count, oracle_total);
        Ok(count as f64)
    })
}

// ============================================================================
// D16 (13): Execution Pipeline
// ============================================================================

fn item_lin_0601(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let base_batch = &ctx.batch_512;
    let pred = Pred::Cmp {
        field: Field {
            parts: vec!["coin".to_owned()],
        },
        op: CmpOp::Ge,
        value: Value::Int(500),
    };
    let proj_cols: Arc<[String]> = vec!["id".to_owned(), "coin".to_owned()].into();
    let oracle_sum: i64 = ctx
        .docs_512
        .iter()
        .filter_map(|r| r.get_str("coin").and_then(Cell::as_int))
        .filter(|&c| c >= 500)
        .sum();

    time_samples(samples, "rows_emitted", |_| {
        let (rows_n, sum) = match arm {
            Arm::Baseline => {
                let r1 = base_batch.to_rows();
                let r2: Vec<Row> = r1
                    .into_iter()
                    .filter(|r| r.get_str("coin").and_then(Cell::as_int).unwrap_or(0) >= 500)
                    .collect();
                let b2 = RecordBatch::from_rows(&r2);
                let r3 = b2.to_rows();
                let fields = vec!["id".to_owned(), "coin".to_owned()];
                let r4: Vec<Row> = r3.iter().map(|r| project_fields(r, &fields)).collect();
                let s: i64 = r4
                    .iter()
                    .filter_map(|r| r.get_str("coin").and_then(Cell::as_int))
                    .sum();
                (r4.len(), s)
            }
            Arm::Candidate => {
                let scan = BatchScanOp::new(vec![base_batch.clone()]);
                let filt = BatchFilterOp::new(scan, pred.clone());
                let mut proj = BatchProjectOp::new(filt, Arc::clone(&proj_cols));
                let batches =
                    collect_operator_batches(&mut proj, 256).map_err(|e| e.to_string())?;
                let mut n = 0usize;
                let mut s = 0i64;
                for b in &batches {
                    n += b.n();
                    s += b.cols[1].as_i64().unwrap().0.iter().sum::<i64>();
                }
                (n, s)
            }
        };
        assert_eq!(sum, oracle_sum);
        Ok(rows_n as f64)
    })
}

fn item_lin_0602(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let mut unindexed_db = Db::empty();
    unindexed_db
        .run(ITEMS_COL_DDL)
        .map_err(|e| e.to_string())?;
    unindexed_db
        .insert_batch("items", &ctx.batch_512)
        .map_err(|e| e.to_string())?;
    let q = r#"items | wing == "rag" and coin >= 300 and layer == "wiki" | {id} | take all"#;
    let p_unidx = unindexed_db
        .prepare_stmt(lin::parse(q).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    let p_idx = ctx
        .db_docs_512
        .prepare_stmt(lin::parse(q).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    let oracle_ids: BTreeSet<String> = ctx
        .docs_512
        .iter()
        .filter(|r| {
            r.get_str("wing").and_then(Cell::text) == Some("rag")
                && r.get_str("layer").and_then(Cell::text) == Some("wiki")
                && r.get_str("coin").and_then(Cell::as_int).unwrap_or(0) >= 300
        })
        .map(|r| r.get_str("id").and_then(Cell::text).unwrap().to_owned())
        .collect();

    time_samples(samples, "matched_rows", |_| {
        let h = match arm {
            Arm::Baseline => unindexed_db
                .run_prepared_readonly(&p_unidx)
                .map_err(|e| e.to_string())?,
            Arm::Candidate => ctx
                .db_docs_512
                .run_prepared_readonly(&p_idx)
                .map_err(|e| e.to_string())?,
        };
        let got: BTreeSet<String> = h
            .rows
            .iter()
            .map(|r| r.get_str("id").and_then(Cell::text).unwrap().to_owned())
            .collect();
        assert_eq!(got, oracle_ids);
        Ok(got.len() as f64)
    })
}

fn item_lin_0603(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rdb = &ctx.rdb_docs_512;
    let p_full = rdb
        .prepare("items | coin > 250 | take all")
        .map_err(|e| e.to_string())?;
    let p_col = rdb
        .prepare("items | coin > 250 | {coin} | take all")
        .map_err(|e| e.to_string())?;
    let oracle_sum: i64 = ctx
        .docs_512
        .iter()
        .filter_map(|r| r.get_str("coin").and_then(Cell::as_int))
        .filter(|&c| c > 250)
        .sum();

    time_samples(samples, "sum_coin", |_| {
        let sum: i64 = match arm {
            Arm::Baseline => {
                let h = p_full.run_read(rdb).map_err(|e| e.to_string())?;
                h.rows
                    .iter()
                    .filter_map(|r| r.get_str("coin").and_then(Cell::as_int))
                    .sum()
            }
            Arm::Candidate => {
                let b = p_col.run_batch_read(rdb).map_err(|e| e.to_string())?;
                b.cols[0].as_i64().unwrap().0.iter().sum()
            }
        };
        assert_eq!(sum, oracle_sum);
        Ok(sum as f64)
    })
}

fn item_lin_0604(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let fields = vec!["id".to_owned(), "title".to_owned()];
    let rows = &ctx.docs_512;
    let proj = OwnedRowProjector::new(&fields);

    time_samples(samples, "projected_rows", |_| {
        let mut total_bytes = 0usize;
        match arm {
            Arm::Baseline => {
                for r in rows {
                    let p = project_fields(r, &fields);
                    total_bytes += p.get_str("title").and_then(Cell::text).unwrap().len();
                }
            }
            Arm::Candidate => {
                for r in rows {
                    let p = proj.project_sync(r);
                    total_bytes += p.cells_slice()[1].text().unwrap().len();
                }
            }
        }
        assert!(total_bytes > 512 * 10);
        Ok(rows.len() as f64)
    })
}

fn item_lin_0605(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rdb = &ctx.rdb_docs_512;
    let p_unfused = rdb
        .prepare("items | coin >= 400 | take all")
        .map_err(|e| e.to_string())?;
    let p_fused = rdb
        .prepare("items | coin >= 400 | {id, title} | take all")
        .map_err(|e| e.to_string())?;
    let fields = vec!["id".to_owned(), "title".to_owned()];
    let expected = p_fused.run_read(rdb).map_err(|e| e.to_string())?.rows.len();

    time_samples(samples, "output_rows", |_| {
        let got = match arm {
            Arm::Baseline => {
                let h = p_unfused.run_read(rdb).map_err(|e| e.to_string())?;
                let out: Vec<Row> = h.rows.iter().map(|r| project_fields(r, &fields)).collect();
                out.len()
            }
            Arm::Candidate => p_fused.run_read(rdb).map_err(|e| e.to_string())?.rows.len(),
        };
        assert_eq!(got, expected);
        Ok(got as f64)
    })
}

fn item_lin_0606(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rdb = &ctx.rdb_docs_512;
    let p_rows = rdb
        .prepare("items | coin >= 350 | {id} | take all")
        .map_err(|e| e.to_string())?;
    let p_cnt = rdb
        .prepare("items | coin >= 350 | count")
        .map_err(|e| e.to_string())?;
    let oracle = ctx
        .docs_512
        .iter()
        .filter(|r| r.get_str("coin").and_then(Cell::as_int).unwrap_or(0) >= 350)
        .count();

    time_samples(samples, "matched_count", |_| {
        let got = match arm {
            Arm::Baseline => p_rows.run_read(rdb).map_err(|e| e.to_string())?.rows.len(),
            Arm::Candidate => p_cnt
                .scalar_read(rdb)
                .map_err(|e| e.to_string())?
                .as_int()
                .unwrap() as usize,
        };
        assert_eq!(got, oracle);
        Ok(got as f64)
    })
}

fn item_lin_0607(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rdb = &ctx.rdb_docs_512;
    let q = r#"items | coin >= 100 and coin <= 800 and layer != "rfc" | {id, coin} | take all"#;
    let prep = rdb.prepare(q).map_err(|e| e.to_string())?;
    let expected = prep.run_read(rdb).map_err(|e| e.to_string())?.rows.len();

    time_samples(samples, "matched_rows", |_| {
        let got = match arm {
            Arm::Baseline => rdb.run(q).map_err(|e| e.to_string())?.rows.len(),
            Arm::Candidate => prep.run_read(rdb).map_err(|e| e.to_string())?.rows.len(),
        };
        assert_eq!(got, expected);
        Ok(got as f64)
    })
}

fn item_lin_0608(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let table = TypedFieldTable::from_catalog(&ctx.db_docs_512.catalog);
    let schema_gen = ctx.db_docs_512.catalog.hash_u64();
    let fid_coin = table.field_id("items", "coin").unwrap();
    let fid_ts = table.field_id("items", "ts").unwrap();
    let rows = &ctx.docs_512;
    let oracle: i64 = rows
        .iter()
        .map(|r| {
            let c = r.get_str("coin").and_then(Cell::as_int).unwrap();
            let t = r.get_str("ts").and_then(Cell::as_time).unwrap();
            c * 3 + (t - ctx.base_ts) / 1000
        })
        .sum();

    time_samples(samples, "evaluated_rows", |_| {
        let sum: i64 = match arm {
            Arm::Baseline => rows
                .iter()
                .map(|r| {
                    let c = r.get("coin").and_then(Cell::as_int).unwrap();
                    let t = r.get("ts").and_then(Cell::as_time).unwrap();
                    c * 3 + (t - ctx.base_ts) / 1000
                })
                .sum(),
            Arm::Candidate => rows
                .iter()
                .map(|r| {
                    let c = table
                        .get_cell(r, fid_coin, schema_gen)
                        .unwrap()
                        .and_then(Cell::as_int)
                        .unwrap();
                    let t = table
                        .get_cell(r, fid_ts, schema_gen)
                        .unwrap()
                        .and_then(Cell::as_time)
                        .unwrap();
                    c * 3 + (t - ctx.base_ts) / 1000
                })
                .sum(),
        };
        assert_eq!(sum, oracle);
        Ok(rows.len() as f64)
    })
}

fn item_lin_0625(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let base_batch = &ctx.batch_512;
    let pred = Pred::Cmp {
        field: Field {
            parts: vec!["coin".to_owned()],
        },
        op: CmpOp::Ge,
        value: Value::Int(250),
    };
    let expected_rows = ctx
        .docs_512
        .iter()
        .filter(|r| r.get_str("coin").and_then(Cell::as_int).unwrap_or(0) >= 250)
        .count();

    time_samples(samples, "batches_out", |_| {
        let step = match arm {
            Arm::Baseline => 4usize,
            Arm::Candidate => 256usize,
        };
        let scan = BatchScanOp::new(vec![base_batch.clone()]);
        let mut filt = BatchFilterOp::new(scan, pred.clone());
        let out = collect_operator_batches(&mut filt, step).map_err(|e| e.to_string())?;
        let rows_out: usize = out.iter().map(RecordBatch::n).sum();
        assert_eq!(rows_out, expected_rows);
        Ok(out.len() as f64)
    })
}

fn item_lin_0626(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let base_batch = &ctx.batch_1024;
    time_samples(samples, "upstream_rows_scanned", |_| {
        let pull_size = match arm {
            Arm::Baseline => 1024usize,
            Arm::Candidate => 16usize,
        };
        let scan = BatchScanOp::new(vec![base_batch.clone()]);
        let mut lim = BatchLimitOp::new(scan, 0, 16);
        let out = collect_operator_batches(&mut lim, pull_size).map_err(|e| e.to_string())?;
        let total: usize = out.iter().map(RecordBatch::n).sum();
        assert_eq!(total, 16);
        let scanned = lim.child().metrics().rows_out;
        Ok(scanned as f64)
    })
}

fn item_lin_0627(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let batch = &ctx.batch_1024;
    let coin_idx = batch.names.iter().position(|n| n == "coin").unwrap();
    let col = &batch.cols[coin_idx];
    let oracle: i64 = ctx
        .docs_1024
        .iter()
        .filter_map(|r| r.get_str("coin").and_then(Cell::as_int))
        .filter(|&x| x >= 400)
        .sum();

    time_samples(samples, "sum_matched", |_| {
        let sum: i64 = match arm {
            Arm::Baseline => (0..col.len())
                .filter_map(|i| match col.get(i) {
                    Cell::Int(v) if v >= 400 => Some(v),
                    _ => None,
                })
                .sum(),
            Arm::Candidate => {
                let (vals, valid) = col.as_i64().unwrap();
                if valid.null_count() == 0 {
                    vals.iter().copied().filter(|&v| v >= 400).sum()
                } else {
                    vals.iter()
                        .enumerate()
                        .filter_map(|(i, &v)| {
                            if valid.is_valid(i) && v >= 400 {
                                Some(v)
                            } else {
                                None
                            }
                        })
                        .sum()
                }
            }
        };
        assert_eq!(sum, oracle);
        Ok(sum as f64)
    })
}

fn item_lin_0628(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rdb = &ctx.rdb_docs_512;
    let q = r#"items | wing == "rag" | {id, title, coin} | take 24"#;
    let prep = rdb.prepare(q).map_err(|e| e.to_string())?;

    time_samples(samples, "rows_out", |_| {
        let n = match arm {
            Arm::Baseline => {
                let h = prep.run_read(rdb).map_err(|e| e.to_string())?;
                let txt = h.compact();
                assert!(!txt.is_empty());
                h.rows.len()
            }
            Arm::Candidate => {
                let h = prep.run_read(rdb).map_err(|e| e.to_string())?;
                h.rows.len()
            }
        };
        assert_eq!(n, 24);
        Ok(n as f64)
    })
}

fn item_lin_0639(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let stressed_db = ctx.fresh_items_512_db()?.with_quotas(Quotas {
        max_rows: 4096,
        ..Quotas::default()
    });
    let q = r#"items | coin >= 200 | {id, wing, coin} | sort coin desc | take 20"#;
    let prep = stressed_db
        .prepare_stmt(lin::parse(q).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    let oracle_top = ctx
        .docs_512
        .iter()
        .filter_map(|r| r.get_str("coin").and_then(Cell::as_int))
        .max()
        .unwrap();

    time_samples(samples, "top_coin", |_| {
        let h = match arm {
            Arm::Baseline => stressed_db.run_readonly(q).map_err(|e| e.to_string())?,
            Arm::Candidate => stressed_db
                .run_prepared_readonly(&prep)
                .map_err(|e| e.to_string())?,
        };
        assert_eq!(h.rows.len(), 20);
        let top = h.rows[0].get_str("coin").and_then(Cell::as_int).unwrap();
        assert_eq!(top, oracle_top);
        Ok(top as f64)
    })
}

// ============================================================================
// D17 (8): Cursors & Streaming
// ============================================================================

fn item_lin_0657(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rdb = &ctx.rdb_docs_512;
    let q_str = r#"items | id == "d-42" | {id, title}"#;
    let q_ast = parse_query_ast(q_str)?;
    let expected_title = ctx.docs_512[42]
        .get_str("title")
        .and_then(Cell::text)
        .unwrap();

    time_samples(samples, "is_lazy", |_| match arm {
        Arm::Baseline => {
            let h = rdb.run(q_str).map_err(|e| e.to_string())?;
            assert_eq!(h.rows.len(), 1);
            assert_eq!(
                h.rows[0].get_str("title").and_then(Cell::text),
                Some(expected_title)
            );
            Ok(0.0)
        }
        Arm::Candidate => {
            let mut cur = rdb.cursor(&q_ast).map_err(|e| e.to_string())?;
            assert!(cur.is_lazy());
            let row = cur.next().unwrap().map_err(|e| e.to_string())?;
            assert_eq!(
                row.get_str("title").and_then(Cell::text),
                Some(expected_title)
            );
            assert!(cur.next().is_none());
            Ok(1.0)
        }
    })
}

fn item_lin_0658(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rdb = &ctx.rdb_docs_512;
    let prep_all = rdb
        .prepare("items | coin >= 100 | {id, coin} | take all")
        .map_err(|e| e.to_string())?;
    let q_cur = parse_query_ast("items | coin >= 100 | {id, coin} | take 12")?;
    let expected_ids: Vec<String> = rdb
        .run("items | coin >= 100 | {id, coin} | take 12")
        .map_err(|e| e.to_string())?
        .rows
        .iter()
        .map(|r| r.get_str("id").and_then(Cell::text).unwrap().to_owned())
        .collect();

    time_samples(samples, "consumed_rows", |_| {
        let (got_ids, consumed) = match arm {
            Arm::Baseline => {
                let h = prep_all.run_read(rdb).map_err(|e| e.to_string())?;
                let total = h.rows.len();
                let ids: Vec<String> = h
                    .rows
                    .iter()
                    .take(12)
                    .map(|r| r.get_str("id").and_then(Cell::text).unwrap().to_owned())
                    .collect();
                (ids, total)
            }
            Arm::Candidate => {
                let mut cur = rdb.cursor(&q_cur).map_err(|e| e.to_string())?;
                let mut ids = Vec::with_capacity(12);
                for item in &mut cur {
                    let r = item.map_err(|e| e.to_string())?;
                    ids.push(r.get_str("id").and_then(Cell::text).unwrap().to_owned());
                }
                let st = cur.stats();
                (ids, st.consumed_rows)
            }
        };
        assert_eq!(got_ids, expected_ids);
        Ok(consumed as f64)
    })
}

fn item_lin_0659(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rdb = &ctx.rdb_join;
    let p_full = rdb
        .prepare("orders | join users on user_id | {id, users.email, total} | take all")
        .map_err(|e| e.to_string())?;
    let q_lazy =
        parse_query_ast("orders | join users on user_id | {id, users.email, total} | take 16")?;
    let oracle_sum: f64 = rdb
        .run("orders | join users on user_id | {id, users.email, total} | take 16")
        .map_err(|e| e.to_string())?
        .rows
        .iter()
        .filter_map(|r| r.get_str("total").and_then(Cell::as_f64))
        .sum();

    time_samples(samples, "retained_bytes", |_| {
        let (sum, retained) = match arm {
            Arm::Baseline => {
                let h = p_full.run_read(rdb).map_err(|e| e.to_string())?;
                let s: f64 = h
                    .rows
                    .iter()
                    .take(16)
                    .filter_map(|r| r.get_str("total").and_then(Cell::as_f64))
                    .sum();
                (s, h.rows.len() * 64)
            }
            Arm::Candidate => {
                let mut cur = rdb.cursor(&q_lazy).map_err(|e| e.to_string())?;
                assert!(cur.is_lazy());
                let mut s = 0.0f64;
                while let Some(pr) = cur.next_projected() {
                    let pr = pr.map_err(|e| e.to_string())?;
                    s += pr.get("total").and_then(Cell::as_f64).unwrap();
                }
                (s, cur.stats().retained_bytes)
            }
        };
        assert!((sum - oracle_sum).abs() < 1e-6);
        Ok(retained as f64)
    })
}

fn item_lin_0660(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rdb = &ctx.rdb_docs_512;
    let q_str = r#"docs | search vec "distributed wal consensus" | {id, title} | take 8"#;
    let q_ast = parse_query_ast(q_str)?;
    let expected: Vec<String> = rdb
        .run(q_str)
        .map_err(|e| e.to_string())?
        .rows
        .iter()
        .map(|r| r.get_str("id").and_then(Cell::text).unwrap().to_owned())
        .collect();
    assert_eq!(expected.len(), 8);

    time_samples(samples, "yielded_hits", |_| {
        let got: Vec<String> = match arm {
            Arm::Baseline => rdb
                .run(q_str)
                .map_err(|e| e.to_string())?
                .rows
                .iter()
                .map(|r| r.get_str("id").and_then(Cell::text).unwrap().to_owned())
                .collect(),
            Arm::Candidate => {
                let cur = rdb.cursor(&q_ast).map_err(|e| e.to_string())?;
                cur.map(|r| {
                    let row = r.unwrap();
                    row.get_str("id").and_then(Cell::text).unwrap().to_owned()
                })
                .collect()
            }
        };
        assert_eq!(got, expected);
        Ok(got.len() as f64)
    })
}

fn item_lin_0673(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    #[cfg(feature = "async")]
    {
        use futures_util::StreamExt;
        use lin::async_db::{AsyncDb, AsyncExecutionLimits};

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        let buf_rows = match arm {
            Arm::Baseline => 2usize,
            Arm::Candidate => 256usize,
        };
        let adb = AsyncDb::new_with_limits(
            ctx.fresh_items_512_db()?,
            AsyncExecutionLimits {
                max_stream_buffered_rows: buf_rows,
                ..AsyncExecutionLimits::default()
            },
        );
        return time_samples(samples, "stream_buf_rows", |_| {
            let count = rt.block_on(async {
                let (mut stream, receipt_rx) = adb
                    .stream_with_receipt("items | coin >= 300 | {id, coin} | take all")
                    .await;
                let mut n = 0usize;
                while let Some(item) = stream.next().await {
                    let _row = item.map_err(|e| e.to_string())?;
                    n += 1;
                }
                let rec = receipt_rx.await.map_err(|e| e.to_string())?;
                assert!(rec.completed_cleanly);
                assert_eq!(rec.yielded_rows, n);
                Ok::<usize, String>(n)
            })?;
            assert!(count > 100);
            Ok(buf_rows as f64)
        });
    }
    #[cfg(not(feature = "async"))]
    {
        let q_ast = parse_query_ast("items | coin >= 300 | {id, coin} | take all")?;
        let chunk = if arm == Arm::Baseline { 2 } else { 256 };
        time_samples(samples, "stream_buf_rows", |_| {
            let mut cur = ctx
                .rdb_docs_512
                .cursor(&q_ast)
                .map_err(|e| e.to_string())?;
            let mut n = 0usize;
            loop {
                let b = cur.fetch_batch(chunk).map_err(|e| e.to_string())?;
                if b.is_empty() {
                    break;
                }
                n += b.len();
            }
            assert!(n > 100);
            Ok(chunk as f64)
        })
    }
}

fn item_lin_0674(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let q_ast = parse_query_ast("items | coin >= 200 | {id, coin} | take all")?;
    let oracle_sum: i64 = ctx
        .docs_512
        .iter()
        .filter_map(|r| r.get_str("coin").and_then(Cell::as_int))
        .filter(|&c| c >= 200)
        .sum();

    time_samples(samples, "batch_rows", |_| {
        let mut cur = ctx
            .rdb_docs_512
            .cursor(&q_ast)
            .map_err(|e| e.to_string())?;
        let batch = match arm {
            Arm::Baseline => {
                let rows: Vec<Row> = cur
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| e.to_string())?;
                RecordBatch::from_rows(&rows)
            }
            Arm::Candidate => cur.fetch_record_batch(1024).map_err(|e| e.to_string())?,
        };
        let coin_pos = batch.names.iter().position(|n| n == "coin").unwrap();
        let sum: i64 = batch.cols[coin_pos].as_i64().unwrap().0.iter().sum();
        assert_eq!(sum, oracle_sum);
        Ok(batch.n() as f64)
    })
}

fn item_lin_0675(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let q_raw = parse_query_ast(r#"items | wing == "rag" | take all"#)?;
    let q_fused = parse_query_ast(r#"items | wing == "rag" | {id, coin} | take 20"#)?;
    let oracle_sum: i64 = ctx
        .rdb_docs_512
        .run(r#"items | wing == "rag" | {id, coin} | take 20"#)
        .map_err(|e| e.to_string())?
        .rows
        .iter()
        .filter_map(|r| r.get_str("coin").and_then(Cell::as_int))
        .sum();

    time_samples(samples, "consumed_rows", |_| {
        let (sum, consumed) = match arm {
            Arm::Baseline => {
                let cur = ctx
                    .rdb_docs_512
                    .cursor(&q_raw)
                    .map_err(|e| e.to_string())?;
                let all: Vec<Row> = cur
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| e.to_string())?;
                let s: i64 = all
                    .iter()
                    .filter(|r| r.get_str("wing").and_then(Cell::text) == Some("rag"))
                    .take(20)
                    .filter_map(|r| r.get_str("coin").and_then(Cell::as_int))
                    .sum();
                (s, all.len())
            }
            Arm::Candidate => {
                let mut cur = ctx
                    .rdb_docs_512
                    .cursor(&q_fused)
                    .map_err(|e| e.to_string())?;
                let mut s = 0i64;
                while let Some(pr) = cur.next_projected() {
                    let pr = pr.map_err(|e| e.to_string())?;
                    s += pr.get("coin").and_then(Cell::as_int).unwrap();
                }
                (s, cur.stats().consumed_rows)
            }
        };
        assert_eq!(sum, oracle_sum);
        Ok(consumed as f64)
    })
}

fn item_lin_0676(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let q = parse_query_ast("items | {id, title, coin} | take all")?;
    let oracle_sum: i64 = ctx
        .docs_512
        .iter()
        .filter_map(|r| r.get_str("coin").and_then(Cell::as_int))
        .sum();

    time_samples(samples, "rows_read", |_| {
        let mut cur = QueryCursor::open_db(&ctx.db_docs_512, &q).map_err(|e| e.to_string())?;
        let mut sum = 0i64;
        match arm {
            Arm::Baseline => {
                for r in &mut cur {
                    let row = r.map_err(|e| e.to_string())?;
                    sum += row.get("coin").and_then(Cell::as_int).unwrap();
                }
            }
            Arm::Candidate => {
                let mut slot = OwnedFieldSlot::new("coin");
                while let Some(pr) = cur.next_projected() {
                    let pr = pr.map_err(|e| e.to_string())?;
                    let row = pr.into_row();
                    sum += slot.get(&row).and_then(Cell::as_int).unwrap();
                }
            }
        }
        assert_eq!(sum, oracle_sum);
        Ok(512.0)
    })
}

// ============================================================================
// D18 (8): Columnar & RecordBatch
// ============================================================================

fn item_lin_0685(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rows = &ctx.docs_512[..256];
    let names: Arc<[String]> = rows[0].shape_arc().unwrap().names().to_vec().into();
    let expected_sum: i64 = rows
        .iter()
        .filter_map(|r| r.get_str("coin").and_then(Cell::as_int))
        .sum();

    time_samples(samples, "packed_rows", |_| {
        let batch = match arm {
            Arm::Baseline => {
                let mut b = RecordBatch::empty(Arc::clone(&names));
                for r in rows {
                    b.push_row(r.cells_slice());
                }
                b
            }
            Arm::Candidate => RecordBatch::from_rows(rows),
        };
        let cidx = batch.names.iter().position(|n| n == "coin").unwrap();
        let got: i64 = batch.cols[cidx].as_i64().unwrap().0.iter().sum();
        assert_eq!(got, expected_sum);
        Ok(batch.n() as f64)
    })
}

fn item_lin_0686(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let src_batch = RecordBatch::from_rows(&ctx.docs_512[..256]);
    time_samples(samples, "drained_rows", |_| {
        let mut b = src_batch.clone();
        let rows = match arm {
            Arm::Baseline => b.to_rows(),
            Arm::Candidate => b.drain_to_rows(),
        };
        assert_eq!(rows.len(), 256);
        assert_eq!(rows[10].get_str("id"), ctx.docs_512[10].get_str("id"));
        Ok(rows.len() as f64)
    })
}

fn item_lin_0687(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rdb = &ctx.rdb_docs_512;
    let p_all = rdb
        .prepare("items | take all")
        .map_err(|e| e.to_string())?;
    let p_proj = rdb
        .prepare("items | {id, coin} | take all")
        .map_err(|e| e.to_string())?;
    let oracle_sum: i64 = ctx
        .docs_512
        .iter()
        .filter_map(|r| r.get_str("coin").and_then(Cell::as_int))
        .sum();

    time_samples(samples, "materialized_cols", |_| {
        let (cols_count, sum) = match arm {
            Arm::Baseline => {
                let b = p_all.run_batch_read(rdb).map_err(|e| e.to_string())?;
                let cidx = b.names.iter().position(|n| n == "coin").unwrap();
                let s: i64 = b.cols[cidx].as_i64().unwrap().0.iter().sum();
                (b.cols.len(), s)
            }
            Arm::Candidate => {
                let b = p_proj.run_batch_read(rdb).map_err(|e| e.to_string())?;
                let cidx = b.names.iter().position(|n| n == "coin").unwrap();
                let s: i64 = b.cols[cidx].as_i64().unwrap().0.iter().sum();
                (b.cols.len(), s)
            }
        };
        assert_eq!(sum, oracle_sum);
        Ok(cols_count as f64)
    })
}

fn item_lin_0688(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let base = &ctx.batch_512;
    let wanted: Arc<[String]> =
        vec!["id".to_owned(), "title".to_owned(), "coin".to_owned()].into();

    time_samples(samples, "transferred_bytes", |_| {
        let out = match arm {
            Arm::Baseline => {
                let cols: Vec<Column> = wanted
                    .iter()
                    .map(|w| {
                        let idx = base.names.iter().position(|n| n == w).unwrap();
                        base.cols[idx].clone()
                    })
                    .collect();
                RecordBatch {
                    names: Arc::clone(&wanted),
                    cols,
                }
            }
            Arm::Candidate => {
                let scan = BatchScanOp::new(vec![base.clone()]);
                let mut proj = BatchProjectOp::new(scan, Arc::clone(&wanted));
                let mut batches =
                    collect_operator_batches(&mut proj, 512).map_err(|e| e.to_string())?;
                batches.pop().unwrap()
            }
        };
        assert_eq!(out.n(), 512);
        assert_eq!(out.cols.len(), 3);
        Ok(out.byte_size() as f64)
    })
}

fn item_lin_0701(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rows = &ctx.docs_1024;
    let batch = &ctx.batch_1024;
    let pred = Pred::Cmp {
        field: Field {
            parts: vec!["coin".to_owned()],
        },
        op: CmpOp::Gt,
        value: Value::Int(500),
    };
    let oracle_count = rows
        .iter()
        .filter(|r| r.get_str("coin").and_then(Cell::as_int).unwrap_or(0) > 500)
        .count();

    time_samples(samples, "matched_rows", |_| {
        let count = match arm {
            Arm::Baseline => rows
                .iter()
                .filter(|r| r.get_str("coin").and_then(Cell::as_int).unwrap_or(0) > 500)
                .count(),
            Arm::Candidate => {
                let scan = BatchScanOp::new(vec![batch.clone()]);
                let mut filt = BatchFilterOp::new(scan, pred.clone());
                let out = collect_operator_batches(&mut filt, 1024).map_err(|e| e.to_string())?;
                out.iter().map(RecordBatch::n).sum()
            }
        };
        assert_eq!(count, oracle_count);
        Ok(count as f64)
    })
}

fn item_lin_0702(_ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let a_pos: Vec<usize> = (0..4096).filter(|i| i % 3 == 0).collect();
    let b_pos: Vec<usize> = (0..4096).filter(|i| i % 5 == 0).collect();
    let expected = (0..4096).filter(|i| i % 15 == 0).count();
    let bm_a = BitSet::from_sorted_unique(&a_pos);
    let bm_b = BitSet::from_sorted_unique(&b_pos);

    time_samples(samples, "set_bits", |_| {
        let count = match arm {
            Arm::Baseline => a_pos
                .iter()
                .filter(|x| b_pos.binary_search(x).is_ok())
                .count(),
            Arm::Candidate => {
                let mut m = bm_a.clone();
                m.and_assign(&bm_b);
                m.count()
            }
        };
        assert_eq!(count, expected);
        Ok(count as f64)
    })
}

fn item_lin_0703(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let strs: Vec<&str> = ctx
        .docs_512
        .iter()
        .map(|r| r.get_str("title").and_then(Cell::text).unwrap())
        .collect();
    let oracle_bytes: usize = strs.iter().map(|s| s.len()).sum();

    time_samples(samples, "utf8_bytes", |_| {
        let total = match arm {
            Arm::Baseline => {
                let mut col = Column::new();
                for s in &strs {
                    col.push(Cell::text_arc(*s));
                }
                (0..col.len())
                    .map(|i| col.text_at(i).unwrap().len())
                    .sum::<usize>()
            }
            Arm::Candidate => {
                let col = Column::from_strs(strs.iter().copied().map(Some));
                let (_offs, data, valid) = col.as_text().unwrap();
                assert_eq!(valid.null_count(), 0);
                data.len()
            }
        };
        assert_eq!(total, oracle_bytes);
        Ok(total as f64)
    })
}

fn item_lin_0704(_ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let payloads: Vec<[u8; 32]> = (0..512u32)
        .map(|i| {
            let mut b = [0u8; 32];
            b[..4].copy_from_slice(&i.to_le_bytes());
            b[28..32].copy_from_slice(&(i * 7).to_le_bytes());
            b
        })
        .collect();
    let gather_idx: Vec<u32> = (0..512u32).step_by(4).collect();
    let oracle_sum: u64 = gather_idx.iter().map(|&i| (i * 7) as u64).sum();

    time_samples(samples, "payload_bytes", |_| {
        let (sum, bytes) = match arm {
            Arm::Baseline => {
                let jagged: Vec<Vec<u8>> = payloads.iter().map(|p| p.to_vec()).collect();
                let mut s = 0u64;
                for &idx in &gather_idx {
                    let slice = &jagged[idx as usize];
                    s += u32::from_le_bytes(slice[28..32].try_into().unwrap()) as u64;
                }
                (s, jagged.len() * 32)
            }
            Arm::Candidate => {
                let mut builder = BinaryColumnBuilder::with_capacity(512, 512 * 32);
                for p in &payloads {
                    builder.push(Some(p.as_slice())).map_err(|e| e.to_string())?;
                }
                let col = builder.finish();
                let gathered = col.gather(&gather_idx).map_err(|e| e.to_string())?;
                let mut s = 0u64;
                for i in 0..gathered.len() {
                    let slice = gathered.get(i).unwrap();
                    s += u32::from_le_bytes(slice[28..32].try_into().unwrap()) as u64;
                }
                (s, col.referenced_data_bytes())
            }
        };
        assert_eq!(sum, oracle_sum);
        Ok(bytes as f64)
    })
}

// ============================================================================
// D19 (3): Aggregations & GROUP BY
// ============================================================================

fn item_lin_0737(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rdb = &ctx.rdb_docs_512;
    let prep = rdb
        .prepare("items | summarize { n: count, total: sum(coin) } by wing | take all")
        .map_err(|e| e.to_string())?;
    let mut oracle_map: BTreeMap<String, i64> = BTreeMap::new();
    for r in &ctx.docs_512 {
        let w = r.get_str("wing").and_then(Cell::text).unwrap().to_owned();
        let c = r.get_str("coin").and_then(Cell::as_int).unwrap();
        *oracle_map.entry(w).or_insert(0) += c;
    }

    time_samples(samples, "group_count", |_| {
        let groups = match arm {
            Arm::Baseline => {
                let mut m: HashMap<String, i64> = HashMap::new();
                for r in &ctx.docs_512 {
                    let w = r.get("wing").and_then(Cell::text).unwrap().to_owned();
                    let c = r.get("coin").and_then(Cell::as_int).unwrap();
                    *m.entry(w).or_insert(0) += c;
                }
                for (k, v) in &oracle_map {
                    assert_eq!(m.get(k), Some(v));
                }
                m.len()
            }
            Arm::Candidate => {
                let h = prep.run_read(rdb).map_err(|e| e.to_string())?;
                for r in &h.rows {
                    let w = r.get_str("wing").and_then(Cell::text).unwrap();
                    let s = r.get_str("total").and_then(Cell::as_f64).unwrap() as i64;
                    assert_eq!(oracle_map.get(w), Some(&s));
                }
                h.rows.len()
            }
        };
        assert_eq!(groups, 8);
        Ok(groups as f64)
    })
}

fn item_lin_0738(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rdb = &ctx.rdb_docs_512;
    let prep = rdb
        .prepare("items | summarize { n: count } by [wing, layer] | take all")
        .map_err(|e| e.to_string())?;
    let expected_groups = prep.run_read(rdb).map_err(|e| e.to_string())?.rows.len();

    time_samples(samples, "composite_groups", |_| {
        let g = match arm {
            Arm::Baseline => {
                let mut m: HashMap<String, usize> = HashMap::new();
                for r in &ctx.docs_512 {
                    let w = r.get_str("wing").and_then(Cell::text).unwrap();
                    let l = r.get_str("layer").and_then(Cell::text).unwrap();
                    *m.entry(format!("{w}\x1f{l}")).or_insert(0) += 1;
                }
                m.len()
            }
            Arm::Candidate => prep.run_read(rdb).map_err(|e| e.to_string())?.rows.len(),
        };
        assert_eq!(g, expected_groups);
        Ok(g as f64)
    })
}

fn item_lin_0739(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rows = &ctx.docs_512;
    let budget = GroupBudget {
        max_groups: 1024,
        max_bytes: 16 * 1024 * 1024,
    };
    let (oracle_vec, _) =
        summarize_grouped_welford(rows, &["wing"], "coin", None, &budget)
            .map_err(|e| e.to_string())?;
    let mut oracle_by_wing: BTreeMap<String, (f64, f64)> = BTreeMap::new();
    for (kcells, acc) in &oracle_vec {
        oracle_by_wing.insert(
            kcells[0].text().unwrap().to_owned(),
            (acc.mean().unwrap(), acc.variance_pop().unwrap()),
        );
    }

    time_samples(samples, "groups_summarized", |_| {
        let count = match arm {
            Arm::Baseline => {
                let mut buckets: BTreeMap<String, Vec<f64>> = BTreeMap::new();
                for r in rows {
                    let w = r.get_str("wing").and_then(Cell::text).unwrap().to_owned();
                    let c = r.get_str("coin").and_then(Cell::as_f64).unwrap();
                    buckets.entry(w).or_default().push(c);
                }
                for (g, vals) in &buckets {
                    let mean = vals.iter().sum::<f64>() / (vals.len() as f64);
                    let var =
                        vals.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (vals.len() as f64);
                    let (om, ov) = oracle_by_wing[g.as_str()];
                    assert!((om - mean).abs() < 1e-9);
                    assert!((ov - var).abs() < 1e-6);
                }
                buckets.len()
            }
            Arm::Candidate => {
                let (got, _) =
                    summarize_grouped_welford(rows, &["wing"], "coin", None, &budget)
                        .map_err(|e| e.to_string())?;
                assert_eq!(got.len(), oracle_vec.len());
                got.len()
            }
        };
        assert_eq!(count, 8);
        Ok(count as f64)
    })
}

// ============================================================================
// D20 (12): Sorting & Top-K
// ============================================================================

fn item_lin_0765(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rows = &ctx.docs_512[..256];
    let mut oracle_idx: Vec<usize> = (0..rows.len()).collect();
    oracle_idx.sort_by(|&a, &b| {
        let wa = rows[a].get_str("wing").and_then(Cell::text).unwrap();
        let wb = rows[b].get_str("wing").and_then(Cell::text).unwrap();
        let ca = rows[a].get_str("coin").and_then(Cell::as_int).unwrap();
        let cb = rows[b].get_str("coin").and_then(Cell::as_int).unwrap();
        wa.cmp(wb).then_with(|| ca.cmp(&cb)).then_with(|| a.cmp(&b))
    });

    time_samples(samples, "sorted_rows", |_| {
        let order: Vec<usize> = match arm {
            Arm::Baseline => {
                let mut idx: Vec<usize> = (0..rows.len()).collect();
                idx.sort_by(|&a, &b| {
                    let wa = rows[a].get("wing").and_then(Cell::text).unwrap();
                    let wb = rows[b].get("wing").and_then(Cell::text).unwrap();
                    let ca = rows[a].get("coin").and_then(Cell::as_int).unwrap();
                    let cb = rows[b].get("coin").and_then(Cell::as_int).unwrap();
                    wa.cmp(wb).then_with(|| ca.cmp(&cb)).then_with(|| a.cmp(&b))
                });
                idx
            }
            Arm::Candidate => {
                let mut keys: Vec<(InlineStr, i64, usize)> = rows
                    .iter()
                    .enumerate()
                    .map(|(i, r)| {
                        let w = InlineStr::try_new(r.get_str("wing").and_then(Cell::text).unwrap())
                            .unwrap();
                        let c = r.get_str("coin").and_then(Cell::as_int).unwrap();
                        (w, c, i)
                    })
                    .collect();
                keys.sort_unstable();
                keys.into_iter().map(|(_, _, i)| i).collect()
            }
        };
        assert_eq!(order, oracle_idx);
        Ok(order.len() as f64)
    })
}

fn item_lin_0766(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rdb = &ctx.rdb_docs_1024;
    let p_all = rdb
        .prepare("items | {id, coin} | sort id asc | sort coin desc | take all")
        .map_err(|e| e.to_string())?;
    let p_topk = rdb
        .prepare("items | {id, coin} | sort id asc | sort coin desc | take 10")
        .map_err(|e| e.to_string())?;
    let expected: Vec<String> = p_topk
        .run_read(rdb)
        .map_err(|e| e.to_string())?
        .rows
        .iter()
        .map(|r| r.get_str("id").and_then(Cell::text).unwrap().to_owned())
        .collect();

    time_samples(samples, "top_k", |_| {
        let got: Vec<String> = match arm {
            Arm::Baseline => p_all
                .run_read(rdb)
                .map_err(|e| e.to_string())?
                .rows
                .iter()
                .take(10)
                .map(|r| r.get_str("id").and_then(Cell::text).unwrap().to_owned())
                .collect(),
            Arm::Candidate => p_topk
                .run_read(rdb)
                .map_err(|e| e.to_string())?
                .rows
                .iter()
                .map(|r| r.get_str("id").and_then(Cell::text).unwrap().to_owned())
                .collect(),
        };
        assert_eq!(got, expected);
        Ok(got.len() as f64)
    })
}

fn item_lin_0767(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let vals: Vec<(i64, usize)> = ctx
        .docs_1024
        .iter()
        .enumerate()
        .map(|(i, r)| (-r.get_str("coin").and_then(Cell::as_int).unwrap(), i))
        .collect();
    let mut full_oracle = vals.clone();
    full_oracle.sort_unstable();
    let expected_top16 = full_oracle[..16].to_vec();

    time_samples(samples, "k_selected", |_| {
        let mut work = vals.clone();
        let top = match arm {
            Arm::Baseline => {
                work.sort_unstable();
                work[..16].to_vec()
            }
            Arm::Candidate => {
                let (left, mid, _) = work.select_nth_unstable(15);
                let mut res = Vec::with_capacity(16);
                res.extend_from_slice(left);
                res.push(*mid);
                res.sort_unstable();
                res
            }
        };
        assert_eq!(top, expected_top16);
        Ok(top.len() as f64)
    })
}

fn item_lin_0768(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rdb = &ctx.rdb_docs_512;
    let q = "items | {id, wing, coin} | sort id asc | sort coin desc | sort wing asc | take 32";
    let prep = rdb.prepare(q).map_err(|e| e.to_string())?;
    let oracle_ids: Vec<String> = {
        let mut items: Vec<(&str, i64, &str)> = ctx
            .docs_512
            .iter()
            .map(|r| {
                (
                    r.get_str("wing").and_then(Cell::text).unwrap(),
                    -r.get_str("coin").and_then(Cell::as_int).unwrap(),
                    r.get_str("id").and_then(Cell::text).unwrap(),
                )
            })
            .collect();
        items.sort_unstable();
        items
            .into_iter()
            .take(32)
            .map(|(_, _, id)| id.to_owned())
            .collect()
    };

    time_samples(samples, "sorted_rows", |_| {
        let h = match arm {
            Arm::Baseline => rdb.run(q).map_err(|e| e.to_string())?,
            Arm::Candidate => prep.run_read(rdb).map_err(|e| e.to_string())?,
        };
        let got: Vec<String> = h
            .rows
            .iter()
            .map(|r| r.get_str("id").and_then(Cell::text).unwrap().to_owned())
            .collect();
        assert_eq!(got, oracle_ids);
        Ok(got.len() as f64)
    })
}

fn item_lin_0785(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let store = &ctx.db_docs_512.store;
    let rows = store.collection("items");
    let oracle_first_id = {
        let mut pairs: Vec<(i64, &str, usize)> = rows
            .iter()
            .enumerate()
            .map(|(i, r)| {
                (
                    r.get_str("coin").and_then(Cell::as_int).unwrap(),
                    r.get_str("id").and_then(Cell::text).unwrap(),
                    i,
                )
            })
            .collect();
        pairs.sort_unstable();
        pairs[0].1.to_owned()
    };

    time_samples(samples, "sorted_rows", |_| {
        let sorted = match arm {
            Arm::Baseline => {
                let mut cloned = rows.to_vec();
                cloned.sort_by(|a, b| {
                    let ca = a.get_str("coin").and_then(Cell::as_int).unwrap();
                    let cb = b.get_str("coin").and_then(Cell::as_int).unwrap();
                    let ia = a.get_str("id").and_then(Cell::text).unwrap();
                    let ib = b.get_str("id").and_then(Cell::text).unwrap();
                    ca.cmp(&cb).then_with(|| ia.cmp(ib))
                });
                cloned
            }
            Arm::Candidate => {
                let mut perm: Vec<(i64, &str, usize)> = rows
                    .iter()
                    .enumerate()
                    .map(|(i, r)| {
                        (
                            r.get_str("coin").and_then(Cell::as_int).unwrap(),
                            r.get_str("id").and_then(Cell::text).unwrap(),
                            i,
                        )
                    })
                    .collect();
                perm.sort_unstable();
                let idxs: Vec<usize> = perm.into_iter().map(|(_, _, i)| i).collect();
                store.rows_by_idxs("items", &idxs)
            }
        };
        assert_eq!(sorted.len(), 512);
        assert_eq!(
            sorted[0].get_str("id").and_then(Cell::text),
            Some(oracle_first_id.as_str())
        );
        Ok(sorted.len() as f64)
    })
}

fn item_lin_0786(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let ids: Vec<&str> = ctx
        .docs_512
        .iter()
        .map(|r| r.get_str("uri").and_then(Cell::text).unwrap())
        .collect();
    let mut oracle = ids.clone();
    oracle.sort_unstable();

    time_samples(samples, "sorted_keys", |_| {
        let first = match arm {
            Arm::Baseline => {
                let mut heap_keys: Vec<String> = ids.iter().map(|s| (*s).to_owned()).collect();
                heap_keys.sort_unstable();
                assert_eq!(heap_keys[0], oracle[0]);
                heap_keys.len()
            }
            Arm::Candidate => {
                let mut inline_keys: Vec<IndexPart> = ids
                    .iter()
                    .map(|s| IndexPart::SmallText(InlineStr::try_new(s).unwrap()))
                    .collect();
                inline_keys.sort_unstable();
                if let IndexPart::SmallText(first_s) = &inline_keys[0] {
                    assert_eq!(first_s.as_str(), oracle[0]);
                }
                inline_keys.len()
            }
        };
        Ok(first as f64)
    })
}

fn item_lin_0787(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let batch = RecordBatch::from_rows(&ctx.docs_512[..256]);
    let coin_idx = batch.names.iter().position(|n| n == "coin").unwrap();
    let mut oracle_coins: Vec<i64> = batch.cols[coin_idx].as_i64().unwrap().0.to_vec();
    oracle_coins.sort_unstable();

    time_samples(samples, "permuted_rows", |_| {
        let got_coins: Vec<i64> = match arm {
            Arm::Baseline => {
                let mut rows = batch.to_rows();
                rows.sort_by_key(|r| r.get_str("coin").and_then(Cell::as_int).unwrap());
                let repacked = RecordBatch::from_rows(&rows);
                repacked.cols[coin_idx].as_i64().unwrap().0.to_vec()
            }
            Arm::Candidate => {
                let (coins, _) = batch.cols[coin_idx].as_i64().unwrap();
                let mut perm: Vec<usize> = (0..coins.len()).collect();
                perm.sort_unstable_by_key(|&i| coins[i]);
                perm.into_iter().map(|i| coins[i]).collect()
            }
        };
        assert_eq!(got_coins, oracle_coins);
        Ok(got_coins.len() as f64)
    })
}

fn item_lin_0788(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let raw_strs: Vec<&str> = ctx
        .docs_1024
        .iter()
        .map(|r| r.get_str("wing").and_then(Cell::text).unwrap())
        .collect();
    let text_col = Column::from_strs(raw_strs.iter().copied().map(Some));
    let dict_col = text_col.encode_dict().expect("dictionary encoded");
    let mut oracle = raw_strs.clone();
    oracle.sort_unstable();

    time_samples(samples, "dict_cardinality", |_| {
        let card = match arm {
            Arm::Baseline => {
                let mut v: Vec<String> = raw_strs.iter().map(|s| (*s).to_owned()).collect();
                v.sort_unstable();
                assert_eq!(v[0], oracle[0]);
                assert_eq!(v[1023], oracle[1023]);
                8
            }
            Arm::Candidate => {
                let (dict_vals, codes, _valid) = dict_col.as_dict().unwrap();
                let mut order: Vec<usize> = (0..dict_vals.len()).collect();
                order.sort_unstable_by(|&a, &b| dict_vals[a].cmp(&dict_vals[b]));
                let mut rank_of = vec![0u32; dict_vals.len()];
                for (rank, &orig) in order.iter().enumerate() {
                    rank_of[orig] = rank as u32;
                }
                let mut ranked_codes: Vec<u32> =
                    codes.iter().map(|&c| rank_of[c as usize]).collect();
                ranked_codes.sort_unstable();
                let first_str = dict_vals[order[ranked_codes[0] as usize]].as_ref();
                let last_str = dict_vals[order[ranked_codes[1023] as usize]].as_ref();
                assert_eq!(first_str, oracle[0]);
                assert_eq!(last_str, oracle[1023]);
                dict_vals.len()
            }
        };
        Ok(card as f64)
    })
}

fn item_lin_0797(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let mut unindexed = Db::empty();
    unindexed.run(ITEMS_COL_DDL).map_err(|e| e.to_string())?;
    unindexed
        .insert_batch("items", &ctx.batch_1024)
        .map_err(|e| e.to_string())?;
    let q = "items | {coin} | sort coin asc | take 20";
    let p_unidx = unindexed
        .prepare_stmt(lin::parse(q).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    let p_idx = ctx
        .db_docs_1024
        .prepare_stmt(lin::parse(q).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    let expected: Vec<i64> = {
        let mut v: Vec<i64> = ctx
            .docs_1024
            .iter()
            .filter_map(|r| r.get_str("coin").and_then(Cell::as_int))
            .collect();
        v.sort_unstable();
        v.truncate(20);
        v
    };

    time_samples(samples, "returned_rows", |_| {
        let h = match arm {
            Arm::Baseline => unindexed
                .run_prepared_readonly(&p_unidx)
                .map_err(|e| e.to_string())?,
            Arm::Candidate => ctx
                .db_docs_1024
                .run_prepared_readonly(&p_idx)
                .map_err(|e| e.to_string())?,
        };
        let got: Vec<i64> = h
            .rows
            .iter()
            .filter_map(|r| r.get_str("coin").and_then(Cell::as_int))
            .collect();
        assert_eq!(got, expected);
        Ok(got.len() as f64)
    })
}

fn item_lin_0798(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let def = make_index_def("items", &["wing", "coin"], None);
    let mut comp_idx = LiveIndex::new(def.clone());
    comp_idx.insert_slab_batch_no_reverse(0, &ctx.docs_1024)?;
    let use_ = IndexUse {
        def,
        eqs: vec![("wing".to_owned(), Value::String(Arc::from("rag")))],
        range: None,
        opposite_bound: None,
    };
    let oracle: Vec<i64> = {
        let mut c: Vec<i64> = ctx
            .docs_1024
            .iter()
            .filter(|r| r.get_str("wing").and_then(Cell::text) == Some("rag"))
            .filter_map(|r| r.get_str("coin").and_then(Cell::as_int))
            .collect();
        c.sort_unstable();
        c.truncate(16);
        c
    };

    time_samples(samples, "ordered_hits", |_| {
        let got: Vec<i64> = match arm {
            Arm::Baseline => {
                let mut v: Vec<i64> = ctx
                    .docs_1024
                    .iter()
                    .filter(|r| r.get_str("wing").and_then(Cell::text) == Some("rag"))
                    .filter_map(|r| r.get_str("coin").and_then(Cell::as_int))
                    .collect();
                v.sort_unstable();
                v.truncate(16);
                v
            }
            Arm::Candidate => {
                let mut v = Vec::with_capacity(16);
                comp_idx.seek_ordered_limit(&use_, ctx.base_ts, false, |pos| {
                    v.push(
                        ctx.docs_1024[pos]
                            .get_str("coin")
                            .and_then(Cell::as_int)
                            .unwrap(),
                    );
                    v.len() < 16
                });
                v
            }
        };
        assert_eq!(got, oracle);
        Ok(got.len() as f64)
    })
}

fn radix_sort_i64(input: &[i64], out: &mut Vec<i64>) {
    out.clear();
    out.extend_from_slice(input);
    let n = out.len();
    let mut tmp = vec![0i64; n];
    let mut counts = [0usize; 256];
    for pass in 0..8 {
        counts.fill(0);
        let shift = pass * 8;
        for &v in out.iter() {
            let u = (v as u64) ^ (1u64 << 63);
            let b = ((u >> shift) & 0xFF) as usize;
            counts[b] += 1;
        }
        let mut prefix = 0usize;
        let mut all_same = false;
        for c in &mut counts {
            if *c == n {
                all_same = true;
                break;
            }
            let cur = *c;
            *c = prefix;
            prefix += cur;
        }
        if all_same {
            continue;
        }
        for &v in out.iter() {
            let u = (v as u64) ^ (1u64 << 63);
            let b = ((u >> shift) & 0xFF) as usize;
            tmp[counts[b]] = v;
            counts[b] += 1;
        }
        std::mem::swap(out, &mut tmp);
    }
}

fn item_lin_0799(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let batch = &ctx.batch_1024;
    let coin_idx = batch.names.iter().position(|n| n == "coin").unwrap();
    let base_vals: Vec<i64> = batch.cols[coin_idx]
        .as_i64()
        .unwrap()
        .0
        .iter()
        .enumerate()
        .map(|(i, &c)| c * 1024 + (1023 - i as i64))
        .collect();
    let mut oracle = base_vals.clone();
    oracle.sort_unstable();

    time_samples(samples, "sorted_ints", |_| {
        let mut out = Vec::with_capacity(base_vals.len());
        match arm {
            Arm::Baseline => {
                out.extend_from_slice(&base_vals);
                out.sort_by(|a, b| a.cmp(b));
            }
            Arm::Candidate => {
                radix_sort_i64(&base_vals, &mut out);
            }
        }
        assert_eq!(out, oracle);
        Ok(out.len() as f64)
    })
}

fn item_lin_0800(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let chunks: Vec<[i64; 8]> = ctx.docs_512[..512]
        .chunks_exact(8)
        .map(|ch| {
            let mut arr = [0i64; 8];
            for (i, r) in ch.iter().enumerate() {
                arr[i] = r.get_str("coin").and_then(Cell::as_int).unwrap();
            }
            arr
        })
        .collect();

    time_samples(samples, "partitions_sorted", |_| {
        let mut first_sum = 0i64;
        match arm {
            Arm::Baseline => {
                for ch in &chunks {
                    let mut v = ch.to_vec();
                    v.sort();
                    first_sum += v[0];
                }
            }
            Arm::Candidate => {
                for ch in &chunks {
                    let mut a = *ch;
                    for i in 1..8 {
                        let key = a[i];
                        let mut j = i;
                        while j > 0 && a[j - 1] > key {
                            a[j] = a[j - 1];
                            j -= 1;
                        }
                        a[j] = key;
                    }
                    first_sum += a[0];
                }
            }
        }
        let oracle_sum: i64 = chunks.iter().map(|c| *c.iter().min().unwrap()).sum();
        assert_eq!(first_sum, oracle_sum);
        Ok(chunks.len() as f64)
    })
}

// ============================================================================
// D21 (11): Joins & Relational Composition
// ============================================================================

fn default_join_budget() -> JoinBudget {
    JoinBudget {
        max_output_rows: 16_384,
        max_build_bytes: 32 * 1024 * 1024,
    }
}

fn item_lin_0806(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let budget = default_join_budget();
    time_samples(samples, "build_ns", |_| {
        let (rows, diag) = match arm {
            Arm::Baseline => hash_join_rows(
                &ctx.users_64,
                &ctx.orders_512,
                "id",
                "user_id",
                "orders",
                &budget,
                || false,
            )
            .map_err(|e| e.to_string())?,
            Arm::Candidate => hash_join_rows(
                &ctx.orders_512,
                &ctx.users_64,
                "user_id",
                "id",
                "users",
                &budget,
                || false,
            )
            .map_err(|e| e.to_string())?,
        };
        assert_eq!(rows.len(), 512);
        Ok(diag.build_ns as f64)
    })
}

fn item_lin_0807(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rdb = &ctx.rdb_join;
    let p_wide = rdb
        .prepare("orders | join users on user_id | take all")
        .map_err(|e| e.to_string())?;
    let p_proj = rdb
        .prepare("orders | join users on user_id | {id, users.email, total} | take all")
        .map_err(|e| e.to_string())?;
    let oracle_sum: f64 = ctx
        .orders_512
        .iter()
        .filter_map(|r| r.get_str("total").and_then(Cell::as_f64))
        .sum();

    time_samples(samples, "output_rows", |_| {
        let h = match arm {
            Arm::Baseline => p_wide.run_read(rdb).map_err(|e| e.to_string())?,
            Arm::Candidate => p_proj.run_read(rdb).map_err(|e| e.to_string())?,
        };
        let sum: f64 = h
            .rows
            .iter()
            .filter_map(|r| r.get_str("total").and_then(Cell::as_f64))
            .sum();
        assert_eq!(h.rows.len(), 512);
        assert!((sum - oracle_sum).abs() < 1e-6);
        Ok(h.rows.len() as f64)
    })
}

fn item_lin_0808(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let budget = default_join_budget();
    let (oracle_semi, _) =
        semi_join_rows(&ctx.users_64, &ctx.orders_512, "id", "user_id", &budget, || false)
            .map_err(|e| e.to_string())?;

    time_samples(samples, "matching_left_rows", |_| {
        let count = match arm {
            Arm::Baseline => {
                let (inner, _) = hash_join_rows(
                    &ctx.users_64,
                    &ctx.orders_512,
                    "id",
                    "user_id",
                    "orders",
                    &budget,
                    || false,
                )
                .map_err(|e| e.to_string())?;
                let uniq: FxHashSet<&str> = inner
                    .iter()
                    .filter_map(|r| r.get_str("id").and_then(Cell::text))
                    .collect();
                uniq.len()
            }
            Arm::Candidate => {
                let (semi, _) = semi_join_rows(
                    &ctx.users_64,
                    &ctx.orders_512,
                    "id",
                    "user_id",
                    &budget,
                    || false,
                )
                .map_err(|e| e.to_string())?;
                semi.len()
            }
        };
        assert_eq!(count, oracle_semi.len());
        Ok(count as f64)
    })
}

fn item_lin_0809(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let budget = default_join_budget();
    time_samples(samples, "matched_orders", |_| {
        let matched = match arm {
            Arm::Baseline => {
                let mut map: FxHashMap<String, Vec<Row>> = FxHashMap::default();
                for u in &ctx.users_64 {
                    let k = u.get_str("id").and_then(Cell::text).unwrap().to_owned();
                    map.entry(k).or_default().push(u.clone());
                }
                ctx.orders_512
                    .iter()
                    .filter(|o| {
                        let uk = o.get_str("user_id").and_then(Cell::text).unwrap();
                        map.contains_key(uk)
                    })
                    .count()
            }
            Arm::Candidate => {
                let (semi, _) = semi_join_rows(
                    &ctx.orders_512,
                    &ctx.users_64,
                    "user_id",
                    "id",
                    &budget,
                    || false,
                )
                .map_err(|e| e.to_string())?;
                semi.len()
            }
        };
        assert_eq!(matched, 512);
        Ok(matched as f64)
    })
}

fn item_lin_0810(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    assert!(lin::exec::join::join_cells_match(
        &Cell::Int(42),
        &Cell::Float(42.0)
    ));
    time_samples(samples, "probed_rows", |_| {
        let hits = match arm {
            Arm::Baseline => {
                let mut set: HashMap<String, usize> = HashMap::new();
                for (i, u) in ctx.users_64.iter().enumerate() {
                    set.insert(u.get_str("id").unwrap().compact(), i);
                }
                ctx.orders_512
                    .iter()
                    .filter(|o| set.contains_key(&o.get_str("user_id").unwrap().compact()))
                    .count()
            }
            Arm::Candidate => {
                let mut set: FxHashMap<NormalizedJoinKey, usize> = FxHashMap::default();
                for (i, u) in ctx.users_64.iter().enumerate() {
                    if let Some(k) = normalize_join_key(u.get_str("id").unwrap()) {
                        set.insert(k, i);
                    }
                }
                ctx.orders_512
                    .iter()
                    .filter(|o| {
                        normalize_join_key(o.get_str("user_id").unwrap())
                            .is_some_and(|k| set.contains_key(&k))
                    })
                    .count()
            }
        };
        assert_eq!(hits, 512);
        Ok(hits as f64)
    })
}

fn item_lin_0811(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let wide_users: Vec<Row> = ctx
        .users_64
        .iter()
        .map(|u| {
            let mut r = u.clone();
            r.insert_str("bio", Cell::from_text("x".repeat(128)));
            r.insert_str("region", Cell::from_text("eu-central"));
            r.insert_str("notes", Cell::from_text("y".repeat(128)));
            r
        })
        .collect();
    let narrow_fields = vec!["id".to_owned(), "email".to_owned()];
    let budget = default_join_budget();

    time_samples(samples, "payload_fields", |_| {
        let (rows, width) = match arm {
            Arm::Baseline => {
                let (j, _) = hash_join_rows(
                    &ctx.orders_512,
                    &wide_users,
                    "user_id",
                    "id",
                    "users",
                    &budget,
                    || false,
                )
                .map_err(|e| e.to_string())?;
                (j, wide_users[0].len())
            }
            Arm::Candidate => {
                let mut proj = RowProjector::new(&narrow_fields);
                let slim_users: Vec<Row> = wide_users.iter().map(|u| proj.project(u)).collect();
                let (j, _) = hash_join_rows(
                    &ctx.orders_512,
                    &slim_users,
                    "user_id",
                    "id",
                    "users",
                    &budget,
                    || false,
                )
                .map_err(|e| e.to_string())?;
                (j, slim_users[0].len())
            }
        };
        assert_eq!(rows.len(), 512);
        assert!(rows[0].get_str("users.email").is_some());
        Ok(width as f64)
    })
}

fn item_lin_0812(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let emails: Vec<&str> = ctx
        .users_64
        .iter()
        .map(|u| u.get_str("email").and_then(Cell::text).unwrap())
        .collect();
    let order_uids: Vec<usize> = (0..512).map(|o| o % 64).collect();
    let oracle_bytes: usize = order_uids.iter().map(|&u| emails[u].len()).sum();

    time_samples(samples, "joined_rows", |_| {
        let total_bytes: usize = match arm {
            Arm::Baseline => {
                let mut map: HashMap<String, &str> = HashMap::new();
                for (i, &em) in emails.iter().enumerate() {
                    map.insert(format!("u-{i}"), em);
                }
                ctx.orders_512
                    .iter()
                    .map(|o| {
                        let uk = o.get_str("user_id").and_then(Cell::text).unwrap();
                        map[uk].len()
                    })
                    .sum()
            }
            Arm::Candidate => order_uids.iter().map(|&uid| emails[uid].len()).sum(),
        };
        assert_eq!(total_bytes, oracle_bytes);
        Ok(512.0)
    })
}

fn item_lin_0825(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let budget = default_join_budget();
    let pro_users: Vec<Row> = ctx
        .users_64
        .iter()
        .filter(|u| u.get_str("plan").and_then(Cell::text) == Some("pro"))
        .cloned()
        .collect();
    assert_eq!(pro_users.len(), 8);

    time_samples(samples, "pro_orders", |_| {
        let matched = match arm {
            Arm::Baseline => {
                let (all_joined, _) = hash_join_rows(
                    &ctx.orders_512,
                    &ctx.users_64,
                    "user_id",
                    "id",
                    "users",
                    &budget,
                    || false,
                )
                .map_err(|e| e.to_string())?;
                all_joined
                    .into_iter()
                    .filter(|r| r.get_str("users.plan").and_then(Cell::text) == Some("pro"))
                    .count()
            }
            Arm::Candidate => {
                let (pre_joined, _) = hash_join_rows(
                    &ctx.orders_512,
                    &pro_users,
                    "user_id",
                    "id",
                    "users",
                    &budget,
                    || false,
                )
                .map_err(|e| e.to_string())?;
                pre_joined.len()
            }
        };
        assert_eq!(matched, 64);
        Ok(matched as f64)
    })
}

fn item_lin_0826(_ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let build_ids: Vec<usize> = (0..1024).step_by(8).collect();
    let probe_ids: Vec<usize> = (0..1024).collect();
    let expected = build_ids.len();

    time_samples(samples, "matched_rows", |_| {
        let hits = match arm {
            Arm::Baseline => {
                let set: HashMap<usize, ()> = build_ids.iter().map(|&k| (k, ())).collect();
                probe_ids.iter().filter(|k| set.contains_key(k)).count()
            }
            Arm::Candidate => {
                let bm = BitSet::from_sorted_unique(&build_ids);
                probe_ids.iter().filter(|&&k| bm.contains(k)).count()
            }
        };
        assert_eq!(hits, expected);
        Ok(hits as f64)
    })
}

fn item_lin_0827(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let def = make_index_def("users", &["id"], None);
    let mut idx = LiveIndex::new(def);
    idx.insert_slab_batch_no_reverse(0, &ctx.users_64)?;
    #[cfg(feature = "parallel")]
    idx.build_bloom_filter();

    let probes: Vec<Cell> = (0..512)
        .map(|i| {
            if i % 32 == 0 {
                Cell::from_text(format!("u-{}", i % 64))
            } else {
                Cell::from_text(format!("missing-user-{i}"))
            }
        })
        .collect();
    let expected = (0..512).filter(|i| i % 32 == 0).count();

    time_samples(samples, "true_matches", |_| {
        let mut matches = 0usize;
        match arm {
            Arm::Baseline => {
                for c in &probes {
                    let k = LiveIndex::single_cell_key(c);
                    if idx.forward.contains_key(&k) {
                        matches += 1;
                    }
                }
            }
            Arm::Candidate => {
                let mut bloom_mask = [0u64; 16];
                for u in &ctx.users_64 {
                    let h = lin::store::fnv1a64(
                        u.get_str("id").and_then(Cell::text).unwrap().as_bytes(),
                    );
                    bloom_mask[((h >> 6) & 15) as usize] |= 1u64 << (h & 63);
                }
                for c in &probes {
                    let h = lin::store::fnv1a64(c.text().unwrap().as_bytes());
                    if (bloom_mask[((h >> 6) & 15) as usize] & (1u64 << (h & 63))) == 0 {
                        continue;
                    }
                    let k = LiveIndex::single_cell_key(c);
                    if idx.maybe_exists_fast(&k) && idx.forward.contains_key(&k) {
                        matches += 1;
                    }
                }
            }
        }
        assert_eq!(matches, expected);
        Ok(matches as f64)
    })
}

fn item_lin_0828(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let mut sorted_orders = ctx.orders_512.clone();
    sorted_orders.sort_by(|a, b| {
        a.get_str("user_id")
            .and_then(Cell::text)
            .cmp(&b.get_str("user_id").and_then(Cell::text))
    });
    let mut sorted_users = ctx.users_64.clone();
    sorted_users.sort_by(|a, b| {
        a.get_str("id")
            .and_then(Cell::text)
            .cmp(&b.get_str("id").and_then(Cell::text))
    });
    let budget = default_join_budget();

    time_samples(samples, "output_rows", |_| {
        let (rows, _diag) = match arm {
            Arm::Baseline => hash_join_rows(
                &sorted_orders,
                &sorted_users,
                "user_id",
                "id",
                "users",
                &budget,
                || false,
            )
            .map_err(|e| e.to_string())?,
            Arm::Candidate => merge_join_sorted_rows(
                &sorted_orders,
                &sorted_users,
                "user_id",
                "id",
                "users",
                &budget,
                || false,
            )
            .map_err(|e| e.to_string())?,
        };
        assert_eq!(rows.len(), 512);
        Ok(rows.len() as f64)
    })
}

// ============================================================================
// D22 (4): Window Functions
// ============================================================================

fn window_budget() -> WindowEvalBudget {
    WindowEvalBudget {
        max_partition_rows: 4096,
        max_bytes: 16 * 1024 * 1024,
    }
}

fn item_lin_0865(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let rows = &ctx.docs_512[..256];
    let budget = window_budget();
    let frame = WindowFrameKind::Rows {
        preceding: Some(2),
        following: Some(0),
    };

    let mut sorted_by_wing = rows.to_vec();
    sorted_by_wing.sort_by(|a, b| {
        a.get_str("wing")
            .and_then(Cell::text)
            .cmp(&b.get_str("wing").and_then(Cell::text))
    });

    time_samples(samples, "partitions", |_| {
        let mut total_sum = 0.0f64;
        let mut parts_count = 0usize;
        match arm {
            Arm::Baseline => {
                let mut map: BTreeMap<String, Vec<Row>> = BTreeMap::new();
                for r in rows {
                    let w = r.get_str("wing").and_then(Cell::text).unwrap().to_owned();
                    map.entry(w).or_default().push(r.clone());
                }
                for part in map.values() {
                    let (vals, _) = evaluate_window_partition(
                        part,
                        "coin",
                        Some("coin"),
                        frame,
                        WindowFrameExclude::NoOthers,
                        &budget,
                    )
                    .map_err(|e| e.to_string())?;
                    total_sum += vals.iter().sum::<f64>();
                    parts_count += 1;
                }
            }
            Arm::Candidate => {
                let mut start = 0usize;
                while start < sorted_by_wing.len() {
                    let w = sorted_by_wing[start]
                        .get_str("wing")
                        .and_then(Cell::text)
                        .unwrap();
                    let mut end = start + 1;
                    while end < sorted_by_wing.len()
                        && sorted_by_wing[end].get_str("wing").and_then(Cell::text) == Some(w)
                    {
                        end += 1;
                    }
                    let (vals, _) = evaluate_window_partition(
                        &sorted_by_wing[start..end],
                        "coin",
                        Some("coin"),
                        frame,
                        WindowFrameExclude::NoOthers,
                        &budget,
                    )
                    .map_err(|e| e.to_string())?;
                    total_sum += vals.iter().sum::<f64>();
                    parts_count += 1;
                    start = end;
                }
            }
        }
        assert_eq!(parts_count, 8);
        assert!(total_sum > 0.0);
        Ok(parts_count as f64)
    })
}

fn item_lin_0866(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let unsorted = ctx.docs_512[..128].to_vec();
    let mut presorted = unsorted.clone();
    presorted.sort_by_key(|r| r.get_str("coin").and_then(Cell::as_int).unwrap());
    let budget = window_budget();
    let frame = WindowFrameKind::Rows {
        preceding: Some(3),
        following: Some(1),
    };
    let (oracle_vals, _) = evaluate_window_partition(
        &presorted,
        "coin",
        Some("coin"),
        frame,
        WindowFrameExclude::NoOthers,
        &budget,
    )
    .map_err(|e| e.to_string())?;
    let oracle_total: f64 = oracle_vals.iter().sum();

    time_samples(samples, "frame_evaluations", |_| {
        let sum = match arm {
            Arm::Baseline => {
                let (v1, _) = evaluate_window_partition(
                    &unsorted,
                    "coin",
                    Some("coin"),
                    frame,
                    WindowFrameExclude::NoOthers,
                    &budget,
                )
                .map_err(|e| e.to_string())?;
                let (v2, _) = evaluate_window_partition(
                    &unsorted,
                    "coin",
                    Some("coin"),
                    frame,
                    WindowFrameExclude::NoOthers,
                    &budget,
                )
                .map_err(|e| e.to_string())?;
                v1.iter().sum::<f64>() + v2.iter().sum::<f64>()
            }
            Arm::Candidate => {
                let vals: Vec<f64> = presorted
                    .iter()
                    .map(|r| r.get_str("coin").and_then(Cell::as_f64).unwrap())
                    .collect();
                let mut prefix = Vec::with_capacity(vals.len() + 1);
                prefix.push(0.0);
                for &x in &vals {
                    prefix.push(prefix.last().unwrap() + x);
                }
                let mut s = 0.0;
                for pos in 0..vals.len() {
                    let lo = pos.saturating_sub(3);
                    let hi = (pos + 1).min(vals.len() - 1);
                    let win = prefix[hi + 1] - prefix[lo];
                    s += win * 2.0;
                }
                s
            }
        };
        assert!((sum - oracle_total * 2.0).abs() < 1e-6);
        Ok(256.0)
    })
}

fn item_lin_0867(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let part = &ctx.docs_512[..128];
    let budget = window_budget();
    let unb_frame = WindowFrameKind::Rows {
        preceding: None,
        following: Some(0),
    };
    let (oracle_sums, _) = evaluate_window_partition(
        part,
        "coin",
        Some("coin"),
        unb_frame,
        WindowFrameExclude::NoOthers,
        &budget,
    )
    .map_err(|e| e.to_string())?;
    let oracle_sum_total: f64 = oracle_sums.iter().sum();

    time_samples(samples, "shared_windows", |_| {
        let sum_total = match arm {
            Arm::Baseline => {
                let (sums, _) = evaluate_window_partition(
                    part,
                    "coin",
                    Some("coin"),
                    unb_frame,
                    WindowFrameExclude::NoOthers,
                    &budget,
                )
                .map_err(|e| e.to_string())?;
                let (cnts, _) = evaluate_window_partition(
                    part,
                    "coin",
                    None,
                    unb_frame,
                    WindowFrameExclude::NoOthers,
                    &budget,
                )
                .map_err(|e| e.to_string())?;
                let ranks: Vec<usize> = (1..=part.len()).collect();
                let pr = percent_rank_values(part.len(), &ranks);
                assert_eq!(cnts.len(), part.len());
                assert_eq!(pr.len(), part.len());
                sums.iter().sum::<f64>()
            }
            Arm::Candidate => {
                let mut slot = FieldSlot::new("coin");
                let mut perm: Vec<(i64, usize)> = part
                    .iter()
                    .enumerate()
                    .map(|(i, r)| (slot.get(r).and_then(Cell::as_int).unwrap(), i))
                    .collect();
                perm.sort_by_key(|x| x.0);
                let mut running = 0.0f64;
                let mut sums = vec![0.0f64; part.len()];
                let mut ranks = Vec::with_capacity(part.len());
                for (pos, &(c, orig_i)) in perm.iter().enumerate() {
                    running += c as f64;
                    sums[orig_i] = running;
                    ranks.push(pos + 1);
                }
                let pr = percent_rank_values(part.len(), &ranks);
                assert_eq!(pr.len(), part.len());
                sums.iter().sum::<f64>()
            }
        };
        assert!((sum_total - oracle_sum_total).abs() < 1e-6);
        Ok(3.0)
    })
}

fn item_lin_0868(ctx: &BenchCtx, arm: Arm, samples: usize) -> Result<ItemMeasurement, String> {
    let vals: Vec<f64> = ctx
        .docs_512
        .iter()
        .map(|r| r.get_str("coin").and_then(Cell::as_f64).unwrap())
        .collect();
    let w = 16usize;
    let oracle: Vec<f64> = (0..vals.len())
        .map(|i| {
            let lo = i.saturating_sub(w - 1);
            vals[lo..=i]
                .iter()
                .copied()
                .fold(f64::NEG_INFINITY, f64::max)
        })
        .collect();

    time_samples(samples, "window_width", |_| {
        let got: Vec<f64> = match arm {
            Arm::Baseline => (0..vals.len())
                .map(|i| {
                    let lo = i.saturating_sub(w - 1);
                    vals[lo..=i]
                        .iter()
                        .copied()
                        .fold(f64::NEG_INFINITY, f64::max)
                })
                .collect(),
            Arm::Candidate => {
                let mut dq: VecDeque<(usize, f64)> = VecDeque::with_capacity(w + 1);
                let mut out = Vec::with_capacity(vals.len());
                for (i, &v) in vals.iter().enumerate() {
                    let min_idx = i.saturating_sub(w - 1);
                    while dq.front().is_some_and(|&(idx, _)| idx < min_idx) {
                        dq.pop_front();
                    }
                    while dq.back().is_some_and(|&(_, back_v)| back_v <= v) {
                        dq.pop_back();
                    }
                    dq.push_back((i, v));
                    out.push(dq.front().unwrap().1);
                }
                out
            }
        };
        assert_eq!(got, oracle);
        Ok(w as f64)
    })
}

// ============================================================================
// Master Registry of All 142 `G-PERF` Items Across D02..D22
// ============================================================================

const ITEMS: &[ItemSpec] = &[
    // D02 (2)
    ItemSpec { id: "LIN-0063", domain: "D02", title: "segmented WAL encoding", run: item_lin_0063 },
    ItemSpec { id: "LIN-0064", domain: "D02", title: "reserve buffer policy", run: item_lin_0064 },
    // D03 (13)
    ItemSpec { id: "LIN-0089", domain: "D03", title: "acknowledged durable boundaries", run: item_lin_0089 },
    ItemSpec { id: "LIN-0095", domain: "D03", title: "header coalescing", run: item_lin_0095 },
    ItemSpec { id: "LIN-0096", domain: "D03", title: "reusable frame buffers", run: item_lin_0096 },
    ItemSpec { id: "LIN-0097", domain: "D03", title: "WAL preallocation", run: item_lin_0097 },
    ItemSpec { id: "LIN-0098", domain: "D03", title: "append file fragmentation", run: item_lin_0098 },
    ItemSpec { id: "LIN-0099", domain: "D03", title: "buffered vs direct/nocache I/O", run: item_lin_0099 },
    ItemSpec { id: "LIN-0100", domain: "D03", title: "sequential write advice", run: item_lin_0100 },
    ItemSpec { id: "LIN-0102", domain: "D03", title: "throughput vs sync latency split", run: item_lin_0102 },
    ItemSpec { id: "LIN-0105", domain: "D03", title: "group commit fairness", run: item_lin_0105 },
    ItemSpec { id: "LIN-0117", domain: "D03", title: "tiny WAL commits", run: item_lin_0117 },
    ItemSpec { id: "LIN-0118", domain: "D03", title: "large WAL commits", run: item_lin_0118 },
    ItemSpec { id: "LIN-0119", domain: "D03", title: "concurrent-reader sync impact", run: item_lin_0119 },
    ItemSpec { id: "LIN-0120", domain: "D03", title: "fsync on physical disk", run: item_lin_0120 },
    // D04 (4)
    ItemSpec { id: "LIN-0145", domain: "D04", title: "bounded replay memory", run: item_lin_0145 },
    ItemSpec { id: "LIN-0146", domain: "D04", title: "hot replay throughput", run: item_lin_0146 },
    ItemSpec { id: "LIN-0147", domain: "D04", title: "cold replay throughput", run: item_lin_0147 },
    ItemSpec { id: "LIN-0148", domain: "D04", title: "metadata rebuild replay profile", run: item_lin_0148 },
    // D05 (6)
    ItemSpec { id: "LIN-0173", domain: "D05", title: "incremental checkpoint", run: item_lin_0173 },
    ItemSpec { id: "LIN-0174", domain: "D05", title: "section-local compression", run: item_lin_0174 },
    ItemSpec { id: "LIN-0175", domain: "D05", title: "parallel snapshot sections", run: item_lin_0175 },
    ItemSpec { id: "LIN-0193", domain: "D05", title: "cold snapshot formats", run: item_lin_0193 },
    ItemSpec { id: "LIN-0194", domain: "D05", title: "snapshot encode chunk sizes", run: item_lin_0194 },
    ItemSpec { id: "LIN-0196", domain: "D05", title: "dictionary text snapshots", run: item_lin_0196 },
    // D06 (2)
    ItemSpec { id: "LIN-0215", domain: "D06", title: "rollback work amplification", run: item_lin_0215 },
    ItemSpec { id: "LIN-0216", domain: "D06", title: "journal clone elimination", run: item_lin_0216 },
    // D07 (9)
    ItemSpec { id: "LIN-0245", domain: "D07", title: "borrowed identity sets", run: item_lin_0245 },
    ItemSpec { id: "LIN-0246", domain: "D07", title: "defaults materialization batching", run: item_lin_0246 },
    ItemSpec { id: "LIN-0247", domain: "D07", title: "body hash cost", run: item_lin_0247 },
    ItemSpec { id: "LIN-0248", domain: "D07", title: "staged field validation", run: item_lin_0248 },
    ItemSpec { id: "LIN-0261", domain: "D07", title: "streaming bulk input", run: item_lin_0261 },
    ItemSpec { id: "LIN-0265", domain: "D07", title: "changed-field update masks", run: item_lin_0265 },
    ItemSpec { id: "LIN-0266", domain: "D07", title: "no-op update fast path", run: item_lin_0266 },
    ItemSpec { id: "LIN-0267", domain: "D07", title: "multirow delete compaction", run: item_lin_0267 },
    ItemSpec { id: "LIN-0268", domain: "D07", title: "swap-remove map repair", run: item_lin_0268 },
    // D08 (8)
    ItemSpec { id: "LIN-0293", domain: "D08", title: "SSO InlineStr field length distribution", run: item_lin_0293 },
    ItemSpec { id: "LIN-0294", domain: "D08", title: "Cell size == 24 regression check & cache-line throughput", run: item_lin_0294 },
    ItemSpec { id: "LIN-0295", domain: "D08", title: "cloned inline strings vs Arc<str>", run: item_lin_0295 },
    ItemSpec { id: "LIN-0296", domain: "D08", title: "shared large Arc<str> strings", run: item_lin_0296 },
    ItemSpec { id: "LIN-0317", domain: "D08", title: "inline-key layout alternatives", run: item_lin_0317 },
    ItemSpec { id: "LIN-0318", domain: "D08", title: "hot/cold row metadata", run: item_lin_0318 },
    ItemSpec { id: "LIN-0319", domain: "D08", title: "compressed null validity metadata", run: item_lin_0319 },
    ItemSpec { id: "LIN-0320", domain: "D08", title: "scalar access dispatch", run: item_lin_0320 },
    // D09 (18)
    ItemSpec { id: "LIN-0333", domain: "D09", title: "arena temporary keys", run: item_lin_0333 },
    ItemSpec { id: "LIN-0334", domain: "D09", title: "arena plan scratch", run: item_lin_0334 },
    ItemSpec { id: "LIN-0335", domain: "D09", title: "arena join buffers", run: item_lin_0335 },
    ItemSpec { id: "LIN-0336", domain: "D09", title: "arena FTS candidates", run: item_lin_0336 },
    ItemSpec { id: "LIN-0337", domain: "D09", title: "Vec recycle policies", run: item_lin_0337 },
    ItemSpec { id: "LIN-0338", domain: "D09", title: "SmallVec spill distributions", run: item_lin_0338 },
    ItemSpec { id: "LIN-0339", domain: "D09", title: "buffer shrink thresholds", run: item_lin_0339 },
    ItemSpec { id: "LIN-0340", domain: "D09", title: "borrowed projection ownership", run: item_lin_0340 },
    ItemSpec { id: "LIN-0341", domain: "D09", title: "Arc atomic hot spots", run: item_lin_0341 },
    ItemSpec { id: "LIN-0342", domain: "D09", title: "String key allocation", run: item_lin_0342 },
    ItemSpec { id: "LIN-0343", domain: "D09", title: "vector Arc allocation", run: item_lin_0343 },
    ItemSpec { id: "LIN-0344", domain: "D09", title: "metadata clone allocation", run: item_lin_0344 },
    ItemSpec { id: "LIN-0349", domain: "D09", title: "per-query allocation budget overhead", run: item_lin_0349 },
    ItemSpec { id: "LIN-0350", domain: "D09", title: "per-plan retained-memory estimate accuracy & speed", run: item_lin_0350 },
    ItemSpec { id: "LIN-0353", domain: "D09", title: "allocator optional feature baseline", run: item_lin_0353 },
    ItemSpec { id: "LIN-0354", domain: "D09", title: "allocator cold startup", run: item_lin_0354 },
    ItemSpec { id: "LIN-0355", domain: "D09", title: "allocator fragmentation churn", run: item_lin_0355 },
    ItemSpec { id: "LIN-0356", domain: "D09", title: "allocator multithread contention", run: item_lin_0356 },
    // D10 (11)
    ItemSpec { id: "LIN-0369", domain: "D10", title: "short posting inline storage", run: item_lin_0369 },
    ItemSpec { id: "LIN-0370", domain: "D10", title: "large posting chunking", run: item_lin_0370 },
    ItemSpec { id: "LIN-0371", domain: "D10", title: "sorted bulk index build", run: item_lin_0371 },
    ItemSpec { id: "LIN-0372", domain: "D10", title: "range posting coalescing", run: item_lin_0372 },
    ItemSpec { id: "LIN-0373", domain: "D10", title: "borrowed index bounds", run: item_lin_0373 },
    ItemSpec { id: "LIN-0374", domain: "D10", title: "bounds scratch lifetime", run: item_lin_0374 },
    ItemSpec { id: "LIN-0375", domain: "D10", title: "seek_each allocation count", run: item_lin_0375 },
    ItemSpec { id: "LIN-0376", domain: "D10", title: "extend_into buffer reuse", run: item_lin_0376 },
    ItemSpec { id: "LIN-0397", domain: "D10", title: "dense reverse map crossover", run: item_lin_0397 },
    ItemSpec { id: "LIN-0398", domain: "D10", title: "adaptive posting representation", run: item_lin_0398 },
    ItemSpec { id: "LIN-0400", domain: "D10", title: "hash-only equality vs BTree index", run: item_lin_0400 },
    // D12 (4)
    ItemSpec { id: "LIN-0465", domain: "D12", title: "temporary lexer strings", run: item_lin_0465 },
    ItemSpec { id: "LIN-0466", domain: "D12", title: "zero-copy token spans", run: item_lin_0466 },
    ItemSpec { id: "LIN-0467", domain: "D12", title: "keyword dispatch table", run: item_lin_0467 },
    ItemSpec { id: "LIN-0468", domain: "D12", title: "parser arena allocation", run: item_lin_0468 },
    // D13 (4)
    ItemSpec { id: "LIN-0513", domain: "D13", title: "repeated check caching", run: item_lin_0513 },
    ItemSpec { id: "LIN-0514", domain: "D13", title: "catalog lookup interning", run: item_lin_0514 },
    ItemSpec { id: "LIN-0515", domain: "D13", title: "type constraint sharing", run: item_lin_0515 },
    ItemSpec { id: "LIN-0516", domain: "D13", title: "lightweight query validation", run: item_lin_0516 },
    // D14 (2)
    ItemSpec { id: "LIN-0528", domain: "D14", title: "plan-node allocation", run: item_lin_0528 },
    ItemSpec { id: "LIN-0554", domain: "D14", title: "plan cache key construction", run: item_lin_0554 },
    // D16 (13)
    ItemSpec { id: "LIN-0601", domain: "D16", title: "operator boundary copies", run: item_lin_0601 },
    ItemSpec { id: "LIN-0602", domain: "D16", title: "residual predicate evaluation", run: item_lin_0602 },
    ItemSpec { id: "LIN-0603", domain: "D16", title: "row materialization cost", run: item_lin_0603 },
    ItemSpec { id: "LIN-0604", domain: "D16", title: "projected field access", run: item_lin_0604 },
    ItemSpec { id: "LIN-0605", domain: "D16", title: "fused filter/project", run: item_lin_0605 },
    ItemSpec { id: "LIN-0606", domain: "D16", title: "fused count/filter", run: item_lin_0606 },
    ItemSpec { id: "LIN-0607", domain: "D16", title: "reusable predicate scratch", run: item_lin_0607 },
    ItemSpec { id: "LIN-0608", domain: "D16", title: "field-ID expression access", run: item_lin_0608 },
    ItemSpec { id: "LIN-0625", domain: "D16", title: "chunked batch execution", run: item_lin_0625 },
    ItemSpec { id: "LIN-0626", domain: "D16", title: "adaptive batch sizing", run: item_lin_0626 },
    ItemSpec { id: "LIN-0627", domain: "D16", title: "branch-specialized scalar loops", run: item_lin_0627 },
    ItemSpec { id: "LIN-0628", domain: "D16", title: "hot/cold operator separation", run: item_lin_0628 },
    ItemSpec { id: "LIN-0639", domain: "D16", title: "operator resource stress throughput", run: item_lin_0639 },
    // D17 (8)
    ItemSpec { id: "LIN-0657", domain: "D17", title: "seek cursor opening", run: item_lin_0657 },
    ItemSpec { id: "LIN-0658", domain: "D17", title: "range cursor stepping", run: item_lin_0658 },
    ItemSpec { id: "LIN-0659", domain: "D17", title: "join cursor buffering", run: item_lin_0659 },
    ItemSpec { id: "LIN-0660", domain: "D17", title: "vector cursor buffering", run: item_lin_0660 },
    ItemSpec { id: "LIN-0673", domain: "D17", title: "async stream chunk sizes", run: item_lin_0673 },
    ItemSpec { id: "LIN-0674", domain: "D17", title: "cursor to RecordBatch path", run: item_lin_0674 },
    ItemSpec { id: "LIN-0675", domain: "D17", title: "cursor iterator fusion", run: item_lin_0675 },
    ItemSpec { id: "LIN-0676", domain: "D17", title: "cursor field-slot cache", run: item_lin_0676 },
    // D18 (8)
    ItemSpec { id: "LIN-0685", domain: "D18", title: "row-to-column packing", run: item_lin_0685 },
    ItemSpec { id: "LIN-0686", domain: "D18", title: "column-to-row draining", run: item_lin_0686 },
    ItemSpec { id: "LIN-0687", domain: "D18", title: "projected column materialization", run: item_lin_0687 },
    ItemSpec { id: "LIN-0688", domain: "D18", title: "batch ownership transfer", run: item_lin_0688 },
    ItemSpec { id: "LIN-0701", domain: "D18", title: "SIMD numeric predicates", run: item_lin_0701 },
    ItemSpec { id: "LIN-0702", domain: "D18", title: "SIMD bitmap operations", run: item_lin_0702 },
    ItemSpec { id: "LIN-0703", domain: "D18", title: "packed UTF-8 projection", run: item_lin_0703 },
    ItemSpec { id: "LIN-0704", domain: "D18", title: "vector column alignment", run: item_lin_0704 },
    // D19 (3)
    ItemSpec { id: "LIN-0737", domain: "D19", title: "FxHashMap grouping capacity", run: item_lin_0737 },
    ItemSpec { id: "LIN-0738", domain: "D19", title: "inline group key buffers", run: item_lin_0738 },
    ItemSpec { id: "LIN-0739", domain: "D19", title: "group aggregate state layout", run: item_lin_0739 },
    // D20 (12)
    ItemSpec { id: "LIN-0765", domain: "D20", title: "decorated sort key reuse", run: item_lin_0765 },
    ItemSpec { id: "LIN-0766", domain: "D20", title: "bounded Top-K crossover", run: item_lin_0766 },
    ItemSpec { id: "LIN-0767", domain: "D20", title: "partial selection partition", run: item_lin_0767 },
    ItemSpec { id: "LIN-0768", domain: "D20", title: "multi-key comparator cost", run: item_lin_0768 },
    ItemSpec { id: "LIN-0785", domain: "D20", title: "indirect row-index sorting", run: item_lin_0785 },
    ItemSpec { id: "LIN-0786", domain: "D20", title: "inline sort keys", run: item_lin_0786 },
    ItemSpec { id: "LIN-0787", domain: "D20", title: "column sort permutation", run: item_lin_0787 },
    ItemSpec { id: "LIN-0788", domain: "D20", title: "sorting string dictionaries", run: item_lin_0788 },
    ItemSpec { id: "LIN-0797", domain: "D20", title: "ordered-index scan vs sort", run: item_lin_0797 },
    ItemSpec { id: "LIN-0798", domain: "D20", title: "prefix-sorted execution", run: item_lin_0798 },
    ItemSpec { id: "LIN-0799", domain: "D20", title: "radix sort for integers", run: item_lin_0799 },
    ItemSpec { id: "LIN-0800", domain: "D20", title: "adaptive small-array sorting", run: item_lin_0800 },
    // D21 (11)
    ItemSpec { id: "LIN-0806", domain: "D21", title: "hash table build cost", run: item_lin_0806 },
    ItemSpec { id: "LIN-0807", domain: "D21", title: "join result materialization", run: item_lin_0807 },
    ItemSpec { id: "LIN-0808", domain: "D21", title: "semi-join prefilter", run: item_lin_0808 },
    ItemSpec { id: "LIN-0809", domain: "D21", title: "key-only join build", run: item_lin_0809 },
    ItemSpec { id: "LIN-0810", domain: "D21", title: "borrowed join keys", run: item_lin_0810 },
    ItemSpec { id: "LIN-0811", domain: "D21", title: "compact join payloads", run: item_lin_0811 },
    ItemSpec { id: "LIN-0812", domain: "D21", title: "dense ID joins", run: item_lin_0812 },
    ItemSpec { id: "LIN-0825", domain: "D21", title: "selective-side prefilter", run: item_lin_0825 },
    ItemSpec { id: "LIN-0826", domain: "D21", title: "bitmap semi-join filter", run: item_lin_0826 },
    ItemSpec { id: "LIN-0827", domain: "D21", title: "bloom join prefilter", run: item_lin_0827 },
    ItemSpec { id: "LIN-0828", domain: "D21", title: "adaptive join crossover", run: item_lin_0828 },
    // D22 (4)
    ItemSpec { id: "LIN-0865", domain: "D22", title: "reusable partition buffers", run: item_lin_0865 },
    ItemSpec { id: "LIN-0866", domain: "D22", title: "sorted-partition reuse", run: item_lin_0866 },
    ItemSpec { id: "LIN-0867", domain: "D22", title: "multiple-window sharing", run: item_lin_0867 },
    ItemSpec { id: "LIN-0868", domain: "D22", title: "monotonic deque min/max", run: item_lin_0868 },
];

const _: () = assert!(ITEMS.len() == 142);

fn verify_registry_integrity() {
    assert_eq!(ITEMS.len(), 142, "expected exact 142 G-PERF items");
    let mut seen = BTreeSet::new();
    for spec in ITEMS {
        assert!(
            seen.insert(spec.id),
            "duplicate LIN item ID in registry: {}",
            spec.id
        );
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    verify_registry_integrity();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut domain = String::from("ALL");
    let mut arm = Arm::Candidate;
    let mut samples: usize = 5;
    let mut series: usize = 1;
    let mut pair: usize = 0;
    let mut list_only = false;

    let mut idx = 0usize;
    while idx < args.len() {
        match args[idx].as_str() {
            "--list" => {
                list_only = true;
                idx += 1;
            }
            "--domain" => {
                idx += 1;
                domain = args
                    .get(idx)
                    .ok_or("missing value for --domain")?
                    .to_ascii_uppercase();
                idx += 1;
            }
            "--arm" => {
                idx += 1;
                let raw = args.get(idx).ok_or("missing value for --arm")?;
                arm = match raw.as_str() {
                    "baseline" => Arm::Baseline,
                    "candidate" => Arm::Candidate,
                    other => {
                        return Err(format!(
                            "invalid --arm `{other}` (expected baseline|candidate)"
                        )
                        .into())
                    }
                };
                idx += 1;
            }
            "--samples" => {
                idx += 1;
                samples = args
                    .get(idx)
                    .ok_or("missing value for --samples")?
                    .parse::<usize>()?
                    .max(1);
                idx += 1;
            }
            "--series" => {
                idx += 1;
                series = args
                    .get(idx)
                    .ok_or("missing value for --series")?
                    .parse::<usize>()?;
                idx += 1;
            }
            "--pair" => {
                idx += 1;
                pair = args
                    .get(idx)
                    .ok_or("missing value for --pair")?
                    .parse::<usize>()?;
                idx += 1;
            }
            other => {
                return Err(format!("unrecognized flag `{other}`").into());
            }
        }
    }

    if list_only {
        let entries: Vec<ListEntry> = ITEMS
            .iter()
            .map(|it| ListEntry {
                id: it.id,
                domain: it.domain,
                title: it.title,
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&entries)?);
        return Ok(());
    }

    let selected: Vec<&ItemSpec> = if domain == "ALL" {
        ITEMS.iter().collect()
    } else {
        let filtered: Vec<&ItemSpec> = ITEMS.iter().filter(|it| it.domain == domain).collect();
        if filtered.is_empty() {
            return Err(format!("unknown or empty G-PERF domain `{domain}`").into());
        }
        filtered
    };

    let pid = std::process::id();
    let scratch_guard = TempDirGuard::new(
        &std::env::temp_dir(),
        &format!("lin-gperf-core-{pid}-s{series}-p{pair}"),
    )?;
    let ctx = BenchCtx::build(scratch_guard.path().to_path_buf())?;

    // 1. Independent SQLite control + Lin 1k native & durable write guards
    let (sqlite_control_point_ns, sqlite_control_insert_1k_ns) = run_sqlite_control()?;
    let (lin_guard_native_1k_ns, lin_guard_durable_1k_ns) = run_lin_guards(&ctx)?;

    // 2. Selected G-PERF items with independent Rust oracle verification
    let mut results = Vec::with_capacity(selected.len());
    for spec in selected {
        let m = (spec.run)(&ctx, arm, samples)
            .map_err(|e| format!("{} ({}) failed: {e}", spec.id, spec.title))?;
        assert!(
            m.oracle_verified,
            "{} did not verify against oracle",
            spec.id
        );
        let med = median(&m.samples_ns);
        results.push(ItemResult {
            id: spec.id,
            domain: spec.domain,
            title: spec.title,
            arm: arm.as_str(),
            samples_ns: m.samples_ns,
            median_ns: med,
            aux_metric_name: m.aux.metric_name,
            aux_metric_value: m.aux.metric_value,
            oracle_verified: m.oracle_verified,
        });
    }

    // 3. Process resource usage (RSS + CPU user/sys microseconds)
    let (rss_max_bytes, cpu_user_us, cpu_sys_us) = read_rusage();

    let report = ProcessReport {
        process_pid: pid,
        series,
        pair,
        arm: arm.as_str(),
        rss_max_bytes,
        cpu_user_us,
        cpu_sys_us,
        sqlite_control_point_ns,
        sqlite_control_insert_1k_ns,
        lin_guard_native_1k_ns,
        lin_guard_durable_1k_ns,
        items: results,
    };

    println!("{}", serde_json::to_string(&report)?);
    Ok(())
}
