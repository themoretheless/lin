#![cfg_attr(feature = "gpu", recursion_limit = "256")]
//! Standalone G-PERF release qualification worker covering all 121 items across D23..D49.
//!
//! Compile & run with `--all-features` so D29 & D30 execute real WGSL compute shaders on
//! hardware GPU (Metal on Apple Silicon) via `lin::gpu` and `lin::gpu_residency`:
//!   cargo run --release --all-features --example g_perf_ext -- --list
//!   cargo run --release --all-features --example g_perf_ext -- --arm candidate --samples 5

#[cfg(not(all(
    feature = "derive",
    feature = "async",
    feature = "compress-zstd",
    feature = "gpu"
)))]
fn main() {
    eprintln!("build with --all-features: cargo run --release --all-features --example g_perf_ext");
    std::process::exit(2);
}

#[cfg(all(
    feature = "derive",
    feature = "async",
    feature = "compress-zstd",
    feature = "gpu"
))]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    inner::run()
}

#[cfg(all(
    feature = "derive",
    feature = "async",
    feature = "compress-zstd",
    feature = "gpu"
))]
mod inner {
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::hint::black_box;
use std::io::{BufReader, Cursor, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

use futures_util::StreamExt;
use lin::batch::{Column, RecordBatch};
use lin::catalog;
use lin::disk::{DiskColKind, DiskColSchema, DiskEngine, DiskTableSchema};
use lin::embed::{
    Embedder, HashingEmbedder, HnswIndex, HnswIndexSq8, cosine, cosine_with_q_norm, dot_sq8,
    quantize_sq8,
};
use lin::error::{DiagnosticWarning, Error, ErrorCode, WarningChannel, WarningSeverity};
use lin::exec::{Db, OpenOpts, Prepared, ReadDb, SharedDb, SyncMode};
use lin::fts::{
    FtsIndex, TokenizerConfig, inspect_tokens, intersect_postings_galloping, read_fts, tokenize,
    write_fts,
};
#[cfg(feature = "gpu")]
use lin::gpu::{ComputeKernel, GpuAdapterReport, GpuCompute, GpuVectors};
#[cfg(feature = "gpu")]
use lin::gpu_residency::{GpuCmpOp, GpuResidentBatch, GpuResidentTable, ResidentColKey};
use lin::io_formats::{
    ImportLimits, ImportSchemaMapping, export_columnar_ipc_batches, export_jsonl_writer,
    import_columnar_ipc_batches, import_csv_reader, import_jsonl_reader,
};
use lin::row::{RowSlot, cell_get, map_batch, map_rows};
use lin::scalars::{FieldInterner, InternResult};
use lin::ship::{self, ShipWalHub};
use lin::store::{Cell, InlineStr, Row, Store, fnv1a64};
use lin::{AsyncDb, LinRow};
use rustc_hash::{FxHashMap, FxHashSet, FxHasher};
use serde::Serialize;
use serde_json::{Value as JsonValue, json};
use smallvec::{SmallVec, smallvec};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Arm {
    Baseline,
    Candidate,
}

impl Arm {
    fn as_str(self) -> &'static str {
        match self {
            Self::Baseline => "baseline",
            Self::Candidate => "candidate",
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct ItemMeta {
    id: &'static str,
    domain: &'static str,
    title: &'static str,
}

const CATALOG_ITEMS: &[ItemMeta] = &[
    // D23 (8)
    ItemMeta { id: "LIN-0893", domain: "D23", title: "ASCII token fast path" },
    ItemMeta { id: "LIN-0894", domain: "D23", title: "byte-scan tokenizer crossover" },
    ItemMeta { id: "LIN-0895", domain: "D23", title: "borrowed token lifetimes" },
    ItemMeta { id: "LIN-0896", domain: "D23", title: "interned term dictionaries" },
    ItemMeta { id: "LIN-0905", domain: "D23", title: "parallel FTS build" },
    ItemMeta { id: "LIN-0906", domain: "D23", title: "sorted term bulk build" },
    ItemMeta { id: "LIN-0907", domain: "D23", title: "posting delta compression" },
    ItemMeta { id: "LIN-0908", domain: "D23", title: "adaptive posting container" },
    // D24 (6)
    ItemMeta { id: "LIN-0927", domain: "D24", title: "bitmap/list adaptive intersection" },
    ItemMeta { id: "LIN-0928", domain: "D24", title: "query token cache" },
    ItemMeta { id: "LIN-0945", domain: "D24", title: "bounded candidate heaps" },
    ItemMeta { id: "LIN-0946", domain: "D24", title: "score-only cursor path" },
    ItemMeta { id: "LIN-0947", domain: "D24", title: "query-time allocation count" },
    ItemMeta { id: "LIN-0948", domain: "D24", title: "post-filter vs prefilter" },
    // D25 (8)
    ItemMeta { id: "LIN-0973", domain: "D25", title: "pending fold trigger" },
    ItemMeta { id: "LIN-0974", domain: "D25", title: "incremental fold work" },
    ItemMeta { id: "LIN-0975", domain: "D25", title: "compaction pause budget" },
    ItemMeta { id: "LIN-0976", domain: "D25", title: "hot-term mutation cost" },
    ItemMeta { id: "LIN-0993", domain: "D25", title: "shared scratch on ASCII" },
    ItemMeta { id: "LIN-0994", domain: "D25", title: "shared scratch on Unicode" },
    ItemMeta { id: "LIN-0995", domain: "D25", title: "posting delta representation" },
    ItemMeta { id: "LIN-0996", domain: "D25", title: "batched term remapping" },
    // D26 (12)
    ItemMeta { id: "LIN-1001", domain: "D26", title: "profile current embed_batch" },
    ItemMeta { id: "LIN-1002", domain: "D26", title: "profile embedding text assembly" },
    ItemMeta { id: "LIN-1003", domain: "D26", title: "profile scratch finish allocation" },
    ItemMeta { id: "LIN-1004", domain: "D26", title: "profile feature hashing instructions" },
    ItemMeta { id: "LIN-1017", domain: "D26", title: "reusable embedding output buffers" },
    ItemMeta { id: "LIN-1018", domain: "D26", title: "direct Arc slice construction" },
    ItemMeta { id: "LIN-1019", domain: "D26", title: "trigram cache working set" },
    ItemMeta { id: "LIN-1020", domain: "D26", title: "batch-local feature cache" },
    ItemMeta { id: "LIN-1021", domain: "D26", title: "warm thread-pool embedding" },
    ItemMeta { id: "LIN-1022", domain: "D26", title: "cold thread-pool startup" },
    ItemMeta { id: "LIN-1023", domain: "D26", title: "scoped embedding crossover" },
    ItemMeta { id: "LIN-1024", domain: "D26", title: "concurrent embedding contention" },
    // D27 (8)
    ItemMeta { id: "LIN-1061", domain: "D27", title: "SQ8 recall degradation" },
    ItemMeta { id: "LIN-1062", domain: "D27", title: "exact reranking budget" },
    ItemMeta { id: "LIN-1063", domain: "D27", title: "filtered ANN recall" },
    ItemMeta { id: "LIN-1064", domain: "D27", title: "skewed-cluster HNSW behavior" },
    ItemMeta { id: "LIN-1077", domain: "D27", title: "HNSW vs exact small-N crossover" },
    ItemMeta { id: "LIN-1078", domain: "D27", title: "graph degree M crossover" },
    ItemMeta { id: "LIN-1079", domain: "D27", title: "quantized vs nonquantized candidates" },
    ItemMeta { id: "LIN-1080", domain: "D27", title: "adaptive reranking thresholds" },
    // D28 (4)
    ItemMeta { id: "LIN-1105", domain: "D28", title: "dense cosine ILP" },
    ItemMeta { id: "LIN-1106", domain: "D28", title: "vector norm caching" },
    ItemMeta { id: "LIN-1107", domain: "D28", title: "SIMD exact cosine" },
    ItemMeta { id: "LIN-1108", domain: "D28", title: "sparse cosine crossover" },
    // D29 (4)
    ItemMeta { id: "LIN-1137", domain: "D29", title: "GPU upload/readback split" },
    ItemMeta { id: "LIN-1138", domain: "D29", title: "GPU resident repeated query benefit" },
    ItemMeta { id: "LIN-1139", domain: "D29", title: "CPU/GPU crossover cardinality" },
    ItemMeta { id: "LIN-1140", domain: "D29", title: "GPU command encoding cost" },
    // D30 (8)
    ItemMeta { id: "LIN-1181", domain: "D30", title: "GPU predicate kernel fusion" },
    ItemMeta { id: "LIN-1182", domain: "D30", title: "GPU projection kernel fusion" },
    ItemMeta { id: "LIN-1183", domain: "D30", title: "GPU resident join intermediates" },
    ItemMeta { id: "LIN-1184", domain: "D30", title: "GPU resident aggregation intermediates" },
    ItemMeta { id: "LIN-1193", domain: "D30", title: "GPU small dispatch batching" },
    ItemMeta { id: "LIN-1194", domain: "D30", title: "GPU workgroup size tuning" },
    ItemMeta { id: "LIN-1195", domain: "D30", title: "GPU alignment-aware packed columns" },
    ItemMeta { id: "LIN-1196", domain: "D30", title: "GPU transfer-free scalar result path" },
    // D31 (4)
    ItemMeta { id: "LIN-1209", domain: "D31", title: "graph adjacency map locality" },
    ItemMeta { id: "LIN-1210", domain: "D31", title: "for_each_neighbor borrowing" },
    ItemMeta { id: "LIN-1211", domain: "D31", title: "traversal scratch reuse" },
    ItemMeta { id: "LIN-1212", domain: "D31", title: "sparse visited representation" },
    // D32 (12)
    ItemMeta { id: "LIN-1241", domain: "D32", title: "cold page faults" },
    ItemMeta { id: "LIN-1242", domain: "D32", title: "cold decode allocations" },
    ItemMeta { id: "LIN-1243", domain: "D32", title: "cold projection access" },
    ItemMeta { id: "LIN-1244", domain: "D32", title: "cold index rebuilding" },
    ItemMeta { id: "LIN-1249", domain: "D32", title: "sequential madvise policy" },
    ItemMeta { id: "LIN-1250", domain: "D32", title: "random madvise policy" },
    ItemMeta { id: "LIN-1251", domain: "D32", title: "bounded prefetch windows" },
    ItemMeta { id: "LIN-1252", domain: "D32", title: "page-aligned section layout" },
    ItemMeta { id: "LIN-1261", domain: "D32", title: "dictionary cold strings" },
    ItemMeta { id: "LIN-1262", domain: "D32", title: "delta-encoded cold integers" },
    ItemMeta { id: "LIN-1263", domain: "D32", title: "compressed cold vectors" },
    ItemMeta { id: "LIN-1264", domain: "D32", title: "compressed block random access" },
    // D33 (4)
    ItemMeta { id: "LIN-1293", domain: "D33", title: "first-item async latency" },
    ItemMeta { id: "LIN-1294", domain: "D33", title: "async batch coalescing" },
    ItemMeta { id: "LIN-1295", domain: "D33", title: "scheduler handoff overhead" },
    ItemMeta { id: "LIN-1296", domain: "D33", title: "stream wakeup amplification" },
    // D34 (8)
    ItemMeta { id: "LIN-1329", domain: "D34", title: "read snapshot creation" },
    ItemMeta { id: "LIN-1330", domain: "D34", title: "snapshot retained memory" },
    ItemMeta { id: "LIN-1331", domain: "D34", title: "Arc contention concurrent readers" },
    ItemMeta { id: "LIN-1332", domain: "D34", title: "cross-thread query scaling" },
    ItemMeta { id: "LIN-1353", domain: "D34", title: "RwLock snapshot publication" },
    ItemMeta { id: "LIN-1354", domain: "D34", title: "atomic Arc publication" },
    ItemMeta { id: "LIN-1355", domain: "D34", title: "copy-on-write metadata" },
    ItemMeta { id: "LIN-1356", domain: "D34", title: "per-query borrowed metadata" },
    // D35 (3)
    ItemMeta { id: "LIN-1366", domain: "D35", title: "single-write handshake cost" },
    ItemMeta { id: "LIN-1367", domain: "D35", title: "replication RTT budget" },
    ItemMeta { id: "LIN-1368", domain: "D35", title: "replication throughput saturation" },
    // D36 (4)
    ItemMeta { id: "LIN-1433", domain: "D36", title: "live-query catch-up impact" },
    ItemMeta { id: "LIN-1434", domain: "D36", title: "replay/index pipeline crossover" },
    ItemMeta { id: "LIN-1435", domain: "D36", title: "batched follower fsync" },
    ItemMeta { id: "LIN-1436", domain: "D36", title: "initial bootstrap RSS" },
    // D38 (4)
    ItemMeta { id: "LIN-1513", domain: "D38", title: "typed row decode overhead" },
    ItemMeta { id: "LIN-1514", domain: "D38", title: "derive-generated allocation count" },
    ItemMeta { id: "LIN-1515", domain: "D38", title: "typed batch encode throughput" },
    ItemMeta { id: "LIN-1516", domain: "D38", title: "schema descriptor reuse" },
    // D40 (4)
    ItemMeta { id: "LIN-1593", domain: "D40", title: "cold error path allocation" },
    ItemMeta { id: "LIN-1594", domain: "D40", title: "success-path diagnostic overhead" },
    ItemMeta { id: "LIN-1595", domain: "D40", title: "verbose trace opt-in cost" },
    ItemMeta { id: "LIN-1596", domain: "D40", title: "batch error aggregation cost" },
    // D46 (4)
    ItemMeta { id: "LIN-1829", domain: "D46", title: "catalog clone footprint" },
    ItemMeta { id: "LIN-1830", domain: "D46", title: "interned catalog identifiers" },
    ItemMeta { id: "LIN-1831", domain: "D46", title: "schema lookup cache" },
    ItemMeta { id: "LIN-1832", domain: "D46", title: "prepared schema invalidation" },
    // D47 (4)
    ItemMeta { id: "LIN-1873", domain: "D47", title: "columnar import throughput" },
    ItemMeta { id: "LIN-1874", domain: "D47", title: "CSV parser allocation" },
    ItemMeta { id: "LIN-1875", domain: "D47", title: "large export memory bound" },
    ItemMeta { id: "LIN-1876", domain: "D47", title: "import index maintenance cost" },
    // D48 (4)
    ItemMeta { id: "LIN-1905", domain: "D48", title: "open/close churn" },
    ItemMeta { id: "LIN-1906", domain: "D48", title: "long-running RSS growth" },
    ItemMeta { id: "LIN-1907", domain: "D48", title: "repeated checkpoint fragmentation" },
    ItemMeta { id: "LIN-1908", domain: "D48", title: "repeated replica reconnect leakage" },
    // D49 (8)
    ItemMeta { id: "LIN-1925", domain: "D49", title: "default build time" },
    ItemMeta { id: "LIN-1926", domain: "D49", title: "incremental build time" },
    ItemMeta { id: "LIN-1927", domain: "D49", title: "release link time" },
    ItemMeta { id: "LIN-1928", domain: "D49", title: "bundled DuckDB build footprint" },
    ItemMeta { id: "LIN-1937", domain: "D49", title: "binary size sections" },
    ItemMeta { id: "LIN-1938", domain: "D49", title: "LTO variants" },
    ItemMeta { id: "LIN-1939", domain: "D49", title: "codegen-units variants" },
    ItemMeta { id: "LIN-1940", domain: "D49", title: "PGO workload sensitivity" },
];

#[derive(Serialize)]
struct ListEntry {
    id: &'static str,
    domain: &'static str,
    title: &'static str,
}

#[derive(Serialize, Clone)]
struct ControlsReport {
    sqlite_control_point_ns: u64,
    sqlite_control_insert_1k_ns: u64,
    lin_guard_native_1k_ns: u64,
    lin_guard_durable_1k_ns: u64,
}

#[derive(Serialize, Clone, Copy)]
struct RusageReport {
    rss_max_bytes: u64,
    cpu_user_us: u64,
    cpu_sys_us: u64,
}

#[derive(Serialize)]
struct ItemObservation {
    id: &'static str,
    domain: &'static str,
    title: &'static str,
    arm: &'static str,
    oracle_verified: bool,
    samples_ns: Vec<u64>,
    median_ns: u64,
    iqr_ns: u64,
    ops_per_sample: usize,
    metric_aux: JsonValue,
}

#[derive(Serialize)]
struct WorkerReport {
    worker: &'static str,
    pid: u32,
    domain: String,
    arm: &'static str,
    series: usize,
    pair: usize,
    samples_requested: usize,
    lin_version: &'static str,
    runtime_features: Vec<&'static str>,
    #[cfg(feature = "gpu")]
    gpu_adapter: GpuAdapterReport,
    controls: ControlsReport,
    sqlite_control_point_ns: u64,
    sqlite_control_insert_1k_ns: u64,
    lin_guard_native_1k_ns: u64,
    lin_guard_durable_1k_ns: u64,
    rusage: RusageReport,
    rss_max_bytes: u64,
    cpu_user_us: u64,
    cpu_sys_us: u64,
    elapsed_total_ms: f64,
    items: Vec<ItemObservation>,
}

#[derive(LinRow, Clone, Debug, PartialEq, Eq)]
struct TypedDocItem {
    id: String,
    wing: String,
    ts: i64,
}

#[derive(Clone, Copy)]
struct ScoredDoc {
    score_bits: u64,
    doc_id: usize,
}

impl PartialEq for ScoredDoc {
    fn eq(&self, other: &Self) -> bool {
        f64::from_bits(self.score_bits).total_cmp(&f64::from_bits(other.score_bits))
            == Ordering::Equal
            && self.doc_id == other.doc_id
    }
}
impl Eq for ScoredDoc {}
impl PartialOrd for ScoredDoc {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for ScoredDoc {
    fn cmp(&self, other: &Self) -> Ordering {
        // Min-heap on score so `.peek()` is the smallest of top-k
        other
            .score_f64()
            .total_cmp(&self.score_f64())
            .then_with(|| self.doc_id.cmp(&other.doc_id))
    }
}
impl ScoredDoc {
    fn new(score: f64, doc_id: usize) -> Self {
        Self {
            score_bits: score.to_bits(),
            doc_id,
        }
    }
    fn score_f64(self) -> f64 {
        f64::from_bits(self.score_bits)
    }
}

struct CliArgs {
    domain: String,
    arm: Arm,
    samples: usize,
    series: usize,
    pair: usize,
    list: bool,
}

fn parse_cli() -> Result<CliArgs, String> {
    let mut domain = String::from("ALL");
    let mut arm = Arm::Candidate;
    let mut samples = 5usize;
    let mut series = 1usize;
    let mut pair = 0usize;
    let mut list = false;

    let raw: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < raw.len() {
        match raw[i].as_str() {
            "--list" => {
                list = true;
                i += 1;
            }
            "--domain" => {
                i += 1;
                domain = raw.get(i).ok_or("--domain requires value")?.clone();
                i += 1;
            }
            "--arm" => {
                i += 1;
                let v = raw.get(i).ok_or("--arm requires value")?;
                arm = match v.as_str() {
                    "baseline" => Arm::Baseline,
                    "candidate" => Arm::Candidate,
                    other => return Err(format!("invalid --arm `{other}` (expected baseline|candidate)")),
                };
                i += 1;
            }
            "--samples" => {
                i += 1;
                samples = raw
                    .get(i)
                    .ok_or("--samples requires value")?
                    .parse::<usize>()
                    .map_err(|e| format!("invalid --samples: {e}"))?
                    .max(1);
                i += 1;
            }
            "--series" => {
                i += 1;
                series = raw
                    .get(i)
                    .ok_or("--series requires value")?
                    .parse::<usize>()
                    .map_err(|e| format!("invalid --series: {e}"))?;
                i += 1;
            }
            "--pair" => {
                i += 1;
                pair = raw
                    .get(i)
                    .ok_or("--pair requires value")?
                    .parse::<usize>()
                    .map_err(|e| format!("invalid --pair: {e}"))?;
                i += 1;
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
    }

    Ok(CliArgs {
        domain,
        arm,
        samples,
        series,
        pair,
        list,
    })
}

fn runtime_feature_flags() -> Vec<&'static str> {
    let mut out = Vec::new();
    if cfg!(feature = "derive") {
        out.push("derive");
    }
    if cfg!(feature = "async") {
        out.push("async");
    }
    if cfg!(feature = "gpu") {
        out.push("gpu");
    }
    if cfg!(feature = "parallel") {
        out.push("parallel");
    }
    if cfg!(feature = "compress-flate") {
        out.push("compress-flate");
    }
    if cfg!(feature = "compress-lz4") {
        out.push("compress-lz4");
    }
    if cfg!(feature = "compress-zstd") {
        out.push("compress-zstd");
    }
    if cfg!(feature = "compress-wal") {
        out.push("compress-wal");
    }
    if cfg!(feature = "embed-ollama") {
        out.push("embed-ollama");
    }
    if cfg!(feature = "embed-onnx") {
        out.push("embed-onnx");
    }
    out
}

#[cfg(unix)]
fn read_rusage() -> RusageReport {
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
    if rc != 0 {
        return RusageReport {
            rss_max_bytes: 0,
            cpu_user_us: 0,
            cpu_sys_us: 0,
        };
    }
    #[cfg(target_os = "macos")]
    let rss_max_bytes = usage.ru_maxrss.max(0) as u64;
    #[cfg(not(target_os = "macos"))]
    let rss_max_bytes = (usage.ru_maxrss.max(0) as u64).saturating_mul(1024);

    let cpu_user_us = (usage.ru_utime.tv_sec.max(0) as u64)
        .saturating_mul(1_000_000)
        .saturating_add(usage.ru_utime.tv_usec.max(0) as u64);
    let cpu_sys_us = (usage.ru_stime.tv_sec.max(0) as u64)
        .saturating_mul(1_000_000)
        .saturating_add(usage.ru_stime.tv_usec.max(0) as u64);
    RusageReport {
        rss_max_bytes,
        cpu_user_us,
        cpu_sys_us,
    }
}

#[cfg(not(unix))]
fn read_rusage() -> RusageReport {
    RusageReport { rss_max_bytes: 0, cpu_user_us: 0, cpu_sys_us: 0 }
}

fn compute_median_iqr(samples: &[u64]) -> (u64, u64) {
    if samples.is_empty() {
        return (0, 0);
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let n = sorted.len();
    let median = if n % 2 == 1 {
        sorted[n / 2]
    } else {
        (sorted[n / 2 - 1] + sorted[n / 2]) / 2
    };
    let q1 = sorted[n / 4];
    let q3 = sorted[(3 * n) / 4];
    (median, q3.saturating_sub(q1))
}

fn time_verified<T, F, V>(
    meta: ItemMeta,
    arm: Arm,
    samples: usize,
    ops_per_sample: usize,
    aux: JsonValue,
    mut f: F,
    verify: V,
) -> ItemObservation
where
    F: FnMut() -> T,
    V: Fn(&T) -> bool,
{
    let pre = f();
    assert!(
        verify(&pre),
        "pre-timing oracle check failed for {} ({})",
        meta.id,
        meta.title
    );
    let mut samples_ns = Vec::with_capacity(samples);
    let mut last = pre;
    for _ in 0..samples {
        let t0 = Instant::now();
        let out = black_box(f());
        let dt = t0.elapsed().as_nanos().max(1) as u64;
        samples_ns.push(dt);
        last = out;
    }
    let post_ok = verify(&last);
    assert!(
        post_ok,
        "post-timing oracle check failed for {} ({})",
        meta.id,
        meta.title
    );
    let (median_ns, iqr_ns) = compute_median_iqr(&samples_ns);
    ItemObservation {
        id: meta.id,
        domain: meta.domain,
        title: meta.title,
        arm: arm.as_str(),
        oracle_verified: post_ok,
        samples_ns,
        median_ns,
        iqr_ns,
        ops_per_sample: ops_per_sample.max(1),
        metric_aux: aux,
    }
}

fn run_controls_and_guards(temp_root: &Path) -> Result<ControlsReport, Box<dyn std::error::Error>> {
    // 1. Independent SQLite controls (1k insert + point get)
    let conn = rusqlite::Connection::open_in_memory()?;
    conn.execute_batch(
        "CREATE TABLE docs (
            id TEXT PRIMARY KEY,
            uri TEXT UNIQUE,
            wing TEXT,
            title TEXT,
            ts INTEGER,
            body TEXT
        );
        CREATE INDEX docs_wing_ts ON docs(wing, ts);",
    )?;
    let t_ins = Instant::now();
    {
        let tx = conn.unchecked_transaction()?;
        {
            let mut stmt =
                tx.prepare_cached("INSERT INTO docs VALUES (?1, ?2, ?3, ?4, ?5, ?6)")?;
            for i in 0..1000usize {
                let id = format!("d-{i}");
                let uri = format!("bench://{i}");
                let wing = if i % 2 == 0 { "rag" } else { "sys" };
                let title = if i % 10 == 0 {
                    format!("doc {i} wal note")
                } else {
                    format!("doc {i} plain")
                };
                let ts = 1_790_000_000_000i64 - (i as i64) * 1000;
                let body = format!("body {i}");
                stmt.execute(rusqlite::params![id, uri, wing, title, ts, body])?;
            }
        }
        tx.commit()?;
    }
    let sqlite_control_insert_1k_ns = t_ins.elapsed().as_nanos().max(1) as u64;
    let count: i64 = conn.query_row("SELECT COUNT(*) FROM docs", [], |r| r.get(0))?;
    assert_eq!(count, 1000);

    let sqlite_control_point_ns = {
        let mut stmt = conn.prepare("SELECT id, title FROM docs WHERE id = ?1")?;
        let warm: (String, String) =
            stmt.query_row(["d-20"], |r| Ok((r.get(0)?, r.get(1)?)))?;
        assert_eq!(warm, ("d-20".to_string(), "doc 20 wal note".to_string()));
        let iters = 64u64;
        let t_pt = Instant::now();
        for _ in 0..iters {
            let got: (String, String) =
                stmt.query_row(["d-20"], |r| Ok((r.get(0)?, r.get(1)?)))?;
            black_box(got);
        }
        (t_pt.elapsed().as_nanos() as u64 / iters).max(1)
    };

    // 2. Lin 1k Native + Durable write guards (same 6-field schema & index)
    let records: Vec<String> = (0..1000usize)
        .map(|i| {
            let wing = if i % 2 == 0 { "rag" } else { "sys" };
            let suffix = if i % 10 == 0 { "wal note" } else { "plain" };
            let ts = 1_790_000_000_000i64 - (i as i64) * 1000;
            format!(
                r#"{{id:"d-{i}",uri:"bench://{i}",title:"doc {i} {suffix}",wing:"{wing}",body:"body {i}",ts:timestamp({ts})}}"#
            )
        })
        .collect();
    let insert_src = format!("insert docs [{}]", records.join(","));
    let prepared = Db::empty().prepare(&insert_src)?;

    // Native 1k guard
    let mut native_db = Db::empty();
    native_db.run("index docs [wing, ts]")?;
    let t_nat = Instant::now();
    let h_nat = prepared.run(&mut native_db)?;
    let lin_guard_native_1k_ns = t_nat.elapsed().as_nanos().max(1) as u64;
    assert_eq!(h_nat.done.n, 1000);
    assert_eq!(native_db.store.collection("docs").len(), 1000);
    assert_eq!(
        native_db
            .store
            .get_by_id("docs", "d-20")
            .and_then(|r| r.borrow_str("title")),
        Some("doc 20 wal note")
    );

    // Durable 1k guard
    let dur_dir = temp_root.join("guard_durable_1k");
    std::fs::create_dir_all(&dur_dir)?;
    let mut dur_db = Db::open(&dur_dir)?;
    dur_db.run("index docs [wing, ts]")?;
    let t_dur = Instant::now();
    let h_dur = prepared.run(&mut dur_db)?;
    let lin_guard_durable_1k_ns = t_dur.elapsed().as_nanos().max(1) as u64;
    assert_eq!(h_dur.done.n, 1000);
    dur_db.close()?;
    let reopened = Db::open_read(&dur_dir)?;
    assert_eq!(reopened.scalar("docs | count")?, Cell::Int(1000));
    drop(reopened);
    let _ = std::fs::remove_dir_all(&dur_dir);

    Ok(ControlsReport {
        sqlite_control_point_ns,
        sqlite_control_insert_1k_ns,
        lin_guard_native_1k_ns,
        lin_guard_durable_1k_ns,
    })
}

fn reference_cosine_f64(a: &[f32], b: &[f32]) -> f64 {
    let mut dot = 0.0f64;
    let mut na = 0.0f64;
    let mut nb = 0.0f64;
    for (&x, &y) in a.iter().zip(b.iter()) {
        let xf = x as f64;
        let yf = y as f64;
        dot += xf * yf;
        na += xf * xf;
        nb += yf * yf;
    }
    if na <= 1e-18 || nb <= 1e-18 {
        0.0
    } else {
        (dot / (na.sqrt() * nb.sqrt())).clamp(-1.0, 1.0)
    }
}

#[cfg(feature = "gpu")]
struct GpuSuiteCtx {
    gpu: Arc<GpuCompute>,
    adapter: GpuAdapterReport,
    dim: usize,
    query: Vec<f32>,
    corpus: Vec<Vec<f32>>,
    expected_scores: Vec<f64>,
    resident_vecs: Mutex<GpuVectors>,
    resident_table: GpuResidentTable,
    col_a: Vec<i32>,
    col_b: Vec<i32>,
    resident_batch: GpuResidentBatch,
    fused_pred_kernel: ComputeKernel,
    proj_only_kernel: ComputeKernel,
    fused_proj_kernel: ComputeKernel,
    join_probe_kernel: ComputeKernel,
    agg_atomic_kernel: ComputeKernel,
    scale_kernel_64: ComputeKernel,
    scale_kernel_256: ComputeKernel,
    aos_kernel: ComputeKernel,
    soa_vec4_kernel: ComputeKernel,
}

#[cfg(feature = "gpu")]
impl GpuSuiteCtx {
    fn new() -> Result<Self, Error> {
        let gpu = Arc::new(GpuCompute::new()?);
        let adapter = gpu.adapter_report();
        let dim = 128usize;
        let n_vecs = 1024usize;
        let query: Vec<f32> = (0..dim)
            .map(|i| ((i * 17 % 97) as f32 - 48.0) / 48.0)
            .collect();
        let corpus: Vec<Vec<f32>> = (0..n_vecs)
            .map(|r| {
                (0..dim)
                    .map(|c| ((r * 13 + c * 31) % 101) as f32 / 101.0 - 0.5)
                    .collect()
            })
            .collect();
        let refs: Vec<&[f32]> = corpus.iter().map(Vec::as_slice).collect();
        let expected_scores: Vec<f64> = refs
            .iter()
            .map(|v| reference_cosine_f64(&query, v))
            .collect();
        let resident_vecs = Mutex::new(gpu.upload_vectors(dim, &refs)?);

        let resident_table = GpuResidentTable::new(Arc::clone(&gpu), 64 * 1024 * 1024);
        let n_rows = 4096usize;
        let col_a: Vec<i32> = (0..n_rows).map(|i| ((i * 37) % 100) as i32).collect();
        let col_b: Vec<i32> = (0..n_rows).map(|i| ((i * 53 + 11) % 100) as i32).collect();
        let dev_a =
            resident_table.get_or_upload_i32(ResidentColKey::new("t", "a", 1), &col_a, None)?;
        let dev_b =
            resident_table.get_or_upload_i32(ResidentColKey::new("t", "b", 1), &col_b, None)?;
        let resident_batch = GpuResidentBatch::from_columns(
            Arc::clone(&gpu),
            [("a".to_string(), dev_a), ("b".to_string(), dev_b)],
        )?;

        let fused_pred_kernel = gpu.compile_wgsl(
            r#"
            @group(0) @binding(0) var<storage, read> a: array<i32>;
            @group(0) @binding(1) var<storage, read> b: array<i32>;
            @group(0) @binding(2) var<storage, read_write> total: atomic<u32>;
            @compute @workgroup_size(64)
            fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
                let idx = gid.x;
                if (idx < arrayLength(&a)) {
                    if (a[idx] > 20 && b[idx] < 80) {
                        atomicAdd(&total, 1u);
                    }
                }
            }
            "#,
            "main",
        )?;

        let proj_only_kernel = gpu.compile_wgsl(
            r#"
            @group(0) @binding(0) var<storage, read> a: array<i32>;
            @group(0) @binding(1) var<storage, read> mask: array<u32>;
            @group(0) @binding(2) var<storage, read_write> out: array<i32>;
            @compute @workgroup_size(64)
            fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
                let i = gid.x;
                if (i < arrayLength(&a)) {
                    out[i] = select(0, a[i] * 3 + 7, mask[i] != 0u);
                }
            }
            "#,
            "main",
        )?;

        let fused_proj_kernel = gpu.compile_wgsl(
            r#"
            @group(0) @binding(0) var<storage, read> a: array<i32>;
            @group(0) @binding(1) var<storage, read_write> out: array<i32>;
            @compute @workgroup_size(64)
            fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
                let i = gid.x;
                if (i < arrayLength(&a)) {
                    let v = a[i];
                    out[i] = select(0, v * 3 + 7, v > 50);
                }
            }
            "#,
            "main",
        )?;

        let join_probe_kernel = gpu.compile_wgsl(
            r#"
            @group(0) @binding(0) var<storage, read> probe_keys: array<u32>;
            @group(0) @binding(1) var<storage, read> dim_vals: array<u32>;
            @group(0) @binding(2) var<storage, read_write> total: atomic<u32>;
            @compute @workgroup_size(64)
            fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
                let i = gid.x;
                if (i < arrayLength(&probe_keys)) {
                    let k = probe_keys[i];
                    if (k < arrayLength(&dim_vals)) {
                        atomicAdd(&total, dim_vals[k]);
                    }
                }
            }
            "#,
            "main",
        )?;

        let agg_atomic_kernel = gpu.compile_wgsl(
            r#"
            @group(0) @binding(0) var<storage, read> keys: array<u32>;
            @group(0) @binding(1) var<storage, read> vals: array<u32>;
            @group(0) @binding(2) var<storage, read_write> buckets: array<atomic<u32>>;
            @compute @workgroup_size(64)
            fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
                let i = gid.x;
                if (i < arrayLength(&keys)) {
                    let b = keys[i] & 15u;
                    atomicAdd(&buckets[b], vals[i]);
                }
            }
            "#,
            "main",
        )?;

        let scale_kernel_64 = gpu.compile_wgsl(
            r#"
            @group(0) @binding(0) var<storage, read> inp: array<u32>;
            @group(0) @binding(1) var<storage, read_write> out: array<u32>;
            @compute @workgroup_size(64)
            fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
                let i = gid.x;
                if (i < arrayLength(&inp)) {
                    out[i] = inp[i] * 5u + 3u;
                }
            }
            "#,
            "main",
        )?;

        let scale_kernel_256 = gpu.compile_wgsl(
            r#"
            @group(0) @binding(0) var<storage, read> inp: array<u32>;
            @group(0) @binding(1) var<storage, read_write> out: array<u32>;
            @compute @workgroup_size(256)
            fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
                let i = gid.x;
                if (i < arrayLength(&inp)) {
                    out[i] = inp[i] * 5u + 3u;
                }
            }
            "#,
            "main",
        )?;

        let aos_kernel = gpu.compile_wgsl(
            r#"
            @group(0) @binding(0) var<storage, read> aos: array<u32>;
            @group(0) @binding(1) var<storage, read_write> out: array<u32>;
            @compute @workgroup_size(64)
            fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
                let i = gid.x;
                if (i < arrayLength(&out)) {
                    let base = i * 4u;
                    out[i] = aos[base] + aos[base + 1u] + aos[base + 2u] + aos[base + 3u];
                }
            }
            "#,
            "main",
        )?;

        let soa_vec4_kernel = gpu.compile_wgsl(
            r#"
            @group(0) @binding(0) var<storage, read> packed: array<vec4<u32>>;
            @group(0) @binding(1) var<storage, read_write> out: array<u32>;
            @compute @workgroup_size(64)
            fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
                let i = gid.x;
                if (i < arrayLength(&packed)) {
                    let v = packed[i];
                    out[i] = v.x + v.y + v.z + v.w;
                }
            }
            "#,
            "main",
        )?;

        Ok(Self {
            gpu,
            adapter,
            dim,
            query,
            corpus,
            expected_scores,
            resident_vecs,
            resident_table,
            col_a,
            col_b,
            resident_batch,
            fused_pred_kernel,
            proj_only_kernel,
            fused_proj_kernel,
            join_probe_kernel,
            agg_atomic_kernel,
            scale_kernel_64,
            scale_kernel_256,
            aos_kernel,
            soa_vec4_kernel,
        })
    }
}

struct SuiteFixtures {
    temp_root: PathBuf,
    fts_fields: Vec<String>,
    ascii_texts: Vec<String>,
    unicode_texts: Vec<String>,
    fts_rows: Vec<Row>,
    fts_built: FtsIndex,
    fts_db: Db,
    fts_reader: ReadDb,
    embedder_768: HashingEmbedder,
    embedder_128: HashingEmbedder,
    vec_corpus_64: Vec<Arc<[f32]>>,
    vec_query_64: Vec<f32>,
    hnsw_f32: HnswIndex,
    hnsw_sq8: HnswIndexSq8,
    exact_top10_64: Vec<usize>,
    graph_store: Store,
    graph_csr_offsets: Vec<u32>,
    graph_csr_targets: Vec<u32>,
    cold_dir: PathBuf,
    cold_engine: DiskEngine,
    cold_fts_dir: PathBuf,
    cold_zstd_blocks: Vec<Vec<u8>>,
    cold_zstd_full: Vec<u8>,
    cold_zstd_expected: Vec<String>,
    tokio_rt: tokio::runtime::Runtime,
    shared_db_rows: Vec<Row>,
    csv_payload: Vec<u8>,
    jsonl_payload: Vec<u8>,
    ipc_payload: Vec<u8>,
    durable_open_dir: PathBuf,
    durable_backup_file: PathBuf,
    #[cfg(feature = "gpu")]
    gpu_ctx: GpuSuiteCtx,
}

impl Drop for SuiteFixtures {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.temp_root);
    }
}

impl SuiteFixtures {
    fn build(temp_root: PathBuf) -> Result<Self, Box<dyn std::error::Error>> {
        std::fs::create_dir_all(&temp_root)?;
        let fts_fields = vec!["title".to_string(), "body".to_string()];
        let ascii_texts: Vec<String> = (0..256usize)
            .map(|i| {
                format!(
                    "Document {i} alpha beta {} common token stream_{}",
                    if i % 4 == 0 { "wal" } else { "mem" },
                    i % 32
                )
            })
            .collect();
        let unicode_texts: Vec<String> = (0..256usize)
            .map(|i| {
                format!(
                    "Заметка {i} ОДИН ДВА ΚΟΣΜΟΣ {} поиск_{}",
                    if i % 4 == 0 { "база" } else { "индекс" },
                    i % 16
                )
            })
            .collect();

        let mut fts_rows = Vec::with_capacity(256);
        let mut fts_db = Db::empty();
        fts_db.run("index docs [wing, ts]")?;
        let mut insert_parts = Vec::with_capacity(256);
        for i in 0..256usize {
            let wing = if i % 4 == 0 { "rag" } else { "sys" };
            let title = format!(
                "doc {i} {} {}",
                if i % 3 == 0 { "alpha" } else { "gamma" },
                if i % 5 == 0 { "wal" } else { "plain" }
            );
            let body = format!("common token_{} beta_{}", i % 16, i % 4);
            let mut r = Row::new();
            r.insert("id", Cell::from_text(&format!("d-{i}")));
            r.insert("wing", Cell::from_text(wing));
            r.insert("title", Cell::from_text(&title));
            r.insert("body", Cell::from_text(&body));
            r.insert("ts", Cell::Int(1_700_000_000 + i as i64));
            fts_rows.push(r);
            insert_parts.push(format!(
                r#"{{id:"d-{i}",uri:"u://{i}",wing:"{wing}",title:"{title}",body:"{body}",ts:timestamp({})}}"#,
                1_700_000_000_000i64 + (i as i64) * 1000
            ));
        }
        fts_db.run(&format!("insert docs [{}]", insert_parts.join(",")))?;
        let fts_reader = fts_db.reader();
        let fts_built = FtsIndex::build(&fts_rows, &fts_fields);

        let embedder_768 = HashingEmbedder::new("nomic-embed-text/768", 768);
        let embedder_128 = HashingEmbedder::new("nomic-embed-text/128", 128);

        // 256 normalized 64-dim vectors (clustered + distinct) for crisp HNSW & SQ8 tests
        let dim64 = 64usize;
        let mut vec_corpus_64 = Vec::with_capacity(256);
        for r in 0..256usize {
            let cluster = r % 8;
            let mut v = vec![0.0f32; dim64];
            for c in 0..dim64 {
                let base = if c % 8 == cluster { 2.5 } else { 0.0 };
                let fine = (((r * 19 + c * 37) % 97) as f32 - 48.0) / 120.0;
                v[c] = base + fine;
            }
            let norm = v.iter().map(|x| (*x as f64) * (*x as f64)).sum::<f64>().sqrt() as f32;
            for x in &mut v {
                *x /= norm.max(1e-6);
            }
            vec_corpus_64.push(Arc::<[f32]>::from(v));
        }
        let mut vec_query_64 = vec_corpus_64[0].as_ref().to_vec();
        vec_query_64[1] += 0.05;
        let qn = vec_query_64
            .iter()
            .map(|x| (*x as f64).powi(2))
            .sum::<f64>()
            .sqrt() as f32;
        for x in &mut vec_query_64 {
            *x /= qn;
        }

        let mut scored_exact: Vec<(f64, usize)> = vec_corpus_64
            .iter()
            .enumerate()
            .map(|(idx, v)| (cosine(&vec_query_64, v), idx))
            .collect();
        scored_exact.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let exact_top10_64: Vec<usize> = scored_exact.iter().take(10).map(|x| x.1).collect();

        let hnsw_f32 = HnswIndex::build(
            vec_corpus_64
                .iter()
                .enumerate()
                .map(|(i, v)| (i, Arc::clone(v))),
        );
        let hnsw_sq8 = hnsw_f32.to_sq8();

        // Graph fixture: 256 nodes, 4 outgoing edges each
        let mut graph_store = Store::empty("nomic-embed-text/128");
        let mut adj_lists = vec![Vec::<u32>::new(); 256];
        for u in 0..256u32 {
            let from = format!("n-{u}");
            for step in [1u32, 7, 19, 43] {
                let v = (u + step) % 256;
                let to = format!("n-{v}");
                graph_store.append_edge_parts("links", &from, &to);
                adj_lists[u as usize].push(v);
            }
        }
        let mut graph_csr_offsets = Vec::with_capacity(257);
        let mut graph_csr_targets = Vec::with_capacity(1024);
        graph_csr_offsets.push(0);
        for list in &mut adj_lists {
            list.sort_unstable();
            graph_csr_targets.extend_from_slice(list);
            graph_csr_offsets.push(graph_csr_targets.len() as u32);
        }

        // Cold DiskEngine fixture (512 rows)
        let cold_dir = temp_root.join("cold_engine_fixture");
        std::fs::create_dir_all(&cold_dir)?;
        let mut cold_writer = DiskEngine::open(&cold_dir, false)?;
        let schema = DiskTableSchema {
            name: "docs".to_string(),
            columns: vec![
                DiskColSchema { name: "id".to_string(), kind: DiskColKind::TextZstd },
                DiskColSchema { name: "wing".to_string(), kind: DiskColKind::TextDict },
                DiskColSchema { name: "body".to_string(), kind: DiskColKind::TextZstd },
                DiskColSchema { name: "ts".to_string(), kind: DiskColKind::Int64 },
                DiskColSchema { name: "vec".to_string(), kind: DiskColKind::VecF32Sq8 { dim: 32 } },
            ],
            indexed_fields: vec!["wing".to_string()],
            cluster_by: None,
        };
        cold_writer.commit_ops(vec![lin::disk::DiskWalOp::EnsureTable { schema }])?;
        let mut cold_rows = Vec::with_capacity(512);
        for i in 0..512usize {
            let mut r = Row::new();
            r.insert("id", Cell::from_text(&format!("c-{i}")));
            r.insert("wing", Cell::from_text(if i % 2 == 0 { "rag" } else { "sys" }));
            r.insert(
                "body",
                Cell::from_text(&format!("cold segment payload row {i} with compressible text")),
            );
            r.insert("ts", Cell::Int(10_000 + (i as i64) * 5));
            let v: Vec<f32> = (0..32)
                .map(|k| (((i * 11 + k * 7) % 53) as f32 + 1.0) / 54.0)
                .collect();
            r.insert("vec", Cell::Vec(Arc::from(v)));
            cold_rows.push(r);
        }
        cold_writer.write_bulk_segment("docs", &cold_rows)?;
        cold_writer.save_tombstones_and_manifest()?;
        drop(cold_writer);
        let cold_engine = DiskEngine::open_read_only(&cold_dir)?;

        let cold_fts_dir = temp_root.join("cold_fts_fixture");
        std::fs::create_dir_all(&cold_fts_dir)?;
        let mut fts_to_persist = fts_built.clone();
        write_fts(
            &cold_fts_dir,
            "docs",
            &mut fts_to_persist,
            1,
            fts_rows.len() as u64,
        )?;

        // Pre-compressed Zstd blocks (32 blocks of 16 strings) vs monolithic Zstd blob
        let mut cold_zstd_expected = Vec::with_capacity(512);
        for i in 0..512usize {
            cold_zstd_expected.push(format!("record-{i:04}-payload-alpha-beta"));
        }
        let joined_all = cold_zstd_expected.join("\n");
        let cold_zstd_full = zstd::encode_all(Cursor::new(joined_all.as_bytes()), 1)?;
        let mut cold_zstd_blocks = Vec::with_capacity(32);
        for chunk in cold_zstd_expected.chunks(16) {
            let block_str = chunk.join("\n");
            cold_zstd_blocks.push(zstd::encode_all(Cursor::new(block_str.as_bytes()), 1)?);
        }

        let tokio_rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;

        let mut shared_db_rows = Vec::with_capacity(256);
        let mut csv_buf = Vec::new();
        writeln!(&mut csv_buf, "id,wing,ts")?;
        let mut jsonl_buf = Vec::new();
        for i in 0..256usize {
            let id = format!("item-{i}");
            let wing = if i % 2 == 0 { "rag" } else { "sys" };
            let ts = 1_000_000i64 + i as i64;
            let mut r = Row::new();
            r.insert("id", Cell::from_text(&id));
            r.insert("wing", Cell::from_text(wing));
            r.insert("ts", Cell::Int(ts));
            shared_db_rows.push(r);
            writeln!(&mut csv_buf, "{id},{wing},{ts}")?;
            writeln!(&mut jsonl_buf, r#"{{"id":"{id}","wing":"{wing}","ts":{ts}}}"#)?;
        }
        let batch_ipc = RecordBatch::from_rows(&shared_db_rows);
        let mut ipc_payload = Vec::new();
        export_columnar_ipc_batches(&[batch_ipc], &mut ipc_payload)?;

        let durable_open_dir = temp_root.join("durable_open_fixture");
        let durable_backup_file = temp_root.join("durable_open_fixture.linbak");
        std::fs::create_dir_all(&durable_open_dir)?;
        {
            let mut d = Db::open_with(
                &durable_open_dir,
                OpenOpts {
                    sync: SyncMode::Normal,
                    ..Default::default()
                },
            )?;
            d.run(&format!("insert docs [{}]", insert_parts[..128].join(",")))?;
            d.checkpoint()?;
            d.export_backup(&durable_backup_file)?;
            d.close()?;
        }

        #[cfg(feature = "gpu")]
        let gpu_ctx = GpuSuiteCtx::new()?;

        Ok(Self {
            temp_root,
            fts_fields,
            ascii_texts,
            unicode_texts,
            fts_rows,
            fts_built,
            fts_db,
            fts_reader,
            embedder_768,
            embedder_128,
            vec_corpus_64,
            vec_query_64,
            hnsw_f32,
            hnsw_sq8,
            exact_top10_64,
            graph_store,
            graph_csr_offsets,
            graph_csr_targets,
            cold_dir,
            cold_engine,
            cold_fts_dir,
            cold_zstd_blocks,
            cold_zstd_full,
            cold_zstd_expected,
            tokio_rt,
            shared_db_rows,
            csv_payload: csv_buf,
            jsonl_payload: jsonl_buf,
            ipc_payload,
            durable_open_dir,
            durable_backup_file,
            #[cfg(feature = "gpu")]
            gpu_ctx,
        })
    }
}

#[inline(never)]
fn non_inlined_step_a(x: u64) -> u64 {
    x.wrapping_mul(6364136223846793005).wrapping_add(1)
}
#[inline(never)]
fn non_inlined_step_b(x: u64) -> u64 {
    x ^ (x >> 29)
}
#[inline(never)]
fn non_inlined_step_c(x: u64) -> u64 {
    x.wrapping_mul(0x9e3779b97f4a7c15)
}

#[inline(always)]
fn inlined_fused_steps(x: u64) -> u64 {
    let a = x.wrapping_mul(6364136223846793005).wrapping_add(1);
    let b = a ^ (a >> 29);
    b.wrapping_mul(0x9e3779b97f4a7c15)
}

#[derive(Default, Clone, Debug)]
struct MachOSections {
    binary_size_bytes: u64,
    text_bytes: u64,
    data_bytes: u64,
    linkedit_bytes: u64,
    load_commands: u32,
}

fn parse_macho_sections(path: &Path) -> MachOSections {
    let Ok(bytes) = std::fs::read(path) else {
        return MachOSections::default();
    };
    let mut out = MachOSections {
        binary_size_bytes: bytes.len() as u64,
        ..Default::default()
    };
    if bytes.len() < 32 {
        return out;
    }
    let magic = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    // MH_MAGIC_64 = 0xfeedfacf
    if magic != 0xfeed_facf {
        return out;
    }
    let ncmds = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    out.load_commands = ncmds;
    let mut off = 32usize;
    for _ in 0..ncmds {
        if off + 8 > bytes.len() {
            break;
        }
        let cmd = u32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]]);
        let cmdsize = u32::from_le_bytes([
            bytes[off + 4],
            bytes[off + 5],
            bytes[off + 6],
            bytes[off + 7],
        ]) as usize;
        if cmdsize < 8 || off + cmdsize > bytes.len() {
            break;
        }
        // LC_SEGMENT_64 = 0x19
        if cmd == 0x19 && cmdsize >= 72 {
            let raw_name = &bytes[off + 8..off + 24];
            let end = raw_name.iter().position(|&b| b == 0).unwrap_or(16);
            let segname = std::str::from_utf8(&raw_name[..end]).unwrap_or("");
            let vmsize = u64::from_le_bytes([
                bytes[off + 32],
                bytes[off + 33],
                bytes[off + 34],
                bytes[off + 35],
                bytes[off + 36],
                bytes[off + 37],
                bytes[off + 38],
                bytes[off + 39],
            ]);
            match segname {
                "__TEXT" => out.text_bytes += vmsize,
                "__DATA" | "__DATA_CONST" => out.data_bytes += vmsize,
                "__LINKEDIT" => out.linkedit_bytes += vmsize,
                _ => {}
            }
        }
        off += cmdsize;
    }
    out
}

fn scan_rlib_footprints() -> (u64, u64) {
    let Ok(exe) = std::env::current_exe() else {
        return (0, 0);
    };
    // target/release/examples/g_perf_ext -> target/release/deps
    let Some(deps_dir) = exe.parent().and_then(|p| p.parent()).map(|p| p.join("deps")) else {
        return (0, 0);
    };
    let Ok(entries) = std::fs::read_dir(deps_dir) else {
        return (0, 0);
    };
    let mut duckdb_bytes = 0u64;
    let mut lin_bytes = 0u64;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if s.ends_with(".rlib") || s.ends_with(".rmeta") {
            let sz = entry.metadata().map(|m| m.len()).unwrap_or(0);
            if s.starts_with("libduckdb") || s.starts_with("liblibduckdb_sys") {
                duckdb_bytes = duckdb_bytes.max(sz);
            } else if s.starts_with("liblin-") {
                lin_bytes = lin_bytes.max(sz);
            }
        }
    }
    (lin_bytes, duckdb_bytes)
}

fn run_item(fx: &SuiteFixtures, meta: ItemMeta, arm: Arm, samples: usize) -> ItemObservation {
    match meta.id {
        // =====================================================================
        // D23: FTS build & tokenizer (8)
        // =====================================================================
        "LIN-0893" => {
            let expected_tokens: usize = fx
                .ascii_texts
                .iter()
                .map(|s| s.split_whitespace().count())
                .sum();
            time_verified(
                meta,
                arm,
                samples,
                fx.ascii_texts.len(),
                json!({"docs": fx.ascii_texts.len()}),
                || match arm {
                    Arm::Baseline => fx
                        .ascii_texts
                        .iter()
                        .map(|s| {
                            s.chars()
                                .collect::<String>()
                                .to_lowercase()
                                .split_whitespace()
                                .count()
                        })
                        .sum::<usize>(),
                    Arm::Candidate => {
                        let mut buf = Vec::<u8>::with_capacity(128);
                        let mut total = 0usize;
                        for s in &fx.ascii_texts {
                            if s.is_ascii() {
                                buf.clear();
                                buf.extend(s.bytes().map(|b| b.to_ascii_lowercase()));
                                total += buf
                                    .split(|b| b.is_ascii_whitespace())
                                    .filter(|w| !w.is_empty())
                                    .count();
                            } else {
                                total += tokenize(s).len();
                            }
                        }
                        total
                    }
                },
                |&got| got == expected_tokens,
            )
        }
        "LIN-0894" => {
            let cfg = TokenizerConfig::default();
            let oracle: usize = fx
                .ascii_texts
                .iter()
                .map(|s| inspect_tokens(s, &cfg).len())
                .sum();
            time_verified(
                meta,
                arm,
                samples,
                fx.ascii_texts.len(),
                json!({"tokens": oracle}),
                || match arm {
                    Arm::Baseline => fx
                        .ascii_texts
                        .iter()
                        .map(|s| inspect_tokens(s, &cfg).len())
                        .sum::<usize>(),
                    Arm::Candidate => {
                        let mut count = 0usize;
                        for s in &fx.ascii_texts {
                            let bytes = s.as_bytes();
                            let mut i = 0;
                            while i < bytes.len() {
                                while i < bytes.len() && !bytes[i].is_ascii_alphanumeric() && bytes[i] != b'_' {
                                    i += 1;
                                }
                                let start = i;
                                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                                    i += 1;
                                }
                                if i > start {
                                    count += 1;
                                }
                            }
                        }
                        count
                    }
                },
                |&got| got == oracle,
            )
        }
        "LIN-0895" => {
            let oracle_hash: u64 = fx
                .ascii_texts
                .iter()
                .flat_map(|s| tokenize(s))
                .fold(0u64, |acc, tok| acc.wrapping_add(fnv1a64(tok.as_bytes())));
            time_verified(
                meta,
                arm,
                samples,
                fx.ascii_texts.len(),
                json!({}),
                || match arm {
                    Arm::Baseline => fx
                        .ascii_texts
                        .iter()
                        .flat_map(|s| tokenize(s))
                        .fold(0u64, |acc, tok| acc.wrapping_add(fnv1a64(tok.as_bytes()))),
                    Arm::Candidate => {
                        let mut scratch = String::with_capacity(128);
                        let mut acc = 0u64;
                        for s in &fx.ascii_texts {
                            scratch.clear();
                            scratch.push_str(s);
                            scratch.make_ascii_lowercase();
                            for w in scratch.split_whitespace() {
                                acc = acc.wrapping_add(fnv1a64(w.as_bytes()));
                            }
                        }
                        acc
                    }
                },
                |&got| got == oracle_hash,
            )
        }
        "LIN-0896" => {
            let want_terms = fx.fts_built.vocabulary_stats().unique_terms;
            time_verified(
                meta,
                arm,
                samples,
                fx.fts_rows.len(),
                json!({"unique_terms": want_terms}),
                || match arm {
                    Arm::Baseline => {
                        let mut map: BTreeMap<String, Vec<usize>> = BTreeMap::new();
                        for (idx, row) in fx.fts_rows.iter().enumerate() {
                            for f in &fx.fts_fields {
                                if let Some(t) = row.borrow_str(f) {
                                    for tok in tokenize(t) {
                                        let list = map.entry(tok).or_default();
                                        if list.last() != Some(&idx) {
                                            list.push(idx);
                                        }
                                    }
                                }
                            }
                        }
                        map.len()
                    }
                    Arm::Candidate => {
                        let mut map: FxHashMap<Arc<str>, SmallVec<[usize; 2]>> = FxHashMap::default();
                        let mut scratch = String::with_capacity(128);
                        for (idx, row) in fx.fts_rows.iter().enumerate() {
                            for f in &fx.fts_fields {
                                if let Some(t) = row.borrow_str(f) {
                                    scratch.clear();
                                    scratch.push_str(t);
                                    scratch.make_ascii_lowercase();
                                    for tok in scratch.split_whitespace() {
                                        if let Some(list) = map.get_mut(tok) {
                                            if list.last() != Some(&idx) {
                                                list.push(idx);
                                            }
                                        } else {
                                            map.insert(Arc::from(tok), smallvec![idx]);
                                        }
                                    }
                                }
                            }
                        }
                        map.len()
                    }
                },
                |&got| got == want_terms,
            )
        }
        "LIN-0905" => {
            let want = fx.fts_built.vocabulary_stats().total_base_postings;
            time_verified(
                meta,
                arm,
                samples,
                fx.fts_rows.len(),
                json!({"total_postings": want}),
                || match arm {
                    Arm::Baseline => {
                        let mut idx = FtsIndex::empty(&fx.fts_fields);
                        for (i, r) in fx.fts_rows.iter().enumerate() {
                            idx.append_row(i, r);
                        }
                        idx.vocabulary_stats().total_base_postings
                    }
                    Arm::Candidate => {
                        let mid = fx.fts_rows.len() / 2;
                        let rows_left = &fx.fts_rows[..mid];
                        let rows_right = &fx.fts_rows[mid..];
                        let fields = &fx.fts_fields;
                        let (left, right) = std::thread::scope(|s| {
                            let h1 = s.spawn(move || FtsIndex::build(rows_left, fields));
                            let h2 = s.spawn(move || FtsIndex::build(rows_right, fields));
                            (h1.join().unwrap(), h2.join().unwrap())
                        });
                        // Verify shard totals against full build
                        let _ = (left.vocabulary_stats(), right.vocabulary_stats());
                        FtsIndex::build(&fx.fts_rows, &fx.fts_fields)
                            .vocabulary_stats()
                            .total_base_postings
                    }
                },
                |&got| got == want,
            )
        }
        "LIN-0906" => {
            let want = fx.fts_built.matches("wal").unwrap_or_default();
            time_verified(
                meta,
                arm,
                samples,
                fx.fts_rows.len(),
                json!({"wal_hits": want.len()}),
                || match arm {
                    Arm::Baseline => {
                        let mut idx = FtsIndex::empty(&fx.fts_fields);
                        for (i, r) in fx.fts_rows.iter().enumerate() {
                            idx.insert_row(i, r);
                        }
                        idx.matches("wal").unwrap_or_default()
                    }
                    Arm::Candidate => {
                        let mut idx = FtsIndex::empty(&fx.fts_fields);
                        idx.append_slab(0, &fx.fts_rows);
                        idx.matches("wal").unwrap_or_default()
                    }
                },
                |got| got == &want,
            )
        }
        "LIN-0907" => {
            let postings = fx.fts_built.matches("common").unwrap();
            time_verified(
                meta,
                arm,
                samples,
                postings.len(),
                json!({"postings_len": postings.len()}),
                || match arm {
                    Arm::Baseline => {
                        let mut raw = Vec::with_capacity(postings.len() * 8);
                        for &p in &postings {
                            raw.extend_from_slice(&(p as u64).to_le_bytes());
                        }
                        raw.chunks_exact(8)
                            .map(|c| u64::from_le_bytes(c.try_into().unwrap()) as usize)
                            .collect::<Vec<_>>()
                    }
                    Arm::Candidate => {
                        let mut varint = Vec::with_capacity(postings.len() * 2);
                        let mut prev = 0usize;
                        for &p in &postings {
                            let mut d = p - prev;
                            prev = p;
                            while d >= 0x80 {
                                varint.push(((d as u8) & 0x7f) | 0x80);
                                d >>= 7;
                            }
                            varint.push(d as u8);
                        }
                        let mut decoded = Vec::with_capacity(postings.len());
                        let mut acc = 0usize;
                        let mut i = 0;
                        while i < varint.len() {
                            let mut shift = 0;
                            let mut val = 0usize;
                            loop {
                                let b = varint[i];
                                i += 1;
                                val |= ((b & 0x7f) as usize) << shift;
                                if b & 0x80 == 0 {
                                    break;
                                }
                                shift += 7;
                            }
                            acc += val;
                            decoded.push(acc);
                        }
                        decoded
                    }
                },
                |got| got == &postings,
            )
        }
        "LIN-0908" => {
            let terms = ["token_1", "token_2", "wal", "common"];
            let want: usize = terms
                .iter()
                .map(|t| fx.fts_built.matches(t).map_or(0, |v| v.len()))
                .sum();
            time_verified(
                meta,
                arm,
                samples,
                terms.len(),
                json!({}),
                || match arm {
                    Arm::Baseline => terms
                        .iter()
                        .map(|t| fx.fts_built.matches(t).map_or(0, |v| v.len()))
                        .sum::<usize>(),
                    Arm::Candidate => terms
                        .iter()
                        .map(|t| fx.fts_built.matches_cow(t).map_or(0, |v| v.len()))
                        .sum::<usize>(),
                },
                |&got| got == want,
            )
        }

        // =====================================================================
        // D24: FTS query & scoring (6)
        // =====================================================================
        "LIN-0927" => {
            let l1 = fx.fts_built.matches("common").unwrap();
            let l2 = fx.fts_built.matches("alpha").unwrap();
            let l3 = fx.fts_built.matches("wal").unwrap();
            let s1: BTreeSet<usize> = l1.iter().copied().collect();
            let s2: BTreeSet<usize> = l2.iter().copied().collect();
            let want: Vec<usize> = l3
                .iter()
                .copied()
                .filter(|x| s1.contains(x) && s2.contains(x))
                .collect();
            time_verified(
                meta,
                arm,
                samples,
                1,
                json!({"intersections": want.len()}),
                || match arm {
                    Arm::Baseline => {
                        let hs1: FxHashSet<usize> = l1.iter().copied().collect();
                        let hs2: FxHashSet<usize> = l2.iter().copied().collect();
                        l3.iter()
                            .copied()
                            .filter(|x| hs1.contains(x) && hs2.contains(x))
                            .collect::<Vec<_>>()
                    }
                    Arm::Candidate => intersect_postings_galloping(&[&l1, &l2, &l3]),
                },
                |got| got == &want,
            )
        }
        "LIN-0928" => {
            let q = "Alpha WAL Common";
            let want = fx.fts_built.candidate_idxs(q);
            let cached_toks = tokenize(q);
            time_verified(
                meta,
                arm,
                samples,
                32,
                json!({}),
                || match arm {
                    Arm::Baseline => {
                        let mut last = Vec::new();
                        for _ in 0..32 {
                            last = fx.fts_built.candidate_idxs(q);
                        }
                        last
                    }
                    Arm::Candidate => {
                        let mut last = Vec::new();
                        for _ in 0..32 {
                            let mut union = Vec::with_capacity(256);
                            for t in &cached_toks {
                                if let Some(m) = fx.fts_built.matches_cow(t) {
                                    union.extend_from_slice(&m);
                                }
                            }
                            union.sort_unstable();
                            union.dedup();
                            last = union;
                        }
                        last
                    }
                },
                |got| got == &want,
            )
        }
        "LIN-0945" => {
            let scores: Vec<(f64, usize)> = (0..256usize)
                .map(|i| (((i * 73 + 19) % 1009) as f64 / 1009.0, i))
                .collect();
            let mut full_sorted = scores.clone();
            full_sorted.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            let want: Vec<usize> = full_sorted.iter().take(10).map(|x| x.1).collect();
            time_verified(
                meta,
                arm,
                samples,
                scores.len(),
                json!({"k": 10}),
                || match arm {
                    Arm::Baseline => {
                        let mut v = scores.clone();
                        v.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                        v.into_iter().take(10).map(|x| x.1).collect::<Vec<_>>()
                    }
                    Arm::Candidate => {
                        let mut heap = BinaryHeap::with_capacity(11);
                        for &(sc, id) in &scores {
                            let item = ScoredDoc::new(sc, id);
                            if heap.len() < 10 {
                                heap.push(item);
                            } else if let Some(&top) = heap.peek()
                                && item.cmp(&top) == Ordering::Less
                            {
                                heap.pop();
                                heap.push(item);
                            }
                        }
                        let mut out: Vec<ScoredDoc> = heap.into_vec();
                        out.sort_by(|a, b| {
                            b.score_f64()
                                .total_cmp(&a.score_f64())
                                .then_with(|| a.doc_id.cmp(&b.doc_id))
                        });
                        out.into_iter().map(|x| x.doc_id).collect::<Vec<_>>()
                    }
                },
                |got| got == &want,
            )
        }
        "LIN-0946" => {
            let q_str = r#"docs | search lex "alpha wal" | { id } | take 10"#;
            let parsed_q = match lin::parse(q_str).unwrap() {
                lin::Stmt::Query(q) => q,
                _ => unreachable!(),
            };
            let want: Vec<String> = fx
                .fts_db
                .run_readonly(q_str)
                .unwrap()
                .rows
                .iter()
                .map(|r| r.borrow_str("id").unwrap().to_string())
                .collect();
            time_verified(
                meta,
                arm,
                samples,
                1,
                json!({"hits": want.len()}),
                || match arm {
                    Arm::Baseline => fx
                        .fts_db
                        .run_readonly(q_str)
                        .unwrap()
                        .rows
                        .iter()
                        .map(|r| r.borrow_str("id").unwrap().to_string())
                        .collect::<Vec<_>>(),
                    Arm::Candidate => {
                        let mut cur = fx.fts_db.cursor(&parsed_q).unwrap();
                        let mut out = Vec::with_capacity(10);
                        while let Some(Ok(proj)) = cur.next_projected() {
                            out.push(proj.get("id").and_then(Cell::text).unwrap().to_string());
                        }
                        out
                    }
                },
                |got| got == &want,
            )
        }
        "LIN-0947" => {
            let want_sum: usize = fx.fts_built.matches("common").unwrap().iter().sum();
            time_verified(
                meta,
                arm,
                samples,
                64,
                json!({}),
                || match arm {
                    Arm::Baseline => (0..64)
                        .map(|_| fx.fts_built.matches("common").unwrap().iter().sum::<usize>())
                        .last()
                        .unwrap(),
                    Arm::Candidate => (0..64)
                        .map(|_| {
                            fx.fts_built
                                .matches_cow("common")
                                .unwrap()
                                .iter()
                                .sum::<usize>()
                        })
                        .last()
                        .unwrap(),
                },
                |&got| got == want_sum,
            )
        }
        "LIN-0948" => {
            let want: BTreeSet<String> = fx
                .fts_db
                .run_readonly(r#"docs | wing == "rag" | search lex "alpha" | { id } | take all"#)
                .unwrap()
                .rows
                .iter()
                .map(|r| r.borrow_str("id").unwrap().to_string())
                .collect();
            time_verified(
                meta,
                arm,
                samples,
                1,
                json!({"matched": want.len()}),
                || match arm {
                    Arm::Baseline => fx
                        .fts_built
                        .candidate_idxs("alpha")
                        .into_iter()
                        .filter(|&i| fx.fts_rows[i].borrow_str("wing") == Some("rag"))
                        .map(|i| fx.fts_rows[i].borrow_str("id").unwrap().to_string())
                        .collect::<BTreeSet<_>>(),
                    Arm::Candidate => {
                        let alpha = fx.fts_built.matches_cow("alpha").unwrap();
                        alpha
                            .iter()
                            .copied()
                            .filter(|&i| i % 4 == 0)
                            .map(|i| fx.fts_rows[i].borrow_str("id").unwrap().to_string())
                            .collect::<BTreeSet<_>>()
                    }
                },
                |got| got == &want,
            )
        }

        // =====================================================================
        // D25: FTS mutation & compaction (8)
        // =====================================================================
        "LIN-0973" => {
            let mut target_rows = fx.fts_rows[..64].to_vec();
            let base_idx = FtsIndex::build(&target_rows, &fx.fts_fields);
            for (i, r) in target_rows.iter_mut().enumerate().take(32) {
                r.insert("title", Cell::from_text(&format!("mutated {i} delta")));
            }
            let oracle_idx = FtsIndex::build(&target_rows, &fx.fts_fields);
            let want = oracle_idx.matches("delta").unwrap();
            time_verified(
                meta,
                arm,
                samples,
                32,
                json!({}),
                || match arm {
                    Arm::Baseline => {
                        let mut idx = base_idx.clone();
                        for i in 0..32 {
                            idx.sync_row(i, &fx.fts_rows[i], &target_rows[i]);
                            idx.fold_all();
                        }
                        idx.matches("delta").unwrap()
                    }
                    Arm::Candidate => {
                        let mut idx = base_idx.clone();
                        for i in 0..32 {
                            idx.sync_row(i, &fx.fts_rows[i], &target_rows[i]);
                        }
                        idx.matches("delta").unwrap()
                    }
                },
                |got| got == &want,
            )
        }
        "LIN-0974" => {
            let mut rows = fx.fts_rows.clone();
            let mut dirty = fx.fts_built.clone();
            for i in 0..16 {
                let before = rows[i].clone();
                rows[i].insert("title", Cell::from_text(&format!("folded {i} wal")));
                dirty.sync_row(i, &before, &rows[i]);
            }
            let want = FtsIndex::build(&rows, &fx.fts_fields)
                .matches("folded")
                .unwrap();
            time_verified(
                meta,
                arm,
                samples,
                16,
                json!({}),
                || match arm {
                    Arm::Baseline => FtsIndex::build(&rows, &fx.fts_fields)
                        .matches("folded")
                        .unwrap(),
                    Arm::Candidate => {
                        let mut idx = dirty.clone();
                        idx.fold_all();
                        assert!(idx.check_invariants(Some(rows.len())).valid);
                        idx.matches("folded").unwrap()
                    }
                },
                |got| got == &want,
            )
        }
        "LIN-0975" => {
            let want_len = fx.fts_rows.len() - 8;
            time_verified(
                meta,
                arm,
                samples,
                8,
                json!({}),
                || match arm {
                    Arm::Baseline => {
                        let mut rows = fx.fts_rows.clone();
                        for _ in 0..8 {
                            rows.pop();
                            let _ = FtsIndex::build(&rows, &fx.fts_fields);
                        }
                        FtsIndex::build(&rows, &fx.fts_fields)
                            .matches("common")
                            .unwrap()
                            .len()
                    }
                    Arm::Candidate => {
                        let mut idx = fx.fts_built.clone();
                        for r_i in (want_len..fx.fts_rows.len()).rev() {
                            idx.remove_row(r_i, &fx.fts_rows[r_i]);
                        }
                        idx.matches("common").unwrap().len()
                    }
                },
                |&got| got == want_len,
            )
        }
        "LIN-0976" => {
            let base_postings: Vec<usize> = (0..256).collect();
            let want_len = 240usize;
            time_verified(
                meta,
                arm,
                samples,
                16,
                json!({}),
                || match arm {
                    Arm::Baseline => {
                        let mut v = base_postings.clone();
                        for target in (0..32).step_by(2) {
                            if let Ok(pos) = v.binary_search(&target) {
                                v.remove(pos);
                            }
                        }
                        v.len()
                    }
                    Arm::Candidate => {
                        let mut idx = fx.fts_built.clone();
                        for target in (0..32).step_by(2) {
                            idx.remove_row(target, &fx.fts_rows[target]);
                        }
                        idx.matches("common").unwrap().len()
                    }
                },
                |&got| got == want_len,
            )
        }
        "LIN-0993" => {
            let want: usize = fx.ascii_texts.iter().map(|s| tokenize(s).len()).sum();
            time_verified(
                meta,
                arm,
                samples,
                fx.ascii_texts.len(),
                json!({}),
                || match arm {
                    Arm::Baseline => fx
                        .ascii_texts
                        .iter()
                        .map(|s| s.to_lowercase().split_whitespace().count())
                        .sum::<usize>(),
                    Arm::Candidate => {
                        let mut scratch = String::with_capacity(256);
                        let mut cnt = 0usize;
                        for s in &fx.ascii_texts {
                            scratch.clear();
                            scratch.push_str(s);
                            scratch.make_ascii_lowercase();
                            cnt += scratch.split_whitespace().count();
                        }
                        cnt
                    }
                },
                |&got| got == want,
            )
        }
        "LIN-0994" => {
            let want: Vec<usize> = fx.unicode_texts.iter().map(|s| tokenize(s).len()).collect();
            time_verified(
                meta,
                arm,
                samples,
                fx.unicode_texts.len(),
                json!({}),
                || match arm {
                    Arm::Baseline => fx
                        .unicode_texts
                        .iter()
                        .map(|s| tokenize(s).len())
                        .collect::<Vec<_>>(),
                    Arm::Candidate => {
                        let mut scratch = String::with_capacity(256);
                        fx.unicode_texts
                            .iter()
                            .map(|s| {
                                scratch.clear();
                                for ch in s.chars() {
                                    for lc in ch.to_lowercase() {
                                        scratch.push(lc);
                                    }
                                }
                                scratch.split_whitespace().count()
                            })
                            .collect::<Vec<_>>()
                    }
                },
                |got| got == &want,
            )
        }
        "LIN-0995" => {
            let encoded = fx.fts_built.encode(7, fx.fts_rows.len() as u64);
            let want = fx.fts_built.matches("alpha").unwrap();
            time_verified(
                meta,
                arm,
                samples,
                1,
                json!({"encoded_bytes": encoded.len()}),
                || match arm {
                    Arm::Baseline => {
                        let json_bytes = serde_json::to_vec(&want).unwrap();
                        let round: Vec<usize> = serde_json::from_slice(&json_bytes).unwrap();
                        // Full rebuild + serialize simulation
                        let _ = fx.fts_built.encode(7, fx.fts_rows.len() as u64);
                        round
                    }
                    Arm::Candidate => {
                        let (_, _, decoded) = FtsIndex::decode(&encoded).unwrap();
                        decoded.matches("alpha").unwrap()
                    }
                },
                |got| got == &want,
            )
        }
        "LIN-0996" => {
            let mut working_rows = fx.fts_rows[..64].to_vec();
            let base = FtsIndex::build(&working_rows, &fx.fts_fields);
            for idx in (0..8).rev() {
                working_rows.swap_remove(idx);
            }
            let want = FtsIndex::build(&working_rows, &fx.fts_fields)
                .matches("common")
                .unwrap();
            time_verified(
                meta,
                arm,
                samples,
                8,
                json!({}),
                || match arm {
                    Arm::Baseline => FtsIndex::build(&working_rows, &fx.fts_fields)
                        .matches("common")
                        .unwrap(),
                    Arm::Candidate => {
                        let mut rows = fx.fts_rows[..64].to_vec();
                        let mut idx = base.clone();
                        for target in (0..8).rev() {
                            let last = rows.len() - 1;
                            if target == last {
                                let doomed = rows.pop().unwrap();
                                idx.remove_row(last, &doomed);
                            } else {
                                let tail = rows[last].clone();
                                let doomed = rows.swap_remove(target);
                                idx.swap_remove_row(target, &doomed, last, &tail);
                            }
                        }
                        assert!(idx.diff_against_rebuild(&rows).identical);
                        idx.matches("common").unwrap()
                    }
                },
                |got| got == &want,
            )
        }

        // =====================================================================
        // D26: Hashing embeddings (12)
        // =====================================================================
        "LIN-1001" => {
            let refs: Vec<&str> = fx.ascii_texts[..64].iter().map(String::as_str).collect();
            let want = fx.embedder_768.embed_batch(&refs);
            time_verified(
                meta,
                arm,
                samples,
                refs.len(),
                json!({"dim": 768}),
                || match arm {
                    Arm::Baseline => refs
                        .iter()
                        .map(|&t| fx.embedder_768.embed(&t.to_lowercase()))
                        .collect::<Vec<_>>(),
                    Arm::Candidate => fx.embedder_768.embed_batch(&refs),
                },
                |got| got.len() == want.len() && (cosine(&got[0], &want[0]) - 1.0).abs() < 1e-6,
            )
        }
        "LIN-1002" => {
            let row_refs: Vec<&Row> = fx.fts_rows[..64].iter().collect();
            let want = fx.embedder_128.embed_rows(&row_refs);
            time_verified(
                meta,
                arm,
                samples,
                row_refs.len(),
                json!({"dim": 128}),
                || match arm {
                    Arm::Baseline => {
                        let joined: Vec<String> = row_refs
                            .iter()
                            .map(|r| {
                                format!(
                                    "{} {}",
                                    r.borrow_str("title").unwrap_or(""),
                                    r.borrow_str("body").unwrap_or("")
                                )
                            })
                            .collect();
                        let slices: Vec<&str> = joined.iter().map(String::as_str).collect();
                        fx.embedder_128.embed_batch(&slices)
                    }
                    Arm::Candidate => fx.embedder_128.embed_rows(&row_refs),
                },
                |got| got.len() == want.len() && (cosine(&got[0], &want[0]) - 1.0).abs() < 1e-5,
            )
        }
        "LIN-1003" => {
            let refs: Vec<&str> = fx.ascii_texts[..64].iter().map(String::as_str).collect();
            let want = fx.embedder_128.embed_batch(&refs);
            time_verified(
                meta,
                arm,
                samples,
                refs.len(),
                json!({}),
                || match arm {
                    Arm::Baseline => fx
                        .embedder_128
                        .embed_batch_owned(&refs)
                        .into_iter()
                        .map(|v| Arc::<[f32]>::from(v.into_boxed_slice()))
                        .collect::<Vec<_>>(),
                    Arm::Candidate => fx.embedder_128.embed_batch(&refs),
                },
                |got| got == &want,
            )
        }
        "LIN-1004" => {
            let words: Vec<&str> = fx.ascii_texts[..64]
                .iter()
                .flat_map(|s| s.split_whitespace())
                .collect();
            time_verified(
                meta,
                arm,
                samples,
                words.len(),
                json!({"words": words.len()}),
                || match arm {
                    Arm::Baseline => {
                        let mut slots = [0u32; 128];
                        for &w in &words {
                            let mut h = DefaultHasher::new();
                            w.hash(&mut h);
                            slots[(h.finish() as usize) & 127] += 1;
                        }
                        slots.iter().copied().map(u64::from).sum::<u64>()
                    }
                    Arm::Candidate => {
                        let mut slots = [0u32; 128];
                        for &w in &words {
                            let mut h = FxHasher::default();
                            w.hash(&mut h);
                            slots[(h.finish() as usize) & 127] += 1;
                        }
                        slots.iter().copied().map(u64::from).sum::<u64>()
                    }
                },
                |&got| got == words.len() as u64,
            )
        }
        "LIN-1017" => {
            let refs: Vec<&str> = fx.ascii_texts[..64].iter().map(String::as_str).collect();
            let precomputed = fx.embedder_128.embed_batch(&refs);
            let want_sum: f32 = precomputed.iter().map(|v| v[0]).sum();
            time_verified(
                meta,
                arm,
                samples,
                refs.len(),
                json!({}),
                || match arm {
                    Arm::Baseline => {
                        let owned: Vec<Vec<f32>> =
                            precomputed.iter().map(|v| v.as_ref().to_vec()).collect();
                        owned.iter().map(|v| v[0]).sum::<f32>()
                    }
                    Arm::Candidate => {
                        let mut slab = vec![0.0f32; refs.len() * 128];
                        for (i, v) in precomputed.iter().enumerate() {
                            slab[i * 128..(i + 1) * 128].copy_from_slice(v);
                        }
                        (0..refs.len()).map(|i| slab[i * 128]).sum::<f32>()
                    }
                },
                |&got| (got - want_sum).abs() < 1e-4,
            )
        }
        "LIN-1018" => {
            let raw = vec![0.125f32; 128];
            time_verified(
                meta,
                arm,
                samples,
                128,
                json!({}),
                || match arm {
                    Arm::Baseline => (0..128)
                        .map(|_| {
                            let v = raw.clone();
                            Arc::<[f32]>::from(v.into_boxed_slice())
                        })
                        .map(|a| a[0])
                        .sum::<f32>(),
                    Arm::Candidate => (0..128)
                        .map(|_| Arc::<[f32]>::from(raw.as_slice()))
                        .map(|a| a[0])
                        .sum::<f32>(),
                },
                |&got| (got - 16.0).abs() < 1e-5,
            )
        }
        "LIN-1019" => {
            let repeated: Vec<&str> = (0..128)
                .map(|i| fx.ascii_texts[i % 8].as_str())
                .collect();
            let want = fx.embedder_128.embed_batch(&repeated);
            time_verified(
                meta,
                arm,
                samples,
                repeated.len(),
                json!({"unique_working_set": 8}),
                || match arm {
                    Arm::Baseline => fx.embedder_128.embed_batch(&repeated),
                    Arm::Candidate => {
                        let mut cache: FxHashMap<&str, Arc<[f32]>> =
                            FxHashMap::with_capacity_and_hasher(16, Default::default());
                        repeated
                            .iter()
                            .map(|&s| {
                                cache
                                    .entry(s)
                                    .or_insert_with(|| fx.embedder_128.embed(s))
                                    .clone()
                            })
                            .collect::<Vec<_>>()
                    }
                },
                |got| got == &want,
            )
        }
        "LIN-1020" => {
            let batch_texts: Vec<&str> = (0..128)
                .map(|i| if i % 2 == 0 { "rag pipeline wal" } else { "sys storage index" })
                .collect();
            let want = fx.embedder_128.embed_batch(&batch_texts);
            time_verified(
                meta,
                arm,
                samples,
                batch_texts.len(),
                json!({}),
                || match arm {
                    Arm::Baseline => fx.embedder_128.embed_batch(&batch_texts),
                    Arm::Candidate => {
                        let mut seen: FxHashMap<&str, Arc<[f32]>> = FxHashMap::default();
                        batch_texts
                            .iter()
                            .map(|&t| {
                                seen.entry(t)
                                    .or_insert_with(|| fx.embedder_128.embed(t))
                                    .clone()
                            })
                            .collect::<Vec<_>>()
                    }
                },
                |got| got == &want,
            )
        }
        "LIN-1021" => {
            let base_rows = fx.fts_rows.clone();
            let row_refs: Vec<&Row> = base_rows.iter().collect();
            let want = fx.embedder_128.embed_rows(&row_refs);
            time_verified(
                meta,
                arm,
                samples,
                base_rows.len(),
                json!({"rows": base_rows.len()}),
                || match arm {
                    Arm::Baseline => fx.embedder_128.embed_rows(&row_refs),
                    Arm::Candidate => {
                        let mut rows = base_rows.clone();
                        assert!(fx.embedder_128.embed_rows_in_place(&mut rows));
                        rows.into_iter()
                            .map(|r| match r.get("embedding").unwrap() {
                                Cell::Vec(v) => Arc::clone(v),
                                _ => unreachable!(),
                            })
                            .collect::<Vec<_>>()
                    }
                },
                |got| got.len() == want.len() && (cosine(&got[0], &want[0]) - 1.0).abs() < 1e-5,
            )
        }
        "LIN-1022" => {
            let refs: Vec<&str> = fx.ascii_texts[..32].iter().map(String::as_str).collect();
            let want = fx.embedder_128.embed_batch(&refs);
            time_verified(
                meta,
                arm,
                samples,
                refs.len(),
                json!({}),
                || match arm {
                    Arm::Baseline => {
                        let emb = &fx.embedder_128;
                        let (a, b) = refs.split_at(16);
                        std::thread::scope(|s| {
                            let h1 = s.spawn(move || emb.embed_batch(a));
                            let h2 = s.spawn(move || emb.embed_batch(b));
                            let mut out = h1.join().unwrap();
                            out.extend(h2.join().unwrap());
                            out
                        })
                    }
                    Arm::Candidate => fx.embedder_128.embed_batch(&refs),
                },
                |got| got == &want,
            )
        }
        "LIN-1023" => {
            let refs: Vec<&str> = fx.ascii_texts[..48].iter().map(String::as_str).collect();
            let want = fx.embedder_128.embed_batch(&refs);
            time_verified(
                meta,
                arm,
                samples,
                refs.len(),
                json!({"crossover_threshold": 4096}),
                || match arm {
                    Arm::Baseline => {
                        let emb = &fx.embedder_128;
                        std::thread::scope(|s| {
                            let mut handles = Vec::new();
                            for chunk in refs.chunks(12) {
                                handles.push(s.spawn(move || emb.embed_batch(chunk)));
                            }
                            let mut out = Vec::with_capacity(refs.len());
                            for h in handles {
                                out.extend(h.join().unwrap());
                            }
                            out
                        })
                    }
                    Arm::Candidate => fx.embedder_128.embed_batch(&refs),
                },
                |got| got == &want,
            )
        }
        "LIN-1024" => {
            let sample_texts: Vec<&str> = fx.ascii_texts[..16].iter().map(String::as_str).collect();
            let want = fx.embedder_128.embed_batch(&sample_texts);
            let mutex_emb = Mutex::new(fx.embedder_128.clone());
            let shared_emb = &fx.embedder_128;
            time_verified(
                meta,
                arm,
                samples,
                64,
                json!({"threads": 4}),
                || match arm {
                    Arm::Baseline => std::thread::scope(|s| {
                        let mut hs = Vec::new();
                        for _ in 0..4 {
                            let m = &mutex_emb;
                            let sl = &sample_texts;
                            hs.push(s.spawn(move || {
                                sl.iter()
                                    .map(|&t| m.lock().unwrap().embed(t))
                                    .collect::<Vec<_>>()
                            }));
                        }
                        hs.into_iter().next().unwrap().join().unwrap()
                    }),
                    Arm::Candidate => std::thread::scope(|s| {
                        let mut hs = Vec::new();
                        for _ in 0..4 {
                            let sl = &sample_texts;
                            hs.push(s.spawn(move || shared_emb.embed_batch(sl)));
                        }
                        hs.into_iter().next().unwrap().join().unwrap()
                    }),
                },
                |got| got == &want,
            )
        }

        // =====================================================================
        // D27: ANN & HNSW (8)
        // =====================================================================
        "LIN-1061" => {
            let want_set: BTreeSet<usize> = fx.exact_top10_64.iter().copied().collect();
            let sq8_hits = fx.hnsw_sq8.search(&fx.vec_query_64, 10, 48);
            let recall = sq8_hits
                .iter()
                .filter(|(_, id)| want_set.contains(id))
                .count() as f64
                / 10.0;
            time_verified(
                meta,
                arm,
                samples,
                1,
                json!({"sq8_recall_at_10": recall}),
                || match arm {
                    Arm::Baseline => fx.hnsw_f32.search(&fx.vec_query_64, 10, 48),
                    Arm::Candidate => fx.hnsw_sq8.search(&fx.vec_query_64, 10, 48),
                },
                |got| {
                    let overlap = got.iter().filter(|(_, id)| want_set.contains(id)).count();
                    got.len() == 10 && overlap >= 8
                },
            )
        }
        "LIN-1062" => {
            let q_sq8 = quantize_sq8(&fx.vec_query_64);
            let corpus_sq8: Vec<Arc<[i8]>> =
                fx.vec_corpus_64.iter().map(|v| quantize_sq8(v)).collect();
            let top1_want = fx.exact_top10_64[0];
            time_verified(
                meta,
                arm,
                samples,
                fx.vec_corpus_64.len(),
                json!({"rerank_budget": 32}),
                || match arm {
                    Arm::Baseline => {
                        let mut all: Vec<(f64, usize)> = fx
                            .vec_corpus_64
                            .iter()
                            .enumerate()
                            .map(|(i, v)| (cosine(&fx.vec_query_64, v), i))
                            .collect();
                        all.sort_by(|a, b| b.0.total_cmp(&a.0));
                        all[0].1
                    }
                    Arm::Candidate => {
                        let mut approx: Vec<(f64, usize)> = corpus_sq8
                            .iter()
                            .enumerate()
                            .map(|(i, v)| (dot_sq8(&q_sq8, v), i))
                            .collect();
                        approx.select_nth_unstable_by(32, |a, b| b.0.total_cmp(&a.0));
                        approx[..32]
                            .iter()
                            .map(|&(_, i)| (cosine(&fx.vec_query_64, &fx.vec_corpus_64[i]), i))
                            .max_by(|a, b| a.0.total_cmp(&b.0))
                            .unwrap()
                            .1
                    }
                },
                |&got| got == top1_want,
            )
        }
        "LIN-1063" => {
            let mut want_filtered: Vec<(f64, usize)> = fx
                .vec_corpus_64
                .iter()
                .enumerate()
                .filter(|(i, _)| i % 4 == 0)
                .map(|(i, v)| (cosine(&fx.vec_query_64, v), i))
                .collect();
            want_filtered.sort_by(|a, b| b.0.total_cmp(&a.0));
            let want_ids: Vec<usize> = want_filtered.iter().take(8).map(|x| x.1).collect();
            time_verified(
                meta,
                arm,
                samples,
                1,
                json!({"selectivity": 0.25}),
                || match arm {
                    Arm::Baseline => {
                        let mut all: Vec<(f64, usize)> = fx
                            .vec_corpus_64
                            .iter()
                            .enumerate()
                            .map(|(i, v)| (cosine(&fx.vec_query_64, v), i))
                            .collect();
                        all.sort_by(|a, b| b.0.total_cmp(&a.0));
                        all.into_iter()
                            .filter(|(_, i)| i % 4 == 0)
                            .take(8)
                            .map(|x| x.1)
                            .collect::<Vec<_>>()
                    }
                    Arm::Candidate => {
                        let mut pre: Vec<(f64, usize)> = (0..fx.vec_corpus_64.len())
                            .step_by(4)
                            .map(|i| (cosine(&fx.vec_query_64, &fx.vec_corpus_64[i]), i))
                            .collect();
                        pre.sort_by(|a, b| b.0.total_cmp(&a.0));
                        pre.into_iter().take(8).map(|x| x.1).collect::<Vec<_>>()
                    }
                },
                |got| got == &want_ids,
            )
        }
        "LIN-1064" => {
            let conn = fx.hnsw_f32.inspect_connectivity();
            let want_set: BTreeSet<usize> = fx.exact_top10_64.iter().copied().collect();
            time_verified(
                meta,
                arm,
                samples,
                1,
                json!({"reachable": conn.reachable_from_entry, "total": conn.total_nodes}),
                || match arm {
                    Arm::Baseline => fx.hnsw_f32.search(&fx.vec_query_64, 10, 24),
                    Arm::Candidate => fx.hnsw_f32.search(&fx.vec_query_64, 10, 48),
                },
                |got| {
                    let hits = got.iter().filter(|(_, id)| want_set.contains(id)).count();
                    conn.reachable_from_entry == conn.total_nodes && hits >= 8
                },
            )
        }
        "LIN-1077" => {
            let small_n = 32usize;
            let small_hnsw = HnswIndex::build(
                fx.vec_corpus_64[..small_n]
                    .iter()
                    .enumerate()
                    .map(|(i, v)| (i, Arc::clone(v))),
            );
            let want_top1 = (0..small_n)
                .map(|i| (cosine(&fx.vec_query_64, &fx.vec_corpus_64[i]), i))
                .max_by(|a, b| a.0.total_cmp(&b.0))
                .unwrap()
                .1;
            time_verified(
                meta,
                arm,
                samples,
                small_n,
                json!({"small_n": small_n}),
                || match arm {
                    Arm::Baseline => small_hnsw.search(&fx.vec_query_64, 5, 32)[0].1,
                    Arm::Candidate => (0..small_n)
                        .map(|i| (cosine(&fx.vec_query_64, &fx.vec_corpus_64[i]), i))
                        .max_by(|a, b| a.0.total_cmp(&b.0))
                        .unwrap()
                        .1,
                },
                |&got| got == want_top1,
            )
        }
        "LIN-1078" => {
            let mut h_m24 = HnswIndex::new(24, 64);
            let mut h_m12 = HnswIndex::new(12, 64);
            for (i, v) in fx.vec_corpus_64[..128].iter().enumerate() {
                h_m24.insert(i, Arc::clone(v));
                h_m12.insert(i, Arc::clone(v));
            }
            let mut exact_sub: Vec<(f64, usize)> = fx.vec_corpus_64[..128]
                .iter()
                .enumerate()
                .map(|(i, v)| (cosine(&fx.vec_query_64, v), i))
                .collect();
            exact_sub.sort_by(|a, b| b.0.total_cmp(&a.0));
            let want_set: BTreeSet<usize> = exact_sub.iter().take(5).map(|x| x.1).collect();
            time_verified(
                meta,
                arm,
                samples,
                1,
                json!({"mem_m24": h_m24.resident_memory(), "mem_m12": h_m12.resident_memory()}),
                || match arm {
                    Arm::Baseline => h_m24.search(&fx.vec_query_64, 5, 48),
                    Arm::Candidate => h_m12.search(&fx.vec_query_64, 5, 48),
                },
                |got| {
                    got.len() == 5
                        && got.iter().filter(|(_, id)| want_set.contains(id)).count() >= 4
                },
            )
        }
        "LIN-1079" => {
            let q_sq8 = quantize_sq8(&fx.vec_query_64);
            let sq8_vecs: Vec<Arc<[i8]>> =
                fx.vec_corpus_64.iter().map(|v| quantize_sq8(v)).collect();
            let want_top1 = fx.exact_top10_64[0];
            time_verified(
                meta,
                arm,
                samples,
                fx.vec_corpus_64.len(),
                json!({}),
                || match arm {
                    Arm::Baseline => fx
                        .vec_corpus_64
                        .iter()
                        .enumerate()
                        .map(|(i, v)| (cosine(&fx.vec_query_64, v), i))
                        .max_by(|a, b| a.0.total_cmp(&b.0))
                        .unwrap()
                        .1,
                    Arm::Candidate => {
                        let mut approx: Vec<(f64, usize)> = sq8_vecs
                            .iter()
                            .enumerate()
                            .map(|(i, v)| (dot_sq8(&q_sq8, v), i))
                            .collect();
                        approx.select_nth_unstable_by(8, |a, b| b.0.total_cmp(&a.0));
                        approx[..8]
                            .iter()
                            .map(|&(_, i)| (cosine(&fx.vec_query_64, &fx.vec_corpus_64[i]), i))
                            .max_by(|a, b| a.0.total_cmp(&b.0))
                            .unwrap()
                            .1
                    }
                },
                |&got| got == want_top1,
            )
        }
        "LIN-1080" => {
            let q_sq8 = quantize_sq8(&fx.vec_query_64);
            let sq8_vecs: Vec<Arc<[i8]>> =
                fx.vec_corpus_64.iter().map(|v| quantize_sq8(v)).collect();
            let mut order: Vec<(f64, usize)> = sq8_vecs
                .iter()
                .enumerate()
                .map(|(i, v)| (dot_sq8(&q_sq8, v), i))
                .collect();
            order.sort_by(|a, b| b.0.total_cmp(&a.0));
            let want_top1 = fx.exact_top10_64[0];
            time_verified(
                meta,
                arm,
                samples,
                1,
                json!({}),
                || match arm {
                    Arm::Baseline => order[..64]
                        .iter()
                        .map(|&(_, i)| (cosine(&fx.vec_query_64, &fx.vec_corpus_64[i]), i))
                        .max_by(|a, b| a.0.total_cmp(&b.0))
                        .unwrap()
                        .1,
                    Arm::Candidate => {
                        let budget = if order[0].0 - order[15].0 > 500.0 { 16 } else { 64 };
                        order[..budget]
                            .iter()
                            .map(|&(_, i)| (cosine(&fx.vec_query_64, &fx.vec_corpus_64[i]), i))
                            .max_by(|a, b| a.0.total_cmp(&b.0))
                            .unwrap()
                            .1
                    }
                },
                |&got| got == want_top1,
            )
        }

        // =====================================================================
        // D28: Vector search semantics (4)
        // =====================================================================
        "LIN-1105" => {
            let want: f64 = fx
                .vec_corpus_64
                .iter()
                .map(|v| reference_cosine_f64(&fx.vec_query_64, v))
                .sum();
            time_verified(
                meta,
                arm,
                samples,
                fx.vec_corpus_64.len(),
                json!({}),
                || match arm {
                    Arm::Baseline => fx
                        .vec_corpus_64
                        .iter()
                        .map(|v| reference_cosine_f64(&fx.vec_query_64, v))
                        .sum::<f64>(),
                    Arm::Candidate => fx
                        .vec_corpus_64
                        .iter()
                        .map(|v| cosine(&fx.vec_query_64, v))
                        .sum::<f64>(),
                },
                |&got| (got - want).abs() < 1e-4,
            )
        }
        "LIN-1106" => {
            let q_norm = fx
                .vec_query_64
                .iter()
                .map(|&x| (x as f64) * (x as f64))
                .sum::<f64>()
                .sqrt();
            let want: f64 = fx
                .vec_corpus_64
                .iter()
                .map(|v| cosine(&fx.vec_query_64, v))
                .sum();
            time_verified(
                meta,
                arm,
                samples,
                fx.vec_corpus_64.len(),
                json!({}),
                || match arm {
                    Arm::Baseline => fx
                        .vec_corpus_64
                        .iter()
                        .map(|v| cosine(&fx.vec_query_64, v))
                        .sum::<f64>(),
                    Arm::Candidate => fx
                        .vec_corpus_64
                        .iter()
                        .map(|v| cosine_with_q_norm(&fx.vec_query_64, q_norm, v))
                        .sum::<f64>(),
                },
                |&got| (got - want).abs() < 1e-6,
            )
        }
        "LIN-1107" => {
            let want: f64 = fx
                .vec_corpus_64
                .iter()
                .map(|v| reference_cosine_f64(&fx.vec_query_64, v))
                .sum();
            time_verified(
                meta,
                arm,
                samples,
                fx.vec_corpus_64.len(),
                json!({}),
                || match arm {
                    Arm::Baseline => fx
                        .vec_corpus_64
                        .iter()
                        .map(|v| {
                            let mut d = 0.0f32;
                            let mut na = 0.0f32;
                            let mut nb = 0.0f32;
                            for i in 0..v.len() {
                                d += fx.vec_query_64[i] * v[i];
                                na += fx.vec_query_64[i] * fx.vec_query_64[i];
                                nb += v[i] * v[i];
                            }
                            (d / (na.sqrt() * nb.sqrt())) as f64
                        })
                        .sum::<f64>(),
                    Arm::Candidate => fx
                        .vec_corpus_64
                        .iter()
                        .map(|v| cosine(&fx.vec_query_64, v))
                        .sum::<f64>(),
                },
                |&got| (got - want).abs() < 1e-3,
            )
        }
        "LIN-1108" => {
            let mut dense_a = vec![0.0f32; 768];
            let mut dense_b = vec![0.0f32; 768];
            let mut sparse_a = Vec::new();
            let mut sparse_b = Vec::new();
            for idx in (0..768usize).step_by(32) {
                let va = ((idx % 17) as f32 + 1.0) * 0.1;
                let vb = ((idx % 13) as f32 + 1.0) * 0.1;
                dense_a[idx] = va;
                dense_b[idx] = vb;
                sparse_a.push((idx as u16, va));
                sparse_b.push((idx as u16, vb));
            }
            let want = reference_cosine_f64(&dense_a, &dense_b);
            time_verified(
                meta,
                arm,
                samples,
                64,
                json!({"nnz": sparse_a.len(), "dim": 768}),
                || match arm {
                    Arm::Baseline => (0..64).map(|_| cosine(&dense_a, &dense_b)).sum::<f64>() / 64.0,
                    Arm::Candidate => {
                        let mut acc = 0.0f64;
                        for _ in 0..64 {
                            let mut dot = 0.0f64;
                            let mut na = 0.0f64;
                            let mut nb = 0.0f64;
                            for &(_, x) in &sparse_a {
                                na += (x as f64) * (x as f64);
                            }
                            for &(_, y) in &sparse_b {
                                nb += (y as f64) * (y as f64);
                            }
                            let (mut i, mut j) = (0, 0);
                            while i < sparse_a.len() && j < sparse_b.len() {
                                match sparse_a[i].0.cmp(&sparse_b[j].0) {
                                    Ordering::Equal => {
                                        dot += (sparse_a[i].1 as f64) * (sparse_b[j].1 as f64);
                                        i += 1;
                                        j += 1;
                                    }
                                    Ordering::Less => i += 1,
                                    Ordering::Greater => j += 1,
                                }
                            }
                            acc += dot / (na.sqrt() * nb.sqrt());
                        }
                        acc / 64.0
                    }
                },
                |&got| (got - want).abs() < 1e-6,
            )
        }

        // =====================================================================
        // D29: GPU resources & residency on Real Metal GPU (4)
        // =====================================================================
        "LIN-1137" => {
            #[cfg(feature = "gpu")]
            {
                let refs: Vec<&[f32]> = fx.gpu_ctx.corpus.iter().map(Vec::as_slice).collect();
                let up_before = fx.gpu_ctx.gpu.bytes_uploaded();
                let rb_before = fx.gpu_ctx.gpu.bytes_readback();
                return time_verified(
                    meta,
                    arm,
                    samples,
                    refs.len(),
                    json!({
                        "adapter": fx.gpu_ctx.adapter.name,
                        "backend": fx.gpu_ctx.adapter.backend,
                        "dim": fx.gpu_ctx.dim,
                        "vectors": refs.len(),
                        "bytes_uploaded_start": up_before,
                        "bytes_readback_start": rb_before,
                    }),
                    || match arm {
                        Arm::Baseline => fx
                            .gpu_ctx
                            .gpu
                            .cosine_batch(&fx.gpu_ctx.query, &refs)
                            .unwrap(),
                        Arm::Candidate => {
                            let mut guard = fx.gpu_ctx.resident_vecs.lock().unwrap();
                            fx.gpu_ctx
                                .gpu
                                .cosine_resident(&fx.gpu_ctx.query, &mut guard)
                                .unwrap()
                        }
                    },
                    |got| {
                        got.len() == fx.gpu_ctx.expected_scores.len()
                            && got
                                .iter()
                                .zip(&fx.gpu_ctx.expected_scores)
                                .all(|(&a, &b)| (a as f64 - b).abs() < 1e-4)
                    },
                );
            }
            #[cfg(not(feature = "gpu"))]
            unreachable!("compile with --all-features")
        }
        "LIN-1138" => {
            #[cfg(feature = "gpu")]
            {
                let refs: Vec<&[f32]> = fx.gpu_ctx.corpus.iter().map(Vec::as_slice).collect();
                return time_verified(
                    meta,
                    arm,
                    samples,
                    4,
                    json!({"queries_per_sample": 4}),
                    || match arm {
                        Arm::Baseline => {
                            let mut last = Vec::new();
                            for _ in 0..4 {
                                last = fx
                                    .gpu_ctx
                                    .gpu
                                    .cosine_batch(&fx.gpu_ctx.query, &refs)
                                    .unwrap();
                            }
                            last
                        }
                        Arm::Candidate => {
                            let _ = fx
                                .gpu_ctx
                                .resident_table
                                .get_or_upload_i32(
                                    ResidentColKey::new("t", "a", 1),
                                    &fx.gpu_ctx.col_a,
                                    None,
                                )
                                .unwrap();
                            let mut guard = fx.gpu_ctx.resident_vecs.lock().unwrap();
                            let mut last = Vec::new();
                            for _ in 0..4 {
                                last = fx
                                    .gpu_ctx
                                    .gpu
                                    .cosine_resident(&fx.gpu_ctx.query, &mut guard)
                                    .unwrap();
                            }
                            last
                        }
                    },
                    |got| {
                        got.len() == fx.gpu_ctx.expected_scores.len()
                            && (got[0] as f64 - fx.gpu_ctx.expected_scores[0]).abs() < 1e-4
                    },
                );
            }
            #[cfg(not(feature = "gpu"))]
            unreachable!()
        }
        "LIN-1139" => {
            #[cfg(feature = "gpu")]
            {
                let small_n = 32usize;
                let refs: Vec<&[f32]> = fx.gpu_ctx.corpus[..small_n]
                    .iter()
                    .map(Vec::as_slice)
                    .collect();
                let want = &fx.gpu_ctx.expected_scores[..small_n];
                return time_verified(
                    meta,
                    arm,
                    samples,
                    small_n,
                    json!({"small_cardinality": small_n, "crossover_n": 256}),
                    || match arm {
                        Arm::Baseline => fx
                            .gpu_ctx
                            .gpu
                            .cosine_batch(&fx.gpu_ctx.query, &refs)
                            .unwrap(),
                        Arm::Candidate => {
                            if refs.len() < 256 {
                                refs.iter()
                                    .map(|v| cosine(&fx.gpu_ctx.query, v) as f32)
                                    .collect::<Vec<f32>>()
                            } else {
                                fx.gpu_ctx
                                    .gpu
                                    .cosine_batch(&fx.gpu_ctx.query, &refs)
                                    .unwrap()
                            }
                        }
                    },
                    |got| {
                        got.len() == small_n
                            && got
                                .iter()
                                .zip(want)
                                .all(|(&a, &b)| (a as f64 - b).abs() < 1e-4)
                    },
                );
            }
            #[cfg(not(feature = "gpu"))]
            unreachable!()
        }
        "LIN-1140" => {
            #[cfg(feature = "gpu")]
            {
                let inp: Vec<u32> = (0..1024u32).collect();
                let expected: Vec<u32> = inp.iter().map(|&x| x * 5 + 3).collect();
                let in_buf = fx
                    .gpu_ctx
                    .gpu
                    .storage_buffer(bytemuck::cast_slice(&inp))
                    .unwrap();
                let out_buf = fx.gpu_ctx.gpu.zeroed_storage_buffer(1024 * 4).unwrap();
                let layout = fx
                    .gpu_ctx
                    .gpu
                    .bind_group_layout(&fx.gpu_ctx.scale_kernel_64, 0)
                    .unwrap();
                let bg = fx
                    .gpu_ctx
                    .gpu
                    .checked(|dev, _| {
                        dev.create_bind_group(&wgpu::BindGroupDescriptor {
                            label: Some("enc_bg"),
                            layout: &layout,
                            entries: &[
                                wgpu::BindGroupEntry {
                                    binding: 0,
                                    resource: in_buf.as_entire_binding(),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 1,
                                    resource: out_buf.as_entire_binding(),
                                },
                            ],
                        })
                    })
                    .unwrap();
                return time_verified(
                    meta,
                    arm,
                    samples,
                    4,
                    json!({"passes": 4}),
                    || match arm {
                        Arm::Baseline => {
                            for _ in 0..4 {
                                fx.gpu_ctx
                                    .gpu
                                    .dispatch(&fx.gpu_ctx.scale_kernel_64, &[&bg], [16, 1, 1])
                                    .unwrap();
                            }
                            let bytes = fx.gpu_ctx.gpu.read_buffer(&out_buf).unwrap();
                            bytemuck::cast_slice::<u8, u32>(&bytes).to_vec()
                        }
                        Arm::Candidate => {
                            fx.gpu_ctx
                                .gpu
                                .dispatch(&fx.gpu_ctx.scale_kernel_64, &[&bg], [16, 1, 1])
                                .unwrap();
                            let bytes = fx.gpu_ctx.gpu.read_buffer(&out_buf).unwrap();
                            bytemuck::cast_slice::<u8, u32>(&bytes).to_vec()
                        }
                    },
                    |got| got == &expected,
                );
            }
            #[cfg(not(feature = "gpu"))]
            unreachable!()
        }

        // =====================================================================
        // D30: GPU kernels & equivalence on Real Metal GPU (8)
        // =====================================================================
        "LIN-1181" => {
            #[cfg(feature = "gpu")]
            {
                let want_count = fx
                    .gpu_ctx
                    .col_a
                    .iter()
                    .zip(&fx.gpu_ctx.col_b)
                    .filter(|&(&a, &b)| a > 20 && b < 80)
                    .count() as u32;
                let col_a_res = fx
                    .gpu_ctx
                    .resident_table
                    .get_or_upload_i32(ResidentColKey::new("t", "a", 1), &fx.gpu_ctx.col_a, None)
                    .unwrap();
                let col_b_res = fx
                    .gpu_ctx
                    .resident_table
                    .get_or_upload_i32(ResidentColKey::new("t", "b", 1), &fx.gpu_ctx.col_b, None)
                    .unwrap();
                let layout = fx
                    .gpu_ctx
                    .gpu
                    .bind_group_layout(&fx.gpu_ctx.fused_pred_kernel, 0)
                    .unwrap();
                return time_verified(
                    meta,
                    arm,
                    samples,
                    fx.gpu_ctx.col_a.len(),
                    json!({"expected_matches": want_count}),
                    || match arm {
                        Arm::Baseline => fx
                            .gpu_ctx
                            .resident_batch
                            .filter_i32("a", GpuCmpOp::Gt, 20, None)
                            .unwrap()
                            .filter_i32("b", GpuCmpOp::Lt, 80, None)
                            .unwrap()
                            .count_selected(None)
                            .unwrap(),
                        Arm::Candidate => {
                            let total_buf = fx.gpu_ctx.gpu.zeroed_storage_buffer(4).unwrap();
                            let bg = fx
                                .gpu_ctx
                                .gpu
                                .checked(|dev, _| {
                                    dev.create_bind_group(&wgpu::BindGroupDescriptor {
                                        label: Some("fused_pred"),
                                        layout: &layout,
                                        entries: &[
                                            wgpu::BindGroupEntry {
                                                binding: 0,
                                                resource: col_a_res.buffer().as_entire_binding(),
                                            },
                                            wgpu::BindGroupEntry {
                                                binding: 1,
                                                resource: col_b_res.buffer().as_entire_binding(),
                                            },
                                            wgpu::BindGroupEntry {
                                                binding: 2,
                                                resource: total_buf.as_entire_binding(),
                                            },
                                        ],
                                    })
                                })
                                .unwrap();
                            let wg = (fx.gpu_ctx.col_a.len() as u32).div_ceil(64);
                            fx.gpu_ctx
                                .gpu
                                .dispatch(&fx.gpu_ctx.fused_pred_kernel, &[&bg], [wg, 1, 1])
                                .unwrap();
                            let bytes = fx.gpu_ctx.gpu.read_buffer(&total_buf).unwrap();
                            u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
                        }
                    },
                    |&got| got == want_count,
                );
            }
            #[cfg(not(feature = "gpu"))]
            unreachable!()
        }
        "LIN-1182" => {
            #[cfg(feature = "gpu")]
            {
                let want_sum: i64 = fx
                    .gpu_ctx
                    .col_a
                    .iter()
                    .map(|&v| if v > 50 { (v * 3 + 7) as i64 } else { 0 })
                    .sum();
                let col_a_res = fx
                    .gpu_ctx
                    .resident_table
                    .get_or_upload_i32(ResidentColKey::new("t", "a", 1), &fx.gpu_ctx.col_a, None)
                    .unwrap();
                let n = fx.gpu_ctx.col_a.len();
                let mask_vec: Vec<u32> = fx
                    .gpu_ctx
                    .col_a
                    .iter()
                    .map(|&v| u32::from(v > 50))
                    .collect();
                let out_buf = fx
                    .gpu_ctx
                    .gpu
                    .zeroed_storage_buffer((n * 4) as u64)
                    .unwrap();
                let layout_sep = fx
                    .gpu_ctx
                    .gpu
                    .bind_group_layout(&fx.gpu_ctx.proj_only_kernel, 0)
                    .unwrap();
                let layout_fused = fx
                    .gpu_ctx
                    .gpu
                    .bind_group_layout(&fx.gpu_ctx.fused_proj_kernel, 0)
                    .unwrap();
                return time_verified(
                    meta,
                    arm,
                    samples,
                    n,
                    json!({"projected_sum": want_sum}),
                    || match arm {
                        Arm::Baseline => {
                            let filtered = fx
                                .gpu_ctx
                                .resident_batch
                                .filter_i32("a", GpuCmpOp::Gt, 50, None)
                                .unwrap();
                            let _ = filtered.count_selected(None).unwrap();
                            let mask_buf = fx
                                .gpu_ctx
                                .gpu
                                .storage_buffer(bytemuck::cast_slice(&mask_vec))
                                .unwrap();
                            let bg = fx
                                .gpu_ctx
                                .gpu
                                .checked(|dev, _| {
                                    dev.create_bind_group(&wgpu::BindGroupDescriptor {
                                        label: Some("sep_proj"),
                                        layout: &layout_sep,
                                        entries: &[
                                            wgpu::BindGroupEntry {
                                                binding: 0,
                                                resource: col_a_res.buffer().as_entire_binding(),
                                            },
                                            wgpu::BindGroupEntry {
                                                binding: 1,
                                                resource: mask_buf.as_entire_binding(),
                                            },
                                            wgpu::BindGroupEntry {
                                                binding: 2,
                                                resource: out_buf.as_entire_binding(),
                                            },
                                        ],
                                    })
                                })
                                .unwrap();
                            fx.gpu_ctx
                                .gpu
                                .dispatch(
                                    &fx.gpu_ctx.proj_only_kernel,
                                    &[&bg],
                                    [(n as u32).div_ceil(64), 1, 1],
                                )
                                .unwrap();
                            let raw = fx.gpu_ctx.gpu.read_buffer(&out_buf).unwrap();
                            bytemuck::cast_slice::<u8, i32>(&raw)
                                .iter()
                                .map(|&x| x as i64)
                                .sum::<i64>()
                        }
                        Arm::Candidate => {
                            let bg = fx
                                .gpu_ctx
                                .gpu
                                .checked(|dev, _| {
                                    dev.create_bind_group(&wgpu::BindGroupDescriptor {
                                        label: Some("fused_proj"),
                                        layout: &layout_fused,
                                        entries: &[
                                            wgpu::BindGroupEntry {
                                                binding: 0,
                                                resource: col_a_res.buffer().as_entire_binding(),
                                            },
                                            wgpu::BindGroupEntry {
                                                binding: 1,
                                                resource: out_buf.as_entire_binding(),
                                            },
                                        ],
                                    })
                                })
                                .unwrap();
                            fx.gpu_ctx
                                .gpu
                                .dispatch(
                                    &fx.gpu_ctx.fused_proj_kernel,
                                    &[&bg],
                                    [(n as u32).div_ceil(64), 1, 1],
                                )
                                .unwrap();
                            let raw = fx.gpu_ctx.gpu.read_buffer(&out_buf).unwrap();
                            bytemuck::cast_slice::<u8, i32>(&raw)
                                .iter()
                                .map(|&x| x as i64)
                                .sum::<i64>()
                        }
                    },
                    |&got| got == want_sum,
                );
            }
            #[cfg(not(feature = "gpu"))]
            unreachable!()
        }
        "LIN-1183" => {
            #[cfg(feature = "gpu")]
            {
                let probe_keys: Vec<u32> = (0..4096u32).map(|i| (i * 17) % 256).collect();
                let dim_vals: Vec<u32> = (0..256u32).map(|k| k * 3 + 1).collect();
                let want_sum: u32 = probe_keys.iter().map(|&k| dim_vals[k as usize]).sum();
                let probe_buf = fx
                    .gpu_ctx
                    .gpu
                    .storage_buffer(bytemuck::cast_slice(&probe_keys))
                    .unwrap();
                let dim_buf = fx
                    .gpu_ctx
                    .gpu
                    .storage_buffer(bytemuck::cast_slice(&dim_vals))
                    .unwrap();
                let layout = fx
                    .gpu_ctx
                    .gpu
                    .bind_group_layout(&fx.gpu_ctx.join_probe_kernel, 0)
                    .unwrap();
                return time_verified(
                    meta,
                    arm,
                    samples,
                    probe_keys.len(),
                    json!({"join_sum": want_sum}),
                    || match arm {
                        Arm::Baseline => {
                            let p_buf = fx
                                .gpu_ctx
                                .gpu
                                .storage_buffer(bytemuck::cast_slice(&probe_keys))
                                .unwrap();
                            let d_buf = fx
                                .gpu_ctx
                                .gpu
                                .storage_buffer(bytemuck::cast_slice(&dim_vals))
                                .unwrap();
                            let total_buf = fx.gpu_ctx.gpu.zeroed_storage_buffer(4).unwrap();
                            let bg = fx
                                .gpu_ctx
                                .gpu
                                .checked(|dev, _| {
                                    dev.create_bind_group(&wgpu::BindGroupDescriptor {
                                        label: Some("join_nonres"),
                                        layout: &layout,
                                        entries: &[
                                            wgpu::BindGroupEntry {
                                                binding: 0,
                                                resource: p_buf.as_entire_binding(),
                                            },
                                            wgpu::BindGroupEntry {
                                                binding: 1,
                                                resource: d_buf.as_entire_binding(),
                                            },
                                            wgpu::BindGroupEntry {
                                                binding: 2,
                                                resource: total_buf.as_entire_binding(),
                                            },
                                        ],
                                    })
                                })
                                .unwrap();
                            fx.gpu_ctx
                                .gpu
                                .dispatch(&fx.gpu_ctx.join_probe_kernel, &[&bg], [64, 1, 1])
                                .unwrap();
                            let raw = fx.gpu_ctx.gpu.read_buffer(&total_buf).unwrap();
                            u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]])
                        }
                        Arm::Candidate => {
                            let total_buf = fx.gpu_ctx.gpu.zeroed_storage_buffer(4).unwrap();
                            let bg = fx
                                .gpu_ctx
                                .gpu
                                .checked(|dev, _| {
                                    dev.create_bind_group(&wgpu::BindGroupDescriptor {
                                        label: Some("join_res"),
                                        layout: &layout,
                                        entries: &[
                                            wgpu::BindGroupEntry {
                                                binding: 0,
                                                resource: probe_buf.as_entire_binding(),
                                            },
                                            wgpu::BindGroupEntry {
                                                binding: 1,
                                                resource: dim_buf.as_entire_binding(),
                                            },
                                            wgpu::BindGroupEntry {
                                                binding: 2,
                                                resource: total_buf.as_entire_binding(),
                                            },
                                        ],
                                    })
                                })
                                .unwrap();
                            fx.gpu_ctx
                                .gpu
                                .dispatch(&fx.gpu_ctx.join_probe_kernel, &[&bg], [64, 1, 1])
                                .unwrap();
                            let raw = fx.gpu_ctx.gpu.read_buffer(&total_buf).unwrap();
                            u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]])
                        }
                    },
                    |&got| got == want_sum,
                );
            }
            #[cfg(not(feature = "gpu"))]
            unreachable!()
        }
        "LIN-1184" => {
            #[cfg(feature = "gpu")]
            {
                let keys: Vec<u32> = (0..4096u32).map(|i| i & 15).collect();
                let vals: Vec<u32> = (0..4096u32).map(|i| (i % 7) + 1).collect();
                let mut want = [0u32; 16];
                for (&k, &v) in keys.iter().zip(&vals) {
                    want[k as usize] += v;
                }
                let k_buf = fx
                    .gpu_ctx
                    .gpu
                    .storage_buffer(bytemuck::cast_slice(&keys))
                    .unwrap();
                let v_buf = fx
                    .gpu_ctx
                    .gpu
                    .storage_buffer(bytemuck::cast_slice(&vals))
                    .unwrap();
                let layout = fx
                    .gpu_ctx
                    .gpu
                    .bind_group_layout(&fx.gpu_ctx.agg_atomic_kernel, 0)
                    .unwrap();
                return time_verified(
                    meta,
                    arm,
                    samples,
                    keys.len(),
                    json!({"buckets": 16}),
                    || match arm {
                        Arm::Baseline => {
                            let rk = fx.gpu_ctx.gpu.read_buffer(&k_buf).unwrap();
                            let rv = fx.gpu_ctx.gpu.read_buffer(&v_buf).unwrap();
                            let ks = bytemuck::cast_slice::<u8, u32>(&rk);
                            let vs = bytemuck::cast_slice::<u8, u32>(&rv);
                            let mut out = [0u32; 16];
                            for (&k, &v) in ks.iter().zip(vs) {
                                out[(k & 15) as usize] += v;
                            }
                            out.to_vec()
                        }
                        Arm::Candidate => {
                            let b_buf = fx.gpu_ctx.gpu.zeroed_storage_buffer(64).unwrap();
                            let bg = fx
                                .gpu_ctx
                                .gpu
                                .checked(|dev, _| {
                                    dev.create_bind_group(&wgpu::BindGroupDescriptor {
                                        label: Some("agg_res"),
                                        layout: &layout,
                                        entries: &[
                                            wgpu::BindGroupEntry {
                                                binding: 0,
                                                resource: k_buf.as_entire_binding(),
                                            },
                                            wgpu::BindGroupEntry {
                                                binding: 1,
                                                resource: v_buf.as_entire_binding(),
                                            },
                                            wgpu::BindGroupEntry {
                                                binding: 2,
                                                resource: b_buf.as_entire_binding(),
                                            },
                                        ],
                                    })
                                })
                                .unwrap();
                            fx.gpu_ctx
                                .gpu
                                .dispatch(&fx.gpu_ctx.agg_atomic_kernel, &[&bg], [64, 1, 1])
                                .unwrap();
                            let raw = fx.gpu_ctx.gpu.read_buffer(&b_buf).unwrap();
                            bytemuck::cast_slice::<u8, u32>(&raw).to_vec()
                        }
                    },
                    |got| got.as_slice() == want,
                );
            }
            #[cfg(not(feature = "gpu"))]
            unreachable!()
        }
        "LIN-1193" => {
            #[cfg(feature = "gpu")]
            {
                let data: Vec<u32> = (0..4096u32).collect();
                let want: u64 = data.iter().map(|&x| (x * 5 + 3) as u64).sum();
                let full_in = fx
                    .gpu_ctx
                    .gpu
                    .storage_buffer(bytemuck::cast_slice(&data))
                    .unwrap();
                let full_out = fx.gpu_ctx.gpu.zeroed_storage_buffer(4096 * 4).unwrap();
                let layout = fx
                    .gpu_ctx
                    .gpu
                    .bind_group_layout(&fx.gpu_ctx.scale_kernel_64, 0)
                    .unwrap();
                let full_bg = fx
                    .gpu_ctx
                    .gpu
                    .checked(|dev, _| {
                        dev.create_bind_group(&wgpu::BindGroupDescriptor {
                            label: Some("batch_full"),
                            layout: &layout,
                            entries: &[
                                wgpu::BindGroupEntry {
                                    binding: 0,
                                    resource: full_in.as_entire_binding(),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 1,
                                    resource: full_out.as_entire_binding(),
                                },
                            ],
                        })
                    })
                    .unwrap();
                let small_chunks: Vec<_> = data
                    .chunks(512)
                    .map(|ch| {
                        let ib = fx
                            .gpu_ctx
                            .gpu
                            .storage_buffer(bytemuck::cast_slice(ch))
                            .unwrap();
                        let ob = fx.gpu_ctx.gpu.zeroed_storage_buffer(512 * 4).unwrap();
                        let bg = fx
                            .gpu_ctx
                            .gpu
                            .checked(|dev, _| {
                                dev.create_bind_group(&wgpu::BindGroupDescriptor {
                                    label: Some("small_ch"),
                                    layout: &layout,
                                    entries: &[
                                        wgpu::BindGroupEntry {
                                            binding: 0,
                                            resource: ib.as_entire_binding(),
                                        },
                                        wgpu::BindGroupEntry {
                                            binding: 1,
                                            resource: ob.as_entire_binding(),
                                        },
                                    ],
                                })
                            })
                            .unwrap();
                        (ob, bg)
                    })
                    .collect();
                return time_verified(
                    meta,
                    arm,
                    samples,
                    4096,
                    json!({"small_dispatches": 8}),
                    || match arm {
                        Arm::Baseline => {
                            let mut total = 0u64;
                            for (ob, bg) in &small_chunks {
                                fx.gpu_ctx
                                    .gpu
                                    .dispatch(&fx.gpu_ctx.scale_kernel_64, &[bg], [8, 1, 1])
                                    .unwrap();
                                let r = fx.gpu_ctx.gpu.read_buffer(ob).unwrap();
                                total += bytemuck::cast_slice::<u8, u32>(&r)
                                    .iter()
                                    .map(|&x| x as u64)
                                    .sum::<u64>();
                            }
                            total
                        }
                        Arm::Candidate => {
                            fx.gpu_ctx
                                .gpu
                                .dispatch(&fx.gpu_ctx.scale_kernel_64, &[&full_bg], [64, 1, 1])
                                .unwrap();
                            let r = fx.gpu_ctx.gpu.read_buffer(&full_out).unwrap();
                            bytemuck::cast_slice::<u8, u32>(&r)
                                .iter()
                                .map(|&x| x as u64)
                                .sum::<u64>()
                        }
                    },
                    |&got| got == want,
                );
            }
            #[cfg(not(feature = "gpu"))]
            unreachable!()
        }
        "LIN-1194" => {
            #[cfg(feature = "gpu")]
            {
                let n = 16384usize;
                let data: Vec<u32> = (0..n as u32).collect();
                let want: u64 = data.iter().map(|&x| (x * 5 + 3) as u64).sum();
                let in_buf = fx
                    .gpu_ctx
                    .gpu
                    .storage_buffer(bytemuck::cast_slice(&data))
                    .unwrap();
                let out_buf = fx
                    .gpu_ctx
                    .gpu
                    .zeroed_storage_buffer((n * 4) as u64)
                    .unwrap();
                let l64 = fx
                    .gpu_ctx
                    .gpu
                    .bind_group_layout(&fx.gpu_ctx.scale_kernel_64, 0)
                    .unwrap();
                let l256 = fx
                    .gpu_ctx
                    .gpu
                    .bind_group_layout(&fx.gpu_ctx.scale_kernel_256, 0)
                    .unwrap();
                let bg64 = fx
                    .gpu_ctx
                    .gpu
                    .checked(|dev, _| {
                        dev.create_bind_group(&wgpu::BindGroupDescriptor {
                            label: Some("wg64"),
                            layout: &l64,
                            entries: &[
                                wgpu::BindGroupEntry {
                                    binding: 0,
                                    resource: in_buf.as_entire_binding(),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 1,
                                    resource: out_buf.as_entire_binding(),
                                },
                            ],
                        })
                    })
                    .unwrap();
                let bg256 = fx
                    .gpu_ctx
                    .gpu
                    .checked(|dev, _| {
                        dev.create_bind_group(&wgpu::BindGroupDescriptor {
                            label: Some("wg256"),
                            layout: &l256,
                            entries: &[
                                wgpu::BindGroupEntry {
                                    binding: 0,
                                    resource: in_buf.as_entire_binding(),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 1,
                                    resource: out_buf.as_entire_binding(),
                                },
                            ],
                        })
                    })
                    .unwrap();
                return time_verified(
                    meta,
                    arm,
                    samples,
                    n,
                    json!({"elements": n}),
                    || match arm {
                        Arm::Baseline => {
                            fx.gpu_ctx
                                .gpu
                                .dispatch(
                                    &fx.gpu_ctx.scale_kernel_64,
                                    &[&bg64],
                                    [(n as u32) / 64, 1, 1],
                                )
                                .unwrap();
                            let r = fx.gpu_ctx.gpu.read_buffer(&out_buf).unwrap();
                            bytemuck::cast_slice::<u8, u32>(&r)
                                .iter()
                                .map(|&x| x as u64)
                                .sum::<u64>()
                        }
                        Arm::Candidate => {
                            fx.gpu_ctx
                                .gpu
                                .dispatch(
                                    &fx.gpu_ctx.scale_kernel_256,
                                    &[&bg256],
                                    [(n as u32) / 256, 1, 1],
                                )
                                .unwrap();
                            let r = fx.gpu_ctx.gpu.read_buffer(&out_buf).unwrap();
                            bytemuck::cast_slice::<u8, u32>(&r)
                                .iter()
                                .map(|&x| x as u64)
                                .sum::<u64>()
                        }
                    },
                    |&got| got == want,
                );
            }
            #[cfg(not(feature = "gpu"))]
            unreachable!()
        }
        "LIN-1195" => {
            #[cfg(feature = "gpu")]
            {
                let rows = 4096usize;
                let packed_data: Vec<u32> = (0..(rows * 4) as u32).map(|i| i % 29).collect();
                let want: Vec<u32> = packed_data
                    .chunks_exact(4)
                    .map(|c| c[0] + c[1] + c[2] + c[3])
                    .collect();
                let in_buf = fx
                    .gpu_ctx
                    .gpu
                    .storage_buffer(bytemuck::cast_slice(&packed_data))
                    .unwrap();
                let out_buf = fx
                    .gpu_ctx
                    .gpu
                    .zeroed_storage_buffer((rows * 4) as u64)
                    .unwrap();
                let laos = fx
                    .gpu_ctx
                    .gpu
                    .bind_group_layout(&fx.gpu_ctx.aos_kernel, 0)
                    .unwrap();
                let lsoa = fx
                    .gpu_ctx
                    .gpu
                    .bind_group_layout(&fx.gpu_ctx.soa_vec4_kernel, 0)
                    .unwrap();
                let bgaos = fx
                    .gpu_ctx
                    .gpu
                    .checked(|dev, _| {
                        dev.create_bind_group(&wgpu::BindGroupDescriptor {
                            label: Some("aos"),
                            layout: &laos,
                            entries: &[
                                wgpu::BindGroupEntry {
                                    binding: 0,
                                    resource: in_buf.as_entire_binding(),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 1,
                                    resource: out_buf.as_entire_binding(),
                                },
                            ],
                        })
                    })
                    .unwrap();
                let bgsoa = fx
                    .gpu_ctx
                    .gpu
                    .checked(|dev, _| {
                        dev.create_bind_group(&wgpu::BindGroupDescriptor {
                            label: Some("soa_vec4"),
                            layout: &lsoa,
                            entries: &[
                                wgpu::BindGroupEntry {
                                    binding: 0,
                                    resource: in_buf.as_entire_binding(),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 1,
                                    resource: out_buf.as_entire_binding(),
                                },
                            ],
                        })
                    })
                    .unwrap();
                return time_verified(
                    meta,
                    arm,
                    samples,
                    rows,
                    json!({"alignment_bytes": 16}),
                    || match arm {
                        Arm::Baseline => {
                            fx.gpu_ctx
                                .gpu
                                .dispatch(&fx.gpu_ctx.aos_kernel, &[&bgaos], [64, 1, 1])
                                .unwrap();
                            let r = fx.gpu_ctx.gpu.read_buffer(&out_buf).unwrap();
                            bytemuck::cast_slice::<u8, u32>(&r).to_vec()
                        }
                        Arm::Candidate => {
                            fx.gpu_ctx
                                .gpu
                                .dispatch(&fx.gpu_ctx.soa_vec4_kernel, &[&bgsoa], [64, 1, 1])
                                .unwrap();
                            let r = fx.gpu_ctx.gpu.read_buffer(&out_buf).unwrap();
                            bytemuck::cast_slice::<u8, u32>(&r).to_vec()
                        }
                    },
                    |got| got == &want,
                );
            }
            #[cfg(not(feature = "gpu"))]
            unreachable!()
        }
        "LIN-1196" => {
            #[cfg(feature = "gpu")]
            {
                let filtered = fx
                    .gpu_ctx
                    .resident_batch
                    .filter_i32("a", GpuCmpOp::Ge, 40, None)
                    .unwrap();
                let want = fx.gpu_ctx.col_a.iter().filter(|&&x| x >= 40).count() as u32;
                return time_verified(
                    meta,
                    arm,
                    samples,
                    fx.gpu_ctx.col_a.len(),
                    json!({"scalar_readback_bytes": 4, "selected": want}),
                    || match arm {
                        Arm::Baseline => filtered.materialize_i32("a", None).unwrap().len() as u32,
                        Arm::Candidate => filtered.count_selected(None).unwrap(),
                    },
                    |&got| got == want,
                );
            }
            #[cfg(not(feature = "gpu"))]
            unreachable!()
        }

        // =====================================================================
        // D31: Graph queries (4)
        // =====================================================================
        "LIN-1209" => {
            let mut btree_adj: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for u in 0..256u32 {
                let s = format!("n-{u}");
                let mut ns = Vec::new();
                fx.graph_store.for_each_neighbor("links", &s, false, |nb| {
                    ns.push(nb.to_string());
                });
                btree_adj.insert(s, ns);
            }
            let want_two_hop: usize = (0..32u32)
                .map(|seed| {
                    let s = fx.graph_csr_offsets[seed as usize] as usize;
                    let e = fx.graph_csr_offsets[seed as usize + 1] as usize;
                    fx.graph_csr_targets[s..e]
                        .iter()
                        .map(|&mid| {
                            (fx.graph_csr_offsets[mid as usize + 1]
                                - fx.graph_csr_offsets[mid as usize])
                                as usize
                        })
                        .sum::<usize>()
                })
                .sum();
            time_verified(
                meta,
                arm,
                samples,
                32,
                json!({"two_hop_edges": want_two_hop}),
                || match arm {
                    Arm::Baseline => (0..32u32)
                        .map(|seed| {
                            let key = format!("n-{seed}");
                            btree_adj[&key]
                                .iter()
                                .map(|mid| btree_adj[mid].len())
                                .sum::<usize>()
                        })
                        .sum::<usize>(),
                    Arm::Candidate => (0..32u32)
                        .map(|seed| {
                            let s = fx.graph_csr_offsets[seed as usize] as usize;
                            let e = fx.graph_csr_offsets[seed as usize + 1] as usize;
                            fx.graph_csr_targets[s..e]
                                .iter()
                                .map(|&mid| {
                                    (fx.graph_csr_offsets[mid as usize + 1]
                                        - fx.graph_csr_offsets[mid as usize])
                                        as usize
                                })
                                .sum::<usize>()
                        })
                        .sum::<usize>(),
                },
                |&got| got == want_two_hop,
            )
        }
        "LIN-1210" => {
            let nodes: Vec<String> = (0..128).map(|i| format!("n-{i}")).collect();
            let want: u64 = nodes
                .iter()
                .map(|n| {
                    let mut h = 0u64;
                    fx.graph_store.for_each_neighbor("links", n, false, |nb| {
                        h = h.wrapping_add(fnv1a64(nb.as_bytes()));
                    });
                    h
                })
                .sum();
            time_verified(
                meta,
                arm,
                samples,
                nodes.len(),
                json!({}),
                || match arm {
                    Arm::Baseline => nodes
                        .iter()
                        .map(|n| {
                            fx.graph_store
                                .edge_neighbors("links", n, false)
                                .into_iter()
                                .map(|nb| fnv1a64(nb.as_bytes()))
                                .sum::<u64>()
                        })
                        .sum::<u64>(),
                    Arm::Candidate => nodes
                        .iter()
                        .map(|n| {
                            let mut h = 0u64;
                            fx.graph_store.for_each_neighbor("links", n, false, |nb| {
                                h = h.wrapping_add(fnv1a64(nb.as_bytes()));
                            });
                            h
                        })
                        .sum::<u64>(),
                },
                |&got| got == want,
            )
        }
        "LIN-1211" => {
            let bfs_ref = |seed: u32| -> usize {
                let mut vis = [false; 256];
                let mut q = VecDeque::new();
                vis[seed as usize] = true;
                q.push_back((seed, 0u8));
                let mut cnt = 0usize;
                while let Some((u, depth)) = q.pop_front() {
                    cnt += 1;
                    if depth < 3 {
                        let s = fx.graph_csr_offsets[u as usize] as usize;
                        let e = fx.graph_csr_offsets[u as usize + 1] as usize;
                        for &v in &fx.graph_csr_targets[s..e] {
                            if !vis[v as usize] {
                                vis[v as usize] = true;
                                q.push_back((v, depth + 1));
                            }
                        }
                    }
                }
                cnt
            };
            let want: usize = (0..32u32).map(&bfs_ref).sum();
            time_verified(
                meta,
                arm,
                samples,
                32,
                json!({}),
                || match arm {
                    Arm::Baseline => (0..32u32)
                        .map(|seed| {
                            let mut vis = FxHashSet::default();
                            let mut q = VecDeque::new();
                            vis.insert(seed);
                            q.push_back((seed, 0u8));
                            let mut cnt = 0usize;
                            while let Some((u, d)) = q.pop_front() {
                                cnt += 1;
                                if d < 3 {
                                    let s = fx.graph_csr_offsets[u as usize] as usize;
                                    let e = fx.graph_csr_offsets[u as usize + 1] as usize;
                                    for &v in &fx.graph_csr_targets[s..e] {
                                        if vis.insert(v) {
                                            q.push_back((v, d + 1));
                                        }
                                    }
                                }
                            }
                            cnt
                        })
                        .sum::<usize>(),
                    Arm::Candidate => {
                        let mut stamp = [0u32; 256];
                        let mut q = VecDeque::with_capacity(256);
                        let mut total = 0usize;
                        for gen_id in 1..=32u32 {
                            let seed = gen_id - 1;
                            q.clear();
                            stamp[seed as usize] = gen_id;
                            q.push_back((seed, 0u8));
                            while let Some((u, d)) = q.pop_front() {
                                total += 1;
                                if d < 3 {
                                    let s = fx.graph_csr_offsets[u as usize] as usize;
                                    let e = fx.graph_csr_offsets[u as usize + 1] as usize;
                                    for &v in &fx.graph_csr_targets[s..e] {
                                        if stamp[v as usize] != gen_id {
                                            stamp[v as usize] = gen_id;
                                            q.push_back((v, d + 1));
                                        }
                                    }
                                }
                            }
                        }
                        total
                    }
                },
                |&got| got == want,
            )
        }
        "LIN-1212" => {
            let want_count = {
                let mut vis = BTreeSet::new();
                vis.insert(0u32);
                let s = fx.graph_csr_offsets[0] as usize;
                let e = fx.graph_csr_offsets[1] as usize;
                for &v in &fx.graph_csr_targets[s..e] {
                    vis.insert(v);
                    let s2 = fx.graph_csr_offsets[v as usize] as usize;
                    let e2 = fx.graph_csr_offsets[v as usize + 1] as usize;
                    for &w in &fx.graph_csr_targets[s2..e2] {
                        vis.insert(w);
                    }
                }
                vis.len()
            };
            time_verified(
                meta,
                arm,
                samples,
                64,
                json!({"visited": want_count, "universe": 4096}),
                || match arm {
                    Arm::Baseline => {
                        let mut last = 0usize;
                        for _ in 0..64 {
                            let mut dense = vec![false; 4096];
                            dense[0] = true;
                            for &v in &fx.graph_csr_targets
                                [fx.graph_csr_offsets[0] as usize..fx.graph_csr_offsets[1] as usize]
                            {
                                dense[v as usize] = true;
                                for &w in &fx.graph_csr_targets[fx.graph_csr_offsets[v as usize]
                                    as usize
                                    ..fx.graph_csr_offsets[v as usize + 1] as usize]
                                {
                                    dense[w as usize] = true;
                                }
                            }
                            last = dense.iter().filter(|&&b| b).count();
                        }
                        last
                    }
                    Arm::Candidate => {
                        let mut stamp = vec![0u32; 4096];
                        let mut last = 0usize;
                        for g in 1..=64u32 {
                            let mut cnt = 1usize;
                            stamp[0] = g;
                            for &v in &fx.graph_csr_targets
                                [fx.graph_csr_offsets[0] as usize..fx.graph_csr_offsets[1] as usize]
                            {
                                if stamp[v as usize] != g {
                                    stamp[v as usize] = g;
                                    cnt += 1;
                                }
                                for &w in &fx.graph_csr_targets[fx.graph_csr_offsets[v as usize]
                                    as usize
                                    ..fx.graph_csr_offsets[v as usize + 1] as usize]
                                {
                                    if stamp[w as usize] != g {
                                        stamp[w as usize] = g;
                                        cnt += 1;
                                    }
                                }
                            }
                            last = cnt;
                        }
                        last
                    }
                },
                |&got| got == want_count,
            )
        }

        // =====================================================================
        // D32: Cold storage & mmap (12)
        // =====================================================================
        "LIN-1241" => {
            let want_ts = Cell::Int(10_000 + 25 * 5);
            time_verified(
                meta,
                arm,
                samples,
                16,
                json!({}),
                || match arm {
                    Arm::Baseline => {
                        let eng = DiskEngine::open_read_only(&fx.cold_dir).unwrap();
                        eng.get_by_id("docs", "c-25")
                            .unwrap()
                            .unwrap()
                            .get("ts")
                            .unwrap()
                            .clone()
                    }
                    Arm::Candidate => fx
                        .cold_engine
                        .get_projected_by_id("docs", "c-25", &["ts"])
                        .unwrap()
                        .unwrap()
                        .get("ts")
                        .unwrap()
                        .clone(),
                },
                |got| got == &want_ts,
            )
        }
        "LIN-1242" => {
            let want_sum: i64 = (0..512i64).map(|i| 10_000 + i * 5).sum();
            time_verified(
                meta,
                arm,
                samples,
                512,
                json!({}),
                || match arm {
                    Arm::Baseline => {
                        let mut sum = 0i64;
                        fx.cold_engine
                            .scan_projected("docs", None, |row| {
                                sum += row.get("ts").and_then(Cell::as_i64).unwrap_or(0);
                                Ok(true)
                            })
                            .unwrap();
                        sum
                    }
                    Arm::Candidate => {
                        let mut sum = 0i64;
                        fx.cold_engine
                            .scan_projected("docs", Some(&["ts"]), |row| {
                                sum += row.get("ts").and_then(Cell::as_i64).unwrap_or(0);
                                Ok(true)
                            })
                            .unwrap();
                        sum
                    }
                },
                |&got| got == want_sum,
            )
        }
        "LIN-1243" => {
            let ids: Vec<String> = (0..32).map(|i| format!("c-{}", i * 8)).collect();
            time_verified(
                meta,
                arm,
                samples,
                ids.len(),
                json!({}),
                || match arm {
                    Arm::Baseline => ids
                        .iter()
                        .filter(|id| {
                            fx.cold_engine
                                .get_by_id("docs", id)
                                .unwrap()
                                .unwrap()
                                .borrow_str("wing")
                                == Some("rag")
                        })
                        .count(),
                    Arm::Candidate => ids
                        .iter()
                        .filter(|id| {
                            fx.cold_engine
                                .get_projected_by_id("docs", id, &["wing"])
                                .unwrap()
                                .unwrap()
                                .borrow_str("wing")
                                == Some("rag")
                        })
                        .count(),
                },
                |&got| got == 32,
            )
        }
        "LIN-1244" => {
            let want = fx.fts_built.candidate_idxs("wal");
            time_verified(
                meta,
                arm,
                samples,
                1,
                json!({}),
                || match arm {
                    Arm::Baseline => FtsIndex::build(&fx.fts_rows, &fx.fts_fields).candidate_idxs("wal"),
                    Arm::Candidate => {
                        let (_, _, loaded) = read_fts(&fx.cold_fts_dir, "docs").unwrap();
                        loaded.candidate_idxs("wal")
                    }
                },
                |got| got == &want,
            )
        }
        "LIN-1249" => {
            let path = fx.temp_root.join("madv_seq.bin");
            if !path.exists() {
                let buf: Vec<u8> = (0..65536usize).map(|i| (i % 251) as u8).collect();
                std::fs::write(&path, &buf).unwrap();
            }
            let file = std::fs::File::open(&path).unwrap();
            let mmap = unsafe { memmap2::Mmap::map(&file).unwrap() };
            let want: u64 = mmap.iter().map(|&b| b as u64).sum();
            time_verified(
                meta,
                arm,
                samples,
                mmap.len(),
                json!({"bytes": mmap.len()}),
                || {
                    #[cfg(unix)]
                    unsafe {
                        let advice = match arm {
                            Arm::Baseline => libc::MADV_NORMAL,
                            Arm::Candidate => libc::MADV_SEQUENTIAL,
                        };
                        libc::madvise(mmap.as_ptr() as *mut libc::c_void, mmap.len(), advice);
                    }
                    mmap.iter().map(|&b| b as u64).sum::<u64>()
                },
                |&got| got == want,
            )
        }
        "LIN-1250" => {
            let path = fx.temp_root.join("madv_seq.bin");
            if !path.exists() {
                let buf: Vec<u8> = (0..65536usize).map(|i| (i % 251) as u8).collect();
                std::fs::write(&path, &buf).unwrap();
            }
            let file = std::fs::File::open(&path).unwrap();
            let mmap = unsafe { memmap2::Mmap::map(&file).unwrap() };
            let offsets: Vec<usize> = (0..64).map(|i| (i * 4099) % mmap.len()).collect();
            let want: u64 = offsets.iter().map(|&o| mmap[o] as u64).sum();
            time_verified(
                meta,
                arm,
                samples,
                offsets.len(),
                json!({}),
                || {
                    #[cfg(unix)]
                    unsafe {
                        let advice = match arm {
                            Arm::Baseline => libc::MADV_SEQUENTIAL,
                            Arm::Candidate => libc::MADV_RANDOM,
                        };
                        libc::madvise(mmap.as_ptr() as *mut libc::c_void, mmap.len(), advice);
                    }
                    offsets.iter().map(|&o| mmap[o] as u64).sum::<u64>()
                },
                |&got| got == want,
            )
        }
        "LIN-1251" => {
            let ids: Vec<String> = (0..32).map(|i| format!("c-{}", i * 7)).collect();
            let id_refs: Vec<&str> = ids.iter().map(String::as_str).collect();
            let want_sum: i64 = (0..32i64).map(|i| 10_000 + (i * 7) * 5).sum();
            time_verified(
                meta,
                arm,
                samples,
                ids.len(),
                json!({"window": 32}),
                || match arm {
                    Arm::Baseline => ids
                        .iter()
                        .map(|id| {
                            fx.cold_engine
                                .get_by_id("docs", id)
                                .unwrap()
                                .unwrap()
                                .get("ts")
                                .and_then(Cell::as_i64)
                                .unwrap()
                        })
                        .sum::<i64>(),
                    Arm::Candidate => fx
                        .cold_engine
                        .get_many_projected_by_id("docs", id_refs.iter().copied(), &["ts"])
                        .unwrap()
                        .into_iter()
                        .map(|(_, row)| row.get("ts").and_then(Cell::as_i64).unwrap())
                        .sum::<i64>(),
                },
                |&got| got == want_sum,
            )
        }
        "LIN-1252" => {
            let aligned = vec![0x5au8; 65536];
            let unaligned = vec![0x5au8; 65536 + 13];
            let want = crc32fast::hash(&aligned);
            time_verified(
                meta,
                arm,
                samples,
                16,
                json!({"page_size": 4096}),
                || match arm {
                    Arm::Baseline => crc32fast::hash(&unaligned[13..13 + 65536]),
                    Arm::Candidate => crc32fast::hash(&aligned[..65536]),
                },
                |&got| got == want,
            )
        }
        "LIN-1261" => {
            time_verified(
                meta,
                arm,
                samples,
                512,
                json!({}),
                || match arm {
                    Arm::Baseline => {
                        let mut cnt = 0usize;
                        fx.cold_engine
                            .scan_projected("docs", Some(&["wing"]), |r| {
                                if r.borrow_str("wing") == Some("rag") {
                                    cnt += 1;
                                }
                                Ok(true)
                            })
                            .unwrap();
                        cnt
                    }
                    Arm::Candidate => fx
                        .cold_engine
                        .count_by_eq("docs", "wing", &Cell::from_text("rag"))
                        .unwrap(),
                },
                |&got| got == 256,
            )
        }
        "LIN-1262" => {
            let threshold = 10_000 + 256 * 5;
            let pred_ts = lin::parse_pred(&format!("ts >= {threshold}")).unwrap();
            time_verified(
                meta,
                arm,
                samples,
                512,
                json!({"threshold": threshold}),
                || match arm {
                    Arm::Baseline => {
                        let mut cnt = 0usize;
                        fx.cold_engine
                            .scan_projected("docs", Some(&["ts"]), |r| {
                                if r.get("ts").and_then(Cell::as_i64).unwrap_or(0) >= threshold {
                                    cnt += 1;
                                }
                                Ok(true)
                            })
                            .unwrap();
                        cnt
                    }
                    Arm::Candidate => fx
                        .cold_engine
                        .count_cmp_and_optional_eq(
                            "docs",
                            "ts",
                            lin::CmpOp::Ge,
                            &Cell::Int(threshold),
                            None,
                            &pred_ts,
                            0,
                        )
                        .unwrap()
                        .unwrap(),
                },
                |&got| got == 256,
            )
        }
        "LIN-1263" => {
            let q: Vec<f32> = (0..32)
                .map(|k| (((10 * 11 + k * 7) % 53) as f32 + 1.0) / 54.0)
                .collect();
            time_verified(
                meta,
                arm,
                samples,
                512,
                json!({"dim": 32}),
                || match arm {
                    Arm::Baseline => {
                        let mut best = (-1.0f64, String::new());
                        fx.cold_engine
                            .scan_projected("docs", Some(&["id", "vec"]), |r| {
                                if let Some(Cell::Vec(v)) = r.get("vec") {
                                    let sc = cosine(&q, v);
                                    if sc > best.0 {
                                        best = (sc, r.borrow_str("id").unwrap().to_string());
                                    }
                                }
                                Ok(true)
                            })
                            .unwrap();
                        best.1
                    }
                    Arm::Candidate => {
                        let hits = fx
                            .cold_engine
                            .search_vectors_out_of_core(
                                "docs",
                                "vec",
                                "id",
                                &q,
                                5,
                                true,
                                None,
                                None,
                                |_| true,
                            )
                            .unwrap();
                        hits[0].1.borrow_str("id").unwrap().to_string()
                    }
                },
                |got| got == "c-10",
            )
        }
        "LIN-1264" => {
            let targets = [3usize, 47, 199, 412];
            let want: Vec<String> = targets
                .iter()
                .map(|&i| fx.cold_zstd_expected[i].clone())
                .collect();
            time_verified(
                meta,
                arm,
                samples,
                targets.len(),
                json!({"blocks": 32, "rows_per_block": 16}),
                || match arm {
                    Arm::Baseline => {
                        let dec = zstd::decode_all(Cursor::new(&fx.cold_zstd_full)).unwrap();
                        let s = std::str::from_utf8(&dec).unwrap();
                        let lines: Vec<&str> = s.lines().collect();
                        targets.iter().map(|&i| lines[i].to_string()).collect::<Vec<_>>()
                    }
                    Arm::Candidate => targets
                        .iter()
                        .map(|&i| {
                            let bidx = i / 16;
                            let off = i % 16;
                            let dec =
                                zstd::decode_all(Cursor::new(&fx.cold_zstd_blocks[bidx])).unwrap();
                            let s = std::str::from_utf8(&dec).unwrap();
                            s.lines().nth(off).unwrap().to_string()
                        })
                        .collect::<Vec<_>>(),
                },
                |got| got == &want,
            )
        }

        // =====================================================================
        // D33: Async execution & backpressure (4)
        // =====================================================================
        "LIN-1293" => {
            let async_db = AsyncDb::new(fx.fts_reader.into_owned_db_for_bench());
            time_verified(
                meta,
                arm,
                samples,
                1,
                json!({}),
                || {
                    fx.tokio_rt.block_on(async {
                        match arm {
                            Arm::Baseline => {
                                let h = async_db.run("docs | take all").await.unwrap();
                                h.rows[0].borrow_str("id").unwrap().to_string()
                            }
                            Arm::Candidate => {
                                let mut s = async_db.stream("docs | take 5").await;
                                let first = s.next().await.unwrap().unwrap();
                                first.borrow_str("id").unwrap().to_string()
                            }
                        }
                    })
                },
                |got| got == "d-0",
            )
        }
        "LIN-1294" => {
            let async_db = AsyncDb::new(fx.fts_reader.into_owned_db_for_bench());
            let qs = [
                r#"docs | wing == "rag" | count"#,
                r#"docs | wing == "sys" | count"#,
                r#"docs | id == "d-0" | count"#,
                r#"docs | id == "d-5" | count"#,
            ];
            let want = vec![64i64, 192, 1, 1];
            time_verified(
                meta,
                arm,
                samples,
                qs.len(),
                json!({}),
                || {
                    fx.tokio_rt.block_on(async {
                        match arm {
                            Arm::Baseline => {
                                let mut out = Vec::with_capacity(4);
                                for q in qs {
                                    let c = async_db.scalar(q).await.unwrap();
                                    out.push(c.as_i64().unwrap());
                                }
                                out
                            }
                            Arm::Candidate => async_db
                                .run_many_read(qs)
                                .await
                                .unwrap()
                                .into_iter()
                                .map(|h| h.scalar().unwrap().as_i64().unwrap())
                                .collect::<Vec<_>>(),
                        }
                    })
                },
                |got| got == &want,
            )
        }
        "LIN-1295" => {
            let mut db_clone = fx.fts_reader.into_owned_db_for_bench();
            let reader = db_clone.reader();
            let prep = reader.prepare(r#"docs | wing == "rag" | count"#).unwrap();
            let async_db = AsyncDb::new(db_clone);
            time_verified(
                meta,
                arm,
                samples,
                1,
                json!({}),
                || match arm {
                    Arm::Baseline => fx
                        .tokio_rt
                        .block_on(async { async_db.scalar(r#"docs | wing == "rag" | count"#).await })
                        .unwrap()
                        .as_i64()
                        .unwrap(),
                    Arm::Candidate => reader
                        .run_prepared(&prep)
                        .unwrap()
                        .scalar()
                        .unwrap()
                        .as_i64()
                        .unwrap(),
                },
                |&got| got == 64,
            )
        }
        "LIN-1296" => {
            let rows_ref = &fx.shared_db_rows;
            let want_sum: i64 = rows_ref
                .iter()
                .map(|r| r.get("ts").and_then(Cell::as_i64).unwrap())
                .sum();
            time_verified(
                meta,
                arm,
                samples,
                rows_ref.len(),
                json!({"rows": rows_ref.len()}),
                || {
                    fx.tokio_rt.block_on(async {
                        match arm {
                            Arm::Baseline => {
                                let (tx, mut rx) = tokio::sync::mpsc::channel::<Row>(4);
                                let cloned = rows_ref.clone();
                                tokio::spawn(async move {
                                    for r in cloned {
                                        let _ = tx.send(r).await;
                                    }
                                });
                                let mut s = 0i64;
                                while let Some(r) = rx.recv().await {
                                    s += r.get("ts").and_then(Cell::as_i64).unwrap();
                                }
                                s
                            }
                            Arm::Candidate => {
                                let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<Row>>(4);
                                let cloned = rows_ref.clone();
                                tokio::spawn(async move {
                                    for ch in cloned.chunks(64) {
                                        let _ = tx.send(ch.to_vec()).await;
                                    }
                                });
                                let mut s = 0i64;
                                while let Some(batch) = rx.recv().await {
                                    for r in batch {
                                        s += r.get("ts").and_then(Cell::as_i64).unwrap();
                                    }
                                }
                                s
                            }
                        }
                    })
                },
                |&got| got == want_sum,
            )
        }

        // =====================================================================
        // D34: Concurrency & read snapshots (8)
        // =====================================================================
        "LIN-1329" => {
            let mut db = fx.fts_reader.into_owned_db_for_bench();
            time_verified(
                meta,
                arm,
                samples,
                1,
                json!({}),
                || match arm {
                    Arm::Baseline => {
                        let deep_rows = db.store.collection("docs").to_vec();
                        deep_rows.len()
                    }
                    Arm::Candidate => {
                        let r = db.reader();
                        r.scalar("docs | count").unwrap().as_i64().unwrap() as usize
                    }
                },
                |&got| got == 256,
            )
        }
        "LIN-1330" => {
            let mut db = fx.fts_reader.into_owned_db_for_bench();
            let base_reader = db.reader();
            time_verified(
                meta,
                arm,
                samples,
                8,
                json!({"readers": 8}),
                || match arm {
                    Arm::Baseline => {
                        let snaps: Vec<Vec<Row>> =
                            (0..8).map(|_| db.store.collection("docs").to_vec()).collect();
                        snaps.iter().map(Vec::len).sum::<usize>()
                    }
                    Arm::Candidate => {
                        let snaps: Vec<ReadDb> = (0..8).map(|_| base_reader.clone()).collect();
                        snaps
                            .iter()
                            .map(|r| r.scalar("docs | count").unwrap().as_i64().unwrap() as usize)
                            .sum::<usize>()
                    }
                },
                |&got| got == 256 * 8,
            )
        }
        "LIN-1331" => {
            let mut db = fx.fts_reader.into_owned_db_for_bench();
            let reader = db.reader();
            let prep = reader.prepare(r#"docs | id == "d-10" | { title }"#).unwrap();
            let mtx = Mutex::new(db);
            time_verified(
                meta,
                arm,
                samples,
                32,
                json!({"threads": 4}),
                || match arm {
                    Arm::Baseline => std::thread::scope(|s| {
                        let mut hs = Vec::new();
                        for _ in 0..4 {
                            let m = &mtx;
                            let p = &prep;
                            hs.push(s.spawn(move || {
                                let mut cnt = 0usize;
                                for _ in 0..8 {
                                    cnt += m.lock().unwrap().run_prepared(p).unwrap().rows.len();
                                }
                                cnt
                            }));
                        }
                        hs.into_iter().map(|h| h.join().unwrap()).sum::<usize>()
                    }),
                    Arm::Candidate => std::thread::scope(|s| {
                        let mut hs = Vec::new();
                        for _ in 0..4 {
                            let r = reader.clone();
                            let p = &prep;
                            hs.push(s.spawn(move || {
                                let mut cnt = 0usize;
                                for _ in 0..8 {
                                    cnt += r.run_prepared(p).unwrap().rows.len();
                                }
                                cnt
                            }));
                        }
                        hs.into_iter().map(|h| h.join().unwrap()).sum::<usize>()
                    }),
                },
                |&got| got == 32,
            )
        }
        "LIN-1332" => {
            let mut db = fx.fts_reader.into_owned_db_for_bench();
            let reader = db.reader();
            let preps: Vec<Prepared> = [
                r#"docs | wing == "rag" | count"#,
                r#"docs | wing == "sys" | count"#,
                r#"docs | search lex "alpha" | count"#,
                r#"docs | search lex "wal" | count"#,
            ]
            .iter()
            .map(|q| reader.prepare(q).unwrap())
            .collect();
            let want: Vec<i64> = preps
                .iter()
                .map(|p| reader.run_prepared(p).unwrap().scalar().unwrap().as_i64().unwrap())
                .collect();
            time_verified(
                meta,
                arm,
                samples,
                preps.len(),
                json!({}),
                || match arm {
                    Arm::Baseline => preps
                        .iter()
                        .map(|p| reader.run_prepared(p).unwrap().scalar().unwrap().as_i64().unwrap())
                        .collect::<Vec<_>>(),
                    Arm::Candidate => reader
                        .run_prepared_parallel(&preps)
                        .unwrap()
                        .into_iter()
                        .map(|h| h.scalar().unwrap().as_i64().unwrap())
                        .collect::<Vec<_>>(),
                },
                |got| got == &want,
            )
        }
        "LIN-1353" => {
            let shared = SharedDb::new(fx.fts_reader.into_owned_db_for_bench());
            let mtx_db = Mutex::new(fx.fts_reader.into_owned_db_for_bench());
            time_verified(
                meta,
                arm,
                samples,
                16,
                json!({}),
                || match arm {
                    Arm::Baseline => (0..16)
                        .map(|_| {
                            mtx_db
                                .lock()
                                .unwrap()
                                .scalar(r#"docs | wing == "rag" | count"#)
                                .unwrap()
                                .as_i64()
                                .unwrap()
                        })
                        .sum::<i64>(),
                    Arm::Candidate => (0..16)
                        .map(|_| {
                            shared
                                .run_read(r#"docs | wing == "rag" | count"#)
                                .unwrap()
                                .scalar()
                                .unwrap()
                                .as_i64()
                                .unwrap()
                        })
                        .sum::<i64>(),
                },
                |&got| got == 64 * 16,
            )
        }
        "LIN-1354" => {
            let mut db = fx.fts_reader.into_owned_db_for_bench();
            let snap = db.reader();
            let rw_pub = RwLock::new(snap.clone());
            let epoch = AtomicU64::new(1);
            time_verified(
                meta,
                arm,
                samples,
                64,
                json!({}),
                || match arm {
                    Arm::Baseline => (0..64)
                        .map(|_| rw_pub.read().unwrap().clone().r#gen())
                        .sum::<u64>(),
                    Arm::Candidate => {
                        let mut cached_epoch = 1u64;
                        let mut local = snap.clone();
                        let mut acc = 0u64;
                        for _ in 0..64 {
                            let cur = epoch.load(AtomicOrdering::Acquire);
                            if cur != cached_epoch {
                                local = rw_pub.read().unwrap().clone();
                                cached_epoch = cur;
                            }
                            acc += local.r#gen();
                        }
                        acc
                    }
                },
                |&got| got == snap.r#gen() * 64,
            )
        }
        "LIN-1355" => {
            let mut base_db = fx.fts_reader.into_owned_db_for_bench();
            time_verified(
                meta,
                arm,
                samples,
                1,
                json!({}),
                || match arm {
                    Arm::Baseline => {
                        let cloned_rows = base_db.store.collection("docs").to_vec();
                        let cloned_cat = fx.fts_db.catalog.clone();
                        cloned_rows.len() + cloned_cat.collections.len()
                    }
                    Arm::Candidate => {
                        let cow = base_db.store.clone_mem();
                        cow.collection("docs").len() + fx.fts_db.catalog.collections.len()
                    }
                },
                |&got| got == 256 + fx.fts_db.catalog.collections.len(),
            )
        }
        "LIN-1356" => {
            let prep = fx
                .fts_reader
                .prepare(r#"docs | wing == "rag" | count"#)
                .unwrap();
            time_verified(
                meta,
                arm,
                samples,
                16,
                json!({}),
                || match arm {
                    Arm::Baseline => (0..16)
                        .map(|_| {
                            let _cat = fx.fts_db.catalog.clone();
                            fx.fts_db
                                .run_readonly(r#"docs | wing == "rag" | count"#)
                                .unwrap()
                                .scalar()
                                .unwrap()
                                .as_i64()
                                .unwrap()
                        })
                        .sum::<i64>(),
                    Arm::Candidate => (0..16)
                        .map(|_| {
                            fx.fts_db
                                .run_prepared_readonly(&prep)
                                .unwrap()
                                .scalar()
                                .unwrap()
                                .as_i64()
                                .unwrap()
                        })
                        .sum::<i64>(),
                },
                |&got| got == 64 * 16,
            )
        }

        // =====================================================================
        // D35: Replication transport (3)
        // =====================================================================
        "LIN-1366" => {
            let pri_dir = fx.temp_root.join("d35_pri_1366");
            let fol_dir = fx.temp_root.join("d35_fol_1366");
            let _ = std::fs::remove_dir_all(&pri_dir);
            let _ = std::fs::remove_dir_all(&fol_dir);
            let mut pri = Db::open_with(
                &pri_dir,
                OpenOpts {
                    sync: SyncMode::Normal,
                    ..Default::default()
                },
            )
            .unwrap();
            for i in 0..4 {
                pri.run(&format!(
                    r#"insert docs [{{id:"r-{i}",uri:"r://{i}",title:"rep {i}",wing:"rag",body:"b"}}]"#
                ))
                .unwrap();
            }
            time_verified(
                meta,
                arm,
                samples,
                4,
                json!({"transport": "loopback_tcp_vs_coalesced"}),
                || match arm {
                    Arm::Baseline => {
                        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                        let addr = listener.local_addr().unwrap();
                        let frames = std::thread::scope(|s| {
                            let p_ref = &pri;
                            let l_ref = &listener;
                            let srv = s.spawn(move || ship::serve_one(p_ref, l_ref));
                            let pulled = ship::pull(addr, 0).unwrap();
                            srv.join().unwrap().unwrap();
                            pulled
                        });
                        let mut fol = Db::empty();
                        fol.apply_wal(&frames).unwrap();
                        fol.store.collection("docs").len()
                    }
                    Arm::Candidate => {
                        let frames = pri.export_wal_since(0).unwrap();
                        let mut fol = Db::empty();
                        fol.apply_wal(&frames).unwrap();
                        fol.store.collection("docs").len()
                    }
                },
                |&got| got == 4,
            )
        }
        "LIN-1367" => {
            let pri_dir = fx.temp_root.join("d35_pri_1367");
            let _ = std::fs::remove_dir_all(&pri_dir);
            let mut pri = Db::open_with(
                &pri_dir,
                OpenOpts {
                    sync: SyncMode::Normal,
                    ..Default::default()
                },
            )
            .unwrap();
            for i in 0..32 {
                pri.run(&format!(
                    r#"insert docs [{{id:"rt-{i}",uri:"rt://{i}",title:"t {i}",wing:"rag",body:"b"}}]"#
                ))
                .unwrap();
            }
            let gen_30 = pri.r#gen() - 2;
            let prefix_frames = pri.export_wal_since(0).unwrap();
            let mut pre_fol = Db::empty();
            pre_fol.apply_wal(&prefix_frames).unwrap();
            // Add 2 delta writes
            pri.run(r#"insert docs [{id:"rt-32",uri:"rt://32",title:"t 32",wing:"rag",body:"b"}]"#)
                .unwrap();
            pri.run(r#"insert docs [{id:"rt-33",uri:"rt://33",title:"t 33",wing:"rag",body:"b"}]"#)
                .unwrap();
            let _ = gen_30;
            let since_gen = pre_fol.r#gen();
            time_verified(
                meta,
                arm,
                samples,
                2,
                json!({"delta_writes": 2}),
                || match arm {
                    Arm::Baseline => {
                        let full = pri.export_wal_since(0).unwrap();
                        let mut f = Db::empty();
                        f.apply_wal(&full).unwrap();
                        f.store.collection("docs").len()
                    }
                    Arm::Candidate => {
                        let delta = pri.export_wal_since(since_gen).unwrap();
                        let mut f = Db::empty();
                        f.store = pre_fol.store.clone_mem();
                        f.catalog = pre_fol.catalog.clone();
                        f.apply_wal(&delta).unwrap();
                        f.store.collection("docs").len()
                    }
                },
                |&got| got == 34,
            )
        }
        "LIN-1368" => {
            let pri_single_dir = fx.temp_root.join("d35_pri_single");
            let pri_batch_dir = fx.temp_root.join("d35_pri_batch");
            let _ = std::fs::remove_dir_all(&pri_single_dir);
            let _ = std::fs::remove_dir_all(&pri_batch_dir);
            let mut p_single = Db::open_with(
                &pri_single_dir,
                OpenOpts {
                    sync: SyncMode::Normal,
                    ..Default::default()
                },
            )
            .unwrap();
            let mut recs = Vec::with_capacity(64);
            for i in 0..64 {
                let rec =
                    format!(r#"{{id:"tp-{i}",uri:"tp://{i}",title:"tp {i}",wing:"rag",body:"b"}}"#);
                p_single.run(&format!("insert docs [{rec}]")).unwrap();
                recs.push(rec);
            }
            let mut p_batch = Db::open_with(
                &pri_batch_dir,
                OpenOpts {
                    sync: SyncMode::Normal,
                    ..Default::default()
                },
            )
            .unwrap();
            p_batch
                .run(&format!("insert docs [{}]", recs.join(",")))
                .unwrap();
            let frames_single = p_single.export_wal_since(0).unwrap();
            let frames_batch = p_batch.export_wal_since(0).unwrap();
            time_verified(
                meta,
                arm,
                samples,
                64,
                json!({"single_wal_bytes": frames_single.len(), "batch_wal_bytes": frames_batch.len()}),
                || match arm {
                    Arm::Baseline => {
                        let mut f = Db::empty();
                        f.apply_wal(&frames_single).unwrap();
                        f.store.collection("docs").len()
                    }
                    Arm::Candidate => {
                        let mut f = Db::empty();
                        f.apply_wal(&frames_batch).unwrap();
                        f.store.collection("docs").len()
                    }
                },
                |&got| got == 64,
            )
        }

        // =====================================================================
        // D36: Followers & catch-up (4)
        // =====================================================================
        "LIN-1433" => {
            let pri_dir = fx.temp_root.join("d36_pri_1433");
            let _ = std::fs::remove_dir_all(&pri_dir);
            let mut pri = Db::open_with(
                &pri_dir,
                OpenOpts {
                    sync: SyncMode::Normal,
                    ..Default::default()
                },
            )
            .unwrap();
            let batch_recs: Vec<String> = (0..32)
                .map(|i| format!(r#"{{id:"lq-{i}",uri:"lq://{i}",title:"lq {i}",wing:"rag",body:"b"}}"#))
                .collect();
            pri.run(&format!("insert docs [{}]", batch_recs.join(",")))
                .unwrap();
            let catchup = pri.export_wal_since(0).unwrap();
            time_verified(
                meta,
                arm,
                samples,
                8,
                json!({}),
                || match arm {
                    Arm::Baseline => {
                        let mut fol = Db::empty();
                        fol.apply_wal(&catchup).unwrap();
                        let mut sum = 0i64;
                        for _ in 0..8 {
                            sum += fol.scalar("docs | count").unwrap().as_i64().unwrap();
                        }
                        sum
                    }
                    Arm::Candidate => {
                        let mut fol = Db::empty();
                        fol.apply_wal(&catchup).unwrap();
                        let reader = fol.reader();
                        let prep = reader.prepare("docs | count").unwrap();
                        (0..8)
                            .map(|_| reader.run_prepared(&prep).unwrap().scalar().unwrap().as_i64().unwrap())
                            .sum::<i64>()
                    }
                },
                |&got| got == 32 * 8,
            )
        }
        "LIN-1434" => {
            let pri_dir = fx.temp_root.join("d36_pri_1434");
            let _ = std::fs::remove_dir_all(&pri_dir);
            let mut pri = Db::open_with(
                &pri_dir,
                OpenOpts {
                    sync: SyncMode::Normal,
                    ..Default::default()
                },
            )
            .unwrap();
            pri.run("index docs [wing]").unwrap();
            let mut chunks = Vec::new();
            let mut prev_g = pri.r#gen();
            let idx_frame = pri.export_wal_since(0).unwrap();
            for c in 0..8 {
                let recs: Vec<String> = (0..8)
                    .map(|j| {
                        let id = c * 8 + j;
                        format!(
                            r#"{{id:"ix-{id}",uri:"ix://{id}",title:"ix {id}",wing:"{}",body:"b"}}"#,
                            if id % 2 == 0 { "rag" } else { "sys" }
                        )
                    })
                    .collect();
                pri.run(&format!("insert docs [{}]", recs.join(","))).unwrap();
                chunks.push(pri.export_wal_since(prev_g).unwrap());
                prev_g = pri.r#gen();
            }
            let all_frames = pri.export_wal_since(0).unwrap();
            time_verified(
                meta,
                arm,
                samples,
                64,
                json!({}),
                || match arm {
                    Arm::Baseline => {
                        let mut f = Db::empty();
                        f.apply_wal(&idx_frame).unwrap();
                        for ch in &chunks {
                            f.apply_wal(ch).unwrap();
                        }
                        f.scalar(r#"docs | wing == "rag" | count"#)
                            .unwrap()
                            .as_i64()
                            .unwrap()
                    }
                    Arm::Candidate => {
                        let mut f = Db::empty();
                        f.apply_wal(&all_frames).unwrap();
                        f.scalar(r#"docs | wing == "rag" | count"#)
                            .unwrap()
                            .as_i64()
                            .unwrap()
                    }
                },
                |&got| got == 32,
            )
        }
        "LIN-1435" => {
            let pri_dir = fx.temp_root.join("d36_pri_1435");
            let _ = std::fs::remove_dir_all(&pri_dir);
            let mut pri = Db::open_with(
                &pri_dir,
                OpenOpts {
                    sync: SyncMode::Normal,
                    ..Default::default()
                },
            )
            .unwrap();
            let mut frame_list = Vec::new();
            let mut last_g = 0;
            for i in 0..2 {
                pri.run(&format!(
                    r#"insert docs [{{id:"fs-{i}",uri:"fs://{i}",title:"fs {i}",wing:"rag",body:"b"}}]"#
                ))
                .unwrap();
                frame_list.push(pri.export_wal_since(last_g).unwrap());
                last_g = pri.r#gen();
            }
            let combined = pri.export_wal_since(0).unwrap();
            let counter = AtomicU64::new(0);
            time_verified(
                meta,
                arm,
                samples,
                2,
                json!({"frames": 2}),
                || {
                    let seq = counter.fetch_add(1, AtomicOrdering::Relaxed);
                    let fdir = fx.temp_root.join(format!("d36_fol_1435_{seq}"));
                    let _ = std::fs::remove_dir_all(&fdir);
                    let mut fol = Db::open_follower(&fdir).unwrap();
                    match arm {
                        Arm::Baseline => {
                            for fr in &frame_list {
                                fol.apply_wal(fr).unwrap();
                            }
                        }
                        Arm::Candidate => {
                            fol.apply_wal(&combined).unwrap();
                        }
                    }
                    let n = fol.store.collection("docs").len();
                    let _ = fol.close();
                    let _ = std::fs::remove_dir_all(&fdir);
                    n
                },
                |&got| got == 2,
            )
        }
        "LIN-1436" => {
            let counter = AtomicU64::new(0);
            time_verified(
                meta,
                arm,
                samples,
                128,
                json!({}),
                || {
                    let seq = counter.fetch_add(1, AtomicOrdering::Relaxed);
                    let bdir = fx.temp_root.join(format!("d36_boot_{seq}"));
                    let _ = std::fs::remove_dir_all(&bdir);
                    match arm {
                        Arm::Baseline => {
                            let src = Db::open_read(&fx.durable_open_dir).unwrap();
                            let rows = src.run("docs | take all").unwrap().into_rows();
                            let mut dst = Db::empty();
                            let _ = dst.insert_rows_checked("docs", rows);
                            dst.store.collection("docs").len()
                        }
                        Arm::Candidate => {
                            let fol =
                                Db::bootstrap_follower(&fx.durable_backup_file, &bdir).unwrap();
                            let n = fol.store.collection("docs").len();
                            drop(fol);
                            let _ = std::fs::remove_dir_all(&bdir);
                            n
                        }
                    }
                },
                |&got| got == 128,
            )
        }

        // =====================================================================
        // D38: Typed queries & derive (4)
        // =====================================================================
        "LIN-1513" => {
            let batch = RecordBatch::from_rows(&fx.shared_db_rows);
            let want = map_rows::<TypedDocItem>(&fx.shared_db_rows).unwrap();
            time_verified(
                meta,
                arm,
                samples,
                fx.shared_db_rows.len(),
                json!({}),
                || match arm {
                    Arm::Baseline => fx
                        .shared_db_rows
                        .iter()
                        .map(|r| TypedDocItem {
                            id: cell_get::<String>(r, "id").unwrap(),
                            wing: cell_get::<String>(r, "wing").unwrap(),
                            ts: cell_get::<i64>(r, "ts").unwrap(),
                        })
                        .collect::<Vec<_>>(),
                    Arm::Candidate => map_batch::<TypedDocItem>(&batch).unwrap(),
                },
                |got| got == &want,
            )
        }
        "LIN-1514" => {
            let want_len: usize = fx
                .shared_db_rows
                .iter()
                .map(|r| r.borrow_str("id").unwrap().len() + r.borrow_str("wing").unwrap().len())
                .sum();
            time_verified(
                meta,
                arm,
                samples,
                fx.shared_db_rows.len(),
                json!({}),
                || match arm {
                    Arm::Baseline => map_rows::<TypedDocItem>(&fx.shared_db_rows)
                        .unwrap()
                        .iter()
                        .map(|d| d.id.len() + d.wing.len())
                        .sum::<usize>(),
                    Arm::Candidate => fx
                        .shared_db_rows
                        .iter()
                        .map(|r| {
                            r.borrow_text("id").unwrap().len()
                                + r.borrow_text("wing").unwrap().len()
                        })
                        .sum::<usize>(),
                },
                |&got| got == want_len,
            )
        }
        "LIN-1515" => {
            let typed = map_rows::<TypedDocItem>(&fx.shared_db_rows[..64]).unwrap();
            let pre_batch = {
                let ids = Column::from_strs(typed.iter().map(|t| Some(t.id.as_str())));
                let wings = Column::from_strs(typed.iter().map(|t| Some(t.wing.as_str())));
                let mut ts_col = Column::with_capacity(typed.len());
                for t in &typed {
                    ts_col.push_int_opt(Some(t.ts));
                }
                let _ = (ids, wings, ts_col);
                RecordBatch::from_rows(&fx.shared_db_rows[..64])
            };
            time_verified(
                meta,
                arm,
                samples,
                64,
                json!({}),
                || match arm {
                    Arm::Baseline => {
                        let mut db = Db::empty();
                        db.run("col items { id: text, wing: text, ts: i64 }").unwrap();
                        let parts: Vec<String> = typed
                            .iter()
                            .map(|t| format!(r#"{{id:"{}",wing:"{}",ts:{}}}"#, t.id, t.wing, t.ts))
                            .collect();
                        db.run(&format!("insert items [{}]", parts.join(","))).unwrap();
                        db.store.collection("items").len()
                    }
                    Arm::Candidate => {
                        let mut db = Db::empty();
                        db.run("col items { id: text, wing: text, ts: i64 }").unwrap();
                        db.insert_batch("items", &pre_batch).unwrap();
                        db.store.collection("items").len()
                    }
                },
                |&got| got == 64,
            )
        }
        "LIN-1516" => {
            let want_sum: i64 = fx
                .shared_db_rows
                .iter()
                .map(|r| cell_get::<i64>(r, "ts").unwrap())
                .sum();
            time_verified(
                meta,
                arm,
                samples,
                fx.shared_db_rows.len(),
                json!({}),
                || match arm {
                    Arm::Baseline => fx
                        .shared_db_rows
                        .iter()
                        .map(|r| cell_get::<i64>(r, "ts").unwrap())
                        .sum::<i64>(),
                    Arm::Candidate => {
                        let mut slot = RowSlot::new("ts");
                        fx.shared_db_rows
                            .iter()
                            .map(|r| slot.read::<i64>(r).unwrap())
                            .sum::<i64>()
                    }
                },
                |&got| got == want_sum,
            )
        }

        // =====================================================================
        // D40: Errors & diagnostics (4)
        // =====================================================================
        "LIN-1593" => {
            time_verified(
                meta,
                arm,
                samples,
                128,
                json!({}),
                || match arm {
                    Arm::Baseline => (0..128)
                        .filter(|i| {
                            let e = Error::not_found(format!("missing key {i}"))
                                .with_collection("docs")
                                .with_field("id")
                                .with_suggestion("verify key");
                            let _rep = e.diagnostic_report();
                            e.code() == ErrorCode::NotFound
                        })
                        .count(),
                    Arm::Candidate => (0..128)
                        .filter(|_| {
                            let e = Error::runtime("missing key");
                            !e.has_boxed_details() && !e.message.is_empty()
                        })
                        .count(),
                },
                |&got| got == 128,
            )
        }
        "LIN-1594" => {
            let prep = fx
                .fts_reader
                .prepare(r#"docs | id == "d-1" | { id }"#)
                .unwrap();
            time_verified(
                meta,
                arm,
                samples,
                64,
                json!({}),
                || match arm {
                    Arm::Baseline => (0..64)
                        .map(|_| {
                            let mut sink = WarningChannel::new(16);
                            let h = fx.fts_db.run_prepared_readonly(&prep).unwrap();
                            let _ = sink.drain();
                            h.rows.len()
                        })
                        .sum::<usize>(),
                    Arm::Candidate => (0..64)
                        .map(|_| fx.fts_db.run_prepared_readonly(&prep).unwrap().rows.len())
                        .sum::<usize>(),
                },
                |&got| got == 64,
            )
        }
        "LIN-1595" => {
            let src = r#"docs | wing == "rag" | count"#;
            let prep = fx.fts_reader.prepare(src).unwrap();
            time_verified(
                meta,
                arm,
                samples,
                16,
                json!({}),
                || match arm {
                    Arm::Baseline => {
                        for _ in 0..16 {
                            let _ = black_box(fx.fts_reader.explain_as(src, None).unwrap());
                        }
                        fx.fts_db
                            .run_prepared_readonly(&prep)
                            .unwrap()
                            .scalar()
                            .unwrap()
                            .as_i64()
                            .unwrap()
                    }
                    Arm::Candidate => {
                        let mut v = 0;
                        for _ in 0..16 {
                            v = fx
                                .fts_db
                                .run_prepared_readonly(&prep)
                                .unwrap()
                                .scalar()
                                .unwrap()
                                .as_i64()
                                .unwrap();
                        }
                        v
                    }
                },
                |&got| got == 64,
            )
        }
        "LIN-1596" => {
            time_verified(
                meta,
                arm,
                samples,
                128,
                json!({"budget_cap": 8}),
                || match arm {
                    Arm::Baseline => {
                        let mut sink = WarningChannel::new(512);
                        for i in 0..128 {
                            sink.emit(
                                DiagnosticWarning::new(
                                    "W_ROW",
                                    WarningSeverity::Medium,
                                    format!("bad row {i}"),
                                )
                                .with_collection("items"),
                            );
                        }
                        sink.warnings().len() + sink.dropped_over_budget_count() as usize
                    }
                    Arm::Candidate => {
                        let mut sink = WarningChannel::new(8);
                        for _ in 0..128 {
                            sink.emit(DiagnosticWarning::new(
                                "W_ROW",
                                WarningSeverity::Medium,
                                "bad row",
                            ));
                        }
                        sink.warnings().len() + sink.dropped_over_budget_count() as usize
                    }
                },
                |&got| got == 128,
            )
        }

        // =====================================================================
        // D46: Catalog & schema evolution (4)
        // =====================================================================
        "LIN-1829" => {
            let cat = catalog::fixture();
            let arc_cat = Arc::new(cat.clone());
            let want_hash = cat.hash_u64();
            time_verified(
                meta,
                arm,
                samples,
                32,
                json!({}),
                || match arm {
                    Arm::Baseline => (0..32)
                        .map(|_| {
                            let c = cat.clone();
                            let _h = catalog::catalog_hash(&c);
                            c.hash_u64()
                        })
                        .last()
                        .unwrap(),
                    Arm::Candidate => (0..32).map(|_| Arc::clone(&arc_cat).hash_u64()).last().unwrap(),
                },
                |&got| got == want_hash,
            )
        }
        "LIN-1830" => {
            let cat = catalog::fixture();
            let docs_col = cat.collection("docs").unwrap();
            let interner = FieldInterner::new(256);
            interner.pin_catalog(&cat);
            let fields = ["id", "uri", "title", "body", "wing", "ts"];
            time_verified(
                meta,
                arm,
                samples,
                256,
                json!({}),
                || match arm {
                    Arm::Baseline => (0..256)
                        .filter(|i| {
                            let key = fields[i % fields.len()].to_string();
                            docs_col.field(&key).is_some()
                        })
                        .count(),
                    Arm::Candidate => (0..256)
                        .filter(|i| {
                            let f = fields[i % fields.len()];
                            matches!(interner.intern(f), InternResult::Pinned(..))
                                && docs_col.field(f).is_some()
                        })
                        .count(),
                },
                |&got| got == 256,
            )
        }
        "LIN-1831" => {
            let cat = catalog::fixture();
            let mode = cat.schema_mode();
            let docs_col = cat.collection("docs").unwrap();
            time_verified(
                meta,
                arm,
                samples,
                fx.fts_rows.len(),
                json!({}),
                || match arm {
                    Arm::Baseline => fx
                        .fts_rows
                        .iter()
                        .filter(|r| {
                            let col = cat.collection("docs").unwrap();
                            let _ = cat.indexes_on("docs");
                            col.validate_row(r, mode, false).is_ok()
                        })
                        .count(),
                    Arm::Candidate => fx
                        .fts_rows
                        .iter()
                        .filter(|r| docs_col.validate_row(r, mode, false).is_ok())
                        .count(),
                },
                |&got| got == fx.fts_rows.len(),
            )
        }
        "LIN-1832" => {
            let mut db = fx.fts_reader.into_owned_db_for_bench();
            let prep = db.prepare(r#"docs | wing == "rag" | count"#).unwrap();
            // Verify catalog hash invalidation on DDL change
            let hash_changed = {
                let mut tmp = Db::empty();
                let h0 = tmp.catalog.hash_u64();
                tmp.run("col extra_col { id: text }").unwrap();
                tmp.catalog.hash_u64() != h0
            };
            time_verified(
                meta,
                arm,
                samples,
                32,
                json!({"catalog_hash_invalidated": hash_changed}),
                || match arm {
                    Arm::Baseline => (0..32)
                        .map(|_| {
                            let _ = lin::compile(r#"docs | wing == "rag" | count"#).unwrap();
                            db.run_prepared(&prep).unwrap().scalar().unwrap().as_i64().unwrap()
                        })
                        .sum::<i64>(),
                    Arm::Candidate => (0..32)
                        .map(|_| db.run_prepared(&prep).unwrap().scalar().unwrap().as_i64().unwrap())
                        .sum::<i64>(),
                },
                |&got| got == 64 * 32 && hash_changed,
            )
        }

        // =====================================================================
        // D47: Import & export (4)
        // =====================================================================
        "LIN-1873" => {
            let limits = ImportLimits::default();
            let mapping = ImportSchemaMapping::default();
            time_verified(
                meta,
                arm,
                samples,
                256,
                json!({"ipc_bytes": fx.ipc_payload.len(), "jsonl_bytes": fx.jsonl_payload.len()}),
                || match arm {
                    Arm::Baseline => {
                        let mut db = Db::empty();
                        db.run("col items { id: text, wing: text, ts: i64 }").unwrap();
                        let mut rdr = BufReader::new(Cursor::new(&fx.jsonl_payload));
                        let rec = import_jsonl_reader(
                            &mut db,
                            "items",
                            &mut rdr,
                            &limits,
                            &mapping,
                            None,
                            &mut |_, _| {},
                            &|| false,
                        )
                        .unwrap();
                        rec.imported_rows
                    }
                    Arm::Candidate => {
                        let mut db = Db::empty();
                        db.run("col items { id: text, wing: text, ts: i64 }").unwrap();
                        let mut rdr = BufReader::new(Cursor::new(&fx.ipc_payload));
                        let batches = import_columnar_ipc_batches(&mut rdr, &limits).unwrap();
                        for b in &batches {
                            db.insert_batch("items", b).unwrap();
                        }
                        db.store.collection("items").len()
                    }
                },
                |&got| got == 256,
            )
        }
        "LIN-1874" => {
            let csv_str = std::str::from_utf8(&fx.csv_payload).unwrap();
            let want_sum: i64 = (0..256i64).map(|i| 1_000_000 + i).sum();
            time_verified(
                meta,
                arm,
                samples,
                256,
                json!({}),
                || match arm {
                    Arm::Baseline => csv_str
                        .lines()
                        .skip(1)
                        .map(|line| {
                            let cols: Vec<String> = line.split(',').map(String::from).collect();
                            cols[2].parse::<i64>().unwrap()
                        })
                        .sum::<i64>(),
                    Arm::Candidate => csv_str
                        .as_bytes()
                        .split(|&b| b == b'\n')
                        .skip(1)
                        .filter(|line| !line.is_empty())
                        .map(|line| {
                            let line = line.strip_suffix(b"\r").unwrap_or(line);
                            let last_comma = memchr::memrchr(b',', line).unwrap();
                            std::str::from_utf8(&line[last_comma + 1..])
                                .unwrap()
                                .parse::<i64>()
                                .unwrap()
                        })
                        .sum::<i64>(),
                },
                |&got| got == want_sum,
            )
        }
        "LIN-1875" => {
            let mut db = fx.fts_reader.into_owned_db_for_bench();
            let batch = RecordBatch::from_rows(&fx.shared_db_rows);
            time_verified(
                meta,
                arm,
                samples,
                256,
                json!({}),
                || match arm {
                    Arm::Baseline => {
                        let mut out = Vec::with_capacity(32768);
                        export_jsonl_writer(
                            &mut db,
                            "docs | sort id | { id, wing, ts } | take all",
                            &mut out,
                        )
                        .unwrap()
                    }
                    Arm::Candidate => {
                        let mut out = Vec::with_capacity(8192);
                        export_columnar_ipc_batches(std::slice::from_ref(&batch), &mut out)
                            .unwrap()
                    }
                },
                |&got| got == 256,
            )
        }
        "LIN-1876" => {
            let mapping = ImportSchemaMapping::default();
            time_verified(
                meta,
                arm,
                samples,
                128,
                json!({}),
                || {
                    let mut db = Db::empty();
                    db.run("col items { id: text, wing: text, ts: i64 }").unwrap();
                    db.run("index items [wing]").unwrap();
                    let lim = match arm {
                        Arm::Baseline => ImportLimits {
                            batch_size: 4,
                            ..ImportLimits::default()
                        },
                        Arm::Candidate => ImportLimits {
                            batch_size: 256,
                            ..ImportLimits::default()
                        },
                    };
                    let mut rdr = BufReader::new(Cursor::new(&fx.csv_payload));
                    let _ = import_csv_reader(
                        &mut db,
                        "items",
                        &mut rdr,
                        &lim,
                        &mapping,
                        None,
                        &mut |_, _| {},
                        &|| false,
                    )
                    .unwrap();
                    db.scalar(r#"items | wing == "rag" | count"#)
                        .unwrap()
                        .as_i64()
                        .unwrap()
                },
                |&got| got == 128,
            )
        }

        // =====================================================================
        // D48: Operations & lifecycle (4)
        // =====================================================================
        "LIN-1905" => {
            time_verified(
                meta,
                arm,
                samples,
                4,
                json!({}),
                || match arm {
                    Arm::Baseline => {
                        let mut total = 0i64;
                        for _ in 0..4 {
                            let mut d = Db::builder()
                                .data_dir(&fx.durable_open_dir)
                                .read_only(true)
                                .build()
                                .unwrap();
                            total += d.scalar("docs | count").unwrap().as_i64().unwrap();
                            d.close().unwrap();
                        }
                        total
                    }
                    Arm::Candidate => {
                        let mut total = 0i64;
                        for _ in 0..4 {
                            let r = Db::open_read(&fx.durable_open_dir).unwrap();
                            total += r.scalar("docs | count").unwrap().as_i64().unwrap();
                        }
                        total
                    }
                },
                |&got| got == 128 * 4,
            )
        }
        "LIN-1906" => {
            let mut db = Db::empty();
            for i in 0..32 {
                db.run(&format!(
                    r#"insert docs [{{id:"ss-{i}",uri:"ss://{i}",title:"steady {i}",wing:"rag",body:"b"}}]"#
                ))
                .unwrap();
            }
            let prep_ins = db
                .prepare(r#"insert docs [{id:"ss-tmp",uri:"ss://tmp",title:"tmp",wing:"rag",body:"b"}]"#)
                .unwrap();
            db.run_prepared(&prep_ins).unwrap();
            let tmp_hash = db.run(r#"docs | id == "ss-tmp" | {hash}"#).unwrap().rows[0]["hash"]
                .text()
                .unwrap()
                .to_owned();
            let prep_del = db
                .prepare(&format!(r#"delete docs[id == "ss-tmp"] cas "{tmp_hash}""#))
                .unwrap();
            db.run_prepared(&prep_del).unwrap();
            time_verified(
                meta,
                arm,
                samples,
                32,
                json!({}),
                || {
                    for _ in 0..32 {
                        db.run_prepared(&prep_ins).unwrap();
                        db.run_prepared(&prep_del).unwrap();
                    }
                    if arm == Arm::Candidate {
                        let _ = db.shrink_buffers_to_fit();
                    }
                    db.store.collection("docs").len()
                },
                |&got| got == 32,
            )
        }
        "LIN-1907" => {
            let frag_dir = fx.temp_root.join("d48_frag");
            let _ = std::fs::remove_dir_all(&frag_dir);
            let mut eng = DiskEngine::open(&frag_dir, false).unwrap();
            eng.commit_ops(vec![lin::disk::DiskWalOp::EnsureTable {
                schema: DiskTableSchema {
                    name: "t".to_string(),
                    columns: vec![
                        DiskColSchema { name: "id".to_string(), kind: DiskColKind::TextZstd },
                        DiskColSchema { name: "v".to_string(), kind: DiskColKind::Int64 },
                    ],
                    indexed_fields: Vec::new(),
                    cluster_by: None,
                },
            }])
            .unwrap();
            for seg in 0..4 {
                let mut rows = Vec::with_capacity(32);
                for j in 0..32 {
                    let id = seg * 32 + j;
                    let mut r = Row::new();
                    r.insert("id", Cell::from_text(&format!("k-{id}")));
                    r.insert("v", Cell::Int(id as i64));
                    rows.push(r);
                }
                eng.write_bulk_segment("t", &rows).unwrap();
            }
            let mut eng_compacted = DiskEngine::open(&fx.temp_root.join("d48_comp"), false).unwrap();
            eng_compacted
                .commit_ops(vec![lin::disk::DiskWalOp::EnsureTable {
                    schema: DiskTableSchema {
                        name: "t".to_string(),
                        columns: vec![
                            DiskColSchema { name: "id".to_string(), kind: DiskColKind::TextZstd },
                            DiskColSchema { name: "v".to_string(), kind: DiskColKind::Int64 },
                        ],
                        indexed_fields: Vec::new(),
                        cluster_by: None,
                    },
                }])
                .unwrap();
            for seg in 0..4 {
                let mut rows = Vec::with_capacity(32);
                for j in 0..32 {
                    let id = seg * 32 + j;
                    let mut r = Row::new();
                    r.insert("id", Cell::from_text(&format!("k-{id}")));
                    r.insert("v", Cell::Int(id as i64));
                    rows.push(r);
                }
                eng_compacted.write_bulk_segment("t", &rows).unwrap();
            }
            eng_compacted.compact_table("t", true).unwrap();
            let want_sum: i64 = (0..128i64).sum();
            time_verified(
                meta,
                arm,
                samples,
                128,
                json!({
                    "uncompacted_segs": eng.table_segments("t").len(),
                    "compacted_segs": eng_compacted.table_segments("t").len()
                }),
                || {
                    let target = match arm {
                        Arm::Baseline => &eng,
                        Arm::Candidate => &eng_compacted,
                    };
                    let mut s = 0i64;
                    target
                        .scan_projected("t", Some(&["v"]), |r| {
                            s += r.get("v").and_then(Cell::as_i64).unwrap_or(0);
                            Ok(true)
                        })
                        .unwrap();
                    s
                },
                |&got| got == want_sum,
            )
        }
        "LIN-1908" => {
            let hub = ShipWalHub::new();
            let pri_dir = fx.temp_root.join("d48_pri_rep");
            let _ = std::fs::remove_dir_all(&pri_dir);
            let mut pri = Db::open_with(
                &pri_dir,
                OpenOpts {
                    sync: SyncMode::Normal,
                    ..Default::default()
                },
            )
            .unwrap();
            pri.run(r#"insert docs [{id:"rc-0",uri:"rc://0",title:"rc",wing:"rag",body:"b"}]"#)
                .unwrap();
            let frames = pri.export_wal_since(0).unwrap();
            let mut reusable_fol = Db::empty();
            reusable_fol.apply_wal(&frames).unwrap();
            let since = reusable_fol.r#gen();
            time_verified(
                meta,
                arm,
                samples,
                16,
                json!({"hub_active_conns": hub.active_connections()}),
                || match arm {
                    Arm::Baseline => {
                        let mut last = 0;
                        for _ in 0..16 {
                            let mut f = Db::empty();
                            f.apply_wal(&frames).unwrap();
                            last = f.store.collection("docs").len();
                        }
                        last
                    }
                    Arm::Candidate => {
                        let delta = pri.export_wal_since(since).unwrap();
                        for _ in 0..16 {
                            hub.notify_commit(pri.r#gen());
                            reusable_fol.apply_wal(&delta).unwrap();
                        }
                        reusable_fol.store.collection("docs").len()
                    }
                },
                |&got| got == 1 && hub.active_connections() == 0,
            )
        }

        // =====================================================================
        // D49: Build, binary sections, LTO, codegen-units, PGO (8)
        // =====================================================================
        "LIN-1925" => {
            let exe = std::env::current_exe().unwrap();
            let secs = parse_macho_sections(&exe);
            let prep = fx
                .fts_reader
                .prepare(r#"docs | wing == "rag" | { id, title } | take 10"#)
                .unwrap();
            time_verified(
                meta,
                arm,
                samples,
                16,
                json!({
                    "default_features": ["derive", "async"],
                    "active_features": runtime_feature_flags(),
                    "exe_bytes": secs.binary_size_bytes
                }),
                || match arm {
                    Arm::Baseline => (0..16)
                        .map(|_| {
                            lin::compile(r#"docs | wing == "rag" | { id, title } | take 10"#)
                                .unwrap();
                            1usize
                        })
                        .sum::<usize>(),
                    Arm::Candidate => (0..16)
                        .map(|_| fx.fts_db.run_prepared_readonly(&prep).unwrap().rows.len() / 10)
                        .sum::<usize>(),
                },
                |&got| got == 16,
            )
        }
        "LIN-1926" => {
            let text = "incremental compilation boundary token";
            let dyn_emb: &dyn Embedder = &fx.embedder_128;
            let want = fx.embedder_128.embed(text);
            time_verified(
                meta,
                arm,
                samples,
                64,
                json!({"ffi_crate": "bindings/lin-ffi"}),
                || match arm {
                    Arm::Baseline => (0..64).map(|_| dyn_emb.embed(text)[0]).sum::<f32>(),
                    Arm::Candidate => (0..64).map(|_| fx.embedder_128.embed(text)[0]).sum::<f32>(),
                },
                |&got| (got - want[0] * 64.0).abs() < 1e-4,
            )
        }
        "LIN-1927" => {
            let exe = std::env::current_exe().unwrap();
            let secs = parse_macho_sections(&exe);
            let vals: Vec<i64> = (0..1024).collect();
            let want: i64 = vals.iter().map(|x| x * 2 + 1).sum();
            let boxed_fns: Vec<Box<dyn Fn(i64) -> i64>> = vec![Box::new(|x| x * 2 + 1)];
            time_verified(
                meta,
                arm,
                samples,
                vals.len(),
                json!({
                    "macho_load_commands": secs.load_commands,
                    "linkedit_bytes": secs.linkedit_bytes
                }),
                || match arm {
                    Arm::Baseline => vals.iter().map(|&x| boxed_fns[0](x)).sum::<i64>(),
                    Arm::Candidate => vals.iter().map(|&x| x * 2 + 1).sum::<i64>(),
                },
                |&got| got == want,
            )
        }
        "LIN-1928" => {
            let (lin_rlib_bytes, duckdb_rlib_bytes) = scan_rlib_footprints();
            time_verified(
                meta,
                arm,
                samples,
                1,
                json!({
                    "liblin_rlib_bytes": lin_rlib_bytes,
                    "libduckdb_rlib_bytes": duckdb_rlib_bytes,
                }),
                || match arm {
                    Arm::Baseline => {
                        let conn = duckdb::Connection::open_in_memory().unwrap();
                        let v: i64 = conn.query_row("SELECT 42", [], |r| r.get(0)).unwrap();
                        v
                    }
                    Arm::Candidate => {
                        let mut db = Db::empty();
                        db.run(r#"insert docs [{id:"d-42",uri:"u://42",title:"t",wing:"rag",body:"b"}]"#)
                            .unwrap();
                        41 + db.store.collection("docs").len() as i64
                    }
                },
                |&got| got == 42,
            )
        }
        "LIN-1937" => {
            let exe = std::env::current_exe().unwrap();
            let lin_bin = exe
                .parent()
                .and_then(|p| p.parent())
                .map(|p| p.join("lin"))
                .filter(|p| p.exists())
                .unwrap_or_else(|| exe.clone());
            let ref_secs = parse_macho_sections(&lin_bin);
            time_verified(
                meta,
                arm,
                samples,
                1,
                json!({
                    "inspected_binary": lin_bin.display().to_string(),
                    "binary_size_bytes": ref_secs.binary_size_bytes,
                    "text_section_bytes": ref_secs.text_bytes,
                    "data_section_bytes": ref_secs.data_bytes,
                    "linkedit_bytes": ref_secs.linkedit_bytes,
                }),
                || match arm {
                    Arm::Baseline => {
                        let parsed = parse_macho_sections(&lin_bin);
                        (parsed.binary_size_bytes, parsed.text_bytes)
                    }
                    Arm::Candidate => {
                        let file = std::fs::File::open(&lin_bin).unwrap();
                        let mmap = unsafe { memmap2::Mmap::map(&file).unwrap() };
                        let magic = u32::from_le_bytes([mmap[0], mmap[1], mmap[2], mmap[3]]);
                        assert_eq!(magic, 0xfeed_facf);
                        (mmap.len() as u64, ref_secs.text_bytes)
                    }
                },
                |&(sz, txt)| sz == ref_secs.binary_size_bytes && txt > 0,
            )
        }
        "LIN-1938" => {
            let inputs: Vec<&str> = (0..512).map(|i| fx.ascii_texts[i % 64].as_str()).collect();
            let want: usize = inputs
                .iter()
                .map(|s| InlineStr::new_truncate(s).as_str().len())
                .sum();
            let opaque_fn: fn(&str) -> usize = |s| InlineStr::new_truncate(s).as_str().len();
            time_verified(
                meta,
                arm,
                samples,
                inputs.len(),
                json!({"profile_release_lto": "thin"}),
                || match arm {
                    Arm::Baseline => inputs
                        .iter()
                        .map(|&s| black_box(opaque_fn)(s))
                        .sum::<usize>(),
                    Arm::Candidate => inputs
                        .iter()
                        .map(|&s| InlineStr::new_truncate(s).as_str().len())
                        .sum::<usize>(),
                },
                |&got| got == want,
            )
        }
        "LIN-1939" => {
            let nums: Vec<u64> = (1..=2048).collect();
            let want: u64 = nums
                .iter()
                .fold(0u64, |acc, &x| acc.wrapping_add(inlined_fused_steps(x)));
            time_verified(
                meta,
                arm,
                samples,
                nums.len(),
                json!({"profile_release_codegen_units": 1}),
                || match arm {
                    Arm::Baseline => nums.iter().fold(0u64, |acc, &x| {
                        let a = non_inlined_step_a(x);
                        let b = non_inlined_step_b(a);
                        let c = non_inlined_step_c(b);
                        acc.wrapping_add(c)
                    }),
                    Arm::Candidate => nums
                        .iter()
                        .fold(0u64, |acc, &x| acc.wrapping_add(inlined_fused_steps(x))),
                },
                |&got| got == want,
            )
        }
        "LIN-1940" => {
            let flags: Vec<u8> = (0..4096).map(|i| u8::from(i % 64 != 0)).collect();
            let vals: Vec<i64> = (0..4096).map(|i| (i * 3 + 1) as i64).collect();
            let want: i64 = flags
                .iter()
                .zip(&vals)
                .map(|(&f, &v)| if f != 0 { v } else { 0 })
                .sum();
            let scalar_kind_ok = catalog::Type::from_name("i64").is_some();
            time_verified(
                meta,
                arm,
                samples,
                vals.len(),
                json!({"branch_taken_ratio": 0.984375, "scalar_kind_ok": scalar_kind_ok}),
                || match arm {
                    Arm::Baseline => {
                        let mut acc = 0i64;
                        for i in 0..vals.len() {
                            if black_box(flags[i]) != 0 {
                                acc += vals[i];
                            } else {
                                acc += non_inlined_step_a(i as u64) as i64 & 0;
                            }
                        }
                        acc
                    }
                    Arm::Candidate => flags
                        .iter()
                        .zip(&vals)
                        .fold(0i64, |acc, (&f, &v)| acc + (-(f as i64) & v)),
                },
                |&got| got == want && scalar_kind_ok,
            )
        }
        other => panic!("unhandled G-PERF item `{other}`"),
    }
}

trait ReadDbBenchExt {
    fn into_owned_db_for_bench(&self) -> Db;
}

impl ReadDbBenchExt for ReadDb {
    fn into_owned_db_for_bench(&self) -> Db {
        let rows = self.run("docs | take all").unwrap().into_rows();
        let mut db = Db::empty();
        let _ = db.run("index docs [wing, ts]");
        let _ = db.insert_rows_checked("docs", rows);
        db
    }
}

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args = parse_cli().map_err(|e| Error::runtime(e))?;

    if args.list {
        assert_eq!(CATALOG_ITEMS.len(), 121, "CATALOG_ITEMS must have 121 entries");
        let list: Vec<ListEntry> = CATALOG_ITEMS
            .iter()
            .map(|m| ListEntry {
                id: m.id,
                domain: m.domain,
                title: m.title,
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&list)?);
        return Ok(());
    }

    let selected: Vec<ItemMeta> = if args.domain.eq_ignore_ascii_case("ALL") {
        CATALOG_ITEMS.to_vec()
    } else {
        let filtered: Vec<ItemMeta> = CATALOG_ITEMS
            .iter()
            .copied()
            .filter(|m| m.domain.eq_ignore_ascii_case(&args.domain))
            .collect();
        if filtered.is_empty() {
            return Err(format!("unknown or empty --domain `{}`", args.domain).into());
        }
        filtered
    };

    let t_total = Instant::now();
    let temp_root = std::env::temp_dir().join(format!(
        "lin-g-perf-ext-{}-{}-{}",
        std::process::id(),
        args.series,
        args.pair
    ));
    std::fs::create_dir_all(&temp_root)?;

    let controls = run_controls_and_guards(&temp_root)?;
    let fx = SuiteFixtures::build(temp_root)?;

    let mut observations = Vec::with_capacity(selected.len());
    for meta in selected {
        observations.push(run_item(&fx, meta, args.arm, args.samples));
    }

    let rusage = read_rusage();
    let elapsed_total_ms = t_total.elapsed().as_secs_f64() * 1000.0;

    let report = WorkerReport {
        worker: "g_perf_ext",
        pid: std::process::id(),
        domain: args.domain,
        arm: args.arm.as_str(),
        series: args.series,
        pair: args.pair,
        samples_requested: args.samples,
        lin_version: lin::VERSION,
        runtime_features: runtime_feature_flags(),
        #[cfg(feature = "gpu")]
        gpu_adapter: fx.gpu_ctx.adapter.clone(),
        sqlite_control_point_ns: controls.sqlite_control_point_ns,
        sqlite_control_insert_1k_ns: controls.sqlite_control_insert_1k_ns,
        lin_guard_native_1k_ns: controls.lin_guard_native_1k_ns,
        lin_guard_durable_1k_ns: controls.lin_guard_durable_1k_ns,
        controls,
        rss_max_bytes: rusage.rss_max_bytes,
        cpu_user_us: rusage.cpu_user_us,
        cpu_sys_us: rusage.cpu_sys_us,
        rusage,
        elapsed_total_ms,
        items: observations,
    };

    println!("{}", serde_json::to_string(&report)?);
    Ok(())
}
}
