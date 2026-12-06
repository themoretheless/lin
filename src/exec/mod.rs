use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs::File;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use rustc_hash::{FxHashMap, FxHashSet, FxHasher};
use smallvec::SmallVec;

pub mod agg;
mod cold;
pub(crate) mod dml;
mod gpu_ops;
pub mod graph_ops;
pub mod graph_stream;
pub mod join;
mod matview;
mod mirror;
pub mod pipeline_ops;
pub mod prepared;
pub mod search;
pub(crate) mod shared;
pub mod tx;

#[cfg(test)]
mod tests;

pub use crate::persist::{OpenConfig, OpenMemOpts as OpenOpts, SyncMode};
pub use matview::MaterializedViewStats;
pub use prepared::{BoundNamed, Prepared, PreparedNamed, PreparedSchemaInfo};
pub use shared::{SharedDb, SharedTransaction};
pub use tx::Transaction;

pub(crate) use crate::eval;
pub(crate) use crate::eval::*;
pub(crate) use agg::*;
pub(crate) use join::{
    JoinFieldPlan, merge_join_row, order_total_cell, plan_join_fields, pred_total_gt,
    rows_to_rough_batch,
};

use dml::{pack_has_reembed, pack_has_schema, stmt_append_only, stmt_schema, stmt_writes};
use gpu_ops::rows_to_query_batch;
use prepared::stmt_has_param;
use tx::{Undo, dummy_dml_plan};

use crate::ast::{CmpOp, Field, Pred, Query, Source, Step, Stmt, Value};
use crate::batch::RecordBatch;
use crate::catalog::Catalog;
use crate::check;
use crate::embed::{Embedder, HashingEmbedder};
use crate::error::Error;
use crate::explain::{self, ExplainCtx, RunStats};
use crate::graph::GraphFmt;
use crate::parse;
use crate::persist::{Pack, Persist};
use crate::plan::{self, Plan};
use crate::store::{
    Cell, Row, Store, compact_row, content_hash_inline, now_ms, project_fields, row_text,
};

type StmtOut = (Vec<Row>, Option<String>, Option<Pack>);

#[derive(Debug, Clone, Copy)]
pub struct Done {
    pub r#gen: u64,
    pub n: usize,
}

#[derive(Debug, Clone)]
pub struct Handle {
    pub plan: Arc<Plan>,
    pub rows: Vec<Row>,
    pub done: Done,
    pub message: Option<String>,
    pub ms: f64,
}

/// Pre-mutation and post-mutation row receipt returned by [`Db::execute_returning`]
/// and [`Transaction::execute_returning`] (`D07`: `LIN-0275`).
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
pub struct ReturningReceipt {
    pub affected: usize,
    pub old_rows: Vec<Row>,
    pub new_rows: Vec<Row>,
}

#[inline]
fn shape_orders_3() -> &'static Arc<crate::store::RowShape> {
    static SHAPE: OnceLock<Arc<crate::store::RowShape>> = OnceLock::new();
    SHAPE.get_or_init(|| Row::shape_of(&["id", "total", "user_id"]))
}

impl Handle {
    #[cold]
    #[inline(never)]
    fn recycle_rows_slow(&mut self) {
        if self.rows.len() >= 1024
            && self.rows.len() <= 2_500_000
            && self.rows.first().is_some_and(|r| {
                r.shape_arc()
                    .is_some_and(|s| Arc::ptr_eq(s, crate::store::shape_id_title()))
                    || (r.len() == 2 && r.contains_key("id") && r.contains_key("title"))
            })
        {
            crate::store::release_id_title_rows(std::mem::take(&mut self.rows));
        } else if self.rows.len() >= 1024 && self.rows.len() <= 262_144 && self.rows[0].len() <= 8 {
            crate::store::release_general_rows(std::mem::take(&mut self.rows));
        } else if self.rows.len() == 1 && self.rows[0].len() == 3 {
            let is_orders_shape = self.rows[0]
                .shape_arc()
                .is_some_and(|s| Arc::ptr_eq(s, shape_orders_3()))
                || {
                    let mut ks = self.rows[0].keys();
                    ks.next().map(String::as_str) == Some("id")
                        && ks.next().map(String::as_str) == Some("total")
                        && ks.next().map(String::as_str) == Some("user_id")
                };
            if is_orders_shape && let Some(r) = self.rows.pop() {
                crate::store::release_orders_row(r);
            }
        }
    }
}

impl Drop for Handle {
    #[inline]
    fn drop(&mut self) {
        if self.rows.is_empty() {
            return;
        }
        if self.rows.len() == 1
            && self.rows[0]
                .shape_arc()
                .is_some_and(|s| Arc::ptr_eq(s, crate::store::shape_id_title()))
        {
            crate::store::release_single_id_title_vec(std::mem::take(&mut self.rows));
            return;
        }
        if self.rows.len() >= 1024 || (self.rows.len() == 1 && self.rows[0].len() == 3) {
            self.recycle_rows_slow();
        }
    }
}

impl Handle {
    #[inline]
    pub fn into_rows(mut self) -> Vec<Row> {
        std::mem::take(&mut self.rows)
    }

    /// First cell of the first row (`ExecuteScalar`). Empty result is an error.
    pub fn scalar(&self) -> Result<Cell, Error> {
        let row = self.rows.first().ok_or_else(|| Error::runtime("no rows"))?;
        row.values()
            .next()
            .cloned()
            .ok_or_else(|| Error::runtime("empty row"))
    }

    pub fn scalar_as<T: crate::row::FromCell>(&self) -> Result<T, Error> {
        T::from_cell(&self.scalar()?)
    }

    /// Write verb: affected `n` and `gen` (Dapper `Execute`).
    pub fn execute(&self) -> Done {
        self.done
    }

    pub fn first(&self) -> Result<&Row, Error> {
        self.rows.first().ok_or_else(|| Error::runtime("no rows"))
    }

    pub fn first_or(&self) -> Option<&Row> {
        self.rows.first()
    }

    pub fn first_typed<T: crate::row::FromRow>(&self) -> Result<T, Error> {
        T::from_row(self.first()?)
    }

    pub fn rows_typed<T: crate::row::FromRow>(&self) -> Result<Vec<T>, Error> {
        crate::row::map_rows(&self.rows)
    }

    pub fn compact(&self) -> String {
        let mut out = String::new();
        for row in &self.rows {
            out.push_str(&compact_row(row));
            out.push('\n');
        }
        if let Some(msg) = &self.message {
            out.push_str(msg);
            out.push('\n');
        }
        out.push_str(&format!("gen={} n={}", self.done.r#gen, self.done.n));
        out
    }
}

pub struct Db {
    pub catalog: Catalog,
    pub store: Store,
    /// Durable log handle (writer only). Absent on in-memory and read snapshots.
    pub(crate) persist: Option<Persist>,
    /// Shared flock for [`Db::open_read`] (kept alive for lock lifetime).
    reader_lock: Option<File>,
    /// Source → prepared plan (invalidated on schema change).
    pub(crate) plan_cache: FxHashMap<String, Prepared>,
    /// Queryable AST shape → prepared (no typecheck on hit).
    pub(crate) query_cache: FxHashMap<u64, Prepared>,
    /// 2-hit bloom/ring filter for promoting repeated ad-hoc DML strings into `plan_cache`.
    pub(crate) seen_dml_hashes: [u64; 16],
    /// Packs of a multi-statement cold program in progress: applied to the disk overlay
    /// under a savepoint, logged as one batch when the program ends.
    pub(crate) cold_program_packs: Option<Vec<Pack>>,
    /// Rows staged by `insert_batch` for the `InsertRows` statement it runs next.
    pub(crate) pending_insert_rows: Option<(Vec<Row>, dml::BuiltShape)>,
    /// Hard limits (local prod).
    pub(crate) quotas: Quotas,
    /// Detailed wall-time phases of last open / open_read.
    reopen: ReopenPhases,
    /// Accumulated durable append/insert row counts and wall ms (for rows/s).
    append_rows: u64,
    append_ms: f64,
    /// Named in-memory pins (`pin "x"` / `unpin "x"`; aliases snapshot/restore).
    pub(crate) pins: BTreeMap<String, crate::store::MemBackup>,
    /// Last `pull idb` payload for in-process `push idb`.
    pub(crate) pulled_wal: Vec<u8>,
    /// Durable hot-standby: [`Self::apply_wal`] OK, user writes rejected.
    pub(crate) follower: bool,
    /// Explicit read-only mode (`DbBuilder::read_only(true)`): all writes rejected.
    pub(crate) read_only: bool,
    /// Optional runtime capability & sandboxing policy (`A-04`).
    pub(crate) capability_policy: Option<Arc<crate::security::CapabilityPolicy>>,
    /// Active embedder (`search vec` / hybrid / auto-embed on insert).
    pub(crate) embedder: Option<Arc<dyn Embedder>>,
    /// Cached read-only snapshot keyed by `(gen, docs_epoch, collections_epoch, collections_len, edges_len, facts_len)`.
    pub(crate) reader_cache: Option<((u64, u64, u64, usize, u64, usize), ReadDb)>,
    /// Shared read-only plan & query caches preserved across `reader()` snapshots while catalog is unchanged.
    #[allow(clippy::type_complexity)]
    pub(crate) reader_plan_cache: Option<(
        (u64, usize, usize),
        Arc<std::sync::RwLock<FxHashMap<String, Prepared>>>,
        Arc<std::sync::RwLock<FxHashMap<u64, Prepared>>>,
    )>,
    /// Fields per collection declared with [`Db::declare_columns`].
    pub(crate) declared_cols: FxHashMap<String, Vec<String>>,
    /// When enabled, catalog-declared collections lazily mirror all non-vector fields on read.
    pub(crate) catalog_soa: bool,
    /// When enabled, reject vectors returned by a custom [`Embedder`] whose length != `dim()`.
    pub(crate) strict_embed_dim: bool,
    /// Lazily built mirrors of the declared fields, keyed by collection.
    pub(crate) docs_projection: std::sync::RwLock<Option<join::DocsProjection>>,
    pub(crate) col_mirrors: std::sync::RwLock<FxHashMap<String, Arc<mirror::ColMirror>>>,
    /// Lazily built flat SQ8+f32 vector search matrices, keyed by `collection -> (len, docs_epoch, col_epoch, matrix)`.
    #[allow(clippy::type_complexity)]
    pub(crate) vec_matrices: Arc<
        std::sync::RwLock<FxHashMap<String, (usize, u64, u64, Arc<crate::embed::FlatVecMatrix>)>>,
    >,
    /// Cold `search bm25` cache: `collection -> ((store_gen, disk_query_cache_gen), engine, doc-id order)`.
    /// Keyed on both `store.gen` and `DiskEngine::query_cache_gen()` so savepoints and rollbacks never serve stale results.
    #[allow(clippy::type_complexity)]
    pub(crate) cold_bm25_cache: Arc<
        std::sync::RwLock<
            FxHashMap<
                String,
                (
                    (u64, u64),
                    Arc<crate::fts_engine::FtsEngineV3>,
                    Arc<[Arc<str>]>,
                ),
            >,
        >,
    >,
    /// Registered incrementally maintained `summarize` views, shared across [`ReadDb`] snapshots.
    pub(crate) mat_views:
        Arc<std::sync::RwLock<BTreeMap<String, Arc<matview::MaterializedSummarizeView>>>>,
    /// Registered time-range interval overlap indexes, shared across [`ReadDb`] snapshots.
    pub(crate) interval_indexes: Arc<std::sync::RwLock<Vec<Arc<matview::IntervalOverlapIndex>>>>,
    #[cfg(feature = "gpu")]
    pub(crate) gpu: Option<Arc<crate::gpu::GpuCompute>>,
    #[cfg(feature = "gpu")]
    pub(crate) gpu_cache: std::sync::Mutex<crate::gpu::SearchCache>,
}

/// Shared read-only snapshot of a [`Db`] at a fixed `gen`.
///
/// Cheap to `Clone` (`Arc`). Safe to share across threads. Writes are rejected.
#[derive(Clone)]
pub struct ReadDb {
    inner: Arc<Db>,
    plan_cache: Arc<std::sync::RwLock<FxHashMap<String, Prepared>>>,
    query_cache: Arc<std::sync::RwLock<FxHashMap<u64, Prepared>>>,
}

/// Row / edge / log byte / query resource caps. Defaults suit embeddable single-node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quotas {
    pub max_rows: usize,
    pub max_edges: usize,
    pub max_log_bytes: u64,
    pub max_query_bytes: usize,
    pub max_ast_depth: usize,
    pub max_ast_bytes: usize,
    pub max_output_bytes: usize,
    pub max_execution_work: usize,
    pub max_regex_bytes: usize,
    pub max_graph_expansion: usize,
    pub max_join_expansion: usize,
    pub max_aggregate_bytes: usize,
    pub max_journal_bytes: usize,
    pub max_tx_mutations: usize,
    pub spill_enabled: bool,
    pub max_query_alloc_bytes: Option<usize>,
}

impl Default for Quotas {
    fn default() -> Self {
        Self {
            max_rows: 10_000_000,
            max_edges: 10_000_000,
            max_log_bytes: 512 * 1024 * 1024,
            max_query_bytes: 16 * 1024 * 1024,
            max_ast_depth: 128,
            max_ast_bytes: 8 * 1024 * 1024,
            max_output_bytes: 256 * 1024 * 1024,
            max_execution_work: 50_000_000,
            max_regex_bytes: 10 * 1024 * 1024,
            max_graph_expansion: 100_000,
            max_join_expansion: 1_000_000,
            max_aggregate_bytes: 64 * 1024 * 1024,
            max_journal_bytes: 128 * 1024 * 1024,
            max_tx_mutations: 100_000,
            spill_enabled: false,
            max_query_alloc_bytes: None,
        }
    }
}

impl Quotas {
    /// Set a per-query working-set / materialization allocation budget in bytes (`LIN-0349`).
    #[inline]
    pub const fn with_max_query_alloc_bytes(mut self, bytes: usize) -> Self {
        self.max_query_alloc_bytes = Some(bytes);
        self
    }

    #[inline]
    pub(crate) fn effective_aggregate_bytes(&self) -> usize {
        match self.max_query_alloc_bytes {
            Some(budget) => self.max_aggregate_bytes.min(budget),
            None => self.max_aggregate_bytes,
        }
    }
}

/// Lightweight store counters (stable in 0.2+).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ReopenPhases {
    pub total_ms: f64,
    pub setup_ms: f64,
    pub snapshot_ms: f64,
    pub wal_ms: f64,
    pub metadata_ms: f64,
    pub indexes_ms: f64,
    pub row_maps_ms: f64,
    pub fts_ms: f64,
}

impl From<crate::store::StoreOpenPhases> for ReopenPhases {
    fn from(value: crate::store::StoreOpenPhases) -> Self {
        Self {
            setup_ms: value.setup_ms,
            snapshot_ms: value.snapshot_ms,
            wal_ms: value.wal_ms,
            metadata_ms: value.metadata_ms,
            indexes_ms: value.indexes_ms,
            row_maps_ms: value.row_maps_ms,
            fts_ms: value.fts_ms,
            ..Self::default()
        }
    }
}

/// Lightweight store counters (stable in 0.2+).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Stats {
    pub r#gen: u64,
    pub docs: usize,
    pub facts: usize,
    pub edges: usize,
    pub next_id: u64,
    pub log_bytes: u64,
    pub reopen_ms: u64,
    pub reopen: ReopenPhases,
    pub append_rows: u64,
    pub append_ms: f64,
    pub writes_since_snapshot: u32,
    /// `true` when durable and [`SyncMode::Normal`] (crash may lose uncheckpointed commits).
    pub sync_normal: bool,
    /// `true` when durable opened with cold spill enabled.
    pub cold: bool,
}

impl Stats {
    /// Durable append/insert throughput estimate (0 if no samples).
    pub fn append_rows_per_s(&self) -> f64 {
        if self.append_ms <= 0.0 {
            0.0
        } else {
            (self.append_rows as f64) / (self.append_ms / 1000.0)
        }
    }
}

/// Fluent builder for configuring and opening a [`Db`] instance (`LIN-1445`).
#[derive(Debug, Clone, Default)]
pub struct DbBuilder {
    data_dir: Option<std::path::PathBuf>,
    quotas: Option<Quotas>,
    sync_mode: SyncMode,
    cold: bool,
    read_only: bool,
    strict_embed_dim: bool,
    capability_policy: Option<crate::security::CapabilityPolicy>,
}

impl DbBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn data_dir(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.data_dir = Some(path.into());
        self
    }

    pub fn quotas(mut self, quotas: Quotas) -> Self {
        self.quotas = Some(quotas);
        self
    }

    pub fn sync_mode(mut self, sync_mode: SyncMode) -> Self {
        self.sync_mode = sync_mode;
        self
    }

    pub fn cold(mut self, cold: bool) -> Self {
        self.cold = cold;
        self
    }

    pub fn read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    pub fn strict_embed_dim(mut self, strict: bool) -> Self {
        self.strict_embed_dim = strict;
        self
    }

    pub fn with_capability_policy(mut self, policy: crate::security::CapabilityPolicy) -> Self {
        self.capability_policy = Some(policy);
        self
    }

    pub fn build(self) -> Result<Db, Error> {
        let mut db = match self.data_dir {
            Some(dir) if self.read_only => {
                let t0 = Instant::now();
                let catalog = crate::catalog::fixture();
                let (store, lock, store_phases) = Store::open_read_with_profiled(&dir, &catalog)?;
                let mut catalog = catalog;
                store.merge_extras_into(&mut catalog);
                let embedder = Db::default_embedder(&catalog);
                let mut d = Db {
                    catalog,
                    store,
                    persist: None,
                    reader_lock: Some(lock),
                    plan_cache: FxHashMap::default(),
                    query_cache: FxHashMap::default(),
                    seen_dml_hashes: [0; 16],
                    cold_program_packs: None,
                    pending_insert_rows: None,
                    quotas: Quotas::default(),
                    reopen: store_phases.into(),
                    append_rows: 0,
                    append_ms: 0.0,
                    pins: BTreeMap::new(),
                    pulled_wal: Vec::new(),
                    follower: false,
                    read_only: true,
                    capability_policy: None,
                    embedder: Some(embedder),
                    reader_cache: None,
                    reader_plan_cache: None,
                    declared_cols: Default::default(),
                    catalog_soa: false,
                    strict_embed_dim: false,
                    docs_projection: Default::default(),
                    col_mirrors: Default::default(),
                    vec_matrices: Default::default(),
            cold_bm25_cache: Default::default(),
                    mat_views: Default::default(),
                    interval_indexes: Default::default(),
                    #[cfg(feature = "gpu")]
                    gpu: None,
                    #[cfg(feature = "gpu")]
                    gpu_cache: Default::default(),
                };
                d.reopen.total_ms = t0.elapsed().as_secs_f64() * 1000.0;
                d
            }
            Some(dir) => Db::open_with(
                dir,
                OpenOpts {
                    sync: self.sync_mode,
                    cold: self.cold,
                },
            )?,
            None => {
                let mut d = Db::empty();
                d.read_only = self.read_only;
                d
            }
        };
        if let Some(q) = self.quotas {
            db = db.with_quotas(q);
        }
        if self.strict_embed_dim {
            db = db.with_strict_embed_dim(true);
        }
        if let Some(policy) = self.capability_policy {
            db = db.with_capability_policy(policy);
        }
        if !self.read_only {
            db = db.with_sync_mode(self.sync_mode);
        }
        Ok(db)
    }
}

/// Runtime storage and compute capabilities reported by [`Db::capabilities`] (`LIN-1447`, `LIN-1448`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageCapabilities {
    pub durable: bool,
    pub read_only: bool,
    pub follower: bool,
    pub cold_tier: bool,
    pub gpu_enabled: bool,
    pub has_embedder: bool,
    pub embedder_id: String,
    pub strict_embed_dim: bool,
    pub sync_mode: SyncMode,
    pub spill_enabled: bool,
    pub supported_wal_codecs: &'static [u8],
}

/// Thread-safe cooperative cancellation token for queries (`LIN-1449`, `LIN-1450`).
#[derive(Debug, Clone, Default)]
pub struct QueryCancelToken {
    cancelled: Arc<std::sync::atomic::AtomicBool>,
}

impl QueryCancelToken {
    pub fn new() -> Self {
        Self {
            cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    pub fn cancel(&self) {
        // One-way flag: `Release`/`Acquire` is sufficient (no fencing semantics needed),
        // matching the cancellation flags in `gpu_residency` / `async_db`.
        self.cancelled
            .store(true, std::sync::atomic::Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::Acquire)
    }
}

/// Per-execution cancellation, deadline, row cap, and vector-search precision controls (`LIN-1449`..`LIN-1451`, `LIN-1460`, `LIN-1461`, `LIN-1464`).
#[derive(Debug, Clone, Default)]
pub struct QueryOptions {
    pub cancel_token: Option<QueryCancelToken>,
    pub deadline: Option<Instant>,
    pub max_rows: Option<usize>,
    pub exact_vector_search: bool,
}

/// Telemetry receipt returned alongside [`Handle`] by [`Db::execute_with_options`] (`LIN-1464`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExecutionStats {
    pub elapsed_ms: f64,
    pub prepare_ns: u64,
    pub execute_ns: u64,
    pub rows_returned: usize,
    pub truncated_by_max_rows: bool,
    pub used_exact_vector_search: bool,
    pub generation: u64,
}

/// Per-statement execution summary inside [`BatchExecutionReceipt`] (`LIN-0459`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatementExecutionSummary {
    pub index: usize,
    pub rows_affected: usize,
    pub rows_returned: usize,
    pub generation: u64,
    pub message: Option<String>,
}

/// Atomic batch execution receipt returned by [`Db::execute_batch`] (`LIN-0459`).
#[derive(Debug, Clone, PartialEq)]
pub struct BatchExecutionReceipt {
    pub statement_count: usize,
    pub total_rows_affected: usize,
    pub statements: Vec<StatementExecutionSummary>,
    pub last_rows: Vec<Row>,
    pub base_generation: u64,
    pub committed_generation: u64,
    pub elapsed_us: u64,
}

#[derive(Clone, Default)]
struct ActiveQueryGuard {
    cancel_token: Option<QueryCancelToken>,
    deadline: Option<Instant>,
}

impl ActiveQueryGuard {
    #[inline]
    fn check(&self) -> Result<(), Error> {
        if let Some(ref tok) = self.cancel_token
            && tok.is_cancelled()
        {
            return Err(Error::canceled("query execution canceled"));
        }
        if let Some(dl) = self.deadline
            && Instant::now() >= dl
        {
            return Err(Error::deadline_exceeded(
                "query execution deadline exceeded",
            ));
        }
        Ok(())
    }
}

thread_local! {
    static ACTIVE_QUERY_GUARD: std::cell::RefCell<Option<ActiveQueryGuard>> =
        const { std::cell::RefCell::new(None) };
}

#[inline]
pub(crate) fn check_active_query_guard() -> Result<(), Error> {
    ACTIVE_QUERY_GUARD.with(|slot| {
        let borrow = slot.borrow();
        if let Some(ref guard) = *borrow {
            guard.check()
        } else {
            Ok(())
        }
    })
}

const PLAN_CACHE_MAX: usize = 512;
/// Maximum rows and approximate payload bytes packed into a single WAL frame on cold
/// overlay inserts (`MAX_RECORD` is 16 MiB); larger inserts split into consecutive
/// frames under one group-synced commit so cold collections never promote into RAM.
const COLD_WAL_CHUNK_ROWS: usize = 131_072;
const COLD_WAL_CHUNK_BYTES: usize = 4 * 1024 * 1024;

#[inline]
fn approx_row_wal_bytes(row: &Row) -> usize {
    let mut b = 24usize;
    for (k, c) in row.iter() {
        b += k.len() + 12;
        b += match c {
            Cell::Text(s) => s.len(),
            Cell::SmallText(s) => s.len(),
            Cell::Vec(v) => v.len() * 4,
            _ => 8,
        };
    }
    b
}

fn split_cold_insert_ranges(rows: &[Row]) -> Vec<(usize, usize)> {
    let n = rows.len();
    if n == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut chunk_bytes = 0usize;
    for (i, row) in rows.iter().enumerate() {
        let rb = approx_row_wal_bytes(row);
        let count = i - start;
        if count > 0 && (count >= COLD_WAL_CHUNK_ROWS || chunk_bytes + rb > COLD_WAL_CHUNK_BYTES) {
            out.push((start, i));
            start = i;
            chunk_bytes = 0;
        }
        chunk_bytes = chunk_bytes.saturating_add(rb);
    }
    if start < n {
        out.push((start, n));
    }
    out
}

fn approx_pack_wal_bytes(pack: &Pack) -> usize {
    use crate::persist::ColData;
    match pack {
        Pack::InsertCols {
            fields,
            cols,
            n,
            edges,
            ..
        } => {
            let mut b = 64 + fields.iter().map(|f| f.len() + 8).sum::<usize>() + edges.len() * 64;
            for col in cols {
                b += match col {
                    ColData::Text(v) => v.iter().map(|s| s.len() + 5).sum::<usize>(),
                    ColData::Int(v) => v.len() * 9,
                    ColData::Float(v) => v.len() * 9,
                    ColData::Bool(v) => v.len() * 2,
                    ColData::Time(v) => v.len() * 9,
                    ColData::Vec(v) => v
                        .iter()
                        .map(|opt| opt.as_ref().map_or(1, |vec| vec.len() * 4 + 6))
                        .sum::<usize>(),
                    ColData::Null => 4,
                };
            }
            b.max((*n as usize) * 8)
        }
        Pack::Batch { packs } => packs.iter().map(approx_pack_wal_bytes).sum::<usize>() + 32,
        other => other.byte_size() + 64,
    }
}

impl Db {
    fn default_embedder(catalog: &Catalog) -> Arc<dyn Embedder> {
        static DEFAULT_HASH_EMBEDDER: OnceLock<(String, Arc<dyn Embedder>)> = OnceLock::new();
        let (cached_id, cached_emb) = DEFAULT_HASH_EMBEDDER.get_or_init(|| {
            let id = catalog.embed_id.clone();
            let emb: Arc<dyn Embedder> = Arc::new(HashingEmbedder::from_embed_id(&id));
            (id, emb)
        });
        if cached_id == &catalog.embed_id {
            return Arc::clone(cached_emb);
        }
        Arc::new(HashingEmbedder::from_embed_id(&catalog.embed_id))
    }

    fn bare(catalog: Catalog, store: Store) -> Self {
        let embedder = Self::default_embedder(&catalog);
        let mut db = Self {
            catalog,
            store,
            persist: None,
            reader_lock: None,
            plan_cache: FxHashMap::default(),
            query_cache: FxHashMap::default(),
            seen_dml_hashes: [0; 16],
            cold_program_packs: None,
            pending_insert_rows: None,
            quotas: Quotas::default(),
            reopen: ReopenPhases::default(),
            append_rows: 0,
            append_ms: 0.0,
            pins: BTreeMap::new(),
            pulled_wal: Vec::new(),
            follower: false,
            read_only: false,
            capability_policy: None,
            embedder: Some(embedder),
            reader_cache: None,
            reader_plan_cache: None,
            declared_cols: Default::default(),
            catalog_soa: false,
            strict_embed_dim: false,
            docs_projection: Default::default(),
            col_mirrors: Default::default(),
            vec_matrices: Default::default(),
            cold_bm25_cache: Default::default(),
            mat_views: Default::default(),
            interval_indexes: Default::default(),
            #[cfg(feature = "gpu")]
            gpu: None,
            #[cfg(feature = "gpu")]
            gpu_cache: Default::default(),
        };
        db.store.rebuild_fts(&db.catalog);
        db
    }

    pub fn fixture() -> Self {
        let catalog = crate::catalog::fixture();
        let store = Store::fixture(&catalog);
        let mut db = Self::bare(catalog, store);
        let _ = db.reembed_collection("docs");
        db
    }

    pub fn empty() -> Self {
        let catalog = crate::catalog::fixture();
        let store = Store::empty(catalog.embed_id.clone());
        Self::bare(catalog, store)
    }

    pub fn with_quotas(mut self, quotas: Quotas) -> Self {
        self.quotas = quotas;
        self.reader_cache = None;
        self
    }

    /// Enable or disable spill-to-disk for out-of-core aggregations when memory quota is exceeded.
    pub fn with_spill(mut self, enabled: bool) -> Self {
        self.quotas.spill_enabled = enabled;
        self.reader_cache = None;
        self
    }

    /// Enable experimental GPU cosine scoring. Initialization errors are explicit.
    #[cfg(feature = "gpu")]
    pub fn with_gpu(mut self, gpu: Arc<crate::gpu::GpuCompute>) -> Self {
        self.gpu = Some(gpu);
        self.gpu_cache = Default::default();
        self.reader_cache = None;
        self
    }

    /// Attach a hardware compute backend to an existing database.
    #[cfg(feature = "gpu")]
    pub fn enable_gpu(&mut self, gpu: Arc<crate::gpu::GpuCompute>) {
        self.gpu = Some(gpu);
        self.gpu_cache = Default::default();
        self.reader_cache = None;
    }

    /// Release cached GPU data and return search to the CPU backend.
    #[cfg(feature = "gpu")]
    pub fn disable_gpu(&mut self) {
        self.gpu = None;
        self.gpu_cache = Default::default();
        self.reader_cache = None;
    }

    /// The attached backend, for custom compute pipelines and native resources.
    #[cfg(feature = "gpu")]
    pub fn gpu(&self) -> Option<&Arc<crate::gpu::GpuCompute>> {
        self.gpu.as_ref()
    }

    /// Inspect uploads/reuse of the latest vector corpus (experimental GPU API).
    #[cfg(feature = "gpu")]
    pub fn gpu_cache_stats(&self) -> Result<crate::gpu::GpuCacheStats, Error> {
        Ok(self
            .gpu_cache
            .lock()
            .map_err(|_| Error::runtime("GPU cache lock poisoned"))?
            .stats())
    }

    /// Return the active GPU adapter capabilities, memory limits, and UMA status.
    #[cfg(feature = "gpu")]
    pub fn gpu_adapter_report(&self) -> Option<crate::gpu::GpuAdapterReport> {
        self.gpu.as_ref().map(|g| g.adapter_report())
    }

    /// Replace the active embedder. Updates `catalog.embed_id`, and updates `store.embed_id`
    /// immediately when no vector-bearing collection currently holds stored rows (otherwise
    /// `store.embed_id` remains at the stored vectors' model until [`Self::reembed_collection`]
    /// recomputes them, so vector search refuses mixed-model queries).
    pub fn with_embedder(mut self, embedder: Arc<dyn Embedder>) -> Self {
        let new_id = embedder.id().to_string();
        let has_stored_vec_rows = self
            .catalog
            .collections
            .iter()
            .any(|(name, col)| col.has_vec() && self.store.get_col_count(name) > 0);
        self.catalog.set_embed_id(new_id.clone());
        if !has_stored_vec_rows || self.store.embed_id == new_id {
            self.store.embed_id = new_id;
            if let Some(p) = self.persist.as_mut() {
                p.catalog_hash = self.catalog.hash_str().to_string();
            }
        }
        self.embedder = Some(embedder);
        self.clear_plan_cache();
        self.reader_cache = None;
        self
    }

    /// Disable embedding (vec/hybrid degrade: vec empty, hybrid→lex only).
    pub fn without_embedder(mut self) -> Self {
        self.embedder = None;
        #[cfg(feature = "gpu")]
        {
            self.gpu_cache = Default::default();
        }
        self.clear_plan_cache();
        self.reader_cache = None;
        self
    }

    pub fn with_sync_mode(mut self, sync: SyncMode) -> Self {
        if let Some(p) = self.persist.as_mut() {
            p.sync = sync;
        }
        if self.store.is_native_disk()
            && let Some(d) = self.store.disk.as_mut()
        {
            d.engine_mut().set_sync_full(sync == SyncMode::Full);
        }
        self
    }

    /// Override WAL dictionary vector codec (codec 5) writing for this [`Db`] instance
    /// without changing the process-wide [`crate::persist::set_wal_dictionary_writer`] flag.
    pub fn with_wal_dictionary(mut self, enabled: bool) -> Self {
        self.set_wal_dictionary(Some(enabled));
        self
    }

    /// Set (`Some(true/false)`) or clear (`None`, inheriting process global) this instance's
    /// WAL dictionary codec 5 writer policy.
    pub fn set_wal_dictionary(&mut self, enabled: Option<bool>) {
        if let Some(p) = self.persist.as_mut() {
            p.wal_dictionary = enabled;
        }
    }

    /// Whether WAL dictionary codec 5 writing is currently active for this [`Db`] instance.
    pub fn wal_dictionary_enabled(&self) -> bool {
        self.persist
            .as_ref()
            .and_then(|p| p.wal_dictionary)
            .unwrap_or_else(crate::persist::wal_dictionary_writer)
    }

    /// Enforce (`strict = true`) or relax (`strict = false`, default) strict validation that
    /// every vector returned by the active [`Embedder`] has length equal to [`Embedder::dim`].
    pub fn with_strict_embed_dim(mut self, strict: bool) -> Self {
        self.strict_embed_dim = strict;
        self.reader_cache = None;
        self
    }

    pub fn set_strict_embed_dim(&mut self, strict: bool) {
        self.strict_embed_dim = strict;
        self.reader_cache = None;
    }

    pub fn strict_embed_dim(&self) -> bool {
        self.strict_embed_dim
    }

    /// Recompute and rewrite `head` (and `snapshot` when present) with the current [`Catalog`]
    /// hash after replaying any uncheckpointed WAL frames (`catalog_hash` migration utility).
    pub fn repair_catalog_hash(path: impl AsRef<Path>) -> Result<String, Error> {
        let catalog = crate::catalog::fixture();
        Store::repair_catalog_hash(path, &catalog)
    }

    /// Open durable store. Default: [`SyncMode::Full`], `cold: false`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        Self::open_with(path, OpenOpts::default())
    }

    pub fn open_with(path: impl AsRef<Path>, opts: impl Into<OpenConfig>) -> Result<Self, Error> {
        let cfg = opts.into();
        let opts = cfg.opts;
        let t0 = Instant::now();
        let catalog = crate::catalog::fixture();
        let dir = path.as_ref();
        if crate::store::checkpoint::is_pure_disk_dir(dir) {
            let (store, store_phases) =
                Store::open_native_disk(dir, &catalog, opts.sync == SyncMode::Full)?;
            let mut catalog = catalog;
            store.merge_extras_into(&mut catalog);
            let embedder = Self::default_embedder(&catalog);
            let mut db = Self {
                catalog,
                store,
                persist: None,
                reader_lock: None,
                plan_cache: FxHashMap::default(),
                query_cache: FxHashMap::default(),
                seen_dml_hashes: [0; 16],
                cold_program_packs: None,
                pending_insert_rows: None,
                quotas: Quotas::default(),
                reopen: store_phases.into(),
                append_rows: 0,
                append_ms: 0.0,
                pins: BTreeMap::new(),
                pulled_wal: Vec::new(),
                follower: false,
                read_only: false,
                capability_policy: None,
                embedder: Some(embedder),
                reader_cache: None,
                reader_plan_cache: None,
                declared_cols: Default::default(),
                catalog_soa: false,
                strict_embed_dim: false,
                docs_projection: Default::default(),
                col_mirrors: Default::default(),
                vec_matrices: Default::default(),
            cold_bm25_cache: Default::default(),
                mat_views: Default::default(),
                interval_indexes: Default::default(),
                #[cfg(feature = "gpu")]
                gpu: None,
                #[cfg(feature = "gpu")]
                gpu_cache: Default::default(),
            };
            db.reopen.total_ms = t0.elapsed().as_secs_f64() * 1000.0;
            return Ok(db);
        }
        let (store, persist, store_phases) = Store::open_with_profiled(dir, &catalog, cfg)?;
        if opts.sync == SyncMode::Full {
            dml::warm_insert_build_workers();
        }
        let mut catalog = catalog;
        store.merge_extras_into(&mut catalog);
        let embedder = Self::default_embedder(&catalog);
        let mut db = Self {
            catalog,
            store,
            persist: Some(persist),
            reader_lock: None,
            plan_cache: FxHashMap::default(),
            query_cache: FxHashMap::default(),
            seen_dml_hashes: [0; 16],
            cold_program_packs: None,
            pending_insert_rows: None,
            quotas: Quotas::default(),
            reopen: store_phases.into(),
            append_rows: 0,
            append_ms: 0.0,
            pins: BTreeMap::new(),
            pulled_wal: Vec::new(),
            follower: false,
            read_only: false,
            capability_policy: None,
            embedder: Some(embedder),
            reader_cache: None,
            reader_plan_cache: None,
            declared_cols: Default::default(),
            catalog_soa: false,
            strict_embed_dim: false,
            docs_projection: Default::default(),
            col_mirrors: Default::default(),
            vec_matrices: Default::default(),
            cold_bm25_cache: Default::default(),
            mat_views: Default::default(),
            interval_indexes: Default::default(),
            #[cfg(feature = "gpu")]
            gpu: None,
            #[cfg(feature = "gpu")]
            gpu_cache: Default::default(),
        };
        db.reopen.total_ms = t0.elapsed().as_secs_f64() * 1000.0;
        Ok(db)
    }

    /// Open a durable database with segmented WAL archiving & unlimited Point-in-Time Recovery (`PITR`).
    pub fn open_with_pitr(path: impl AsRef<Path>) -> Result<Self, Error> {
        Self::open_with(path, OpenOpts::default().with_pitr())
    }

    /// Reconstruct an in-memory **Point-in-Time Recovery (Time-Travel)** database image
    /// at historical generation `target_gen` from `wal_archive/base.snap` + `seg-*.wal` + live `log`.
    pub fn open_at_gen(path: impl AsRef<Path>, target_gen: u64) -> Result<Self, Error> {
        let dir = path.as_ref();
        crate::persist::validate_data_dir(dir)?;
        let base_cat = crate::catalog::fixture();
        let store = crate::persist::recover_store_at_gen(dir, &base_cat, target_gen)?;
        let mut catalog = base_cat;
        store.merge_extras_into(&mut catalog);
        let mut db = Self::bare(catalog, store);
        db.read_only = true;
        Ok(db)
    }

    /// Reconstruct an encrypted **Point-in-Time Recovery (Time-Travel)** database image
    /// at historical generation `target_gen` using an explicit [`crate::persist::WalEncryptionConfig`].
    pub fn open_at_gen_encrypted(
        path: impl AsRef<Path>,
        target_gen: u64,
        encryption: crate::persist::WalEncryptionConfig,
    ) -> Result<Self, Error> {
        crate::persist::with_wal_encryption_scope(Some(&encryption), || {
            Self::open_at_gen(path, target_gen)
        })
    }

    /// Branch/restore a writable durable database into `dst_dir` from `src_dir` at historical `target_gen`.
    pub fn clone_at_gen(
        src_dir: impl AsRef<Path>,
        dst_dir: impl AsRef<Path>,
        target_gen: u64,
    ) -> Result<Self, Error> {
        let src_enc = crate::persist::lookup_dir_wal_encryption(src_dir.as_ref());
        Self::clone_at_gen_with_encryption(src_dir, dst_dir, target_gen, src_enc)
    }

    /// Branch/restore an encrypted writable durable database into `dst_dir` from `src_dir` at `target_gen`.
    pub fn clone_at_gen_encrypted(
        src_dir: impl AsRef<Path>,
        dst_dir: impl AsRef<Path>,
        target_gen: u64,
        encryption: crate::persist::WalEncryptionConfig,
    ) -> Result<Self, Error> {
        Self::clone_at_gen_with_encryption(src_dir, dst_dir, target_gen, Some(encryption))
    }

    fn clone_at_gen_with_encryption(
        src_dir: impl AsRef<Path>,
        dst_dir: impl AsRef<Path>,
        target_gen: u64,
        encryption: Option<crate::persist::WalEncryptionConfig>,
    ) -> Result<Self, Error> {
        let src = src_dir.as_ref();
        let dst = dst_dir.as_ref();
        crate::persist::validate_data_dir(src)?;
        crate::persist::validate_data_dir(dst)?;
        let src_norm = std::fs::canonicalize(src).unwrap_or_else(|_| src.to_path_buf());
        let dst_norm = std::fs::canonicalize(dst).unwrap_or_else(|_| dst.to_path_buf());
        if src == dst || src_norm == dst_norm {
            return Err(Error::runtime(
                "clone_at_gen: destination directory must differ from source directory",
            ));
        }
        for marker in [
            "head",
            "snapshot",
            "log",
            "LOCK",
            "cold",
            "wal_archive",
            "manifest.json",
            "DISK_LOCK",
            "segments",
        ] {
            if dst.join(marker).exists() {
                return Err(Error::runtime(format!(
                    "clone_at_gen: destination '{}' already contains database artifact '{marker}'",
                    dst.display()
                )));
            }
        }
        let base_cat = crate::catalog::fixture();
        let mut store = crate::persist::with_wal_encryption_scope(encryption.as_ref(), || {
            crate::persist::recover_store_at_gen(src, &base_cat, target_gen)
        })?;
        let mut catalog = base_cat;
        store.merge_extras_into(&mut catalog);
        let hash = catalog.hash_str().to_string();
        let snap = store.try_capture_snapshot(&hash)?;
        crate::persist::ensure_dir(dst)?;
        crate::persist::with_wal_encryption_scope(encryption.as_ref(), || {
            crate::persist::write_snapshot(dst, &snap)
        })?;
        crate::persist::write_head(
            dst,
            &crate::persist::Head {
                r#gen: snap.r#gen,
                catalog_hash: hash,
                embed_id: snap.embed_id.clone(),
            },
        )?;
        let mut open_cfg = if crate::persist::archive_dir(src).exists() {
            OpenOpts::default().with_pitr()
        } else {
            OpenConfig::from(OpenOpts::default())
        };
        if let Some(enc) = encryption {
            open_cfg = open_cfg.with_wal_encryption(enc);
        }
        Self::open_with(dst, open_cfg)
    }

    /// Open a durable database with at-rest ChaCha20-Poly1305 AEAD WAL & snapshot encryption.
    pub fn open_encrypted(
        path: impl AsRef<Path>,
        encryption: crate::persist::WalEncryptionConfig,
    ) -> Result<Self, Error> {
        Self::open_with(path, OpenOpts::default().with_wal_encryption(encryption))
    }

    /// Rotate the active ChaCha20-Poly1305 WAL & snapshot AEAD key to `(new_key_id, new_key)`.
    ///
    /// Checkpoints any uncompacted WAL frames cleanly first, switches the active encryption key,
    /// writes a fresh encrypted snapshot under `new_key_id`, and re-keys `wal_archive` + `mirror_dir`
    /// if configured so retiring an old compromised key never breaks PITR or leaves stale ciphertext.
    pub fn rotate_wal_key(&mut self, new_key_id: u16, new_key: [u8; 32]) -> Result<(), Error> {
        self.require_ddl_col(None)?;
        if self.persist.is_none() {
            return Err(Error::runtime(
                "rotate_wal_key requires an open durable database with WalEncryptionConfig",
            ));
        }
        // 1. Flush any uncompacted active `log` cleanly under the existing keyring first so FD
        //    offsets, `wal_index`, `log.fec`, and `wal_archive` stay 100% consistent if I/O fails.
        if self.persist.as_ref().is_some_and(|p| p.log_bytes > 0) {
            self.checkpoint()?;
        }
        let (dir, sync, has_archive, mirror_dir_opt, cfg) = {
            let persist = self.persist.as_mut().unwrap();
            let mut cfg = persist
                .encryption
                .clone()
                .unwrap_or_else(|| crate::persist::WalEncryptionConfig::new(new_key_id, new_key));
            cfg.rotate_key(new_key_id, new_key);
            crate::persist::register_dir_wal_encryption(&persist.dir, Some(cfg.clone()));
            persist.encryption = Some(cfg.clone());
            let mirror = persist
                .redundancy
                .as_ref()
                .and_then(|r| r.cfg.mirror_dir.clone());
            (
                persist.dir.clone(),
                persist.sync,
                persist.wal_archive.is_some(),
                mirror,
                cfg,
            )
        };
        // 2. Write a fresh snapshot sealed under `new_key_id`.
        self.checkpoint()?;
        // 3. Re-key `wal_archive` (`base.snap` + `seg-*.wal` + `seg.idx`) if present so historical
        //    PITR generations can be opened even after retiring the old key!
        if has_archive || crate::persist::archive_dir(&dir).exists() {
            crate::persist::rekey_wal_archive_if_present(&dir, &cfg, sync)?;
        }
        // 4. Sync updated snapshot/archive to Dual-WAL mirror if configured.
        if let Some(ref mirror_dir) = mirror_dir_opt {
            let _ = crate::persist::sync_directory_to_mirror(&dir, mirror_dir, sync);
        }
        Ok(())
    }

    /// Open a durable database with redundant self-healing WAL (`LIN\x07` hash chain,
    /// `RS(K, 2)` dual-parity FEC, `head.bak`, and optional Dual-WAL mirror directory).
    pub fn open_with_redundancy(
        path: impl AsRef<Path>,
        redundancy: crate::persist::WalRedundancyConfig,
    ) -> Result<Self, Error> {
        Self::open_with(path, OpenOpts::default().with_wal_redundancy(redundancy))
    }

    /// Open a durable database with maximum local redundancy + synchronous Dual-WAL mirroring.
    pub fn open_redundant(
        path: impl AsRef<Path>,
        mirror_dir: impl Into<std::path::PathBuf>,
    ) -> Result<Self, Error> {
        Self::open_with(path, OpenOpts::default().with_wal_mirror(mirror_dir))
    }

    /// Verify the `LIN\x07` rolling hash chain and dual checksums (`CRC32C + XXH32`) of the active WAL.
    pub fn verify_wal_chain(&self) -> Result<crate::persist::WalChainAuditReport, Error> {
        let Some(dir) = self
            .persist
            .as_ref()
            .map(|p| p.dir.as_path())
            .or(self.store.data_dir.as_deref())
        else {
            return Ok(crate::persist::WalChainAuditReport {
                valid: true,
                terminal_chain_crc: crate::persist::WAL_CHAIN_GENESIS,
                ..Default::default()
            });
        };
        crate::persist::verify_wal_chain(dir)
    }

    pub(crate) fn cold_bm25_engine_and_ids(
        &self,
        collection: &str,
    ) -> Result<Option<(Arc<crate::fts_engine::FtsEngineV3>, Arc<[Arc<str>]>)>, Error> {
        if !self.store.is_disk_backed(collection) {
            return Ok(None);
        }
        let Some(eng) = self.store.disk_engine_read() else {
            return Ok(None);
        };
        let Some(fields) = self.store.fts_fields(collection) else {
            return Ok(None);
        };
        let cache_key = (self.store.r#gen, eng.query_cache_gen());
        let in_savepoint = eng.has_active_savepoint();
        if !in_savepoint
            && let Some(hit) = self.cold_bm25_cache.read().ok().and_then(|m| {
                m.get(collection)
                    .filter(|(k, _, _)| *k == cache_key)
                    .map(|(_, engine, ids)| (Arc::clone(engine), Arc::clone(ids)))
            })
        {
            return Ok(Some(hit));
        }
        let est = eng.count_table(collection);
        let mut rows_proj = Vec::with_capacity(est);
        let mut ids = Vec::with_capacity(est);
        let mut fcols: Vec<&str> = Vec::with_capacity(fields.len() + 2);
        fcols.push("id");
        for f in &fields {
            if f != "id" && !fcols.contains(&f.as_str()) {
                fcols.push(f.as_str());
            }
        }
        if self
            .catalog
            .collection(collection)
            .is_some_and(|c| c.fields.contains_key("snippet"))
            && !fcols.contains(&"snippet")
        {
            fcols.push("snippet");
        }
        let mut id_slot = crate::store::row::FieldSlot::new("id");
        eng.scan_projected(collection, Some(&fcols), |row| {
            ids.push(
                id_slot
                    .get(row)
                    .and_then(Cell::text_shared)
                    .unwrap_or_default(),
            );
            rows_proj.push(row.clone());
            Ok(true)
        })?;
        let built = Arc::new(crate::fts_engine::FtsEngineV3::build(&rows_proj, &fields));
        let ids_arc: Arc<[Arc<str>]> = ids.into();
        if !in_savepoint
            && let Ok(mut cache) = self.cold_bm25_cache.write()
        {
            cache.insert(
                collection.to_string(),
                (cache_key, Arc::clone(&built), Arc::clone(&ids_arc)),
            );
        }
        Ok(Some((built, ids_arc)))
    }

    /// Ranked multi-field `BM25F` search via **Block-Max WAND** (`FtsEngineV3`) without row re-scanning.
    pub fn search_bm25f(
        &self,
        collection: &str,
        query: &str,
        cfg: &crate::fts_engine::Bm25fConfig,
        k: usize,
    ) -> Result<Vec<(f32, Row)>, Error> {
        self.require_read_col(collection)?;
        if k == 0 {
            return Ok(Vec::new());
        }
        let has_rls = self
            .catalog
            .collection(collection)
            .and_then(|c| c.filter.as_ref())
            .is_some();
        let now = if has_rls { now_ms() } else { 0 };
        if self.store.is_disk_backed(collection) {
            let Some((v3, ids)) = self.cold_bm25_engine_and_ids(collection)? else {
                return Err(Error::runtime(format!(
                    "collection '{collection}' does not have an FTS index"
                )));
            };
            let fetch_k = if has_rls { ids.len().max(k) } else { k };
            let hits = v3.search_bm25f_wand(query, cfg, fetch_k);
            let mut out = Vec::with_capacity(k.min(hits.len()));
            for h in hits {
                let Some(id) = ids.get(h.doc_id as usize) else {
                    continue;
                };
                if let Some(r) = self.store.disk_point_row(collection, "id", id.as_ref()) {
                    if has_rls && !self.row_passes_col_filter(collection, &r, now) {
                        continue;
                    }
                    out.push((h.score, r));
                    if out.len() >= k {
                        break;
                    }
                }
            }
            return Ok(out);
        }
        let fetch_k = if has_rls {
            k.saturating_mul(8).max(128)
        } else {
            k
        };
        let hits = self.search_bm25f_hits(collection, query, cfg, fetch_k)?;
        let rows = self.store.collection(collection);
        Ok(hits
            .into_iter()
            .filter_map(|h| {
                let r = rows.get(h.doc_id as usize)?;
                if has_rls && !self.row_passes_col_filter(collection, r, now) {
                    return None;
                }
                Some((h.score, r.clone()))
            })
            .take(k)
            .collect())
    }

    /// Ranked `BM25F` `(doc_id, score)` hits via **Block-Max WAND** without cloning `Row`s.
    pub fn search_bm25f_hits(
        &self,
        collection: &str,
        query: &str,
        cfg: &crate::fts_engine::Bm25fConfig,
        k: usize,
    ) -> Result<Vec<crate::fts_engine::FtsScoredHit>, Error> {
        self.require_read_col(collection)?;
        if self.store.is_disk_backed(collection) {
            let Some((v3, ids)) = self.cold_bm25_engine_and_ids(collection)? else {
                return Err(Error::runtime(format!(
                    "collection '{collection}' does not have an FTS index"
                )));
            };
            let has_rls = self
                .catalog
                .collection(collection)
                .and_then(|c| c.filter.as_ref())
                .is_some();
            if !has_rls {
                return Ok(v3.search_bm25f_wand(query, cfg, k));
            }
            let now = now_ms();
            let raw = v3.search_bm25f_wand(query, cfg, ids.len().max(k));
            return Ok(raw
                .into_iter()
                .filter(|h| {
                    ids.get(h.doc_id as usize)
                        .and_then(|id| self.store.disk_point_row(collection, "id", id.as_ref()))
                        .is_some_and(|r| self.row_passes_col_filter(collection, &r, now))
                })
                .take(k)
                .collect());
        }
        let Some(fts) = self.store.fts_get(collection) else {
            return Err(Error::runtime(format!(
                "collection '{collection}' does not have an FTS index"
            )));
        };
        let rows = self.store.collection(collection);
        let eng = fts.engine_v3(rows);
        let has_rls = self
            .catalog
            .collection(collection)
            .and_then(|c| c.filter.as_ref())
            .is_some();
        if !has_rls {
            return Ok(eng.search_bm25f_wand(query, cfg, k));
        }
        let now = now_ms();
        let raw = eng.search_bm25f_wand(query, cfg, rows.len().max(k));
        Ok(raw
            .into_iter()
            .filter(|h| {
                rows.get(h.doc_id as usize)
                    .is_some_and(|r| self.row_passes_col_filter(collection, r, now))
            })
            .take(k)
            .collect())
    }

    /// Exact positional phrase search (`"write ahead log"`), optionally restricted to `field_filter`.
    pub fn search_phrase(
        &self,
        collection: &str,
        phrase: &str,
        field_filter: Option<&str>,
        cfg: &crate::fts_engine::Bm25fConfig,
        k: usize,
    ) -> Result<Vec<(f32, Row)>, Error> {
        self.require_read_col(collection)?;
        if k == 0 {
            return Ok(Vec::new());
        }
        let has_rls = self
            .catalog
            .collection(collection)
            .and_then(|c| c.filter.as_ref())
            .is_some();
        let now = if has_rls { now_ms() } else { 0 };
        if self.store.is_disk_backed(collection) {
            let Some((v3, ids)) = self.cold_bm25_engine_and_ids(collection)? else {
                return Err(Error::runtime(format!(
                    "collection '{collection}' does not have an FTS index"
                )));
            };
            let fetch_k = if has_rls { ids.len().max(k) } else { k };
            let hits = v3.search_phrase(phrase, field_filter, cfg, fetch_k);
            let mut out = Vec::with_capacity(k.min(hits.len()));
            for h in hits {
                let Some(id) = ids.get(h.doc_id as usize) else {
                    continue;
                };
                if let Some(r) = self.store.disk_point_row(collection, "id", id.as_ref()) {
                    if has_rls && !self.row_passes_col_filter(collection, &r, now) {
                        continue;
                    }
                    out.push((h.score, r));
                    if out.len() >= k {
                        break;
                    }
                }
            }
            return Ok(out);
        }
        let Some(fts) = self.store.fts_get(collection) else {
            return Err(Error::runtime(format!(
                "collection '{collection}' does not have an FTS index"
            )));
        };
        let rows = self.store.collection(collection);
        let eng = fts.engine_v3(rows);
        let fetch_k = if has_rls { rows.len().max(k) } else { k };
        let hits = eng.search_phrase(phrase, field_filter, cfg, fetch_k);
        Ok(hits
            .into_iter()
            .filter_map(|h| {
                let r = rows.get(h.doc_id as usize)?;
                if has_rls && !self.row_passes_col_filter(collection, r, now) {
                    return None;
                }
                Some((h.score, r.clone()))
            })
            .take(k)
            .collect())
    }

    /// Positional proximity search (`NEAR/max_slop`) over `collection`.
    pub fn search_proximity(
        &self,
        collection: &str,
        query: &str,
        max_slop: u32,
        ordered: bool,
        field_filter: Option<&str>,
        cfg: &crate::fts_engine::Bm25fConfig,
        k: usize,
    ) -> Result<Vec<(f32, Row)>, Error> {
        self.require_read_col(collection)?;
        if k == 0 {
            return Ok(Vec::new());
        }
        let has_rls = self
            .catalog
            .collection(collection)
            .and_then(|c| c.filter.as_ref())
            .is_some();
        let now = if has_rls { now_ms() } else { 0 };
        if self.store.is_disk_backed(collection) {
            let Some((v3, ids)) = self.cold_bm25_engine_and_ids(collection)? else {
                return Err(Error::runtime(format!(
                    "collection '{collection}' does not have an FTS index"
                )));
            };
            let fetch_k = if has_rls { ids.len().max(k) } else { k };
            let hits = v3.search_proximity(query, max_slop, ordered, field_filter, cfg, fetch_k);
            let mut out = Vec::with_capacity(k.min(hits.len()));
            for h in hits {
                let Some(id) = ids.get(h.doc_id as usize) else {
                    continue;
                };
                if let Some(r) = self.store.disk_point_row(collection, "id", id.as_ref()) {
                    if has_rls && !self.row_passes_col_filter(collection, &r, now) {
                        continue;
                    }
                    out.push((h.score, r));
                    if out.len() >= k {
                        break;
                    }
                }
            }
            return Ok(out);
        }
        let Some(fts) = self.store.fts_get(collection) else {
            return Err(Error::runtime(format!(
                "collection '{collection}' does not have an FTS index"
            )));
        };
        let rows = self.store.collection(collection);
        let eng = fts.engine_v3(rows);
        let fetch_k = if has_rls { rows.len().max(k) } else { k };
        let hits = eng.search_proximity(query, max_slop, ordered, field_filter, cfg, fetch_k);
        Ok(hits
            .into_iter()
            .filter_map(|h| {
                let r = rows.get(h.doc_id as usize)?;
                if has_rls && !self.row_passes_col_filter(collection, r, now) {
                    return None;
                }
                Some((h.score, r.clone()))
            })
            .take(k)
            .collect())
    }

    /// Persist redundant cold `mmap` FTS v3 segments (`fts/<col>.seg` + `.seg.bak`) for `collection`.
    pub fn spill_fts_to_cold_mmap(&mut self, collection: &str) -> Result<(), Error> {
        self.require_ddl_col(Some(collection))?;
        if collection == "docs" {
            self.store.flush_fts_deferred_docs();
        }
        let Some(dir) = self
            .persist
            .as_ref()
            .map(|p| p.dir.clone())
            .or_else(|| self.store.data_dir.clone())
        else {
            return Err(Error::runtime(
                "spill_fts_to_cold_mmap requires a durable data directory",
            ));
        };
        if self.store.is_disk_backed(collection) {
            let Some((v3, _)) = self.cold_bm25_engine_and_ids(collection)? else {
                return Err(Error::runtime(format!(
                    "collection '{collection}' does not have an FTS index"
                )));
            };
            return crate::fts_engine::write_fts_v3_redundant(
                &dir,
                collection,
                self.store.r#gen,
                &v3,
            );
        }
        let Some(fts) = self.store.fts_get(collection) else {
            return Err(Error::runtime(format!(
                "collection '{collection}' does not have an FTS index"
            )));
        };
        let rows = self.store.collection(collection);
        let eng = fts.engine_v3(rows);
        crate::fts_engine::write_fts_v3_redundant(&dir, collection, self.store.r#gen, eng)
    }

    /// Open the zero-copy cold `mmap` FTS v3 segment (`fts/<col>.seg` with `.seg.bak` failover).
    pub fn open_cold_fts_mmap(
        &self,
        collection: &str,
    ) -> Result<crate::fts_engine::MmapFtsSegment, Error> {
        self.require_read_col(collection)?;
        let Some(dir) = self
            .persist
            .as_ref()
            .map(|p| p.dir.as_path())
            .or(self.store.data_dir.as_deref())
        else {
            return Err(Error::runtime(
                "open_cold_fts_mmap requires a durable data directory",
            ));
        };
        crate::fts_engine::MmapFtsSegment::open_redundant(dir, collection)
    }

    /// Scrub all 128-doc block `CRC32C + XXH32` checksums in `fts/<col>.seg` + `.seg.bak`,
    /// healing damaged blocks from the surviving twin or rebuilding from live `Store` rows.
    pub fn scrub_and_heal_fts(
        &self,
        collection: &str,
    ) -> Result<crate::fts_engine::FtsSegmentHealthReport, Error> {
        self.require_ddl_col(Some(collection))?;
        let Some(dir) = self
            .persist
            .as_ref()
            .map(|p| p.dir.as_path())
            .or(self.store.data_dir.as_deref())
        else {
            return Err(Error::runtime(
                "scrub_and_heal_fts requires a durable data directory",
            ));
        };
        let fallback = self.store.fts_get(collection).map(|fts| {
            let fields = fts.fields.clone();
            (self.store.r#gen, self.store.collection(collection), fields)
        });
        match fallback {
            Some((g, rows, ref fields)) => crate::fts_engine::scrub_and_heal_fts_segment(
                dir,
                collection,
                Some((g, rows, fields)),
            ),
            None => crate::fts_engine::scrub_and_heal_fts_segment(dir, collection, None),
        }
    }

    /// Open a durable **read-only follower** (hot standby).
    pub fn open_follower(path: impl AsRef<Path>) -> Result<Self, Error> {
        Self::open_follower_with(path, OpenOpts::default())
    }

    pub fn open_follower_with(
        path: impl AsRef<Path>,
        opts: impl Into<OpenConfig>,
    ) -> Result<Self, Error> {
        let mut db = Self::open_with(path, opts)?;
        db.follower = true;
        Ok(db)
    }

    /// Write a portable backup into `data_dir` and open it as a follower.
    ///
    /// Stages snapshot, head, and empty log files so an I/O fault (`ENOSPC`) or interrupted
    /// transfer never leaves a half-written active follower directory (`LIN-1417`, `LIN-1697`).
    pub fn bootstrap_follower(
        backup: impl AsRef<Path>,
        data_dir: impl AsRef<Path>,
    ) -> Result<Self, Error> {
        let snap = crate::persist::read_backup(backup.as_ref())?;
        let dir = data_dir.as_ref();
        crate::persist::validate_data_dir(dir)?;
        let parent = dir
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent).map_err(crate::persist::io_err)?;

        // Check any directory-scoped FaultFs attached to `dir` before staging.
        crate::persist::fault_fs::check_path_op(
            crate::persist::FaultOp::Write,
            &dir.join(crate::persist::SNAPSHOT_NAME),
            64,
        )
        .map_err(crate::persist::io_err_from_os)?;

        let stage_dir = parent.join(format!(
            ".{}.bootstrap-{}-{}.tmp",
            dir.file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("follower"),
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&stage_dir);

        let stage_res = (|| -> Result<(), Error> {
            crate::persist::ensure_dir(&stage_dir)?;
            crate::persist::write_snapshot(&stage_dir, &snap)?;
            crate::persist::write_head(
                &stage_dir,
                &crate::persist::Head {
                    r#gen: snap.r#gen,
                    catalog_hash: snap.catalog_hash.clone(),
                    embed_id: snap.embed_id.clone(),
                },
            )?;
            let staged_log = stage_dir.join(crate::persist::LOG_NAME);
            crate::persist::fault_fs::check_path_op(
                crate::persist::FaultOp::Append,
                &dir.join(crate::persist::LOG_NAME),
                0,
            )
            .map_err(crate::persist::io_err_from_os)?;
            std::fs::write(&staged_log, []).map_err(crate::persist::io_err)?;
            crate::persist::sync_dir_checked(&stage_dir)?;

            if !dir.exists() {
                crate::persist::fault_fs::check_path_op(crate::persist::FaultOp::Rename, dir, 0)
                    .map_err(crate::persist::io_err_from_os)?;
                std::fs::rename(&stage_dir, dir).map_err(crate::persist::io_err)?;
                let _ = crate::persist::sync_dir_checked(parent);
            } else {
                crate::persist::ensure_dir(dir)?;
                for name in [
                    crate::persist::SNAPSHOT_NAME,
                    crate::persist::HEAD_NAME,
                    crate::persist::LOG_NAME,
                ] {
                    let dst = dir.join(name);
                    crate::persist::fault_fs::check_path_op(
                        crate::persist::FaultOp::Rename,
                        &dst,
                        0,
                    )
                    .map_err(crate::persist::io_err_from_os)?;
                    std::fs::rename(stage_dir.join(name), &dst).map_err(crate::persist::io_err)?;
                }
                crate::persist::sync_dir_checked(dir)?;
                let _ = std::fs::remove_dir_all(&stage_dir);
            }
            Ok(())
        })();

        if let Err(err) = stage_res {
            let _ = std::fs::remove_dir_all(&stage_dir);
            return Err(err);
        }
        Self::open_follower(dir)
    }

    /// Attach or remove a pluggable [`crate::persist::FaultFs`] I/O fault shim on this durable `Db` (`LIN-1705`).
    pub fn set_fault_fs(&mut self, fault_fs: Option<Arc<crate::persist::FaultFs>>) {
        if let Some(p) = self.persist.as_mut() {
            p.set_fault_fs(fault_fs);
        }
    }

    /// Return the active [`crate::persist::FaultFs`] shim if one is attached to this durable `Db`.
    pub fn fault_fs(&self) -> Option<&Arc<crate::persist::FaultFs>> {
        self.persist.as_ref().and_then(|p| p.fault_fs.as_ref())
    }

    /// Shrink excess collection, index, cache, WAL encode scratch, and thread-local row pool
    /// capacities, returning approximate freed bytes (`D07`: `LIN-0260`).
    pub fn shrink_buffers_to_fit(&mut self) -> usize {
        let mut freed = self.store.shrink_buffers_to_fit();
        self.reader_cache = None;
        self.reader_plan_cache = None;
        let pc_ex = self
            .plan_cache
            .capacity()
            .saturating_sub(self.plan_cache.len());
        freed = freed.saturating_add(pc_ex * std::mem::size_of::<(String, Prepared)>());
        self.plan_cache.shrink_to_fit();
        let qc_ex = self
            .query_cache
            .capacity()
            .saturating_sub(self.query_cache.len());
        freed = freed.saturating_add(qc_ex * std::mem::size_of::<(u64, Prepared)>());
        self.query_cache.shrink_to_fit();
        let pw_ex = self
            .pulled_wal
            .capacity()
            .saturating_sub(self.pulled_wal.len());
        freed = freed.saturating_add(pw_ex);
        self.pulled_wal.shrink_to_fit();
        *self
            .docs_projection
            .write()
            .unwrap_or_else(|e| e.into_inner()) = None;
        if let Ok(mut mirrors) = self.col_mirrors.write() {
            mirrors.clear();
            mirrors.shrink_to_fit();
        }
        if let Ok(mut vmat) = self.vec_matrices.write() {
            vmat.clear();
            vmat.shrink_to_fit();
        }
        if let Ok(mut cbm) = self.cold_bm25_cache.write() {
            cbm.clear();
            cbm.shrink_to_fit();
        }
        if let Some(p) = self.persist.as_mut() {
            let eb_ex = p.encode_buf.capacity().saturating_sub(p.encode_buf.len());
            freed = freed.saturating_add(eb_ex);
            p.encode_buf.clear();
            p.encode_buf.shrink_to_fit();
            let wi_ex = p.wal_index.capacity().saturating_sub(p.wal_index.len());
            freed = freed.saturating_add(wi_ex * std::mem::size_of::<(u64, u64)>());
            p.wal_index.shrink_to_fit();
        }
        freed = freed.saturating_add(crate::store::value::purge_thread_row_pools());
        freed
    }

    /// Execute a DML statement (`insert`, `update`, `delete`) atomically and return exact
    /// pre-mutation `old_rows` and post-mutation `new_rows` (`D07`: `LIN-0275`).
    pub fn execute_returning(&mut self, src: &str) -> Result<ReturningReceipt, Error> {
        if self.read_only {
            return Err(Error::permission_denied(
                "read-only database: writes not allowed",
            ));
        }
        if self.follower {
            return Err(Error::runtime(
                "follower: read-only — apply_wal for replication, open primary for writes",
            ));
        }
        let mut tx = self.transaction()?;
        let receipt = tx.execute_returning(src)?;
        tx.commit()?;
        Ok(receipt)
    }

    /// Open an encrypted durable data dir as a read-only snapshot using `encryption`.
    pub fn open_read_encrypted(
        path: impl AsRef<Path>,
        encryption: crate::persist::WalEncryptionConfig,
    ) -> Result<ReadDb, Error> {
        crate::persist::with_wal_encryption_scope(Some(&encryption), || Self::open_read(path))
    }

    /// Open a durable data dir as a read-only snapshot (no log truncate / no head write).
    pub fn open_read(path: impl AsRef<Path>) -> Result<ReadDb, Error> {
        let t0 = Instant::now();
        let catalog = crate::catalog::fixture();
        let (store, lock, store_phases) = Store::open_read_with_profiled(path, &catalog)?;
        let mut catalog = catalog;
        store.merge_extras_into(&mut catalog);
        let embedder = Self::default_embedder(&catalog);
        let mut inner = Self {
            catalog,
            store,
            persist: None,
            reader_lock: Some(lock),
            plan_cache: FxHashMap::default(),
            query_cache: FxHashMap::default(),
            seen_dml_hashes: [0; 16],
            cold_program_packs: None,
            pending_insert_rows: None,
            quotas: Quotas::default(),
            reopen: store_phases.into(),
            append_rows: 0,
            append_ms: 0.0,
            pins: BTreeMap::new(),
            pulled_wal: Vec::new(),
            follower: false,
            read_only: false,
            capability_policy: None,
            embedder: Some(embedder),
            reader_cache: None,
            reader_plan_cache: None,
            declared_cols: Default::default(),
            catalog_soa: false,
            strict_embed_dim: false,
            docs_projection: Default::default(),
            col_mirrors: Default::default(),
            vec_matrices: Default::default(),
            cold_bm25_cache: Default::default(),
            mat_views: Default::default(),
            interval_indexes: Default::default(),
            #[cfg(feature = "gpu")]
            gpu: None,
            #[cfg(feature = "gpu")]
            gpu_cache: Default::default(),
        };
        inner.reopen.total_ms = t0.elapsed().as_secs_f64() * 1000.0;
        Ok(ReadDb {
            inner: Arc::new(inner),
            plan_cache: Arc::new(std::sync::RwLock::new(FxHashMap::default())),
            query_cache: Arc::new(std::sync::RwLock::new(FxHashMap::default())),
        })
    }

    pub fn close(&mut self) -> Result<(), Error> {
        if let Some(mut p) = self.persist.take() {
            self.store.checkpoint(&mut p)?;
        } else if self.store.is_native_disk()
            && let Some(d) = self.store.disk.as_mut()
        {
            d.engine_mut().checkpoint()?;
        }
        self.reader_lock = None;
        Ok(())
    }

    /// Force a durable checkpoint + log compaction (no-op if in-memory).
    pub fn checkpoint(&mut self) -> Result<(), Error> {
        if let Some(p) = self.persist.as_mut() {
            self.store.checkpoint(p)?;
        } else if self.store.is_native_disk()
            && let Some(d) = self.store.disk.as_mut()
        {
            d.engine_mut().checkpoint()?;
        }
        Ok(())
    }

    pub fn is_durable(&self) -> bool {
        self.persist.is_some() || self.store.is_native_disk()
    }

    /// Start a fluent [`DbBuilder`] (`LIN-1445`).
    pub fn builder() -> DbBuilder {
        DbBuilder::new()
    }

    /// True when this database was opened in strict read-only mode (`DbBuilder::read_only(true)`).
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Inspect runtime storage, durability, cold-tier, GPU, and codec capabilities (`LIN-1447`, `LIN-1448`).
    pub fn capabilities(&self) -> StorageCapabilities {
        let (sync_mode, cold_persist) = match self.persist.as_ref() {
            Some(p) => (p.sync, p.cold),
            None => (SyncMode::Full, false),
        };
        #[cfg(feature = "gpu")]
        let gpu_enabled = self.gpu.is_some();
        #[cfg(not(feature = "gpu"))]
        let gpu_enabled = false;

        StorageCapabilities {
            durable: self.is_durable(),
            read_only: self.read_only,
            follower: self.follower,
            cold_tier: cold_persist || self.store.disk.is_some(),
            gpu_enabled,
            has_embedder: self.embedder.is_some(),
            embedder_id: self
                .embedder
                .as_ref()
                .map(|e| e.id().to_string())
                .unwrap_or_else(|| self.catalog.embed_id.clone()),
            strict_embed_dim: self.strict_embed_dim,
            sync_mode,
            spill_enabled: self.quotas.spill_enabled,
            supported_wal_codecs: crate::persist::CodecCapabilities::supported_wal_codecs(),
        }
    }

    /// True when opened via [`Self::open_follower`] / [`Self::bootstrap_follower`].
    pub fn is_follower(&self) -> bool {
        self.follower
    }

    /// Attach a [`CapabilityPolicy`](crate::security::CapabilityPolicy) to enforce on reads, writes, DDL, and I/O (`A-04`).
    pub fn with_capability_policy(mut self, policy: crate::security::CapabilityPolicy) -> Self {
        self.set_capability_policy(Some(policy));
        self
    }

    /// Update or clear the runtime [`CapabilityPolicy`](crate::security::CapabilityPolicy) (`A-04`).
    pub fn set_capability_policy(&mut self, policy: Option<crate::security::CapabilityPolicy>) {
        self.capability_policy = policy.map(Arc::new);
        self.clear_plan_cache();
        self.reader_cache = None;
        self.reader_plan_cache = None;
    }

    /// Return the configured [`CapabilityPolicy`](crate::security::CapabilityPolicy), if any.
    pub fn capability_policy(&self) -> Option<&crate::security::CapabilityPolicy> {
        self.capability_policy.as_deref()
    }

    #[inline]
    pub(crate) fn check_capability_stmts(&self, stmts: &[Stmt]) -> Result<(), Error> {
        if let Some(policy) = &self.capability_policy {
            policy.check_stmts_allowed_with_catalog(stmts, &self.catalog)?;
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn require_read_col(&self, collection: &str) -> Result<(), Error> {
        if let Some(policy) = &self.capability_policy {
            policy.check_stmt_allowed("query", Some(collection))?;
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn require_ddl_col(&self, collection: Option<&str>) -> Result<(), Error> {
        if self.read_only {
            return Err(Error::permission_denied(
                "read-only database: DDL / maintenance not allowed",
            ));
        }
        if self.follower {
            return Err(Error::runtime("follower is read-only"));
        }
        if let Some(policy) = &self.capability_policy {
            policy.check_stmt_allowed("ddl", collection)?;
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn enforces_dml_rls(&self, collection: &str) -> bool {
        self.capability_policy
            .as_ref()
            .is_some_and(|p| !p.allow_bypass_rls)
            && self
                .catalog
                .collection(collection)
                .and_then(|c| c.filter.as_ref())
                .is_some()
    }

    #[inline]
    pub(crate) fn check_row_dml_rls(
        &self,
        collection: &str,
        row: &Row,
        now: i64,
    ) -> Result<(), Error> {
        if self.enforces_dml_rls(collection) && !self.row_passes_col_filter(collection, row, now) {
            return Err(Error::permission_denied(format!(
                "permission denied: row violates RLS filter policy on collection `{collection}`"
            ))
            .with_collection(collection));
        }
        Ok(())
    }

    /// Current commit generation.
    pub fn r#gen(&self) -> u64 {
        self.store.r#gen
    }

    /// Freeze a consistent in-memory snapshot at the current `gen` for concurrent readers.
    pub fn reader(&mut self) -> ReadDb {
        if self.store.has_deferred_doc_ops() {
            self.store.flush_fts_deferred_docs();
        }
        if self.store.facts_rows_stale {
            self.store.ensure_facts_rows();
        }
        let cache_key = (
            self.store.r#gen,
            self.store.docs_epoch,
            self.store.collections.epoch(),
            self.store.collections.len(),
            self.store.edges.epoch(),
            self.store.facts_len(),
        );
        if let Some((k, cached)) = &self.reader_cache
            && *k == cache_key
        {
            return cached.clone();
        }
        let mirrors = self
            .col_mirrors
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let cat_sig = (
            self.catalog.runtime_hash_u64(),
            self.catalog.fks.len(),
            self.catalog.guards.len(),
        );
        let (shared_plans, shared_queries) = match &self.reader_plan_cache {
            Some((sig, plans, queries)) if *sig == cat_sig => {
                (Arc::clone(plans), Arc::clone(queries))
            }
            _ => {
                let plans = Arc::new(std::sync::RwLock::new(FxHashMap::default()));
                let queries = Arc::new(std::sync::RwLock::new(FxHashMap::default()));
                self.reader_plan_cache = Some((cat_sig, Arc::clone(&plans), Arc::clone(&queries)));
                (plans, queries)
            }
        };
        let rdb = ReadDb {
            inner: Arc::new(Self {
                catalog: self.catalog.clone(),
                store: self.store.clone_mem(),
                persist: None,
                reader_lock: None,
                plan_cache: FxHashMap::default(),
                query_cache: FxHashMap::default(),
                seen_dml_hashes: [0; 16],
                cold_program_packs: None,
                pending_insert_rows: None,
                quotas: self.quotas,
                reopen: self.reopen,
                append_rows: 0,
                append_ms: 0.0,
                pins: BTreeMap::new(),
                pulled_wal: Vec::new(),
                follower: false,
                read_only: false,
                capability_policy: self.capability_policy.clone(),
                embedder: self.embedder.clone(),
                reader_cache: None,
                reader_plan_cache: None,
                declared_cols: self.declared_cols.clone(),
                catalog_soa: self.catalog_soa,
                strict_embed_dim: self.strict_embed_dim,
                docs_projection: Default::default(),
                col_mirrors: std::sync::RwLock::new(mirrors),
                vec_matrices: Arc::clone(&self.vec_matrices),
                cold_bm25_cache: Arc::clone(&self.cold_bm25_cache),
                mat_views: Arc::clone(&self.mat_views),
                interval_indexes: Arc::clone(&self.interval_indexes),
                #[cfg(feature = "gpu")]
                gpu: self.gpu.clone(),
                #[cfg(feature = "gpu")]
                gpu_cache: Default::default(),
            }),
            plan_cache: shared_plans,
            query_cache: shared_queries,
        };
        self.reader_cache = Some((cache_key, rdb.clone()));
        rdb
    }

    /// Ship WAL frames with `gen > since` (follower / network).
    pub fn export_wal_since(&self, since: u64) -> Result<Vec<u8>, Error> {
        if let Some(policy) = self.capability_policy() {
            policy.check_stmt_allowed("export_wal", None)?;
            if !policy.per_collection.is_empty() {
                return Err(Error::permission_denied(
                    "permission denied: `export_wal` forbidden under scoped per-collection policy",
                )
                .with_operation("export_wal"));
            }
        }
        let Some(p) = self.persist.as_ref() else {
            return Ok(Vec::new());
        };
        if p.wal_archive.is_some()
            && p.wal_index
                .first()
                .is_none_or(|&(first_g, _)| first_g > since.saturating_add(1))
        {
            return crate::persist::export_archived_wal_since(&p.dir, since);
        }
        if p.has_segment_packs {
            return crate::persist::export_wal_since(&p.dir, since);
        }
        crate::persist::export_wal_since_indexed(&p.dir, since, &p.wal_index)
    }

    /// Look up the `(dir, start_offset, end_offset, cur_gen)` byte range in `log` for
    /// frames strictly newer than `since` in `O(log N)` without performing file I/O.
    pub(crate) fn wal_export_window(
        &self,
        since: u64,
    ) -> Option<(std::path::PathBuf, u64, u64, u64)> {
        let p = self.persist.as_ref()?;
        if p.has_segment_packs {
            return None;
        }
        let &(last_gen, _) = p.wal_index.last()?;
        if last_gen <= since || last_gen != self.store.r#gen {
            return None;
        }
        let idx = p.wal_index.partition_point(|&(g, _)| g <= since);
        let &(first_gen, start_offset) = p.wal_index.get(idx)?;
        if first_gen > since.saturating_add(1) {
            return None;
        }
        if idx == 0 && p.wal_index.first().is_none_or(|&(_, off)| off != 0) {
            return None;
        }
        if start_offset >= p.log_bytes {
            return None;
        }
        Some((p.dir.clone(), start_offset, p.log_bytes, self.store.r#gen))
    }

    /// Apply shipped WAL frames.
    pub fn apply_wal(&mut self, frames: &[u8]) -> Result<usize, Error> {
        if self.persist.is_some() && !self.follower {
            return Err(Error::runtime(
                "apply_wal: refused on durable primary — use open_follower / bootstrap_follower",
            ));
        }
        if self.read_only && !self.follower {
            return Err(Error::permission_denied(
                "read-only database: apply_wal not allowed",
            ));
        }
        if let Some(policy) = self.capability_policy() {
            policy.check_stmt_allowed("import", None)?;
        }

        let follower_enc = self.persist.as_ref().and_then(|p| p.encryption.clone());
        let mut to_apply: Vec<(&[u8], crate::persist::LogRecord)> = Vec::new();
        let mut next_needed = self.store.r#gen + 1;
        crate::persist::with_wal_encryption_scope(follower_enc.as_ref(), || {
            crate::persist::for_each_wal_frame_raw(frames, |raw, rec| {
                if rec.r#gen < next_needed {
                    return Ok(());
                }
                if rec.r#gen != next_needed {
                    return Err(Error::runtime(format!(
                        "apply_wal: gap — need gen {}, got {} (follower at {})",
                        next_needed, rec.r#gen, self.store.r#gen
                    )));
                }
                next_needed += 1;
                to_apply.push((raw, rec));
                Ok(())
            })
        })?;

        if to_apply.is_empty() {
            return Ok(0);
        }

        if self.persist.is_some() {
            let mut sealed_owned: Vec<Vec<u8>> = Vec::new();
            let effective_slices: Vec<&[u8]> = if let Some(ref enc_cfg) = follower_enc {
                sealed_owned.reserve(to_apply.len());
                for &(raw, _) in &to_apply {
                    match crate::persist::seal_wal_frame_slice_if_needed(enc_cfg, raw)? {
                        Some(s) => sealed_owned.push(s),
                        None => sealed_owned.push(raw.to_vec()),
                    }
                }
                sealed_owned.iter().map(Vec::as_slice).collect()
            } else {
                to_apply.iter().map(|&(raw, _)| raw).collect()
            };
            let raw_len: usize = effective_slices.iter().map(|r| r.len()).sum();
            if let Some(p) = self.persist.as_mut()
                && p.log_bytes + (raw_len as u64) > self.quotas.max_log_bytes
            {
                self.store.checkpoint(p)?;
            }
            if let Some(p) = self.persist.as_mut() {
                let prev_offset = p.log_bytes;
                let append_sync = p.append_sync();
                if effective_slices.len() == 1 {
                    crate::persist::append_validated_frames(
                        &mut p.log,
                        effective_slices[0],
                        append_sync,
                        &mut p.log_bytes,
                    )?;
                } else {
                    let slices: Vec<std::io::IoSlice<'_>> = effective_slices
                        .iter()
                        .map(|raw| std::io::IoSlice::new(raw))
                        .collect();
                    crate::persist::append_validated_frame_slices(
                        &mut p.log,
                        &slices,
                        raw_len,
                        append_sync,
                        &mut p.log_bytes,
                    )?;
                }
                let mut cur_offset = prev_offset;
                for (raw_slice, &(_, ref rec)) in effective_slices.iter().zip(to_apply.iter()) {
                    p.wal_index.push((rec.r#gen, cur_offset));
                    cur_offset += raw_slice.len() as u64;
                }
                p.note_frames_appended(prev_offset)?;
                p.writes_since_snapshot += to_apply.len() as u32;
            }
        }

        let n = to_apply.len();
        let mut saw_schema = false;
        for (_, rec) in to_apply {
            if pack_has_schema(&rec.pack) {
                saw_schema = true;
            }
            match rec.pack {
                Pack::AppendFactsBulk { s, p, o } => {
                    self.store.append_facts_spo_bulk_owned(s, p, o);
                }
                other => {
                    self.store.apply_pack(&other);
                }
            }
            self.store.next_id = rec.next_id;
            self.store.r#gen = rec.r#gen;
        }
        if saw_schema {
            self.store.merge_extras_into(&mut self.catalog);
            self.store.ensure_fts(&self.catalog);
        }
        if let Some(mut m) = self.col_mirrors.write().ok() {
            m.clear();
        }
        if let Some(mut v) = self.vec_matrices.write().ok() {
            v.clear();
        }
        if let Some(mut mv) = self.mat_views.write().ok() {
            mv.clear();
        }
        if let Some(mut iv) = self.interval_indexes.write().ok() {
            iv.clear();
        }
        #[cfg(feature = "gpu")]
        if let Ok(mut gc) = self.gpu_cache.lock() {
            *gc = Default::default();
        }
        if let Some(p) = self.persist.as_mut() {
            if saw_schema {
                p.catalog_hash = self.catalog.hash_str().to_string();
            }
            self.store.maybe_checkpoint(p)?;
        }
        if saw_schema {
            self.clear_plan_cache();
        }
        self.reader_cache = None;
        Ok(n)
    }

    pub fn stats(&self) -> Stats {
        let (log_bytes, writes_since_snapshot, sync_normal, cold) = match self.persist.as_ref() {
            Some(p) => (
                p.log_bytes,
                p.writes_since_snapshot,
                p.sync == SyncMode::Normal,
                p.cold,
            ),
            None if self.store.is_native_disk() => {
                let wb = self
                    .store
                    .disk_engine_read()
                    .map(|eng| eng.wal_bytes)
                    .unwrap_or(0);
                (wb, 0, false, true)
            }
            None => (0, 0, false, false),
        };
        Stats {
            r#gen: self.store.r#gen,
            docs: self.store.get_col_count("docs"),
            facts: self.store.facts_len(),
            edges: self.store.total_edge_count(),
            next_id: self.store.next_id,
            log_bytes,
            reopen_ms: self.reopen.total_ms as u64,
            reopen: self.reopen,
            append_rows: self.append_rows,
            append_ms: self.append_ms,
            writes_since_snapshot,
            sync_normal,
            cold,
        }
    }

    fn total_rows(&self) -> usize {
        self.store.row_count()
    }

    pub(crate) fn check_quotas(&self) -> Result<(), Error> {
        let rows = self.total_rows();
        if rows > self.quotas.max_rows {
            return Err(Error::runtime(format!(
                "quota: rows {rows} > max_rows {}",
                self.quotas.max_rows
            )));
        }
        let edges = self.store.total_edge_count();
        if edges > self.quotas.max_edges {
            return Err(Error::runtime(format!(
                "quota: edges {edges} > max_edges {}",
                self.quotas.max_edges
            )));
        }
        if let Some(p) = self.persist.as_ref()
            && p.log_bytes > self.quotas.max_log_bytes
        {
            return Err(Error::runtime(format!(
                "quota: log_bytes {} > max_log_bytes {}",
                p.log_bytes, self.quotas.max_log_bytes
            )));
        }
        Ok(())
    }

    /// Write a portable JSON backup of the current memory image.
    pub fn export_backup(&mut self, path: impl AsRef<Path>) -> Result<(), Error> {
        if self.read_only {
            return Err(Error::permission_denied(
                "read-only database: export_backup not allowed",
            ));
        }
        let target_path = if let Some(policy) = self.capability_policy() {
            policy.check_stmt_allowed("export_backup", None)?;
            policy.validate_sandboxed_path(path.as_ref())?
        } else {
            path.as_ref().to_path_buf()
        };
        if !self.follower
            && let Some(p) = self.persist.as_mut()
        {
            self.store.checkpoint(p)?;
        } else if !self.follower
            && self.store.is_native_disk()
            && !self.store.has_any_edges()
            && self.store.facts_len() == 0
        {
            self.checkpoint()?;
            if let Some(eng) = self.store.disk_engine_read() {
                return eng.export_portable_backup_file(&target_path);
            }
        }
        let hash = self.catalog.hash_str().to_string();
        let log_offset = self
            .persist
            .as_ref()
            .and_then(|p| p.log.metadata().ok().map(|m| m.len()))
            .unwrap_or(0);
        let snap = self.store.try_capture_snapshot_at(hash, log_offset)?;
        crate::persist::write_backup(&target_path, &snap)
    }

    /// Load a backup file into a fresh in-memory Db.
    pub fn import_backup(path: impl AsRef<Path>) -> Result<Self, Error> {
        let snap = crate::persist::read_backup(path.as_ref())?;
        let store = Store::from_snapshot(std::path::Path::new("."), snap)?;
        let mut catalog = crate::catalog::fixture();
        store.merge_extras_into(&mut catalog);
        Ok(Self::bare(catalog, store))
    }

    /// Import backup into a durable data directory (replaces store files).
    pub fn import_backup_into(
        backup: impl AsRef<Path>,
        data_dir: impl AsRef<Path>,
    ) -> Result<Self, Error> {
        Self::import_backup_into_checked(backup, data_dir, true)
    }

    /// Import backup into a durable data directory. When `overwrite` is `false`, refuses
    /// to clobber an existing non-empty directory.
    pub fn import_backup_into_checked(
        backup: impl AsRef<Path>,
        data_dir: impl AsRef<Path>,
        overwrite: bool,
    ) -> Result<Self, Error> {
        let dir = data_dir.as_ref();
        if !overwrite
            && dir.exists()
            && std::fs::read_dir(dir)
                .map_err(|e| Error::runtime(format!("persist: {e}")))?
                .next()
                .is_some()
        {
            return Err(Error::runtime(format!(
                "refusing to overwrite non-empty data directory '{}' (pass --force to overwrite)",
                dir.display()
            )));
        }
        let snap = crate::persist::read_backup(backup.as_ref())?;
        crate::persist::ensure_dir(dir)?;
        crate::persist::write_snapshot(dir, &snap)?;
        crate::persist::write_head(
            dir,
            &crate::persist::Head {
                r#gen: snap.r#gen,
                catalog_hash: snap.catalog_hash.clone(),
                embed_id: snap.embed_id.clone(),
            },
        )?;
        let log_path = dir.join(crate::persist::LOG_NAME);
        std::fs::write(&log_path, []).map_err(|e| Error::runtime(format!("persist: {e}")))?;
        Self::open(dir)
    }

    pub fn clear_plan_cache(&mut self) {
        self.plan_cache.clear();
        self.query_cache.clear();
        self.seen_dml_hashes = [0; 16];
        self.reader_plan_cache = None;
        *self
            .docs_projection
            .write()
            .unwrap_or_else(|e| e.into_inner()) = None;
        if let Ok(mut guard) = self.vec_matrices.write() {
            guard.clear();
        }
    }

    #[inline]
    pub(crate) fn note_dml_seen(&mut self, src: &str) -> bool {
        let mut hasher = FxHasher::default();
        src.hash(&mut hasher);
        let h = hasher.finish().max(1);
        let slot = &mut self.seen_dml_hashes[(h as usize) & 15];
        if *slot == h {
            true
        } else {
            *slot = h;
            false
        }
    }

    #[inline]
    pub(crate) fn insert_plan_cache(&mut self, key: String, prep: Prepared) {
        if self.plan_cache.len() >= PLAN_CACHE_MAX {
            self.plan_cache.clear();
        }
        self.plan_cache.insert(key, prep);
    }

    fn query_cache_key(&self, q: &Query) -> u64 {
        let mut h = FxHasher::default();
        self.catalog.runtime_hash_u64().hash(&mut h);
        q.hash(&mut h);
        h.finish()
    }

    /// Compile a fluent [`Query`] once; cache hit skips typecheck/plan.
    pub fn prepare_query(&mut self, q: &Query) -> Result<Prepared, Error> {
        let key = self.query_cache_key(q);
        if let Some(p) = self.query_cache.get(&key)
            && matches!(&*p.stmts, [Stmt::Query(cached)] if cached == q)
        {
            return Ok(p.clone());
        }
        let prepared = self.prepare_stmt(Stmt::Query(q.clone()))?;
        if self.query_cache.len() >= PLAN_CACHE_MAX {
            self.query_cache.clear();
        }
        self.query_cache.insert(key, prepared.clone());
        Ok(prepared)
    }

    /// Parse, typecheck, and plan once. Reuse via [`Prepared::run`] / [`Self::run_prepared`].
    pub fn prepare(&mut self, src: &str) -> Result<Prepared, Error> {
        if let Some(p) = self.plan_cache.get(src) {
            return Ok(p.clone());
        }
        let prepared = self.prepare_uncached(src)?;
        self.insert_plan_cache(src.to_string(), prepared.clone());
        Ok(prepared)
    }

    fn prepare_uncached(&self, src: &str) -> Result<Prepared, Error> {
        if src.len() > self.quotas.max_query_bytes {
            return Err(Error::new(format!(
                "query length {} exceeds max_query_bytes quota {}",
                src.len(),
                self.quotas.max_query_bytes
            )));
        }
        let stmts = parse::parse_program_with_limits(
            src,
            self.quotas.max_query_bytes,
            self.quotas.max_ast_depth,
        )?;
        let mut prepared = self.prepare_stmts(stmts)?;
        prepared.src = src.to_string();
        Ok(prepared)
    }

    /// Typecheck + plan a program already parsed as AST (no string cache).
    pub fn prepare_stmts(&self, stmts: Vec<Stmt>) -> Result<Prepared, Error> {
        let ast_bytes = crate::ast::estimate_ast_bytes(&stmts);
        if ast_bytes > self.quotas.max_ast_bytes {
            return Err(Error::new(format!(
                "prepared AST size {} exceeds max_ast_bytes quota {}",
                ast_bytes, self.quotas.max_ast_bytes
            )));
        }
        self.check_capability_stmts(&stmts)?;
        self.prepare_stmts_checked(stmts)
    }

    pub(crate) fn prepare_stmts_checked(&self, stmts: Vec<Stmt>) -> Result<Prepared, Error> {
        let _re_guard = crate::eval::RegexQuotaScope::enter(self.quotas.max_regex_bytes);
        let (_, staged) = check::check_program(&stmts, &self.catalog)?;
        let plan_cat = staged.as_ref().unwrap_or(&self.catalog);
        let plan = Arc::new(plan::plan_program(&stmts, plan_cat)?);
        let writes = stmts.iter().any(stmt_writes);
        let append_only = writes && stmts.iter().all(|s| stmt_append_only(s) || !stmt_writes(s));
        let schema = stmts.iter().any(stmt_schema);
        let has_params = stmts.iter().any(stmt_has_param);
        let point_get = if !has_params
            && stmts.len() == 1
            && let Stmt::Query(q) = &stmts[0]
            && !writes
        {
            Self::try_extract_point_get(q, plan_cat, &self.store).map(Arc::new)
        } else {
            None
        };
        let point_graph = if !has_params
            && stmts.len() == 1
            && let Stmt::Query(q) = &stmts[0]
            && !writes
            && point_get.is_none()
        {
            Self::try_extract_point_graph(q, plan_cat, &self.store).map(Arc::new)
        } else {
            None
        };
        let agg_plan = if !has_params
            && stmts.len() == 1
            && let Stmt::Query(q) = &stmts[0]
            && !writes
            && point_get.is_none()
            && point_graph.is_none()
        {
            Self::try_extract_agg_plan(q, plan_cat).map(Arc::new)
        } else {
            None
        };
        let scan_project = if !has_params
            && stmts.len() == 1
            && let Stmt::Query(q) = &stmts[0]
            && !writes
            && point_get.is_none()
            && point_graph.is_none()
            && agg_plan.is_none()
        {
            Self::try_extract_scan_project(q, plan_cat).map(Arc::new)
        } else {
            None
        };
        let point_delete = if !has_params && stmts.len() == 1 {
            Self::try_extract_point_delete(&stmts[0], &self.catalog, &self.store).map(Arc::new)
        } else {
            None
        };
        let point_update = if !has_params && stmts.len() == 1 {
            Self::try_extract_point_update(&stmts[0], &self.catalog, &self.store).map(Arc::new)
        } else {
            None
        };
        let append_facts = if !has_params && stmts.len() == 1 {
            Self::try_extract_append_facts(&stmts[0]).map(Arc::new)
        } else {
            None
        };
        Ok(Prepared {
            src: String::new(),
            stmts: Arc::from(stmts),
            plan,
            catalog_hash: self.catalog.runtime_hash_u64(),
            writes,
            append_only,
            schema,
            has_params,
            point_get,
            point_graph,
            scan_project,
            agg_plan,
            point_delete,
            point_update,
            append_facts,
        })
    }

    pub fn prepare_stmt(&self, stmt: Stmt) -> Result<Prepared, Error> {
        self.prepare_stmts(vec![stmt])
    }

    pub fn run_stmt(&mut self, stmt: Stmt) -> Result<Handle, Error> {
        let prepared = self.prepare_stmt(stmt)?;
        self.run_prepared(&prepared)
    }

    pub fn run_stmts(&mut self, stmts: Vec<Stmt>) -> Result<Handle, Error> {
        let prepared = self.prepare_stmts(stmts)?;
        self.run_prepared(&prepared)
    }

    /// Execute independent source snippets atomically as one commit.
    pub fn run_group<I, S>(&mut self, sources: I) -> Result<Handle, Error>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut stmts = Vec::new();
        for source in sources {
            stmts.extend(parse::parse_program(source.as_ref())?);
        }
        self.run_stmts(stmts)
    }

    /// Run independent sources one after another, each atomic on its own exactly as with
    /// [`Db::execute`], but with a single WAL sync for the whole group instead of one per
    /// statement. No result may be reported to its caller before this returns: a statement
    /// is durable only once the group sync has succeeded, and if that sync fails every
    /// statement that had succeeded is reported as failed.
    ///
    /// Only [`SyncMode::Full`] changes behaviour; other modes and non-durable databases
    /// just run the sources in order.
    pub fn execute_group_sync<S: AsRef<str>>(&mut self, sources: &[S]) -> Vec<Result<Done, Error>> {
        self.group_sync(sources.len(), |db, i| {
            db.run_src_ext(sources[i].as_ref(), false)
        })
        .into_iter()
        .map(|r| r.map(|h| h.done))
        .collect()
    }

    /// Run `body` (a group of `n` commits) with per-commit fsync deferred, then make the
    /// whole group durable with one sync. An error means the group reached the log but
    /// was not confirmed durable: no commit of the group may be acknowledged.
    pub(crate) fn with_group_sync(
        &mut self,
        n: usize,
        body: impl FnOnce(&mut Self),
    ) -> Result<(), Error> {
        let deferred = n > 1
            && self.persist.as_mut().is_some_and(|p| {
                if p.sync == SyncMode::Full {
                    p.sync = SyncMode::Normal;
                    true
                } else {
                    false
                }
            });
        body(self);
        if deferred && let Some(p) = self.persist.as_mut() {
            p.sync = SyncMode::Full;
            crate::persist::durable_sync(&p.log)
                .map_err(|e| Error::runtime(format!("group commit sync failed: {e}")))?;
            if let Some(ref red) = p.redundancy
                && let Some(ref mlog) = red.mirror_log
            {
                crate::persist::durable_sync(mlog)
                    .map_err(|e| Error::runtime(format!("mirror group commit sync failed: {e}")))?;
            }
        }
        Ok(())
    }

    fn group_sync(
        &mut self,
        n: usize,
        mut run: impl FnMut(&mut Self, usize) -> Result<Handle, Error>,
    ) -> Vec<Result<Handle, Error>> {
        let savepoint = if n > 1
            && self
                .persist
                .as_ref()
                .is_some_and(|p| p.sync == SyncMode::Full)
        {
            let p = self.persist.as_ref().unwrap();
            Some((
                Box::new(self.store.mem_backup()),
                Box::new(self.catalog.clone()),
                self.store.r#gen,
                p.log_bytes,
                p.wal_index.len(),
                p.writes_since_snapshot,
            ))
        } else {
            None
        };
        let mut results: Vec<Result<Handle, Error>> = Vec::with_capacity(n);
        let synced = self.with_group_sync(n, |db| {
            results.extend((0..n).map(|i| run(db, i)));
        });
        if let Err(err) = synced {
            if let Some((
                mem_bak,
                cat_bak,
                base_gen,
                saved_log_bytes,
                saved_idx_len,
                saved_writes,
            )) = savepoint
            {
                self.rollback(Undo::Full(mem_bak), Some(cat_bak), base_gen);
                if let Some(p) = self.persist.as_mut() {
                    // The rollback truncate must itself be durable: after a failed
                    // fsync the kernel may already have dropped the dirty pages, so a
                    // bare `set_len` can be lost by a subsequent crash and resurrect a
                    // torn prefix of the failed group on replay — commits the callers
                    // were told had failed. A truncate failure is reported, not
                    // swallowed.
                    if let Err(trunc_err) =
                        p.rollback_to_offset(saved_log_bytes, crate::persist::SyncMode::Full)
                    {
                        let combined = Error::runtime(format!(
                            "group commit sync failed ({err}); WAL rollback truncate also failed: {trunc_err}"
                        ));
                        for r in &mut results {
                            *r = Err(combined.clone());
                        }
                        return results;
                    }
                    p.wal_index.truncate(saved_idx_len);
                    p.writes_since_snapshot = saved_writes;
                    p.catalog_hash = self.catalog.hash_str().to_string();
                }
            }
            for r in &mut results {
                if r.is_ok() {
                    *r = Err(err.clone());
                }
            }
        }
        results
    }

    #[inline]
    fn try_fast_docs_id_title_get(&self, prepared: &Prepared) -> Option<Handle> {
        let pg = prepared.point_get.as_ref()?;
        if !pg.is_docs_id_title
            || self.store.disk.is_some()
            || !self.store.fts_deferred_doc_swaps.is_empty()
        {
            return None;
        }
        let idx = match pg.prepared_idx {
            Some(i)
                if i < self.store.docs_id.len()
                    && (self.store.docs_epoch == pg.prepared_docs_epoch
                        || self.store.docs_id[i].as_ref() == pg.key.as_str()) =>
            {
                i
            }
            _ => self.store.row_index("docs", &pg.key)?,
        };
        if idx >= self.store.docs_id.len() || idx >= self.store.docs_title.len() {
            return None;
        }
        let rows = crate::store::take_single_id_title_vec_with_arcs(
            &self.store.docs_id[idx],
            &self.store.docs_title[idx],
        );
        Some(Handle {
            plan: Arc::clone(&prepared.plan),
            rows,
            done: Done {
                r#gen: self.store.r#gen,
                n: 1,
            },
            message: None,
            ms: 0.0,
        })
    }

    #[inline]
    pub fn run_prepared(&mut self, prepared: &Prepared) -> Result<Handle, Error> {
        let result = (|| {
            self.check_capability_stmts(&prepared.stmts)?;
            if prepared.is_stale_for(self) {
                let fresh = self.prepare_stmts_checked(prepared.stmts.to_vec())?;
                return self.run_prepared(&fresh);
            }
            if let Some(h) = self.try_fast_docs_id_title_get(prepared) {
                return Ok(h);
            }
            self.run_prepared_ext(prepared, true)
        })();
        self.finish_cold_read(result)
    }

    pub(crate) fn execute_prepared(&mut self, prepared: &Prepared) -> Result<Done, Error> {
        let result = self.run_prepared_ext(prepared, false);
        Ok(self.finish_cold_read(result)?.done)
    }

    /// Point DML on a disk-backed collection can go through the engine overlay (no promotion
    /// into memory) when the WAL is the main persist log (or native disk / staged overlay) and
    /// nothing needs in-memory row positions: no HNSW graph to maintain. Callers must rule out
    /// unique-key changes themselves.
    pub(crate) fn disk_overlay_point_dml(&self, collection: &str) -> bool {
        self.catalog.constraints.is_empty()
            && !self.enforces_dml_rls(collection)
            && self
                .catalog
                .collection(collection)
                .is_none_or(|c| !c.has_extended_validation(&self.catalog))
            && (self.persist.is_some()
                || self.store.is_native_disk()
                || self.cold_program_packs.is_some())
            && self.store.can_apply_disk_overlay(collection)
    }

    /// `delete <collection>[pred]` against a disk-backed collection without promoting it.
    /// Same contract as the in-memory path: CAS is required unless the collection is
    /// append-only, every matched row must carry the expected hash, and no match is an error.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn cold_overlay_delete(
        &mut self,
        collection: &str,
        pred: &Pred,
        cas: Option<&str>,
        cas_each: bool,
        mut cas_written: Option<&mut FxHashSet<(String, String)>>,
        plan: &Arc<Plan>,
        want_rows: bool,
    ) -> Result<Handle, Error> {
        let t0 = Instant::now();
        let now = if pred_needs_now(pred) { now_ms() } else { 0 };
        let append_only = self
            .catalog
            .collection(collection)
            .is_some_and(|c| c.append_only);
        if !append_only && cas.is_none() && !cas_each {
            return Err(Error::runtime("delete requires cas"));
        }
        let rows = {
            let Some(eng) = self.store.disk_engine_read() else {
                return Err(Error::runtime("disk engine lock poisoned"));
            };
            eng.query_filter(collection, Some(pred), None, None, now)?
        };
        if rows.is_empty() {
            return Err(Error::runtime("delete: no matching row"));
        }
        self.ensure_not_referenced(collection, &rows)?;
        if !append_only && cas_each {
            if let Some(written) = cas_written.as_deref() {
                for row in &rows {
                    if let Some(id) = row_text(row, "id")
                        && written.contains(&(collection.to_string(), id.to_string()))
                    {
                        return Err(Error::runtime(format!(
                            "cas mismatch: row {id} changed mid-pack"
                        )));
                    }
                }
            }
        } else if !append_only && let Some(cas) = cas {
            for row in &rows {
                let got = row_text(row, "hash").unwrap_or("");
                if got != cas {
                    return Err(Error::runtime(format!(
                        "cas mismatch: expected {cas:?}, found {got:?}"
                    )));
                }
            }
        }
        if let Some(written) = cas_written.as_deref_mut() {
            for row in &rows {
                if let Some(id) = row_text(row, "id") {
                    written.insert((collection.to_string(), id.to_string()));
                }
            }
        }
        let n = rows.len();
        let pack = Pack::Delete {
            collection: collection.to_string(),
            rows,
        };
        let Pack::Delete { rows, .. } = self.commit_disk_overlay_pack(pack)? else {
            unreachable!("commit_disk_overlay_pack returns its input pack");
        };
        let rows = if want_rows { rows } else { Vec::new() };
        if !rows.is_empty() {
            self.check_output_quota(&rows)?;
        }
        Ok(Handle {
            plan: Arc::clone(plan),
            rows,
            done: Done {
                r#gen: self.store.r#gen,
                n,
            },
            message: None,
            ms: t0.elapsed().as_secs_f64() * 1000.0,
        })
    }

    /// `insert <collection> ...` into a disk-backed collection without promoting it: rows go
    /// to the engine overlay after the same checks the in-memory path performs (duplicate
    /// id, unique keys, foreign keys, row quota). Returns `None` when a unique key cannot be
    /// verified against the disk engine, so the caller falls back to the in-memory path.
    pub(crate) fn cold_overlay_insert(
        &mut self,
        collection: &str,
        records: &[crate::ast::Record],
        cas_written: Option<&mut FxHashSet<(String, String)>>,
        plan: &Arc<Plan>,
        want_rows: bool,
    ) -> Result<Option<Handle>, Error> {
        self.cold_overlay_insert_edges(collection, records, &[], cas_written, plan, want_rows)
    }

    /// [`Self::cold_overlay_insert`] with the statement's `edge` clauses: edges start at the
    /// first inserted row, exactly as in the in-memory path, and are logged in the same pack.
    /// Edges live in memory; the overlay savepoint remembers how many there were, so a
    /// rolled-back program or transaction drops the ones it added.
    fn cold_overlay_insert_edges(
        &mut self,
        collection: &str,
        records: &[crate::ast::Record],
        edges: &[crate::ast::InsertEdge],
        cas_written: Option<&mut FxHashSet<(String, String)>>,
        plan: &Arc<Plan>,
        want_rows: bool,
    ) -> Result<Option<Handle>, Error> {
        let edges_need_now = edges.iter().any(|e| match &e.target {
            crate::ast::EdgeTarget::Value(v) => value_needs_now(v),
            crate::ast::EdgeTarget::Page(_) => false,
        });
        let now = if edges_need_now || records.iter().any(record_needs_now) {
            now_ms()
        } else {
            0
        };
        let rows: Vec<Row> = records
            .iter()
            .map(|rec| {
                let mut row = crate::store::acquire_row();
                for (k, v) in &rec.fields {
                    row.insert(k.as_str(), value_cell(v, now));
                }
                row
            })
            .collect();
        self.cold_overlay_insert_rows(collection, rows, edges, now, cas_written, plan, want_rows)
    }

    /// Core of [`Self::cold_overlay_insert_edges`], shared with [`Self::insert_batch`]:
    /// `rows` are the new rows with absent fields left out. Returns `None` (nothing
    /// written, no id allocated) when a key has semantics this path does not reproduce.
    #[allow(clippy::too_many_arguments)]
    fn cold_overlay_insert_rows(
        &mut self,
        collection: &str,
        mut rows: Vec<Row>,
        edges: &[crate::ast::InsertEdge],
        now: i64,
        mut cas_written: Option<&mut FxHashSet<(String, String)>>,
        plan: &Arc<Plan>,
        want_rows: bool,
    ) -> Result<Option<Handle>, Error> {
        if !self.catalog.constraints.is_empty() || self.enforces_dml_rls(collection) {
            return Ok(None);
        }
        let t0 = Instant::now();
        // Unique constraints, composite and partial ones included, are checked against the
        // disk engine.
        let Some(unique_keys) = self.store.disk_unique_keys(collection) else {
            return Ok(None);
        };
        let key_now = if unique_keys.iter().any(|k| k.pred.is_some()) {
            now_ms()
        } else {
            0
        };
        for row in &rows {
            // Vector keys are left to the in-memory path; decide before any id is allocated.
            if unique_keys.iter().any(|k| !k.supports(row)) {
                return Ok(None);
            }
        }
        let n = rows.len();
        let total = self.total_rows();
        if total + n > self.quotas.max_rows {
            return Err(Error::runtime(format!(
                "quota: rows {} > max_rows {}",
                total + n,
                self.quotas.max_rows
            )));
        }
        let has_fks = self.catalog.fks.iter().any(|fk| fk.from_col == collection);
        for row in &mut rows {
            if row.get("id").and_then(Cell::text).is_none() {
                row.insert("id", Cell::text_arc(self.store.alloc_id()));
            }
            if row.get("hash").and_then(Cell::text).is_none()
                && let Some(body) = row.get("body").and_then(Cell::text)
            {
                let h = content_hash_inline(body);
                row.insert("hash", Cell::SmallText(h));
            }
        }
        {
            // One engine guard for the whole batch, ids borrowed from the rows.
            let eng = self.store.disk_engine_read();
            let mut seen_ids: FxHashSet<&str> = FxHashSet::default();
            seen_ids.reserve(rows.len());
            let mut seen_keys: FxHashSet<(usize, String)> = FxHashSet::default();
            let mut fk_watchers = if has_fks {
                self.batch_fk_watchers(collection)
            } else {
                smallvec::SmallVec::new()
            };
            for row in &rows {
                let id = row_text(row, "id").unwrap_or("");
                if !seen_ids.insert(id)
                    || eng.as_ref().is_some_and(|e| e.exists_by_id(collection, id))
                {
                    return Err(Error::runtime(format!("duplicate id: {id}")));
                }
                for (ki, key) in unique_keys.iter().enumerate() {
                    // Outside a partial index's predicate the row is not constrained.
                    let Some(text) = key.indexed_text(row, key_now) else {
                        continue;
                    };
                    if !seen_keys.insert((ki, text))
                        || self
                            .store
                            .disk_unique_conflict(collection, key, row, None, key_now)
                    {
                        return Err(Error::runtime(
                            if collection == "docs" && key.fields == ["uri"] {
                                format!("duplicate uri: {}", row_text(row, "uri").unwrap_or(""))
                            } else {
                                format!("unique index {}: duplicate key", key.label(collection))
                            },
                        ));
                    }
                }
                if !fk_watchers.is_empty() {
                    self.check_row_fks_dedup(collection, row, &mut fk_watchers)?;
                }
            }
        }
        if let Some(written) = cas_written.as_deref_mut() {
            for row in &rows {
                if let Some(id) = row_text(row, "id") {
                    written.insert((collection.to_string(), id.to_string()));
                }
            }
        }
        self.maybe_embed_rows(collection, &mut rows)?;
        let new_edges: Vec<crate::store::Edge> = match rows.first().and_then(|r| row_text(r, "id"))
        {
            Some(from_id) if !edges.is_empty() => edges
                .iter()
                .map(|e| crate::store::Edge {
                    rel: e.rel.clone(),
                    from: from_id.to_string(),
                    to: match &e.target {
                        // A page target resolves to the document's id when it exists.
                        crate::ast::EdgeTarget::Page(uri) => {
                            self.doc_id_for_key(uri).unwrap_or_else(|| uri.clone())
                        }
                        crate::ast::EdgeTarget::Value(v) => value_text(v, now),
                    },
                })
                .collect(),
            _ => Vec::new(),
        };
        let rows = if n == 1 {
            let pack = Pack::Insert {
                collection: collection.to_string(),
                row: rows.pop().unwrap_or_default(),
                edges: new_edges,
            };
            if !want_rows
                && edges.is_empty()
                && self.cold_program_packs.is_none()
                && self.persist.is_some()
            {
                self.commit_disk_overlay_pack_discard(pack)?;
                Vec::new()
            } else {
                match self.commit_disk_overlay_pack(pack)? {
                    Pack::Insert { row, .. } if want_rows => vec![row],
                    _ => Vec::new(),
                }
            }
        } else {
            let ranges = split_cold_insert_ranges(&rows);
            if ranges.len() <= 1
                && !want_rows
                && new_edges.is_empty()
                && self.cold_program_packs.is_none()
                && self.persist.is_some()
            {
                let pack = crate::persist::rows_to_insert_pack(collection, &rows, Vec::new());
                {
                    let p = self.persist.as_mut().expect("persist checked");
                    self.store.durable_commit(p, pack)?;
                }
                self.store.apply_disk_overlay_ops_owned(vec![
                    crate::disk::DiskWalOp::UpsertBatch {
                        table: collection.to_string(),
                        rows,
                    },
                ])?;
                self.store.r#gen = self.store.r#gen.saturating_add(1);
                if let Some(p) = self.persist.as_mut() {
                    self.store.maybe_checkpoint(p)?;
                }
                Vec::new()
            } else if ranges.len() <= 1 {
                let pack = crate::persist::rows_to_insert_pack(collection, &rows, new_edges);
                self.commit_disk_overlay_pack(pack)?;
                if want_rows { rows } else { Vec::new() }
            } else if self.cold_program_packs.is_some() {
                let mut edges_opt = Some(new_edges);
                for (start, end) in ranges {
                    let pack = crate::persist::rows_to_insert_pack(
                        collection,
                        &rows[start..end],
                        edges_opt.take().unwrap_or_default(),
                    );
                    self.store.apply_pack(&pack);
                    if let Some(packs) = self.cold_program_packs.as_mut() {
                        packs.push(pack);
                    }
                }
                if want_rows { rows } else { Vec::new() }
            } else if self.store.is_native_disk() {
                let edges_to_apply = new_edges.clone();
                let mut edges_opt = Some(new_edges);
                let mut packs = Vec::with_capacity(ranges.len());
                for (start, end) in ranges {
                    packs.push(crate::persist::rows_to_insert_pack(
                        collection,
                        &rows[start..end],
                        edges_opt.take().unwrap_or_default(),
                    ));
                }
                self.store
                    .commit_pack_to_native_disk(&Pack::Batch { packs })?;
                if !edges_to_apply.is_empty() {
                    for e in edges_to_apply {
                        let _ = self.store.append_edge_parts(&e.rel, &e.from, &e.to);
                    }
                }
                self.store.r#gen = self.store.r#gen.saturating_add(1);
                if want_rows { rows } else { Vec::new() }
            } else {
                let edges_to_apply = new_edges.clone();
                let mut edges_opt = Some(new_edges);
                let mut packs = Vec::with_capacity(ranges.len());
                for (start, end) in ranges {
                    packs.push(crate::persist::rows_to_insert_pack(
                        collection,
                        &rows[start..end],
                        edges_opt.take().unwrap_or_default(),
                    ));
                }
                let base_gen = self.store.r#gen;
                let new_gen =
                    self.durable_commit_batch_or_chunks(Pack::Batch { packs }, base_gen)?;
                let out_rows = if want_rows {
                    let cloned = rows.clone();
                    self.store.apply_disk_overlay_ops_owned(vec![
                        crate::disk::DiskWalOp::UpsertBatch {
                            table: collection.to_string(),
                            rows,
                        },
                    ])?;
                    cloned
                } else {
                    self.store.apply_disk_overlay_ops_owned(vec![
                        crate::disk::DiskWalOp::UpsertBatch {
                            table: collection.to_string(),
                            rows,
                        },
                    ])?;
                    Vec::new()
                };
                if !edges_to_apply.is_empty() {
                    for e in edges_to_apply {
                        let _ = self.store.append_edge_parts(&e.rel, &e.from, &e.to);
                    }
                }
                self.store.r#gen = new_gen;
                if let Some(p) = self.persist.as_mut() {
                    self.store.maybe_checkpoint(p)?;
                }
                out_rows
            }
        };
        if !rows.is_empty() {
            self.check_output_quota(&rows)?;
        }
        Ok(Some(Handle {
            plan: Arc::clone(plan),
            rows,
            done: Done {
                r#gen: self.store.r#gen,
                n,
            },
            message: None,
            ms: t0.elapsed().as_secs_f64() * 1000.0,
        }))
    }

    /// `update <collection>[pred] { .. }` against a disk-backed collection without promoting
    /// it. Mirrors the in-memory path: CAS, immutability guards, content hash refresh and
    /// foreign keys are checked for every matched row before anything is written.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn cold_overlay_update(
        &mut self,
        collection: &str,
        pred: Option<&Pred>,
        cas: Option<&str>,
        cas_each: bool,
        mut cas_written: Option<&mut FxHashSet<(String, String)>>,
        record: &crate::ast::Record,
        plan: &Arc<Plan>,
        want_rows: bool,
    ) -> Result<Handle, Error> {
        let t0 = Instant::now();
        if !cas_each && cas.is_none() {
            return Err(Error::runtime("update requires cas"));
        }
        let has_guards = !self.catalog.guards.is_empty();
        let needs_now = pred.is_some_and(pred_needs_now) || record_needs_now(record) || has_guards;
        let now = if needs_now { now_ms() } else { 0 };
        let before_rows = {
            let Some(eng) = self.store.disk_engine_read() else {
                return Err(Error::runtime("disk engine lock poisoned"));
            };
            eng.query_filter(collection, pred, None, None, now)?
        };
        if before_rows.is_empty() {
            return Err(Error::runtime("update: no matching row"));
        }
        let assigns_id = record.fields.iter().any(|(k, _)| k == "id");
        let old_ids: Vec<Option<String>> = before_rows
            .iter()
            .map(|r| row_text(r, "id").map(str::to_string))
            .collect();
        if cas_each {
            if let Some(written) = cas_written.as_deref() {
                for row in &before_rows {
                    if let Some(id) = row_text(row, "id")
                        && written.contains(&(collection.to_string(), id.to_string()))
                    {
                        return Err(Error::runtime(format!(
                            "cas mismatch: row {id} changed mid-pack"
                        )));
                    }
                }
            }
        } else if let Some(cas) = cas {
            for row in &before_rows {
                let got = row_text(row, "hash").unwrap_or("");
                if got != cas {
                    return Err(Error::runtime(format!(
                        "cas mismatch: expected {cas:?}, found {got:?}"
                    )));
                }
            }
        }
        let has_body = record.fields.iter().any(|(k, _)| k == "body");
        let has_fks = self.catalog.fks.iter().any(|fk| fk.from_col == collection);
        let unique_keys = self
            .store
            .unique_keys_assigned(collection, record.fields.iter().map(|(k, _)| k.as_str()));
        let mut seen_keys: FxHashSet<(usize, String)> = FxHashSet::default();
        let mut updated_rows = Vec::with_capacity(before_rows.len());
        // Same rule as the in-memory update: a changed title / body / snippet is
        // embedded again unless the statement sets the embedding itself.
        let reembed = self.update_needs_reembed(&record.fields);
        for before in before_rows {
            if has_guards {
                self.check_row_update_guards(collection, &before, &record.fields, now)?;
            }
            let old_keys: Vec<Option<String>> = unique_keys
                .iter()
                .map(|k| k.indexed_text(&before, now_ms()))
                .collect();
            let updated =
                self.patch_updated_row(collection, before, &record.fields, now, has_body, reembed)?;
            self.cold_check_unique_keys(
                collection,
                &unique_keys,
                &old_keys,
                &updated,
                &mut seen_keys,
            )?;
            if has_fks {
                self.check_row_fks(collection, &updated)?;
            }
            updated_rows.push(updated);
        }
        if assigns_id {
            self.cold_check_id_change(collection, &old_ids, &updated_rows)?;
        }
        if let Some(written) = cas_written.as_deref_mut() {
            for id in old_ids.iter().flatten() {
                written.insert((collection.to_string(), id.clone()));
            }
            for row in &updated_rows {
                if let Some(id) = row_text(row, "id") {
                    written.insert((collection.to_string(), id.to_string()));
                }
            }
        }
        let n = updated_rows.len();
        let rows = self.commit_cold_update(collection, &old_ids, updated_rows)?;
        let rows = if want_rows { rows } else { Vec::new() };
        if !rows.is_empty() {
            self.check_output_quota(&rows)?;
        }
        Ok(Handle {
            plan: Arc::clone(plan),
            rows,
            done: Done {
                r#gen: self.store.r#gen,
                n,
            },
            message: None,
            ms: t0.elapsed().as_secs_f64() * 1000.0,
        })
    }

    pub(crate) fn exec_cold_point_delete(
        &mut self,
        pd: &prepared::PointDeletePlan,
        plan: &Arc<Plan>,
        want_rows: bool,
    ) -> Result<Handle, Error> {
        let has_incoming_fk = self.catalog.fks.iter().any(|fk| fk.to_col == pd.collection);
        let can_id_only = !want_rows
            && pd.field == "id"
            && pd.collection != "facts"
            && !has_incoming_fk
            && !self.enforces_dml_rls(&pd.collection);
        let row = if can_id_only {
            if pd.append_only || pd.cas_each {
                if !self.store.disk_has_key(&pd.collection, "id", &pd.key) {
                    return Err(Error::runtime("delete: no matching row"));
                }
            } else {
                let Some(found) = self.store.disk_engine_read().and_then(|eng| {
                    eng.get_projected_by_id(&pd.collection, &pd.key, &["id", "hash"])
                        .ok()
                        .flatten()
                }) else {
                    return Err(Error::runtime("delete: no matching row"));
                };
                let got = row_text(&found, "hash").unwrap_or("");
                let cas = pd.cas.as_deref().unwrap_or("");
                if got != cas {
                    return Err(Error::runtime(format!(
                        "cas mismatch: expected {cas:?}, found {got:?}"
                    )));
                }
            }
            Row::from_parts(
                Arc::clone(crate::store::shape_id()),
                [Cell::from_text(&pd.key)],
            )
        } else {
            let Some(row) = self
                .store
                .disk_point_row(&pd.collection, &pd.field, &pd.key)
            else {
                return Err(Error::runtime("delete: no matching row"));
            };
            if self.enforces_dml_rls(&pd.collection)
                && !self.row_passes_col_filter(&pd.collection, &row, now_ms())
            {
                return Err(Error::runtime("delete: no matching row"));
            }
            if !pd.append_only && !pd.cas_each {
                let got = row_text(&row, "hash").unwrap_or("");
                let cas = pd.cas.as_deref().unwrap_or("");
                if got != cas {
                    return Err(Error::runtime(format!(
                        "cas mismatch: expected {cas:?}, found {got:?}"
                    )));
                }
            }
            self.ensure_not_referenced(&pd.collection, std::slice::from_ref(&row))?;
            row
        };
        let pack = Pack::Delete {
            collection: pd.collection.clone(),
            rows: vec![row],
        };
        let out = if want_rows {
            let Pack::Delete { rows: out, .. } = self.commit_disk_overlay_pack(pack)? else {
                unreachable!("commit_disk_overlay_pack returns its input pack");
            };
            out
        } else {
            self.commit_disk_overlay_pack_discard(pack)?;
            Vec::new()
        };
        Ok(Handle {
            plan: Arc::clone(plan),
            rows: out,
            done: Done {
                r#gen: self.store.r#gen,
                n: 1,
            },
            message: None,
            ms: 0.0,
        })
    }

    /// Uniqueness of single-column unique keys changed by a cold `update`, checked against
    /// the disk engine (and against the other rows of the same statement via `seen`).
    /// An `update` of a cold collection that assigns `id`: like the in-memory path, it may
    /// rename one row to an id no other live row holds.
    fn cold_check_id_change(
        &self,
        collection: &str,
        old_ids: &[Option<String>],
        updated: &[Row],
    ) -> Result<(), Error> {
        let eng = self.store.disk_engine_read();
        for (old, row) in old_ids.iter().zip(updated) {
            let Some(new_id) = row_text(row, "id") else {
                continue;
            };
            if old.as_deref() == Some(new_id) {
                continue;
            }
            if updated.len() > 1
                || eng
                    .as_ref()
                    .is_some_and(|e| e.exists_by_id(collection, new_id))
            {
                return Err(Error::runtime(format!("duplicate id: {new_id}")));
            }
        }
        Ok(())
    }

    /// Commit updated rows of a cold collection. Rows whose `id` changed are logged as a
    /// delete of the old id plus an upsert of the new row, in one record, since an overlay
    /// update is an upsert keyed by `id`.
    fn commit_cold_update_ext(
        &mut self,
        collection: &str,
        old_ids: &[Option<String>],
        rows: Vec<Row>,
        want_rows: bool,
    ) -> Result<Vec<Row>, Error> {
        let renamed: Vec<Row> = old_ids
            .iter()
            .zip(&rows)
            .filter_map(|(old, row)| {
                let old = old.as_deref()?;
                (row_text(row, "id") != Some(old))
                    .then(|| Row::from([("id", Cell::from_text(old))]))
            })
            .collect();
        let update = Pack::Update {
            collection: collection.to_string(),
            rows,
        };
        if renamed.is_empty() {
            if !want_rows {
                self.commit_disk_overlay_pack_discard(update)?;
                return Ok(Vec::new());
            }
            let Pack::Update { rows, .. } = self.commit_disk_overlay_pack(update)? else {
                unreachable!("commit_disk_overlay_pack returns its input pack");
            };
            return Ok(rows);
        }
        let pack = Pack::Batch {
            packs: vec![
                Pack::Delete {
                    collection: collection.to_string(),
                    rows: renamed,
                },
                update,
            ],
        };
        if !want_rows {
            self.commit_disk_overlay_pack_discard(pack)?;
            return Ok(Vec::new());
        }
        let Pack::Batch { mut packs } = self.commit_disk_overlay_pack(pack)? else {
            unreachable!("commit_disk_overlay_pack returns its input pack");
        };
        match packs.pop() {
            Some(Pack::Update { rows, .. }) => Ok(rows),
            _ => unreachable!("the update is the last pack of the batch"),
        }
    }

    fn commit_cold_update(
        &mut self,
        collection: &str,
        old_ids: &[Option<String>],
        rows: Vec<Row>,
    ) -> Result<Vec<Row>, Error> {
        self.commit_cold_update_ext(collection, old_ids, rows, true)
    }

    /// Reject an update that moves a row onto a unique key another row already holds.
    /// `old[i]` is the row's key under `keys[i]` before the update (`None` when it was
    /// not indexed): an unchanged key needs no check.
    fn cold_check_unique_keys(
        &self,
        collection: &str,
        keys: &[crate::store::DiskUniqueKey],
        old: &[Option<String>],
        updated: &Row,
        seen: &mut FxHashSet<(usize, String)>,
    ) -> Result<(), Error> {
        if keys.is_empty() {
            return Ok(());
        }
        let now = now_ms();
        for (i, key) in keys.iter().enumerate() {
            let Some(new) = key.indexed_text(updated, now) else {
                continue;
            };
            if old[i].as_deref() == Some(new.as_str()) {
                continue;
            }
            let own_id = row_text(updated, "id");
            if !seen.insert((i, new))
                || self
                    .store
                    .disk_unique_conflict(collection, key, updated, own_id, now)
            {
                return Err(Error::runtime(
                    if collection == "docs" && key.fields == ["uri"] {
                        format!("duplicate uri: {}", row_text(updated, "uri").unwrap_or(""))
                    } else {
                        format!("unique index {}: duplicate key", key.label(collection))
                    },
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn exec_cold_point_update(
        &mut self,
        pu: &prepared::PointUpdatePlan,
        plan: &Arc<Plan>,
        want_rows: bool,
    ) -> Result<Handle, Error> {
        let unique_keys = self.store.unique_keys_assigned(
            &pu.collection,
            pu.record.fields.iter().map(|(k, _)| k.as_str()),
        );
        let has_guards = self
            .catalog
            .guards
            .iter()
            .any(|g| g.collection == pu.collection);
        let will_reembed = self.update_needs_reembed(&pu.record.fields);
        let mut skip: smallvec::SmallVec<[&str; 4]> = smallvec::SmallVec::new();
        if pu.field == "id" && !has_guards {
            for (k, _) in &pu.record.fields {
                let ks = k.as_str();
                if ks != "id"
                    && (pu.cas_each || ks != "hash")
                    && !unique_keys
                        .iter()
                        .any(|uk| uk.fields.iter().any(|f| f == ks))
                {
                    skip.push(ks);
                }
            }
            if will_reembed
                && !unique_keys
                    .iter()
                    .any(|uk| uk.fields.iter().any(|f| f == "embedding"))
                && !skip.contains(&"embedding")
            {
                skip.push("embedding");
            }
        }
        let Some(before) =
            self.store
                .disk_point_row_skipping(&pu.collection, &pu.field, &pu.key, &skip)
        else {
            return Err(Error::runtime("update: no matching row"));
        };
        if !pu.cas_each {
            let got = row_text(&before, "hash").unwrap_or("");
            let cas = pu.cas.as_deref().unwrap_or("");
            if got != cas {
                return Err(Error::runtime(format!(
                    "cas mismatch: expected {cas:?}, found {got:?}"
                )));
            }
        }
        let needs_now = has_guards
            || !unique_keys.is_empty()
            || self.enforces_dml_rls(&pu.collection)
            || pu
                .record
                .fields
                .iter()
                .any(|(_, v)| eval::value_needs_now(v));
        let now = if needs_now { now_ms() } else { 0 };
        if self.enforces_dml_rls(&pu.collection)
            && !self.row_passes_col_filter(&pu.collection, &before, now)
        {
            return Err(Error::runtime("update: no matching row"));
        }
        self.check_row_update_guards(&pu.collection, &before, &pu.record.fields, now)?;
        let old_keys: smallvec::SmallVec<[Option<String>; 4]> = unique_keys
            .iter()
            .map(|k| k.indexed_text(&before, now))
            .collect();
        let mut old_ids: smallvec::SmallVec<[Option<String>; 1]> = smallvec::SmallVec::new();
        old_ids.push(row_text(&before, "id").map(str::to_string));
        let has_body = pu.record.fields.iter().any(|(k, _)| k == "body");
        let updated = self.patch_updated_row(
            &pu.collection,
            before,
            &pu.record.fields,
            now,
            has_body,
            will_reembed,
        )?;
        self.check_row_dml_rls(&pu.collection, &updated, now)?;
        self.cold_check_unique_keys(
            &pu.collection,
            &unique_keys,
            &old_keys,
            &updated,
            &mut FxHashSet::default(),
        )?;
        self.check_row_fks(&pu.collection, &updated)?;
        let updated = vec![updated];
        if pu.record.fields.iter().any(|(k, _)| k == "id") {
            self.cold_check_id_change(&pu.collection, &old_ids, &updated)?;
        }
        let out = self.commit_cold_update_ext(&pu.collection, &old_ids, updated, want_rows)?;
        Ok(Handle {
            plan: Arc::clone(plan),
            rows: out,
            done: Done {
                r#gen: self.store.r#gen,
                n: 1,
            },
            message: None,
            ms: 0.0,
        })
    }

    fn cold_program_stmts_eligible(
        &self,
        stmts: &[Stmt],
        allow_non_disk_write_check: bool,
    ) -> bool {
        let _ = allow_non_disk_write_check;
        stmts.iter().any(dml::stmt_writes)
            && stmts.iter().all(|stmt| match stmt {
                Stmt::Insert {
                    collection,
                    records,
                    edges,
                } => {
                    let _ = edges;
                    !records.is_empty() && self.disk_overlay_point_dml(collection)
                }
                Stmt::Update {
                    collection, record, ..
                } => {
                    self.disk_overlay_point_dml(collection)
                        && !record
                            .fields
                            .iter()
                            .any(|(k, _)| self.store.unique_key_needs_memory(collection, k))
                }
                Stmt::Delete { collection, .. } => self.disk_overlay_point_dml(collection),
                Stmt::Let { .. } | Stmt::Query(_) => true,
                _ => false,
            })
    }

    fn exec_cold_overlay_program_steps(
        &mut self,
        stmts: &[Stmt],
        plan: &Arc<Plan>,
        want_rows: bool,
    ) -> Result<Option<Handle>, Error> {
        let track_written = stmts.iter().any(|stmt| {
            matches!(
                stmt,
                Stmt::Update { cas_each: true, .. } | Stmt::Delete { cas_each: true, .. }
            )
        });
        let mut written: FxHashSet<(String, String)> = FxHashSet::default();
        let mut bindings: BTreeMap<String, Vec<Row>> = BTreeMap::new();
        let last_idx = stmts.len().saturating_sub(1);
        let mut last: Option<Handle> = None;
        for (i, stmt) in stmts.iter().enumerate() {
            let rows_wanted = want_rows && i == last_idx;
            let cw = if track_written {
                Some(&mut written)
            } else {
                None
            };
            match stmt {
                Stmt::Insert {
                    collection,
                    records,
                    edges,
                } => match self.cold_overlay_insert_edges(
                    collection,
                    records,
                    edges,
                    cw,
                    plan,
                    rows_wanted,
                )? {
                    Some(h) => last = Some(h),
                    None => return Ok(None),
                },
                Stmt::Update {
                    collection,
                    pred,
                    cas,
                    cas_each,
                    record,
                } => {
                    last = Some(self.cold_overlay_update(
                        collection,
                        pred.as_ref(),
                        cas.as_deref(),
                        *cas_each,
                        cw,
                        record,
                        plan,
                        rows_wanted,
                    )?);
                }
                Stmt::Delete {
                    collection,
                    pred,
                    cas,
                    cas_each,
                } => {
                    last = Some(self.cold_overlay_delete(
                        collection,
                        pred,
                        cas.as_deref(),
                        *cas_each,
                        cw,
                        plan,
                        rows_wanted,
                    )?);
                }
                Stmt::Let { name, query } => {
                    let rows = self.exec_query(query, &bindings)?;
                    let n = rows.len();
                    let out_rows = if i == last_idx {
                        if rows_wanted {
                            self.check_output_quota(&rows)?;
                            rows
                        } else {
                            Vec::new()
                        }
                    } else {
                        bindings.insert(name.clone(), rows);
                        Vec::new()
                    };
                    last = Some(Handle {
                        plan: Arc::clone(plan),
                        rows: out_rows,
                        done: Done {
                            r#gen: self.store.r#gen,
                            n,
                        },
                        message: None,
                        ms: 0.0,
                    });
                }
                Stmt::Query(q) => {
                    let mut rows = self.exec_query(q, &bindings)?;
                    let n = rows.len();
                    if !rows_wanted {
                        rows.clear();
                    }
                    if !rows.is_empty() {
                        self.check_output_quota(&rows)?;
                    }
                    last = Some(Handle {
                        plan: Arc::clone(plan),
                        rows,
                        done: Done {
                            r#gen: self.store.r#gen,
                            n,
                        },
                        message: None,
                        ms: 0.0,
                    });
                }
                _ => return Ok(None),
            }
        }
        Ok(last)
    }

    /// Execute cold-overlay DML inside an active `Transaction` (which owns the savepoint and
    /// defers WAL logging to `Transaction::commit`). Returns `Ok(None)` when the statements need
    /// the in-memory path.
    pub(crate) fn try_cold_overlay_in_tx(
        &mut self,
        stmts: &[Stmt],
        plan: &Arc<Plan>,
        base_gen: u64,
        want_rows: bool,
    ) -> Result<Option<(Handle, Option<Pack>, bool)>, Error> {
        if stmts.is_empty()
            || !stmts.iter().any(dml::stmt_writes)
            || !self.catalog.constraints.is_empty()
        {
            return Ok(None);
        }
        if self.cold_program_packs.is_some() {
            return Ok(None);
        }
        let eligible = if stmts.len() == 1 {
            match &stmts[0] {
                Stmt::Delete { collection, .. } => self.store.can_apply_disk_overlay(collection),
                Stmt::Update {
                    collection, record, ..
                } => {
                    self.store.can_apply_disk_overlay(collection)
                        && !record
                            .fields
                            .iter()
                            .any(|(k, _)| self.store.unique_key_needs_memory(collection, k))
                }
                Stmt::Insert {
                    collection,
                    records,
                    edges,
                } => {
                    let _ = edges;
                    !records.is_empty() && self.store.can_apply_disk_overlay(collection)
                }
                _ => false,
            }
        } else {
            stmts.iter().all(|stmt| match stmt {
                Stmt::Insert {
                    collection,
                    records,
                    edges,
                } => {
                    let _ = edges;
                    !records.is_empty() && self.store.can_apply_disk_overlay(collection)
                }
                Stmt::Update {
                    collection, record, ..
                } => {
                    self.store.can_apply_disk_overlay(collection)
                        && !record
                            .fields
                            .iter()
                            .any(|(k, _)| self.store.unique_key_needs_memory(collection, k))
                }
                Stmt::Delete { collection, .. } => self.store.can_apply_disk_overlay(collection),
                Stmt::Let { .. } | Stmt::Query(_) => true,
                _ => false,
            })
        };
        if !eligible {
            return Ok(None);
        }

        let t0 = Instant::now();
        self.cold_program_packs = Some(Vec::with_capacity(stmts.len()));
        let res = if stmts.len() == 1 {
            match &stmts[0] {
                Stmt::Delete {
                    collection,
                    pred,
                    cas,
                    cas_each,
                } => self
                    .cold_overlay_delete(
                        collection,
                        pred,
                        cas.as_deref(),
                        *cas_each,
                        None,
                        plan,
                        want_rows,
                    )
                    .map(Some),
                Stmt::Update {
                    collection,
                    pred,
                    cas,
                    cas_each,
                    record,
                } => self
                    .cold_overlay_update(
                        collection,
                        pred.as_ref(),
                        cas.as_deref(),
                        *cas_each,
                        None,
                        record,
                        plan,
                        want_rows,
                    )
                    .map(Some),
                Stmt::Insert {
                    collection,
                    records,
                    edges,
                } => self
                    .cold_overlay_insert_edges(collection, records, edges, None, plan, want_rows),
                _ => Ok(None),
            }
        } else {
            self.exec_cold_overlay_program_steps(stmts, plan, want_rows)
        };
        let packs = self.cold_program_packs.take().unwrap_or_default();
        let handle = match res {
            Ok(Some(h)) => h,
            Ok(None) => return Ok(None),
            Err(e) => return Err(e),
        };
        let pack = dml::fold_packs(packs);
        let wrote = pack.is_some();
        if wrote {
            if self.is_durable() {
                self.store.r#gen = base_gen.saturating_add(1);
            } else {
                self.store.r#gen = self.store.r#gen.saturating_add(1);
            }
        }
        let mut h = handle;
        h.done.r#gen = self.store.r#gen;
        h.ms = t0.elapsed().as_secs_f64() * 1000.0;
        Ok(Some((h, pack, wrote)))
    }

    /// A program of several statements targeting cold collections runs against the disk overlay
    /// under one savepoint: later statements see earlier ones, `cas each` tracks per-row mid-pack
    /// conflicts, `let` and queries bind/read overlay state, nothing is promoted into memory,
    /// the whole program is logged as one batch, and any failure rolls every statement back.
    /// Returns `None` (with nothing changed) when some statement needs the in-memory path.
    fn cold_overlay_program(
        &mut self,
        stmts: &[Stmt],
        plan: &Arc<Plan>,
        want_rows: bool,
    ) -> Result<Option<Handle>, Error> {
        if stmts.len() <= 1 || !self.cold_program_stmts_eligible(stmts, false) {
            return Ok(None);
        }
        let t0 = Instant::now();
        let saved_next_id = self.store.next_id;
        self.store.begin_disk_overlay_savepoint();
        self.cold_program_packs = Some(Vec::with_capacity(stmts.len()));
        let step = self.exec_cold_overlay_program_steps(stmts, plan, want_rows);
        let packs = self.cold_program_packs.take().unwrap_or_default();
        let base_gen = self.store.r#gen;
        let is_native = self.store.is_native_disk();
        let committed: Result<Option<(Handle, u64)>, Error> = match step {
            Ok(Some(last)) => match dml::fold_packs(packs) {
                Some(batch) => {
                    if self.persist.is_some() {
                        self.durable_commit_batch_or_chunks(batch, base_gen)
                            .map(|new_gen| Some((last, new_gen)))
                    } else if is_native {
                        self.store.rollback_disk_overlay_savepoint();
                        self.store
                            .commit_pack_to_native_disk(&batch)
                            .map(|()| Some((last, base_gen + 1)))
                    } else {
                        Err(Error::runtime("disk overlay requires a durable log"))
                    }
                }
                None => Ok(Some((last, base_gen + 1))),
            },
            Ok(None) => Ok(None),
            Err(e) => Err(e),
        };
        match committed {
            Ok(Some((mut h, new_gen))) => {
                if !is_native {
                    self.store.commit_disk_overlay_savepoint();
                }
                self.store.r#gen = new_gen;
                if let Some(p) = self.persist.as_mut() {
                    self.store.maybe_checkpoint(p)?;
                }
                h.done.r#gen = self.store.r#gen;
                h.ms = t0.elapsed().as_secs_f64() * 1000.0;
                Ok(Some(h))
            }
            Ok(None) => {
                self.store.rollback_disk_overlay_savepoint();
                self.store.next_id = saved_next_id;
                Ok(None)
            }
            Err(e) => {
                self.store.rollback_disk_overlay_savepoint();
                self.store.next_id = saved_next_id;
                Err(e)
            }
        }
    }

    pub(crate) fn durable_commit_batch_or_chunks(
        &mut self,
        combined: Pack,
        base_gen: u64,
    ) -> Result<u64, Error> {
        const SINGLE_FRAME_CAP: usize = 8 * 1024 * 1024;
        if approx_pack_wal_bytes(&combined) <= SINGLE_FRAME_CAP {
            let Some(p) = self.persist.as_mut() else {
                return Err(Error::runtime("disk overlay requires a durable log"));
            };
            self.store.r#gen = base_gen;
            self.store.durable_commit(p, combined)?;
            return Ok(base_gen.saturating_add(1));
        }
        fn flatten_packs(p: Pack, out: &mut Vec<Pack>) {
            match p {
                Pack::Batch { packs } => {
                    for sub in packs {
                        flatten_packs(sub, out);
                    }
                }
                other => out.push(other),
            }
        }
        let mut flat = Vec::new();
        flatten_packs(combined, &mut flat);
        let mut frames: Vec<Pack> = Vec::new();
        let mut cur_group: Vec<Pack> = Vec::new();
        let mut cur_bytes = 0usize;
        for p in flat {
            let pb = approx_pack_wal_bytes(&p);
            if !cur_group.is_empty() && cur_bytes + pb > SINGLE_FRAME_CAP {
                frames.push(dml::fold_packs(std::mem::take(&mut cur_group)).unwrap());
                cur_bytes = 0;
            }
            cur_bytes = cur_bytes.saturating_add(pb);
            cur_group.push(p);
        }
        if !cur_group.is_empty() {
            frames.push(dml::fold_packs(cur_group).unwrap());
        }
        let (saved_log_bytes, saved_idx_len, saved_writes) = {
            let Some(p) = self.persist.as_ref() else {
                return Err(Error::runtime("disk overlay requires a durable log"));
            };
            (p.log_bytes, p.wal_index.len(), p.writes_since_snapshot)
        };
        let n_frames = frames.len();
        let mut write_err: Option<Error> = None;
        let sync_res = self.with_group_sync(n_frames, |db| {
            db.store.r#gen = base_gen;
            for frame in frames {
                let Some(p) = db.persist.as_mut() else {
                    write_err = Some(Error::runtime("disk overlay requires a durable log"));
                    break;
                };
                if let Err(e) = db.store.durable_commit(p, frame) {
                    write_err = Some(e);
                    break;
                }
                db.store.r#gen = db.store.r#gen.saturating_add(1);
            }
        });
        if let Some(err) = write_err.or_else(|| sync_res.err()) {
            if let Some(p) = self.persist.as_mut() {
                // Same contract as `group_sync`: the rollback truncate must be durable,
                // otherwise a crash can resurrect a torn prefix of the failed batch on
                // replay. A truncate failure is reported, not swallowed.
                if let Err(trunc_err) =
                    p.rollback_to_offset(saved_log_bytes, crate::persist::SyncMode::Full)
                {
                    self.store.r#gen = base_gen;
                    return Err(Error::runtime(format!(
                        "commit failed ({err}); WAL rollback truncate also failed: {trunc_err}"
                    )));
                }
                p.wal_index.truncate(saved_idx_len);
                p.writes_since_snapshot = saved_writes;
            }
            self.store.r#gen = base_gen;
            return Err(err);
        }
        Ok(base_gen + n_frames as u64)
    }

    /// Id of the document addressed by `key` (an id or a uri), whether `docs` is in memory
    /// or on disk; a cold collection is probed through the engine, not materialized.
    fn doc_id_for_key(&self, key: &str) -> Option<String> {
        if self.store.is_disk_backed("docs") {
            let row = self
                .store
                .disk_point_row("docs", "id", key)
                .or_else(|| self.store.disk_point_row("docs", "uri", key))?;
            return row_text(&row, "id").map(str::to_string);
        }
        self.store
            .find_doc_key(key)
            .and_then(|r| row_text(r, "id"))
            .map(str::to_string)
    }

    #[inline]
    fn invalidate_disk_table_caches(&mut self, collection: &str) {
        if let Some(d) = self.store.disk.as_mut()
            && let Some(lazy) = d.tables.get_mut(collection)
            && lazy.materialized.get().is_some()
        {
            lazy.materialized = OnceLock::new();
        }
        if let Some(cold) = self.store.cold_fts_disk.remove(collection) {
            self.store
                .dirty_fts_disk
                .insert(collection.to_string(), cold.fields.clone());
            if let Some((_, saved_cold, _)) = self.store.overlay_savepoint_fts.as_mut() {
                saved_cold.entry(collection.to_string()).or_insert(cold);
            }
        }
        if let Some(fts_idx) = self.store.fts.remove(collection) {
            self.store
                .dirty_fts_disk
                .insert(collection.to_string(), fts_idx.fields.clone());
            if let Some((saved_fts, _, _)) = self.store.overlay_savepoint_fts.as_mut() {
                saved_fts.entry(collection.to_string()).or_insert(fts_idx);
            }
        }
    }

    #[inline]
    fn sync_disk_table_count(&mut self, collection: &str, nrows: usize) {
        if let Some(d) = self.store.disk.as_mut()
            && let Some(lazy) = d.tables.get_mut(collection)
        {
            lazy.row_count = nrows;
        }
        if let Some(cnt) = self.store.col_counts.get_mut(collection) {
            *cnt = nrows;
        } else {
            self.store.col_counts.insert(collection.to_string(), nrows);
        }
    }

    /// Apply `pack` to `DiskEngine`'s in-memory overlay (`MemTable` + tombstones) without a
    /// redundant `cold/wal` write + fsync when `Persist::log` already durably logged `pack`.
    fn apply_pack_disk_mem_only(&mut self, pack: &Pack) -> Result<(), Error> {
        if self.store.is_native_disk() {
            self.store.apply_pack(pack);
            return Ok(());
        }
        match pack {
            Pack::Update { collection, rows } if self.store.can_apply_disk_overlay(collection) => {
                if rows.is_empty() {
                    return Ok(());
                }
                self.invalidate_disk_table_caches(collection);
                let nrows = {
                    let d = self
                        .store
                        .disk
                        .as_mut()
                        .ok_or_else(|| Error::runtime("disk engine missing"))?;
                    let eng = d.engine_mut();
                    eng.upsert_rows_mem_only(collection, rows.clone())?;
                    eng.count_table(collection)
                };
                self.sync_disk_table_count(collection, nrows);
                Ok(())
            }
            Pack::Delete { collection, rows } if self.store.can_apply_disk_overlay(collection) => {
                if rows.is_empty() {
                    return Ok(());
                }
                self.invalidate_disk_table_caches(collection);
                let nrows = if rows.len() == 1 {
                    let Some(id) = row_text(&rows[0], "id") else {
                        return Ok(());
                    };
                    let d = self
                        .store
                        .disk
                        .as_mut()
                        .ok_or_else(|| Error::runtime("disk engine missing"))?;
                    let eng = d.engine_mut();
                    eng.delete_id_mem_only(collection, id)?;
                    eng.count_table(collection)
                } else {
                    let ids: Vec<String> = rows
                        .iter()
                        .filter_map(|r| row_text(r, "id").map(str::to_string))
                        .collect();
                    if ids.is_empty() {
                        return Ok(());
                    }
                    let d = self
                        .store
                        .disk
                        .as_mut()
                        .ok_or_else(|| Error::runtime("disk engine missing"))?;
                    let eng = d.engine_mut();
                    eng.delete_by_ids_mem_only(collection, &ids)?;
                    eng.count_table(collection)
                };
                self.sync_disk_table_count(collection, nrows);
                Ok(())
            }
            Pack::Insert {
                collection,
                row,
                edges,
            } if edges.is_empty() && self.store.can_apply_disk_overlay(collection) => {
                self.invalidate_disk_table_caches(collection);
                let nrows = {
                    let d = self
                        .store
                        .disk
                        .as_mut()
                        .ok_or_else(|| Error::runtime("disk engine missing"))?;
                    let eng = d.engine_mut();
                    eng.upsert_row_mem_only(collection, row.clone())?;
                    eng.count_table(collection)
                };
                self.sync_disk_table_count(collection, nrows);
                Ok(())
            }
            Pack::InsertBulk {
                collection,
                rows,
                edges,
            } if edges.is_empty() && self.store.can_apply_disk_overlay(collection) => {
                if rows.is_empty() {
                    return Ok(());
                }
                self.invalidate_disk_table_caches(collection);
                let nrows = {
                    let d = self
                        .store
                        .disk
                        .as_mut()
                        .ok_or_else(|| Error::runtime("disk engine missing"))?;
                    let eng = d.engine_mut();
                    eng.upsert_rows_mem_only(collection, rows.clone())?;
                    eng.count_table(collection)
                };
                self.sync_disk_table_count(collection, nrows);
                Ok(())
            }
            Pack::InsertCols {
                collection,
                fields,
                cols,
                n,
                edges,
            } if edges.is_empty() && self.store.can_apply_disk_overlay(collection) => {
                if *n == 0 {
                    return Ok(());
                }
                let built = crate::persist::cols_to_rows(fields, cols, *n as usize);
                self.invalidate_disk_table_caches(collection);
                let nrows = {
                    let d = self
                        .store
                        .disk
                        .as_mut()
                        .ok_or_else(|| Error::runtime("disk engine missing"))?;
                    let eng = d.engine_mut();
                    eng.upsert_rows_mem_only(collection, built)?;
                    eng.count_table(collection)
                };
                self.sync_disk_table_count(collection, nrows);
                Ok(())
            }
            _ => {
                self.store.apply_pack_mem_only(pack);
                Ok(())
            }
        }
    }

    #[inline]
    fn can_durable_commit_ref(pack: &Pack) -> bool {
        match pack {
            Pack::Update { .. } => true,
            Pack::Delete { collection, rows } => {
                let keys: &[&str] = if collection == "facts" {
                    &["s", "p", "o"]
                } else {
                    &["id", "uri"]
                };
                rows.iter()
                    .all(|r| r.iter().all(|(k, _)| keys.contains(&k.as_str())))
            }
            _ => false,
        }
    }

    /// Durably log `pack`, then apply it to the disk overlay. Returns the pack back.
    fn commit_disk_overlay_pack(&mut self, pack: Pack) -> Result<Pack, Error> {
        // Inside a multi-statement program or interactive transaction the pack only reaches
        // the overlay now; all packs are logged as one batch on completion/commit.
        if let Some(packs) = self.cold_program_packs.as_mut() {
            packs.push(pack.clone());
            self.store.apply_pack(&pack);
            return Ok(pack);
        }
        if self.store.is_native_disk() {
            self.store.commit_pack_to_native_disk(&pack)?;
            self.store.r#gen = self.store.r#gen.saturating_add(1);
            return Ok(pack);
        }
        let Some(p) = self.persist.as_mut() else {
            return Err(Error::runtime("disk overlay requires a durable log"));
        };
        if Self::can_durable_commit_ref(&pack) {
            self.store.durable_commit_ref(p, &pack)?;
        } else {
            self.store.durable_commit(p, pack.clone())?;
        }
        self.apply_pack_disk_mem_only(&pack)?;
        self.store.r#gen = self.store.r#gen.saturating_add(1);
        if let Some(p) = self.persist.as_mut() {
            self.store.maybe_checkpoint(p)?;
        }
        Ok(pack)
    }

    /// Durably log `pack` and move it into the disk overlay without cloning when rows aren't needed.
    fn commit_disk_overlay_pack_discard(&mut self, pack: Pack) -> Result<(), Error> {
        if let Some(packs) = self.cold_program_packs.as_mut() {
            self.store.apply_pack(&pack);
            packs.push(pack);
            return Ok(());
        }
        if self.store.is_native_disk() {
            self.store.commit_pack_to_native_disk(&pack)?;
            self.store.r#gen = self.store.r#gen.saturating_add(1);
            return Ok(());
        }
        let Some(p) = self.persist.as_mut() else {
            return Err(Error::runtime("disk overlay requires a durable log"));
        };
        if Self::can_durable_commit_ref(&pack) {
            self.store.durable_commit_ref(p, &pack)?;
        } else {
            self.store.durable_commit(p, pack.clone())?;
        }
        match pack {
            Pack::Update { collection, rows } if self.store.can_apply_disk_overlay(&collection) => {
                if !rows.is_empty() {
                    self.invalidate_disk_table_caches(&collection);
                    let nrows = {
                        let d = self
                            .store
                            .disk
                            .as_mut()
                            .ok_or_else(|| Error::runtime("disk engine missing"))?;
                        let eng = d.engine_mut();
                        eng.upsert_rows_mem_only(&collection, rows)?;
                        eng.count_table(&collection)
                    };
                    self.sync_disk_table_count(&collection, nrows);
                }
            }
            Pack::Delete { collection, rows } if self.store.can_apply_disk_overlay(&collection) => {
                if rows.len() == 1 {
                    if let Some(id) = row_text(&rows[0], "id") {
                        self.invalidate_disk_table_caches(&collection);
                        let nrows = {
                            let d = self
                                .store
                                .disk
                                .as_mut()
                                .ok_or_else(|| Error::runtime("disk engine missing"))?;
                            let eng = d.engine_mut();
                            eng.delete_id_mem_only(&collection, id)?;
                            eng.count_table(&collection)
                        };
                        self.sync_disk_table_count(&collection, nrows);
                    }
                } else if !rows.is_empty() {
                    let ids: Vec<String> = rows
                        .iter()
                        .filter_map(|r| row_text(r, "id").map(str::to_string))
                        .collect();
                    if !ids.is_empty() {
                        self.invalidate_disk_table_caches(&collection);
                        let nrows = {
                            let d = self
                                .store
                                .disk
                                .as_mut()
                                .ok_or_else(|| Error::runtime("disk engine missing"))?;
                            let eng = d.engine_mut();
                            eng.delete_by_ids_mem_only(&collection, &ids)?;
                            eng.count_table(&collection)
                        };
                        self.sync_disk_table_count(&collection, nrows);
                    }
                }
            }
            Pack::Insert {
                collection,
                row,
                edges,
            } if edges.is_empty() && self.store.can_apply_disk_overlay(&collection) => {
                self.invalidate_disk_table_caches(&collection);
                let nrows = {
                    let d = self
                        .store
                        .disk
                        .as_mut()
                        .ok_or_else(|| Error::runtime("disk engine missing"))?;
                    let eng = d.engine_mut();
                    eng.upsert_row_mem_only(&collection, row)?;
                    eng.count_table(&collection)
                };
                self.sync_disk_table_count(&collection, nrows);
            }
            other => {
                let mut ops = Vec::new();
                crate::store::checkpoint::pack_into_disk_wal_ops(other, &mut ops);
                if !ops.is_empty() {
                    let _ = self.store.apply_disk_overlay_ops_owned(ops);
                }
            }
        }
        self.store.r#gen = self.store.r#gen.saturating_add(1);
        if let Some(p) = self.persist.as_mut() {
            self.store.maybe_checkpoint(p)?;
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn can_fast_docs_wing_update(&self, pu: &prepared::PointUpdatePlan) -> bool {
        if !pu.is_docs_wing_only
            || self.is_durable()
            || self.store.is_disk_backed(&pu.collection)
            || !(pu.cas.is_some() || pu.cas_each)
        {
            return false;
        }
        let schema_ok = if self.catalog.runtime_hash_u64() == pu.prepared_cat_hash {
            pu.schema_fast_eligible
        } else {
            (self.catalog.guards.is_empty()
                || !self
                    .catalog
                    .guards
                    .iter()
                    .any(|g| g.collection == "docs" && g.field == "wing"))
                && (self.catalog.fks.is_empty()
                    || !self.catalog.fks.iter().any(|fk| fk.from_col == "docs"))
        };
        schema_ok
            && (self.store.fts.is_empty()
                || !self
                    .store
                    .fts
                    .get("docs")
                    .is_some_and(|f| f.fields.iter().any(|fld| fld == "wing")))
    }

    #[inline]
    pub(crate) fn exec_docs_wing_update_core(
        &mut self,
        pu: &prepared::PointUpdatePlan,
        idx: usize,
        want_rows: bool,
        tx_mode: bool,
    ) -> Result<(Option<Cell>, Option<u8>, Vec<Row>), Error> {
        let (has_unique_idx, wing_idx_kind) = if self.catalog.runtime_hash_u64()
            == pu.prepared_cat_hash
            && self.store.indexes.len() == pu.prepared_indexes_len
        {
            (pu.has_unique_idx, pu.wing_idx_kind)
        } else {
            prepared::classify_docs_wing_indexes(&self.store.indexes, &pu.collection)
        };
        let has_complex_idx = wing_idx_kind == prepared::WingIdxKind::Complex;
        let needs_ts = wing_idx_kind == prepared::WingIdxKind::WingTs;

        let Store {
            collections,
            docs_wing,
            indexes,
            retired_cells,
            deferred_doc_wing_updates,
            ..
        } = &mut self.store;
        let docs_col = collections.get_mut(&pu.collection).unwrap();
        let defer_wing_idx = docs_col.len() >= 64;
        let large_table = docs_col.len() >= 512;
        let row = &mut docs_col[idx];
        let shape_hit = row
            .shape_arc()
            .zip(pu.prepared_shape.as_ref())
            .is_some_and(|(a, b)| Arc::ptr_eq(a, b));
        let wing_slot_used = if shape_hit { pu.wing_slot } else { None };
        if !pu.cas_each {
            let got = if shape_hit {
                pu.hash_slot
                    .and_then(|s| row.cells_slice().get(s as usize))
                    .and_then(Cell::text)
                    .unwrap_or("")
            } else {
                row_text(row, "hash").unwrap_or("")
            };
            let cas = pu.cas.as_deref().unwrap_or("");
            if got != cas {
                return Err(Error::runtime(format!(
                    "cas mismatch: expected {cas:?}, found {got:?}"
                )));
            }
        }
        let mut dyn_arc: Option<Arc<str>> = None;
        let new_cell = if let Some((c, _)) = &pu.const_wing {
            c.clone()
        } else {
            let now = if value_needs_now(&pu.record.fields[0].1) {
                now_ms()
            } else {
                0
            };
            let cell = value_cell(&pu.record.fields[0].1, now);
            dyn_arc = Some(cell.text_shared().unwrap_or_default());
            cell
        };
        let wing_str: &str = if let Some((_, a)) = &pu.const_wing {
            a.as_ref()
        } else {
            dyn_arc.as_deref().unwrap_or("")
        };
        let mut old_keys: SmallVec<[crate::index::IndexKey; 4]> = SmallVec::new();
        if has_complex_idx {
            for live_idx in indexes.values() {
                if live_idx.def.collection == pu.collection {
                    old_keys.push(live_idx.key_of(row));
                }
            }
        }
        let ts_cell = if needs_ts {
            if shape_hit {
                pu.ts_slot
                    .and_then(|s| row.cells_slice().get(s as usize))
                    .cloned()
                    .unwrap_or(Cell::Null)
            } else {
                row.get("ts").cloned().unwrap_or(Cell::Null)
            }
        } else {
            Cell::Null
        };
        let prev_cell = if let Some(ws) = wing_slot_used
            && let Some(slot) = row.cells_mut().get_mut(ws as usize)
        {
            Some(std::mem::replace(slot, new_cell))
        } else if let Some(slot) = row.get_mut("wing") {
            Some(std::mem::replace(slot, new_cell))
        } else {
            row.insert("wing", new_cell)
        };
        let same_wing = prev_cell
            .as_ref()
            .and_then(Cell::text)
            .is_some_and(|s| s == wing_str);
        if has_complex_idx {
            let mut key_iter = old_keys.into_iter();
            for live_idx in indexes.values_mut() {
                if live_idx.def.collection == pu.collection {
                    let old_k = key_iter.next();
                    let new_k = Some(live_idx.key_of(row));
                    if let Err(e) = live_idx.update_keys(idx, old_k, new_k) {
                        if let Some(prev) = prev_cell {
                            if let Some(ws) = wing_slot_used
                                && let Some(slot) = row.cells_mut().get_mut(ws as usize)
                            {
                                *slot = prev;
                            } else {
                                row.insert("wing", prev);
                            }
                        } else {
                            row.remove("wing");
                        }
                        return Err(Error::runtime(e));
                    }
                }
            }
        } else if !same_wing && wing_idx_kind != prepared::WingIdxKind::None {
            if defer_wing_idx
                && !has_unique_idx
                && deferred_doc_wing_updates.len() < deferred_doc_wing_updates.inline_size()
            {
                let new_wing = match &pu.const_wing {
                    Some((_, a)) => Arc::clone(a),
                    None => dyn_arc.as_ref().map(Arc::clone).unwrap_or_default(),
                };
                deferred_doc_wing_updates.push(crate::store::DeferredDocWingUpdate {
                    idx,
                    prev_wing: prev_cell.clone().unwrap_or(Cell::Null),
                    new_wing,
                    ts: ts_cell,
                });
            } else {
                let new_wing_cell = wing_slot_used
                    .and_then(|ws| row.cells_slice().get(ws as usize))
                    .unwrap_or_else(|| row.get("wing").unwrap_or(&Cell::Null));
                for live_idx in indexes.values_mut() {
                    if live_idx.def.collection == pu.collection {
                        if live_idx.def.fields.len() == 1 && live_idx.def.fields[0] == "wing" {
                            let old_k = Some(crate::index::LiveIndex::single_cell_key(
                                prev_cell.as_ref().unwrap_or(&Cell::Null),
                            ));
                            let new_k =
                                Some(crate::index::LiveIndex::single_cell_key(new_wing_cell));
                            if let Err(e) = live_idx.update_keys(idx, old_k, new_k) {
                                if let Some(prev) = prev_cell {
                                    if let Some(ws) = wing_slot_used
                                        && let Some(slot) = row.cells_mut().get_mut(ws as usize)
                                    {
                                        *slot = prev;
                                    } else {
                                        row.insert("wing", prev);
                                    }
                                } else {
                                    row.remove("wing");
                                }
                                return Err(Error::runtime(e));
                            }
                        } else if live_idx.def.fields.len() == 2
                            && live_idx.def.fields[0] == "wing"
                            && live_idx.def.fields[1] == "ts"
                        {
                            let old_k = Some(crate::index::LiveIndex::two_cell_key(
                                prev_cell.as_ref().unwrap_or(&Cell::Null),
                                &ts_cell,
                            ));
                            let new_k = Some(crate::index::LiveIndex::two_cell_key(
                                new_wing_cell,
                                &ts_cell,
                            ));
                            if let Err(e) = live_idx.update_keys(idx, old_k, new_k) {
                                if let Some(prev) = prev_cell {
                                    if let Some(ws) = wing_slot_used
                                        && let Some(slot) = row.cells_mut().get_mut(ws as usize)
                                    {
                                        *slot = prev;
                                    } else {
                                        row.insert("wing", prev);
                                    }
                                } else {
                                    row.remove("wing");
                                }
                                return Err(Error::runtime(e));
                            }
                        }
                    }
                }
            }
        }
        if !same_wing && idx < docs_wing.len() {
            docs_wing.set_str(idx, wing_str);
        }
        if tx_mode {
            let out_rows = if want_rows && !large_table {
                vec![row.clone()]
            } else {
                Vec::new()
            };
            return Ok((prev_cell, wing_slot_used, out_rows));
        }
        let out_rows = if !want_rows || large_table {
            if let Some(prev) = prev_cell
                && retired_cells.len() < retired_cells.inline_size()
            {
                retired_cells.push(prev);
            }
            Vec::new()
        } else {
            vec![row.clone()]
        };
        Ok((None, wing_slot_used, out_rows))
    }

    #[inline]
    fn run_prepared_ext(&mut self, prepared: &Prepared, want_rows: bool) -> Result<Handle, Error> {
        if prepared.is_stale_for(self) {
            let fresh = self.prepare_stmts_checked(prepared.stmts.to_vec())?;
            return self.run_exec_plan_core(
                &fresh.stmts,
                &fresh.plan,
                fresh.writes,
                fresh.append_only,
                fresh.schema,
                fresh.point_get.as_deref(),
                fresh.point_graph.as_deref(),
                fresh.scan_project.as_deref(),
                fresh.agg_plan.as_deref(),
                fresh.point_delete.as_deref(),
                fresh.point_update.as_deref(),
                fresh.append_facts.as_deref(),
                want_rows,
            );
        }
        self.run_exec_plan_core(
            &prepared.stmts,
            &prepared.plan,
            prepared.writes,
            prepared.append_only,
            prepared.schema,
            prepared.point_get.as_deref(),
            prepared.point_graph.as_deref(),
            prepared.scan_project.as_deref(),
            prepared.agg_plan.as_deref(),
            prepared.point_delete.as_deref(),
            prepared.point_update.as_deref(),
            prepared.append_facts.as_deref(),
            want_rows,
        )
    }

    #[inline]
    pub(crate) fn run_exec_plan_ext(
        &mut self,
        ep: &prepared::ExecPlan,
        want_rows: bool,
    ) -> Result<Handle, Error> {
        self.run_exec_plan_core(
            &ep.stmts,
            &ep.plan,
            ep.writes,
            ep.append_only,
            ep.schema,
            ep.point_get.as_deref(),
            ep.point_graph.as_deref(),
            ep.scan_project.as_deref(),
            ep.agg_plan.as_deref(),
            ep.point_delete.as_deref(),
            ep.point_update.as_deref(),
            ep.append_facts.as_deref(),
            want_rows,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn run_exec_plan_core(
        &mut self,
        stmts: &[Stmt],
        plan: &Arc<Plan>,
        writes: bool,
        append_only: bool,
        schema: bool,
        point_get: Option<&prepared::PointGetPlan>,
        point_graph: Option<&prepared::PointGraphPlan>,
        scan_project: Option<&prepared::ScanProjectPlan>,
        agg_plan: Option<&prepared::AggPlan>,
        point_delete: Option<&prepared::PointDeletePlan>,
        point_update: Option<&prepared::PointUpdatePlan>,
        append_facts: Option<&prepared::PreparedAppendFacts>,
        want_rows: bool,
    ) -> Result<Handle, Error> {
        self.check_capability_stmts(stmts)?;
        if let Some(pgr) = point_graph {
            if (pgr.collection == "docs" || pgr.is_hop) && self.store.has_deferred_doc_ops() {
                self.store.flush_fts_deferred_docs();
            }
            if pgr.collection == "facts"
                && self.store.facts_rows_stale
                && !self.store.is_disk_backed("facts")
            {
                self.store.ensure_facts_rows();
            }
            if let Some(res) = self.execute_point_graph(pgr, plan, want_rows) {
                return res;
            }
        }
        if let Some(pg) = point_get {
            if !self.store.fts_deferred_doc_swaps.is_empty()
                || (!pg.is_docs_id_title && !self.store.deferred_doc_wing_updates.is_empty())
            {
                self.store.flush_fts_deferred_docs();
            }
            if pg.is_docs_id_title
                && self.store.disk.is_none()
                && self.store.fts_deferred_doc_swaps.is_empty()
            {
                let idx_opt = pg
                    .prepared_idx
                    .filter(|&i| {
                        i < self.store.docs_id.len()
                            && (self.store.docs_epoch == pg.prepared_docs_epoch
                                || self.store.docs_id[i].as_ref() == pg.key.as_str())
                    })
                    .or_else(|| self.store.row_index("docs", &pg.key));
                if let Some(idx) = idx_opt
                    && idx < self.store.docs_id.len()
                    && idx < self.store.docs_title.len()
                {
                    let rows = if want_rows {
                        crate::store::take_single_id_title_vec_with_arcs(
                            &self.store.docs_id[idx],
                            &self.store.docs_title[idx],
                        )
                    } else {
                        Vec::new()
                    };
                    return Ok(Handle {
                        plan: Arc::clone(plan),
                        rows,
                        done: Done {
                            r#gen: self.store.r#gen,
                            n: 1,
                        },
                        message: None,
                        ms: 0.0,
                    });
                }
            }
            let row = self.execute_point_get(pg);
            let (rows, n) = match row {
                Some(r) => (
                    if want_rows {
                        crate::store::wrap_single_row_vec(r)
                    } else {
                        Vec::new()
                    },
                    1,
                ),
                None => (Vec::new(), 0),
            };
            return Ok(Handle {
                plan: Arc::clone(plan),
                rows,
                done: Done {
                    r#gen: self.store.r#gen,
                    n,
                },
                message: None,
                ms: 0.0,
            });
        }
        if let Some(sp) = scan_project {
            if sp.collection == "docs" && self.store.has_deferred_doc_ops() {
                self.store.flush_fts_deferred_docs();
            } else if sp.collection == "facts"
                && self.store.facts_rows_stale
                && !self.store.is_disk_backed("facts")
            {
                self.store.ensure_facts_rows();
            }
            let (rows, n) = self.execute_scan_project(sp, want_rows)?;
            return Ok(Handle {
                plan: Arc::clone(plan),
                rows,
                done: Done {
                    r#gen: self.store.r#gen,
                    n,
                },
                message: None,
                ms: 0.0,
            });
        }
        if self.read_only && writes {
            return Err(Error::permission_denied(
                "read-only database: writes not allowed",
            ));
        }
        if self.follower && writes {
            return Err(Error::runtime(
                "follower: read-only — apply_wal for replication, open primary for writes",
            ));
        }
        let _re_guard = crate::eval::RegexQuotaScope::enter(self.quotas.max_regex_bytes);
        let can_coalesce_wing_update = point_update.is_some_and(|pu| pu.is_docs_wing_only)
            && self.store.deferred_doc_wing_updates.len()
                < self.store.deferred_doc_wing_updates.inline_size();
        if (point_delete.is_none() && !self.store.fts_deferred_doc_swaps.is_empty())
            || (!self.store.deferred_doc_wing_updates.is_empty() && !can_coalesce_wing_update)
        {
            self.store.flush_fts_deferred_docs();
        }
        // A search over a cold collection whose full-text index an earlier write dropped:
        // rebuild it from the engine first, so the search does not fall back to loading
        // the collection.
        if !self.store.dirty_fts_disk.is_empty() && self.cold_program_packs.is_none() {
            for stmt in stmts.iter() {
                if let Stmt::Query(q) = stmt
                    && let Source::Collection(name) = &q.source
                    && q.steps.iter().any(|s| matches!(s, Step::Search { .. }))
                    && self.store.dirty_fts_disk.contains_key(name)
                {
                    self.store.rebuild_dirty_disk_fts(name)?;
                }
            }
        }
        if let Some(pd) = point_delete
            && self.catalog.constraints.is_empty()
        {
            if !pd.append_only && !pd.cas_each && pd.cas.is_none() {
                return Err(Error::runtime("delete requires cas"));
            }
            if self.disk_overlay_point_dml(&pd.collection) {
                return self.exec_cold_point_delete(pd, plan, want_rows);
            }
            if self.store.is_disk_backed(&pd.collection) {
                self.store.try_promote_disk_col(&pd.collection)?;
            }
            if !self.is_durable()
                && !self.enforces_dml_rls(&pd.collection)
                && pd.collection == "docs"
                && self.store.r#gen == pd.prepared_gen
                && self.store.docs_epoch == pd.prepared_docs_epoch
                && let Some(idx) = pd.prepared_idx
            {
                self.store
                    .point_delete_docs_at_in_memory(idx, pd.prepared_kd_kt.as_ref());
                self.store.r#gen = self.store.r#gen.saturating_add(1);
                return Ok(Handle {
                    plan: Arc::clone(plan),
                    rows: Vec::new(),
                    done: Done {
                        r#gen: self.store.r#gen,
                        n: 1,
                    },
                    message: None,
                    ms: 0.0,
                });
            }
            let idx = if pd.collection == "docs"
                && pd.field == "id"
                && self.store.fts_deferred_doc_swaps.is_empty()
                && let Some(i) = pd.prepared_idx
                && self
                    .store
                    .docs_id
                    .get(i)
                    .is_some_and(|id| id.as_ref() == pd.key.as_str())
            {
                i
            } else {
                match self.store.point_index(&pd.collection, &pd.field, &pd.key) {
                    Some(i) => i,
                    None => return Err(Error::runtime("delete: no matching row")),
                }
            };
            if self.enforces_dml_rls(&pd.collection) {
                let rows = self.store.collection(&pd.collection);
                if !self.row_passes_col_filter(&pd.collection, &rows[idx], now_ms()) {
                    return Err(Error::runtime("delete: no matching row"));
                }
            }
            if !pd.append_only && !pd.cas_each {
                let rows = self.store.collection(&pd.collection);
                let got = row_text(&rows[idx], "hash").unwrap_or("");
                let cas = pd.cas.as_deref().unwrap_or("");
                if got != cas {
                    return Err(Error::runtime(format!(
                        "cas mismatch: expected {cas:?}, found {got:?}"
                    )));
                }
            }
            if !self.is_durable()
                && pd.collection == "docs"
                && (!want_rows || self.store.collection("docs").len() >= 64)
            {
                self.store.point_delete_docs_at_in_memory(idx, None);
                self.store.r#gen = self.store.r#gen.saturating_add(1);
                return Ok(Handle {
                    plan: Arc::clone(plan),
                    rows: Vec::new(),
                    done: Done {
                        r#gen: self.store.r#gen,
                        n: 1,
                    },
                    message: None,
                    ms: 0.0,
                });
            }
            if let Some(p) = self.persist.as_mut() {
                let doomed = self.store.collection(&pd.collection)[idx].clone();
                let pack = Pack::Delete {
                    collection: pd.collection.clone(),
                    rows: vec![doomed],
                };
                self.store.durable_commit(p, pack)?;
            } else if self.store.is_native_disk() {
                let doomed = self.store.collection(&pd.collection)[idx].clone();
                let pack = Pack::Delete {
                    collection: pd.collection.clone(),
                    rows: vec![doomed],
                };
                self.store.commit_pack_to_native_disk(&pack)?;
            }
            let out = self.store.delete_rows_at(&pd.collection, &[idx]);
            self.store.r#gen = self.store.r#gen.saturating_add(1);
            if let Some(p) = self.persist.as_mut() {
                self.store.maybe_checkpoint(p)?;
            }
            return Ok(Handle {
                plan: Arc::clone(plan),
                rows: if want_rows { out } else { Vec::new() },
                done: Done {
                    r#gen: self.store.r#gen,
                    n: 1,
                },
                message: None,
                ms: 0.0,
            });
        }
        if let Some(pu) = point_update
            && self.catalog.constraints.is_empty()
        {
            if !pu.cas_each && pu.cas.is_none() {
                return Err(Error::runtime("update requires cas"));
            }
            // Assigning a unique-indexed field needs a uniqueness check against the whole
            // collection, which only the promoted in-memory index provides.
            if self.disk_overlay_point_dml(&pu.collection)
                && !pu
                    .record
                    .fields
                    .iter()
                    .any(|(k, _)| self.store.unique_key_needs_memory(&pu.collection, k))
            {
                return self.exec_cold_point_update(pu, plan, want_rows);
            }
            if self.store.is_disk_backed(&pu.collection) {
                self.store.try_promote_disk_col(&pu.collection)?;
            }
            let idx = if pu.collection == "docs"
                && self.store.fts_deferred_doc_swaps.is_empty()
                && let Some(i) = pu.prepared_idx
                && ((self.store.docs_epoch == pu.prepared_docs_epoch
                    && self.store.collections.rewrite_epoch() == pu.prepared_rewrite_epoch
                    && i < self.store.docs_id.len())
                    || (pu.field == "id"
                        && self
                            .store
                            .docs_id
                            .get(i)
                            .is_some_and(|id| id.as_ref() == pu.key.as_str())))
            {
                i
            } else {
                match self.store.point_index(&pu.collection, &pu.field, &pu.key) {
                    Some(i) => i,
                    None => return Err(Error::runtime("update: no matching row")),
                }
            };
            if !self.enforces_dml_rls(&pu.collection) && self.can_fast_docs_wing_update(pu) {
                let (_, _, out_rows) =
                    self.exec_docs_wing_update_core(pu, idx, want_rows, false)?;
                self.store.r#gen = self.store.r#gen.saturating_add(1);
                return Ok(Handle {
                    plan: Arc::clone(plan),
                    rows: out_rows,
                    done: Done {
                        r#gen: self.store.r#gen,
                        n: 1,
                    },
                    message: None,
                    ms: 0.0,
                });
            }
            let has_guards = self
                .catalog
                .guards
                .iter()
                .any(|g| g.collection == pu.collection);
            let now = if has_guards || record_needs_now(&pu.record) {
                now_ms()
            } else {
                0
            };
            let has_body = pu.record.fields.iter().any(|(k, _)| k == "body");
            let reembed = self.update_needs_reembed(&pu.record.fields);
            let updated = {
                let rows = self.store.collection(&pu.collection);
                let before_ref = &rows[idx];
                if self.enforces_dml_rls(&pu.collection)
                    && !self.row_passes_col_filter(&pu.collection, before_ref, now_ms())
                {
                    return Err(Error::runtime("update: no matching row"));
                }
                if !pu.cas_each {
                    let got = row_text(before_ref, "hash").unwrap_or("");
                    let cas = pu.cas.as_deref().unwrap_or("");
                    if got != cas {
                        return Err(Error::runtime(format!(
                            "cas mismatch: expected {cas:?}, found {got:?}"
                        )));
                    }
                }
                if has_guards {
                    self.check_row_update_guards(
                        &pu.collection,
                        before_ref,
                        &pu.record.fields,
                        now,
                    )?;
                }
                self.check_update_id(&pu.collection, &pu.record, &[idx], now)?;
                self.patch_updated_row(
                    &pu.collection,
                    before_ref.clone(),
                    &pu.record.fields,
                    now,
                    has_body,
                    reembed,
                )?
            };
            if self.enforces_dml_rls(&pu.collection) {
                let rls_now = if now != 0 { now } else { now_ms() };
                self.check_row_dml_rls(&pu.collection, &updated, rls_now)?;
            }
            if !self.catalog.fks.is_empty() {
                self.check_row_fks(&pu.collection, &updated)?;
            }
            if !self.store.indexes.is_empty() {
                let Store {
                    collections,
                    indexes,
                    ..
                } = &mut self.store;
                let before_ref = &collections.get(&pu.collection).unwrap()[idx];
                let mut applied = 0usize;
                let mut err_msg: Option<String> = None;
                for live_idx in indexes.values_mut() {
                    if live_idx.def.collection == pu.collection {
                        if let Err(e) = live_idx.update_row(idx, before_ref, &updated) {
                            err_msg = Some(e);
                            break;
                        }
                        applied += 1;
                    }
                }
                if let Some(e) = err_msg {
                    for live_idx in indexes.values_mut() {
                        if applied == 0 {
                            break;
                        }
                        if live_idx.def.collection == pu.collection {
                            let _ = live_idx.update_row(idx, &updated, before_ref);
                            applied -= 1;
                        }
                    }
                    return Err(Error::runtime(e));
                }
            }
            if !self.store.hnsw.is_empty() {
                let Store {
                    collections, hnsw, ..
                } = &mut self.store;
                if let Some(h) = hnsw.get_mut(&pu.collection) {
                    if let Some(Cell::Vec(v)) = updated.get("embedding") {
                        h.insert(idx, Arc::clone(v));
                    } else if collections
                        .get(&pu.collection)
                        .is_some_and(|c| c[idx].contains_key("embedding"))
                    {
                        h.remove(idx);
                    }
                }
            }
            let durable = self.is_durable();
            let ret_rows = if want_rows {
                vec![updated.clone()]
            } else {
                Vec::new()
            };
            let pack = if durable {
                Some(Pack::Update {
                    collection: pu.collection.clone(),
                    rows: vec![updated.clone()],
                })
            } else {
                None
            };
            if let Some(pack) = pack {
                let commit_res = if let Some(p) = self.persist.as_mut() {
                    self.store.durable_commit(p, pack)
                } else if self.store.is_native_disk() {
                    self.store.commit_pack_to_native_disk(&pack)
                } else {
                    Ok(())
                };
                if let Err(err) = commit_res {
                    let Store {
                        collections,
                        indexes,
                        hnsw,
                        ..
                    } = &mut self.store;
                    let before_ref = &collections.get(&pu.collection).unwrap()[idx];
                    for live_idx in indexes.values_mut() {
                        if live_idx.def.collection == pu.collection {
                            let _ = live_idx.update_row(idx, &updated, before_ref);
                        }
                    }
                    if let Some(h) = hnsw.get_mut(&pu.collection) {
                        if let Some(Cell::Vec(v)) = before_ref.get("embedding") {
                            h.insert(idx, Arc::clone(v));
                        } else {
                            h.remove(idx);
                        }
                    }
                    return Err(err);
                }
            }
            let has_fts = !self.store.fts.is_empty() && self.store.fts.contains_key(&pu.collection);
            let before = {
                let b = std::mem::take(
                    &mut self.store.collections.get_mut(&pu.collection).unwrap()[idx],
                );
                self.store
                    .row_maps_sync_updated(&pu.collection, idx, &b, &updated);
                self.store.collections.get_mut(&pu.collection).unwrap()[idx] = updated;
                b
            };
            if has_fts {
                self.store.fts_sync_at(&pu.collection, idx, &before);
            }
            self.store.r#gen = self.store.r#gen.saturating_add(1);
            if let Some(p) = self.persist.as_mut() {
                self.store.maybe_checkpoint(p)?;
            }
            return Ok(Handle {
                plan: Arc::clone(plan),
                rows: ret_rows,
                done: Done {
                    r#gen: self.store.r#gen,
                    n: 1,
                },
                message: None,
                ms: 0.0,
            });
        }
        if let Some(pf) = append_facts
            && (!want_rows || pf.s.len() > 128)
            && self.cold_program_packs.is_none()
            && !self.store.is_disk_backed("facts")
            && !self.store.is_native_disk()
            && self.catalog.collections.contains_key("facts")
        {
            let t0 = Instant::now();
            let base_gen = self.store.r#gen;
            let prev_facts_len = self.store.facts_len();
            let changed = self.store.append_prepared_facts(&pf.s, &pf.p, &pf.o);
            if changed == 0 {
                return Ok(Handle {
                    plan: Arc::clone(plan),
                    rows: Vec::new(),
                    done: Done {
                        r#gen: self.store.r#gen,
                        n: 0,
                    },
                    message: Some("idempotent".into()),
                    ms: t0.elapsed().as_secs_f64() * 1000.0,
                });
            }
            if let Err(e) = self.check_quotas() {
                self.store.rollback_facts_append(prev_facts_len);
                self.store.r#gen = base_gen;
                return Err(e);
            }
            if let Some(p) = self.persist.as_mut() {
                if p.log_bytes > self.quotas.max_log_bytes
                    && let Err(e) = self.store.checkpoint(p)
                {
                    self.store.rollback_facts_append(prev_facts_len);
                    self.store.r#gen = base_gen;
                    return Err(e);
                }
                if let Err(e) = self.store.durable_commit_facts_preencoded(
                    p,
                    pf.s.len() as u32,
                    &pf.encoded_spo,
                ) {
                    self.store.rollback_facts_append(prev_facts_len);
                    self.store.r#gen = base_gen;
                    return Err(e);
                }
            }
            self.store.r#gen = self.store.r#gen.saturating_add(1);
            if let Some(p) = self.persist.as_mut() {
                self.store.maybe_checkpoint(p)?;
            }
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            let n = pf.s.len();
            self.append_rows = self.append_rows.saturating_add(n as u64);
            self.append_ms += ms;
            return Ok(Handle {
                plan: Arc::clone(plan),
                rows: Vec::new(),
                done: Done {
                    r#gen: self.store.r#gen,
                    n,
                },
                message: None,
                ms,
            });
        }
        #[cfg(feature = "gpu")]
        let has_gpu_agg = self.gpu.is_some()
            && stmts.first().is_some_and(|s| match s {
                Stmt::Query(q) => self.uses_gpu_filter(q) || self.uses_gpu_count(q),
                _ => false,
            });
        #[cfg(not(feature = "gpu"))]
        let has_gpu_agg = false;

        if !has_gpu_agg
            && self.quotas.max_query_alloc_bytes.is_none()
            && let Some(agg) = agg_plan
        {
            let t0 = Instant::now();
            let now = if agg.needs_now { now_ms() } else { 0 };
            let rows = self.execute_agg_plan(agg, now)?;
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            let n = rows.len();
            return Ok(Handle {
                plan: Arc::clone(plan),
                rows: if want_rows { rows } else { Vec::new() },
                done: Done {
                    r#gen: self.store.r#gen,
                    n,
                },
                message: None,
                ms,
            });
        }

        self.run_bound_stmts(stmts, plan, writes, append_only, schema, want_rows)
    }

    pub(crate) fn run_bound_stmts(
        &mut self,
        stmts: &[Stmt],
        plan: &Arc<Plan>,
        writes: bool,
        append_only: bool,
        schema: bool,
        want_rows: bool,
    ) -> Result<Handle, Error> {
        let result = self.run_bound_stmts_inner(
            stmts,
            plan,
            writes,
            append_only,
            schema,
            want_rows,
        );
        self.finish_cold_read(result)
    }

    fn run_bound_stmts_inner(
        &mut self,
        stmts: &[Stmt],
        plan: &Arc<Plan>,
        writes: bool,
        append_only: bool,
        schema: bool,
        want_rows: bool,
    ) -> Result<Handle, Error> {
        self.check_capability_stmts(stmts)?;
        if self.read_only && writes {
            return Err(Error::permission_denied(
                "read-only database: writes not allowed",
            ));
        }
        if self.follower && writes {
            return Err(Error::runtime(
                "follower: read-only — apply_wal for replication, open primary for writes",
            ));
        }
        if !schema
            && self.cold_program_packs.is_none()
            && let Some(h) = self.cold_overlay_program(stmts, plan, want_rows)?
        {
            return Ok(h);
        }
        // A lone `delete` on a cold collection only needs the matching rows: read them through
        // the engine and tombstone them in the overlay instead of promoting the collection.
        if let [
            Stmt::Delete {
                collection,
                pred,
                cas,
                cas_each,
            },
        ] = stmts
            && self.disk_overlay_point_dml(collection)
        {
            return self.cold_overlay_delete(
                collection,
                pred,
                cas.as_deref(),
                *cas_each,
                None,
                plan,
                want_rows,
            );
        }
        // Same for a lone `update`, as long as it cannot change a unique key (that needs a
        // collection-wide uniqueness check, which the promoted in-memory index provides).
        if let [
            Stmt::Update {
                collection,
                pred,
                cas,
                cas_each,
                record,
            },
        ] = stmts
            && self.disk_overlay_point_dml(collection)
            && !record
                .fields
                .iter()
                .any(|(k, _)| self.store.unique_key_needs_memory(collection, k))
        {
            return self.cold_overlay_update(
                collection,
                pred.as_ref(),
                cas.as_deref(),
                *cas_each,
                None,
                record,
                plan,
                want_rows,
            );
        }
        if let [
            Stmt::Insert {
                collection,
                records,
                edges,
            },
        ] = stmts
            && !records.is_empty()
            && self.disk_overlay_point_dml(collection)
            && let Some(h) =
                self.cold_overlay_insert_edges(collection, records, edges, None, plan, want_rows)?
        {
            return Ok(h);
        }
        let base_gen = self.store.r#gen;
        let t0 = Instant::now();
        // Writes to a cold collection need a full backup (see `stmts_write_disk_collection`).
        let touches_disk = writes && tx::stmts_write_disk_collection(&self.store, stmts);
        let mut undo = if !writes {
            Undo::None
        } else if append_only && !schema && !touches_disk {
            Undo::Append(self.store.append_mark())
        } else if !schema
            && !touches_disk
            && stmts.iter().all(|s| {
                matches!(
                    s,
                    Stmt::Update { .. } | Stmt::Delete { .. } | Stmt::Query(_) | Stmt::Let { .. }
                )
            })
        {
            Undo::Rows(smallvec::SmallVec::new())
        } else {
            Undo::Full(Box::new(self.store.mem_backup()))
        };
        let cat_backup = if matches!(undo, Undo::Full(_)) || schema {
            Some(Box::new(self.catalog.clone()))
        } else {
            None
        };

        let ((rows, message, pack, wrote, affected_hint), prepared_encoding) =
            match self.exec_program_ext(stmts, &mut undo, true, want_rows) {
                Ok(v) => v,
                Err(e) => {
                    self.rollback(undo, cat_backup, base_gen);
                    return Err(e);
                }
            };
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        let n = if !rows.is_empty() {
            rows.len()
        } else if affected_hint > 0 {
            affected_hint
        } else {
            pack_affect_n(pack.as_ref()).unwrap_or(0)
        };
        if wrote {
            if let Err(e) = self.check_quotas() {
                self.rollback(undo, cat_backup, base_gen);
                return Err(e);
            }
            let has_reembed = pack.as_ref().is_some_and(pack_has_reembed);
            if let Some(pack) = pack {
                if let Some(p) = self.persist.as_mut()
                    && p.log_bytes > self.quotas.max_log_bytes
                    && let Err(e) = self.store.checkpoint(p)
                {
                    self.rollback(undo, cat_backup, base_gen);
                    return Err(e);
                }
                if let Some(p) = self.persist.as_mut() {
                    if schema {
                        p.catalog_hash = self.catalog.hash_str().to_string();
                    }
                    if let Err(e) = self
                        .store
                        .durable_commit_prepared(p, pack, prepared_encoding)
                    {
                        self.rollback(undo, cat_backup, base_gen);
                        return Err(e);
                    }
                } else if self.store.is_native_disk() {
                    if let Err(e) = self.store.commit_pack_to_native_disk(&pack) {
                        self.rollback(undo, cat_backup, base_gen);
                        return Err(e);
                    }
                }
            }
            self.store.r#gen = self.store.r#gen.saturating_add(1);
            if has_reembed && let Some(p) = self.persist.as_ref() {
                crate::persist::write_head(
                    &p.dir,
                    &crate::persist::Head {
                        r#gen: self.store.r#gen,
                        catalog_hash: p.catalog_hash.clone(),
                        embed_id: self.store.embed_id.clone(),
                    },
                )?;
            }
            if matches!(undo, Undo::Full(_)) {
                self.store.commit_disk_overlay_savepoint();
            }
            if let Some(p) = self.persist.as_mut() {
                self.store.maybe_checkpoint(p)?;
            }
            if append_only {
                self.append_rows = self.append_rows.saturating_add(n as u64);
                self.append_ms += ms;
            }
        } else if matches!(undo, Undo::Full(_)) {
            self.store.commit_disk_overlay_savepoint();
        }
        if schema {
            self.clear_plan_cache();
        }
        if !rows.is_empty() {
            self.check_output_quota(&rows)?;
        }
        Ok(Handle {
            plan: Arc::clone(plan),
            rows,
            done: Done {
                r#gen: self.store.r#gen,
                n,
            },
            message,
            ms,
        })
    }

    /// Shared DRY columnar OLAP dispatcher: filter/join/window/sort + project → [`RecordBatch`].
    pub(crate) fn try_columnar_query_batch(&self, q: &Query) -> Option<RecordBatch> {
        let q = crate::catalog::with_catalog_filter(q, &self.catalog);
        let now = if query_needs_now(&q, &self.catalog) {
            now_ms()
        } else {
            0
        };
        let bindings = Default::default();
        if !self.uses_gpu_filter(&q) && !self.uses_gpu_join(&q) {
            if let Some(batch) = self.try_filter_project_batch(&q, &bindings, now) {
                return Some(batch);
            }
            if let Some(batch) = self.try_join_project_batch(&q, &bindings, now) {
                return Some(batch);
            }
            if let Some(batch) = self.try_window_project_batch(&q, &bindings, now) {
                return Some(batch);
            }
        }
        if !self.uses_gpu_filter(&q)
            && let Some(batch) = self.try_sort_project_batch(&q, &bindings, now)
        {
            return Some(batch);
        }
        if !self.uses_gpu_filter(&q)
            && !self.uses_gpu_join(&q)
            && !self.uses_gpu_sort(&q)
            && let Some(batch) = self.try_vectorized_pipeline_batch(&q, &bindings, now)
        {
            return Some(batch);
        }
        if !self.uses_gpu_graph(&q)
            && let Some(batch) = self.try_graph_columnar_batch(&q, now)
        {
            return Some(batch);
        }
        None
    }

    /// Vectorized CSR graph batch kernel (`Wave 5`): executes `Scan`/`Filter` + `Graph`/`Hop`
    /// + optional `Project` + `Take` directly over `u32` CSR vertex IDs into `Column::Dict` /
    /// `Column::Text` without allocating intermediate `Vec<Row>` for edge lists!
    fn try_graph_columnar_batch(&self, q: &Query, now: i64) -> Option<RecordBatch> {
        let Source::Collection(col_name) = &q.source else {
            return None;
        };
        if self.has_active_graph_rls(col_name) || self.capability_policy.is_some() {
            return None;
        }
        let mut filter_pred: Option<&Pred> = None;
        let mut graph_step: Option<(&str, i64)> = None;
        let mut proj_fields: Option<&[Field]> = None;
        let mut take_opt: Option<Option<i64>> = None;

        for step in &q.steps {
            match step {
                Step::Filter(p) if graph_step.is_none() && filter_pred.is_none() => {
                    filter_pred = Some(p);
                }
                Step::Graph { rel, depth } if graph_step.is_none() => {
                    graph_step = Some((rel.as_str(), depth.unwrap_or(1)));
                }
                Step::Project(fs)
                    if graph_step.is_some()
                        && proj_fields.is_none()
                        && take_opt.is_none()
                        && fs.iter().all(|f| f.leaf().is_some()) =>
                {
                    proj_fields = Some(fs.as_slice());
                }
                Step::Take { n } if graph_step.is_some() && take_opt.is_none() => {
                    take_opt = Some(*n);
                }
                _ => return None,
            }
        }
        let (rel, depth) = graph_step?;
        let (edge_rel, reverse) = match self.catalog.rel(rel).and_then(|r| r.reverse_of.as_deref())
        {
            Some(of) => (of, true),
            None => (rel, false),
        };
        let gv = self.store.graph_view();
        let crate::store::graph_csr::GraphView::Hot(csr) = gv else {
            return None;
        };
        let Some(rid) = gv.lookup_rel(edge_rel) else {
            let names: Vec<String> = match proj_fields {
                Some(fs) => fs.iter().map(Field::as_str).collect(),
                None => vec!["from".into(), "rel".into(), "to".into()],
            };
            return Some(RecordBatch::with_capacity(Arc::from(names), 0));
        };

        let mut seen_nodes = crate::store::graph_csr::AdaptiveVisitedVids::new(gv.num_vertices());
        let mut frontier: smallvec::SmallVec<[crate::store::graph_csr::Vid; 16]> =
            smallvec::SmallVec::new();
        let mut next: smallvec::SmallVec<[crate::store::graph_csr::Vid; 16]> =
            smallvec::SmallVec::new();

        let seed_rows = match filter_pred {
            Some(p) => self.filter_scan(col_name, p, now, None),
            None => self.scan(col_name, None),
        };
        let mut id_slot = crate::store::row::FieldSlot::new("id");
        let mut uri_slot = crate::store::row::FieldSlot::new("uri");
        for r in &seed_rows {
            for k_opt in [
                id_slot.get(r).and_then(Cell::text),
                uri_slot.get(r).and_then(Cell::text),
            ] {
                if let Some(k) = k_opt
                    && let Some(vid) = gv.lookup_vid(k)
                    && seen_nodes.insert(vid)
                {
                    frontier.push(vid);
                }
            }
        }
        let row_cap = if depth > 3 {
            self.quotas.max_graph_expansion
        } else {
            300
        };
        let eff_take = match take_opt {
            Some(Some(k)) => (k.max(0) as usize).min(row_cap),
            Some(None) => row_cap,
            None => 50.min(row_cap),
        };
        let mut seen_edges: rustc_hash::FxHashSet<u64> = rustc_hash::FxHashSet::default();
        let mut from_codes: Vec<u32> = Vec::new();
        let mut to_codes: Vec<u32> = Vec::new();

        'bfs: for _ in 0..depth.max(1) {
            next.clear();
            if frontier.len() > 1 {
                frontier.sort_unstable();
            }
            for &src_vid in &frontier {
                for &dst_vid in gv.neighbors(rid, src_vid, reverse) {
                    let (fv, tv) = if reverse {
                        (dst_vid, src_vid)
                    } else {
                        (src_vid, dst_vid)
                    };
                    let packed = ((fv as u64) << 32) | (tv as u64);
                    if seen_edges.insert(packed) {
                        from_codes.push(fv);
                        to_codes.push(tv);
                        if from_codes.len() >= eff_take {
                            break 'bfs;
                        }
                    }
                    if seen_nodes.insert(dst_vid) {
                        next.push(dst_vid);
                    }
                }
            }
            if seen_nodes.len() > self.quotas.max_graph_expansion {
                return None;
            }
            if next.is_empty() {
                break;
            }
            std::mem::swap(&mut frontier, &mut next);
        }

        let n = from_codes.len();
        let out_names: Vec<String> = match proj_fields {
            Some(fs) => fs.iter().map(Field::as_str).collect(),
            None => vec!["from".into(), "rel".into(), "to".into()],
        };
        if n == 0 {
            return Some(RecordBatch::with_capacity(Arc::from(out_names), 0));
        }
        let vkeys = csr.vertex_keys();
        let (dict_vals, eff_from_codes, eff_to_codes): (Vec<Arc<str>>, Vec<u32>, Vec<u32>) =
            if n.saturating_mul(4) < vkeys.len() {
                let mut uniq_vids: Vec<u32> = Vec::with_capacity(n * 2);
                uniq_vids.extend_from_slice(&from_codes);
                uniq_vids.extend_from_slice(&to_codes);
                uniq_vids.sort_unstable();
                uniq_vids.dedup();
                let vals: Vec<Arc<str>> = uniq_vids
                    .iter()
                    .map(|&v| Arc::clone(&vkeys[v as usize]))
                    .collect();
                let fc: Vec<u32> = from_codes
                    .iter()
                    .map(|v| uniq_vids.binary_search(v).unwrap() as u32)
                    .collect();
                let tc: Vec<u32> = to_codes
                    .iter()
                    .map(|v| uniq_vids.binary_search(v).unwrap() as u32)
                    .collect();
                (vals, fc, tc)
            } else {
                (vkeys.to_vec(), from_codes, to_codes)
            };
        let rel_arc: Arc<str> = Arc::from(edge_rel);
        let col_for = |fname: &str| -> crate::batch::Column {
            match fname {
                "from" => crate::batch::Column::Dict {
                    values: dict_vals.clone(),
                    codes: eff_from_codes.clone(),
                    valid: crate::batch::Validity::all_valid(n),
                },
                "to" => crate::batch::Column::Dict {
                    values: dict_vals.clone(),
                    codes: eff_to_codes.clone(),
                    valid: crate::batch::Validity::all_valid(n),
                },
                "rel" => crate::batch::Column::Dict {
                    values: vec![Arc::clone(&rel_arc)],
                    codes: vec![0u32; n],
                    valid: crate::batch::Validity::all_valid(n),
                },
                _ => crate::batch::Column::Nulls { n, cap: n },
            }
        };
        let cols: Vec<crate::batch::Column> = out_names.iter().map(|nm| col_for(nm)).collect();
        Some(RecordBatch {
            names: Arc::from(out_names),
            cols,
        })
    }

    /// Columnar read path: FK join+project, filter+project, window+project, or sort+project → [`RecordBatch`].
    pub fn run_prepared_batch(&mut self, prepared: &Prepared) -> Result<RecordBatch, Error> {
        let result = self.run_prepared_batch_inner(prepared);
        self.finish_cold_read(result)
    }

    fn run_prepared_batch_inner(&mut self, prepared: &Prepared) -> Result<RecordBatch, Error> {
        self.check_capability_stmts(&prepared.stmts)?;
        if prepared.writes {
            return Err(Error::runtime("run_batch is read-only"));
        }
        if prepared.is_stale_for(self) {
            let fresh = self.prepare_stmts_checked(prepared.stmts.to_vec())?;
            return self.run_prepared_batch(&fresh);
        }
        if self.quotas.max_query_alloc_bytes.is_none()
            && prepared.stmts.len() == 1
            && let Stmt::Query(q) = &prepared.stmts[0]
            && let Some(batch) = self.try_columnar_query_batch(q)
        {
            return Ok(batch);
        }
        let h = self.run_prepared(prepared)?;
        let batch = match &prepared.stmts[..] {
            [Stmt::Query(q)] => rows_to_query_batch(&h.rows, q),
            _ => rows_to_rough_batch(&h.rows),
        };
        self.check_batch_alloc_quota(&batch)?;
        Ok(batch)
    }

    pub fn run_batch(&mut self, src: &str) -> Result<RecordBatch, Error> {
        let prepared = self.prepare(src)?;
        self.run_prepared_batch(&prepared)
    }

    /// Read-only run (`&self`): rejects mutating statements.
    pub fn run_readonly(&self, src: &str) -> Result<Handle, Error> {
        let prepared = self.prepare_uncached(src)?;
        self.run_prepared_readonly(&prepared)
    }

    pub fn run_prepared_readonly(&self, prepared: &Prepared) -> Result<Handle, Error> {
        let result = self.run_prepared_readonly_inner(prepared);
        self.finish_cold_read(result)
    }

    fn run_prepared_readonly_inner(&self, prepared: &Prepared) -> Result<Handle, Error> {
        self.check_capability_stmts(&prepared.stmts)?;
        if prepared.writes {
            return Err(Error::runtime("read-only snapshot: writes not allowed"));
        }
        if prepared.is_stale_for(self) {
            crate::check::check_program(&prepared.stmts, &self.catalog)?;
            return self.run_bound_stmts_readonly(&prepared.stmts, &prepared.plan);
        }
        if self.quotas.max_query_alloc_bytes.is_none()
            && let Some(h) = self.try_fast_docs_id_title_get(prepared)
        {
            return Ok(h);
        }
        if let Some(pgr) = &prepared.point_graph
            && let Some(res) = self.execute_point_graph(pgr, &prepared.plan, true)
        {
            let h = res?;
            self.check_output_quota(&h.rows)?;
            return Ok(h);
        }
        if let Some(pg) = &prepared.point_get {
            let row = self.execute_point_get(pg);
            let (rows, n) = match row {
                Some(r) => (crate::store::wrap_single_row_vec(r), 1),
                None => (Vec::new(), 0),
            };
            self.check_output_quota(&rows)?;
            return Ok(Handle {
                plan: Arc::clone(&prepared.plan),
                rows,
                done: Done {
                    r#gen: self.store.r#gen,
                    n,
                },
                message: None,
                ms: 0.0,
            });
        }
        if let Some(sp) = &prepared.scan_project
            && !(sp.collection == "docs" && self.store.has_deferred_doc_ops())
            && !(sp.collection == "facts"
                && self.store.facts_rows_stale
                && !self.store.is_disk_backed("facts"))
        {
            let (rows, n) = self.execute_scan_project(sp, true)?;
            return Ok(Handle {
                plan: Arc::clone(&prepared.plan),
                rows,
                done: Done {
                    r#gen: self.store.r#gen,
                    n,
                },
                message: None,
                ms: 0.0,
            });
        }
        #[cfg(feature = "gpu")]
        let has_gpu_agg = self.gpu.is_some()
            && prepared.stmts.first().is_some_and(|s| match s {
                Stmt::Query(q) => self.uses_gpu_filter(q) || self.uses_gpu_count(q),
                _ => false,
            });
        #[cfg(not(feature = "gpu"))]
        let has_gpu_agg = false;

        if !has_gpu_agg
            && self.quotas.max_query_alloc_bytes.is_none()
            && let Some(agg) = &prepared.agg_plan
        {
            let t0 = Instant::now();
            let now = if agg.needs_now { now_ms() } else { 0 };
            let rows = self.execute_agg_plan(agg, now)?;
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            let n = rows.len();
            return Ok(Handle {
                plan: prepared.plan.clone(),
                rows,
                done: Done {
                    r#gen: self.store.r#gen,
                    n,
                },
                message: None,
                ms,
            });
        }
        self.run_bound_stmts_readonly(&prepared.stmts, &prepared.plan)
    }

    pub(crate) fn run_bound_stmts_readonly(
        &self,
        stmts: &[Stmt],
        plan: &Arc<Plan>,
    ) -> Result<Handle, Error> {
        let result = self.run_bound_stmts_readonly_inner(stmts, plan);
        self.finish_cold_read(result)
    }

    fn run_bound_stmts_readonly_inner(
        &self,
        stmts: &[Stmt],
        plan: &Arc<Plan>,
    ) -> Result<Handle, Error> {
        self.check_capability_stmts(stmts)?;
        let _re_guard = crate::eval::RegexQuotaScope::enter(self.quotas.max_regex_bytes);
        let t0 = Instant::now();
        let (rows, message, pack) = self.exec_program_readonly(stmts)?;
        debug_assert!(pack.is_none());
        self.check_output_quota(&rows)?;
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        let n = rows.len();
        Ok(Handle {
            plan: Arc::clone(plan),
            rows,
            done: Done {
                r#gen: self.store.r#gen,
                n,
            },
            message,
            ms,
        })
    }

    #[inline]
    pub(crate) fn check_query_alloc_bytes(&self, bytes: usize, context: &str) -> Result<(), Error> {
        if let Some(budget) = self.quotas.max_query_alloc_bytes
            && bytes > budget
        {
            return Err(Error::resource_limit(format!(
                "query {context} allocation bytes {bytes} exceeds max_query_alloc_bytes quota {budget}"
            )));
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn check_query_alloc_rows(
        &self,
        rows: &[Row],
        extra_bytes: usize,
        context: &str,
    ) -> Result<(), Error> {
        if let Some(budget) = self.quotas.max_query_alloc_bytes {
            let row_bytes = rows.iter().map(crate::store::row_byte_size).sum::<usize>();
            let total = row_bytes.saturating_add(extra_bytes);
            if total > budget {
                return Err(Error::resource_limit(format!(
                    "query {context} allocation bytes {total} exceeds max_query_alloc_bytes quota {budget}"
                )));
            }
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn check_batch_alloc_quota(&self, batch: &RecordBatch) -> Result<(), Error> {
        if let Some(budget) = self.quotas.max_query_alloc_bytes {
            let bytes = batch.byte_size();
            if bytes > budget {
                return Err(Error::resource_limit(format!(
                    "query batch materialization bytes {bytes} exceeds max_query_alloc_bytes quota {budget}"
                )));
            }
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn check_output_quota(&self, rows: &[Row]) -> Result<(), Error> {
        if rows.is_empty() {
            return Ok(());
        }
        self.check_query_alloc_rows(rows, 0, "materialization")?;
        let max_bytes = self.quotas.max_output_bytes;
        if rows.len() > 256 && max_bytes >= 64 * 1024 * 1024 {
            let sample_n = 32usize;
            let sample_bytes: usize = rows[..sample_n]
                .iter()
                .map(crate::store::row_byte_size)
                .sum();
            let est = (sample_bytes / sample_n).saturating_mul(rows.len());
            if est.saturating_mul(4) < max_bytes {
                return Ok(());
            }
        }
        let out_bytes = rows.iter().map(crate::store::row_byte_size).sum::<usize>();
        if out_bytes > max_bytes {
            return Err(Error::resource_limit(format!(
                "query output bytes {} exceeds max_output_bytes quota {}",
                out_bytes, max_bytes
            )));
        }
        Ok(())
    }

    fn exec_program_readonly(&self, stmts: &[Stmt]) -> Result<StmtOut, Error> {
        let _re_guard = crate::eval::RegexQuotaScope::enter(self.quotas.max_regex_bytes);
        let mut bindings: BTreeMap<String, Vec<Row>> = BTreeMap::new();
        let mut last_rows = Vec::new();
        let mut last_msg = None;
        let last_idx = stmts.len().saturating_sub(1);
        for (i, stmt) in stmts.iter().enumerate() {
            match stmt {
                Stmt::Let { name, query } => {
                    let rows = self.exec_query(query, &bindings)?;
                    last_msg = None;
                    if i == last_idx {
                        last_rows = rows;
                    } else {
                        last_rows.clear();
                        bindings.insert(name.clone(), rows);
                    }
                }
                Stmt::Query(q) => {
                    last_rows = self.exec_query(q, &bindings)?;
                    last_msg = None;
                }
                Stmt::IdbSlice { .. }
                | Stmt::IdbPull { .. }
                | Stmt::IdbPush
                | Stmt::Snapshot { .. }
                | Stmt::Restore { .. }
                | Stmt::Pin { .. }
                | Stmt::Unpin { .. } => {
                    last_rows = Vec::new();
                    last_msg = Some("no-op".into());
                }
                _ => {
                    return Err(Error::runtime("read-only snapshot: writes not allowed"));
                }
            }
        }
        Ok((last_rows, last_msg, None))
    }

    pub(crate) fn finish_cold_read<T>(&self, result: Result<T, Error>) -> Result<T, Error> {
        match result {
            Ok(value) => {
                self.store.check_cold_read_health()?;
                Ok(value)
            }
            Err(error) => Err(error),
        }
    }

    pub fn run(&mut self, src: &str) -> Result<Handle, Error> {
        let result = self.run_src_ext(src, true);
        self.finish_cold_read(result)
    }

    /// Execute `query` under cancellation, deadline, output row ceiling, and exact-vector controls (`LIN-1449`..`LIN-1451`, `LIN-1460`, `LIN-1461`, `LIN-1464`).
    pub fn execute_with_options(
        &mut self,
        query: &str,
        opts: &QueryOptions,
    ) -> Result<(Handle, ExecutionStats), Error> {
        let t_start = Instant::now();
        let guard = ActiveQueryGuard {
            cancel_token: opts.cancel_token.clone(),
            deadline: opts.deadline,
        };
        guard.check()?;

        struct GuardReset;
        impl Drop for GuardReset {
            fn drop(&mut self) {
                ACTIVE_QUERY_GUARD.with(|slot| {
                    *slot.borrow_mut() = None;
                });
            }
        }
        ACTIVE_QUERY_GUARD.with(|slot| {
            *slot.borrow_mut() = Some(guard.clone());
        });
        let _reset = GuardReset;

        let t_prep = Instant::now();
        let prepared = self.prepare(query)?;
        let prepare_ns = u64::try_from(t_prep.elapsed().as_nanos()).unwrap_or(u64::MAX);
        guard.check()?;

        let saved_hnsw = if opts.exact_vector_search && !self.store.hnsw.is_empty() {
            Some(std::mem::take(&mut self.store.hnsw))
        } else {
            None
        };
        let prev_filtered_hnsw = self.store.filtered_hnsw_enabled;
        if opts.exact_vector_search {
            self.store.filtered_hnsw_enabled = false;
        }

        let t_exec = Instant::now();
        let run_res = self.run_prepared(&prepared);
        let execute_ns = u64::try_from(t_exec.elapsed().as_nanos()).unwrap_or(u64::MAX);

        if let Some(hnsw) = saved_hnsw {
            self.store.hnsw = hnsw;
        }
        self.store.filtered_hnsw_enabled = prev_filtered_hnsw;

        let mut handle = run_res?;
        guard.check()?;

        let mut truncated_by_max_rows = false;
        if let Some(max_rows) = opts.max_rows
            && handle.rows.len() > max_rows
        {
            handle.rows.truncate(max_rows);
            handle.done.n = handle.rows.len();
            truncated_by_max_rows = true;
        }

        let stats = ExecutionStats {
            elapsed_ms: t_start.elapsed().as_secs_f64() * 1000.0,
            prepare_ns,
            execute_ns,
            rows_returned: handle.rows.len(),
            truncated_by_max_rows,
            used_exact_vector_search: opts.exact_vector_search,
            generation: handle.done.r#gen,
        };
        Ok((handle, stats))
    }

    /// Write / batch verb: `n` + `gen` without keeping the row buffer.
    pub fn execute(&mut self, src: &str) -> Result<Done, Error> {
        let result = self.run_src_ext(src, false);
        Ok(self.finish_cold_read(result)?.done)
    }

    fn run_src_ext(&mut self, src: &str, want_rows: bool) -> Result<Handle, Error> {
        check_active_query_guard()?;
        if !self.plan_cache.is_empty()
            && let Some(ep) = self.plan_cache.get(src).map(Prepared::exec_plan)
        {
            return self.run_exec_plan_ext(&ep, want_rows);
        }
        if src.len() > self.quotas.max_query_bytes {
            return Err(Error::new(format!(
                "query length {} exceeds max_query_bytes quota {}",
                src.len(),
                self.quotas.max_query_bytes
            )));
        }
        if !self.follower
            && !self.read_only
            && src.len() <= self.quotas.max_ast_bytes.min(2048)
            && src.trim_start().starts_with("insert")
            && let Some((collection, fields)) = parse::try_parse_single_insert(src)
            && !self.store.is_disk_backed(collection)
            && self.cold_program_packs.is_none()
            && !fields
                .iter()
                .any(|(_, v)| matches!(v, crate::ast::Value::Param(_)))
        {
            check::check_single_insert_borrowed(collection, &fields, &self.catalog)?;
            return self.exec_single_insert_borrowed(collection, fields, want_rows);
        }
        let stmts = parse::parse_program_with_limits(
            src,
            self.quotas.max_query_bytes,
            self.quotas.max_ast_depth,
        )?;
        self.run_preparsed_ext(src, stmts, want_rows)
    }

    fn exec_single_insert_borrowed(
        &mut self,
        collection: &str,
        fields: SmallVec<[(&str, crate::ast::Value); 8]>,
        want_rows: bool,
    ) -> Result<Handle, Error> {
        if let Some(policy) = &self.capability_policy {
            policy.check_stmt_allowed("insert", Some(collection))?;
        }
        if self.store.has_deferred_doc_ops() {
            self.store.flush_fts_deferred_docs();
        }
        let next_rows = self.total_rows().saturating_add(1);
        if next_rows > self.quotas.max_rows {
            return Err(Error::runtime(format!(
                "quota: rows {next_rows} > max_rows {}",
                self.quotas.max_rows
            )));
        }
        let edges_len = self.store.total_edge_count();
        if edges_len > self.quotas.max_edges {
            return Err(Error::runtime(format!(
                "quota: edges {edges_len} > max_edges {}",
                self.quotas.max_edges
            )));
        }
        if let Some(p) = self.persist.as_ref()
            && p.log_bytes > self.quotas.max_log_bytes
        {
            return Err(Error::runtime(format!(
                "quota: log_bytes {} > max_log_bytes {}",
                p.log_bytes, self.quotas.max_log_bytes
            )));
        }

        let needs_embed = self.embedder.is_some()
            && self
                .catalog
                .collection(collection)
                .is_some_and(|c| c.has_vec());
        let now = if fields.iter().any(|(_, v)| value_needs_now(v)) {
            now_ms()
        } else {
            0
        };
        let prev_next_id = self.store.next_id;
        let mut has_body = false;
        let mut has_hash = false;
        let mut id_arc: Option<Arc<str>> = None;
        let mut uri_arc: Option<Arc<str>> = None;
        let mut body_arc: Option<Arc<str>> = None;
        let mut row = crate::store::acquire_row();
        for (k, v) in fields {
            let cell = value_cell(&v, now);
            match k {
                "id" => id_arc = cell.text_shared(),
                "uri" if collection == "docs" => uri_arc = cell.text_shared(),
                "body" => {
                    has_body = true;
                    body_arc = cell.text_shared();
                }
                "hash" => has_hash = cell.text().is_some(),
                _ => {}
            }
            row.insert(k, cell);
        }
        if id_arc.is_none() {
            let gen_id: Arc<str> = Arc::from(self.store.alloc_id());
            row.insert("id", Cell::Text(Arc::clone(&gen_id)));
            id_arc = Some(gen_id);
        }
        if has_body
            && !has_hash
            && let Some(body) = body_arc
        {
            row.insert("hash", Cell::SmallText(content_hash_inline(body.as_ref())));
        }
        if !self.store.collection(collection).is_empty() {
            if let Some(ref id) = id_arc
                && self.store.row_index(collection, id.as_ref()).is_some()
            {
                self.store.next_id = prev_next_id;
                return Err(Error::runtime(format!("duplicate id: {id}")));
            }
            if collection == "docs"
                && let Some(ref uri) = uri_arc
                && self.store.get_by_uri(uri.as_ref()).is_some()
            {
                self.store.next_id = prev_next_id;
                return Err(Error::runtime(format!("duplicate uri: {uri}")));
            }
        }
        if !self.catalog.fks.is_empty()
            && let Err(e) = self.check_row_fks(collection, &row)
        {
            self.store.next_id = prev_next_id;
            return Err(e);
        }
        if let Some(col_def) = self.catalog.collection(collection)
            && col_def.has_extended_validation(&self.catalog)
        {
            let mode = col_def.effective_schema_mode(&self.catalog);
            if let Err(e) = col_def.validate_row(&row, mode, false) {
                self.store.next_id = prev_next_id;
                return Err(e);
            }
        }
        if !self.catalog.constraints.is_empty()
            && let Err(e) = crate::constraints::check_write_constraints(
                self,
                collection,
                std::slice::from_ref(&row),
                &[],
                false,
                now,
            )
        {
            self.store.next_id = prev_next_id;
            return Err(e);
        }
        if self.enforces_dml_rls(collection) {
            let rls_now = if now != 0 { now } else { now_ms() };
            if let Err(e) = self.check_row_dml_rls(collection, &row, rls_now) {
                self.store.next_id = prev_next_id;
                return Err(e);
            }
        }
        if needs_embed
            && let Err(e) = self.maybe_embed_rows(collection, std::slice::from_mut(&mut row))
        {
            self.store.next_id = prev_next_id;
            return Err(e);
        }
        if want_rows && let Err(e) = self.check_output_quota(std::slice::from_ref(&row)) {
            self.store.next_id = prev_next_id;
            return Err(e);
        }

        let start = self.store.collection(collection).len();
        if !self.store.indexes.is_empty()
            && let Err(e) = self.store.index_insert_row(collection, start, &row)
        {
            self.store.next_id = prev_next_id;
            return Err(e);
        }

        let durable = self.is_durable();
        let base_gen = self.store.r#gen;
        let mark = if durable {
            let cur_next_id = self.store.next_id;
            self.store.next_id = prev_next_id;
            let m = self.store.append_mark();
            self.store.next_id = cur_next_id;
            Some(m)
        } else {
            None
        };

        if !self.store.fts.is_empty() && self.store.fts.contains_key(collection) {
            self.store.fts_insert_row(collection, start, &row);
        }
        if !self.store.hnsw.is_empty()
            && let Some(Cell::Vec(v)) = row.get("embedding")
            && let Some(hnsw) = self.store.hnsw.get_mut(collection)
        {
            hnsw.insert(start, Arc::clone(v));
        }
        self.store.row_maps_register_row(collection, start, &row);
        self.store.update_col_count(collection, 1);

        let pack = if durable {
            Some(crate::persist::rows_to_insert_pack(
                collection.to_string(),
                std::slice::from_ref(&row),
                Vec::new(),
            ))
        } else {
            None
        };
        let out_rows = if want_rows {
            vec![row.clone()]
        } else {
            Vec::new()
        };
        self.store.collection_append_mut(collection).push(row);

        if let Some(pack) = pack {
            if let Some(p) = self.persist.as_mut() {
                if let Err(e) = self.store.durable_commit(p, pack) {
                    if let Some(m) = mark {
                        self.rollback(Undo::Append(m), None, base_gen);
                    }
                    return Err(e);
                }
            } else if self.store.is_native_disk()
                && let Err(e) = self.store.commit_pack_to_native_disk(&pack)
            {
                if let Some(m) = mark {
                    self.rollback(Undo::Append(m), None, base_gen);
                }
                return Err(e);
            }
        }
        self.store.r#gen = self.store.r#gen.saturating_add(1);
        self.reader_cache = None;
        if let Some(p) = self.persist.as_mut() {
            self.store.maybe_checkpoint(p)?;
        }
        self.append_rows += 1;
        let plan = if want_rows {
            tx::cached_single_insert_plan(&self.catalog, collection, has_body)
        } else {
            dummy_dml_plan()
        };
        Ok(Handle {
            plan,
            rows: out_rows,
            done: Done {
                r#gen: self.store.r#gen,
                n: 1,
            },
            message: None,
            ms: 0.0,
        })
    }

    /// Execute `src` when `stmts` was already parsed on a caller thread (e.g., `LinServer`),
    /// consulting `plan_cache` first and avoiding redundant row/plan materialization when `!want_rows`.
    pub(crate) fn run_preparsed_ext(
        &mut self,
        src: &str,
        stmts: Vec<Stmt>,
        want_rows: bool,
    ) -> Result<Handle, Error> {
        if !self.plan_cache.is_empty()
            && let Some(ep) = self.plan_cache.get(src).map(Prepared::exec_plan)
        {
            return self.run_exec_plan_ext(&ep, want_rows);
        }
        if src.len() > self.quotas.max_query_bytes {
            return Err(Error::new(format!(
                "query length {} exceeds max_query_bytes quota {}",
                src.len(),
                self.quotas.max_query_bytes
            )));
        }
        let ast_bytes = crate::ast::estimate_ast_bytes(&stmts);
        if ast_bytes > self.quotas.max_ast_bytes {
            return Err(Error::new(format!(
                "prepared AST size {} exceeds max_ast_bytes quota {}",
                ast_bytes, self.quotas.max_ast_bytes
            )));
        }
        self.check_capability_stmts(&stmts)?;
        let writes = stmts.iter().any(stmt_writes);
        let schema = stmts.iter().any(stmt_schema);
        if !writes || schema || self.note_dml_seen(src) {
            let mut prep = self.prepare_stmts_checked(stmts)?;
            prep.src = src.to_string();
            let ep = prep.exec_plan();
            self.insert_plan_cache(src.to_string(), prep);
            return self.run_exec_plan_ext(&ep, want_rows);
        }
        // A single point `update` / `delete` on a cold collection has an overlay fast path
        // only in its prepared form; check `point_key` first so non-point DML never clones `stmts`.
        let is_cold_point_candidate = match stmts.as_slice() {
            [
                Stmt::Update {
                    collection, pred, ..
                },
            ] => {
                self.disk_overlay_point_dml(collection)
                    && pred.as_ref().and_then(point_key).is_some()
            }
            [
                Stmt::Delete {
                    collection, pred, ..
                },
            ] => self.disk_overlay_point_dml(collection) && point_key(pred).is_some(),
            _ => false,
        };
        if is_cold_point_candidate {
            let prep = self.prepare_stmts_checked(stmts)?;
            return self.run_prepared_ext(&prep, want_rows);
        }
        let (_, staged) = check::check_program(&stmts, &self.catalog)?;
        let plan = if want_rows {
            let plan_cat = staged.as_ref().unwrap_or(&self.catalog);
            Arc::new(plan::plan_program(&stmts, plan_cat)?)
        } else {
            dummy_dml_plan()
        };
        let append_only = stmts.iter().all(|s| stmt_append_only(s) || !stmt_writes(s));
        self.run_bound_stmts(&stmts, &plan, writes, append_only, schema, want_rows)
    }

    /// Scalar verb: first cell of the first row (`count`, `take 1` project).
    pub fn scalar(&mut self, src: &str) -> Result<Cell, Error> {
        self.run(src)?.scalar()
    }

    /// Build or rebuild an HNSW approximate nearest-neighbor vector index for a collection.
    pub fn build_hnsw(&mut self, collection: &str) -> Result<(), Error> {
        self.require_ddl_col(Some(collection))?;
        self.store.build_hnsw(collection, 16, 64);
        Ok(())
    }

    /// Allow approximate HNSW for eligible filtered vector top-k queries.
    /// Disabled by default. The setting is local to this database instance.
    pub fn set_filtered_hnsw(&mut self, enabled: bool) {
        self.store.filtered_hnsw_enabled = enabled;
        self.reader_cache = None;
    }

    /// Build or rebuild a compact SQ8-quantized HNSW vector index for a collection (75% less RAM).
    pub fn build_hnsw_sq8(&mut self, collection: &str) -> Result<(), Error> {
        self.require_ddl_col(Some(collection))?;
        self.store.build_hnsw_sq8(collection, 16, 64);
        Ok(())
    }

    /// Quantize an existing collection's HNSW vector index to SQ8 in-place.
    pub fn quantize_hnsw(&mut self, collection: &str) -> Result<bool, Error> {
        self.require_ddl_col(Some(collection))?;
        Ok(self.store.quantize_hnsw(collection))
    }

    /// Resident memory in bytes of the HNSW index for `collection`, if built.
    pub fn hnsw_resident_memory(&self, collection: &str) -> Option<usize> {
        self.store.hnsw_resident_memory(collection)
    }

    /// Insert the rows of a [`RecordBatch`] into `collection` as one atomic statement.
    ///
    /// This is the typed counterpart of `insert <collection> [...]`: no query text is built
    /// or parsed, and the rows go through exactly the same checks and paths as that
    /// statement (type check, generated ids and content hashes, uniqueness, foreign keys,
    /// embeddings, WAL, cold overlay). Null cells mean "field absent". Vector columns are
    /// rejected: embeddings are produced by the configured embedder, not supplied.
    pub fn insert_batch(&mut self, collection: &str, batch: &RecordBatch) -> Result<Done, Error> {
        if let Some(policy) = &self.capability_policy {
            policy.check_stmt_allowed("insert", Some(collection))?;
        }
        if self.read_only {
            return Err(Error::permission_denied(
                "read-only database: writes not allowed",
            ));
        }
        let n = batch.n();
        if batch.cols.iter().any(|c| c.len() != n) {
            return Err(Error::runtime(
                "insert_batch: columns have different lengths",
            ));
        }
        if n == 0 {
            return Ok(Done {
                r#gen: self.store.r#gen,
                n: 0,
            });
        }
        if let Some(done) = self.insert_batch_cold(collection, batch)? {
            return Ok(done);
        }
        if let Some(done) = self.insert_batch_rows(collection, batch)? {
            return Ok(done);
        }
        let mut records: Vec<crate::ast::Record> = (0..n)
            .map(|_| crate::ast::Record {
                fields: Vec::with_capacity(batch.cols.len()),
            })
            .collect();
        for (name, col) in batch.names.iter().zip(&batch.cols) {
            for (i, record) in records.iter_mut().enumerate() {
                let value = match col.get(i) {
                    Cell::Null => continue,
                    Cell::Int(v) => Value::Int(v),
                    Cell::Float(v) => Value::Float(v),
                    Cell::Bool(v) => Value::Bool(v),
                    Cell::Time(v) => Value::Timestamp(v),
                    Cell::Vec(_) => {
                        return Err(Error::runtime(format!(
                            "insert_batch: vector column {name} is not supported"
                        )));
                    }
                    text => match text.text_shared() {
                        Some(s) => Value::String(s),
                        None => continue,
                    },
                };
                record.fields.push((name.clone(), value));
            }
        }
        // No source text is involved, so the parser's AST size quota does not apply: the
        // caller already holds the batch in memory.
        Ok(self
            .run_prepared_ext(
                &self.prepare_stmts_checked(vec![Stmt::Insert {
                    collection: collection.to_string(),
                    records,
                    edges: Vec::new(),
                }])?,
                false,
            )?
            .done)
    }

    /// Atomic batch insertion entrypoint for streaming JSONL/CSV importers (`src/io_formats.rs`),
    /// supporting standard `RecordBatch` columns, `facts` append-only collections, and explicit `Cell::Vec` columns.
    pub(crate) fn insert_imported_rows(
        &mut self,
        collection: &str,
        mut rows: Vec<Row>,
    ) -> Result<Done, Error> {
        if self.read_only {
            return Err(Error::permission_denied(
                "read-only database: writes not allowed",
            ));
        }
        if self.follower {
            return Err(Error::runtime(
                "follower: read-only — apply_wal for replication, open primary for writes",
            ));
        }
        if let Some(policy) = &self.capability_policy {
            policy.check_stmt_allowed("insert", Some(collection))?;
        }
        if rows.is_empty() {
            return Ok(Done {
                r#gen: self.store.r#gen,
                n: 0,
            });
        }
        if collection == "facts" {
            let records: Vec<crate::ast::Record> = rows
                .into_iter()
                .map(|r| crate::ast::Record {
                    fields: r
                        .into_iter()
                        .filter_map(|(k, c)| c.text_shared().map(|s| (k, Value::String(s))))
                        .collect(),
                })
                .collect();
            return Ok(self
                .run_prepared_ext(
                    &self.prepare_stmts_checked(vec![Stmt::AppendFacts { records }])?,
                    false,
                )?
                .done);
        }

        let has_vec_cells = rows
            .iter()
            .any(|r| r.values().any(|c| matches!(c, Cell::Vec(_))));
        if !has_vec_cells {
            let rb = RecordBatch::from_rows(&rows);
            return self.insert_batch(collection, &rb);
        }

        // Vector-bearing row batch: validate non-vector fields against catalog, check constraints,
        // maintain indexes/FTS/HNSW/WAL atomically, and roll back cleanly on any error.
        let cdef = self
            .catalog
            .collection(collection)
            .ok_or_else(|| Error::missing_schema(format!("unknown collection: {collection}")))?
            .clone();
        if cdef.append_only {
            return Err(Error::check(format!(
                "{collection} is append-only; use `append`"
            )));
        }
        let eff_mode = cdef.effective_schema_mode(&self.catalog);
        for row in &rows {
            cdef.validate_row(row, eff_mode, false)?;
        }

        let n = rows.len();
        let next_total = self.total_rows().saturating_add(n);
        if next_total > self.quotas.max_rows {
            return Err(Error::resource_limit(format!(
                "quota: rows {next_total} > max_rows {}",
                self.quotas.max_rows
            )));
        }

        let base_gen = self.store.r#gen;
        let undo = if self.store.is_disk_backed(collection) {
            Undo::Full(Box::new(self.store.mem_backup()))
        } else {
            Undo::Append(self.store.append_mark())
        };
        if self.store.is_disk_backed(collection) {
            self.store.try_promote_disk_col(collection)?;
        }

        let commit_res: Result<(), Error> = (|| {
            for row in &mut rows {
                if row.get("id").and_then(Cell::text).is_none() {
                    row.insert("id", Cell::text_arc(self.store.alloc_id()));
                }
                if row.get("hash").and_then(Cell::text).is_none()
                    && let Some(body) = row.get("body").and_then(Cell::text)
                {
                    row.insert("hash", Cell::SmallText(content_hash_inline(body)));
                }
            }
            crate::constraints::check_write_constraints(
                self,
                collection,
                &rows,
                &[],
                false,
                now_ms(),
            )?;
            if self.enforces_dml_rls(collection) {
                let rls_now = now_ms();
                for row in &rows {
                    self.check_row_dml_rls(collection, row, rls_now)?;
                }
            }

            let mut seen_ids: FxHashSet<String> = FxHashSet::default();
            let mut seen_uris: FxHashSet<String> = FxHashSet::default();
            for row in &rows {
                if let Some(id) = row_text(row, "id") {
                    if !seen_ids.insert(id.to_string())
                        || self.store.row_index(collection, id).is_some()
                    {
                        return Err(Error::runtime(format!("duplicate id: {id}")));
                    }
                }
                if collection == "docs"
                    && let Some(uri) = row_text(row, "uri")
                    && (!seen_uris.insert(uri.to_string()) || self.store.get_by_uri(uri).is_some())
                {
                    return Err(Error::runtime(format!("duplicate uri: {uri}")));
                }
                if !self.catalog.fks.is_empty() {
                    self.check_row_fks(collection, row)?;
                }
            }

            let start = self.store.collection(collection).len();
            for (offset, row) in rows.iter().enumerate() {
                let idx = start + offset;
                if !self.store.indexes.is_empty() {
                    self.store.index_insert_row(collection, idx, row)?;
                }
                if !self.store.fts.is_empty() && self.store.fts.contains_key(collection) {
                    self.store.fts_insert_row(collection, idx, row);
                }
                if !self.store.hnsw.is_empty()
                    && let Some(Cell::Vec(v)) = row.get("embedding")
                    && let Some(hnsw) = self.store.hnsw.get_mut(collection)
                {
                    hnsw.insert(idx, Arc::clone(v));
                }
                self.store.row_maps_register_row(collection, idx, row);
            }
            self.store.update_col_count(collection, n as isize);

            let pack = if self.is_durable() {
                Some(crate::persist::rows_to_insert_pack(
                    collection,
                    &rows,
                    Vec::new(),
                ))
            } else {
                None
            };
            self.store.collection_append_mut(collection).extend(rows);

            if let Some(pack) = pack {
                if let Some(p) = self.persist.as_mut() {
                    self.store.durable_commit(p, pack)?;
                } else if self.store.is_native_disk() {
                    self.store.commit_pack_to_native_disk(&pack)?;
                }
            }
            self.store.r#gen = self.store.r#gen.saturating_add(1);
            self.reader_cache = None;
            if let Some(p) = self.persist.as_mut() {
                self.store.maybe_checkpoint(p)?;
            }
            Ok(())
        })();

        if let Err(e) = commit_res {
            self.rollback(undo, None, base_gen);
            return Err(e);
        }
        if matches!(undo, Undo::Full(_)) {
            self.store.commit_disk_overlay_savepoint();
        }
        Ok(Done {
            r#gen: self.store.r#gen,
            n,
        })
    }

    /// Type-check a batch for `insert` into `collection` exactly as the checker would
    /// check the equivalent statement. `None` when every cell is null; otherwise whether
    /// some cell is null (an absent field).
    fn check_batch_types(
        &self,
        collection: &str,
        batch: &RecordBatch,
    ) -> Result<Option<bool>, Error> {
        // The checker's type rules depend only on the kind of each value, so one record
        // per (column, kind of cell) with a placeholder value reproduces exactly what it
        // would say about the batch.
        use crate::batch::Column;
        let mut probes: Vec<crate::ast::Record> = Vec::new();
        let mut has_null = false;
        for (name, col) in batch.names.iter().zip(&batch.cols) {
            let mut kinds: smallvec::SmallVec<[Value; 2]> = smallvec::SmallVec::new();
            match col {
                Column::Nulls { .. } => has_null = true,
                Column::Int { valid, .. } => {
                    has_null |= valid.null_count() > 0;
                    kinds.push(Value::Int(0));
                }
                Column::Float { valid, .. } => {
                    has_null |= valid.null_count() > 0;
                    kinds.push(Value::Float(0.0));
                }
                Column::Bool { valid, .. } => {
                    has_null |= valid.null_count() > 0;
                    kinds.push(Value::Bool(false));
                }
                Column::Time { valid, .. } => {
                    has_null |= valid.null_count() > 0;
                    kinds.push(Value::Timestamp(0));
                }
                Column::TaggedText(_) => {
                    has_null |= col.null_count() > 0;
                    kinds.push(Value::String(Arc::from("")));
                }
                Column::Text { valid, .. } | Column::Dict { valid, .. } => {
                    has_null |= valid.null_count() > 0;
                    kinds.push(Value::String(Arc::from("")));
                }
                Column::Cells(cells) => {
                    let mut seen = [false; 5];
                    for cell in cells {
                        let (slot, value) = match cell {
                            Cell::Null => {
                                has_null = true;
                                continue;
                            }
                            Cell::Text(_) | Cell::SmallText(_) if seen[0] => continue,
                            Cell::Text(_) | Cell::SmallText(_) => (0, Value::String(Arc::from(""))),
                            Cell::Int(_) => (1, Value::Int(0)),
                            Cell::Float(_) => (2, Value::Float(0.0)),
                            Cell::Bool(_) => (3, Value::Bool(false)),
                            Cell::Time(_) => (4, Value::Timestamp(0)),
                            Cell::Vec(_) => {
                                return Err(Error::runtime(format!(
                                    "insert_batch: vector column {name} is not supported"
                                )));
                            }
                        };
                        if !seen[slot] {
                            seen[slot] = true;
                            kinds.push(value);
                        }
                    }
                }
            }
            for value in kinds {
                probes.push(crate::ast::Record {
                    fields: vec![(name.clone(), value)],
                });
            }
        }
        if probes.is_empty() {
            return Ok(None);
        }
        check::check_program(
            &[Stmt::Insert {
                collection: collection.to_string(),
                records: probes,
                edges: Vec::new(),
            }],
            &self.catalog,
        )?;
        Ok(Some(has_null))
    }

    /// [`Self::insert_batch`] into a cold collection, straight from the columns: the rows
    /// are built from the batch without a `Record` per row and go to the engine overlay.
    /// `None` when the statement path must handle the batch (collection in memory, inside
    /// a program, keys this path does not reproduce).
    fn insert_batch_cold(
        &mut self,
        collection: &str,
        batch: &RecordBatch,
    ) -> Result<Option<Done>, Error> {
        let n = batch.n();
        let can_init_cold_table = self.persist.as_ref().is_some_and(|p| p.cold)
            && !self.store.is_disk_backed(collection)
            && self.store.collection(collection).is_empty()
            && !self.store.hnsw.contains_key(collection);
        if self.follower
            || self.cold_program_packs.is_some()
            || !self.catalog.constraints.is_empty()
            || self
                .catalog
                .collection(collection)
                .is_some_and(|c| c.has_extended_validation(&self.catalog))
            || (!self.disk_overlay_point_dml(collection) && !can_init_cold_table)
        {
            return Ok(None);
        }
        let Some(has_null) = self.check_batch_types(collection, batch)? else {
            // Every cell is null: a record of absent fields; let the statement path decide.
            return Ok(None);
        };
        if self.store.has_deferred_doc_ops() {
            self.store.flush_fts_deferred_docs();
        }
        let needs_embed = self.embedder.is_some()
            && self
                .catalog
                .collection(collection)
                .is_some_and(|c| c.has_vec());
        // Direct columnar segment write on native disk OR persisted cold tier: encodes
        // straight from `RecordBatch` into an immutable segment without building any per-row
        // maps or touching the memtable overlay.
        let clean_for_direct_segment = !has_null
            && n >= 4_096
            && collection != "docs"
            && collection != "facts"
            && !needs_embed
            && batch.names.iter().any(|c| c == "id")
            && (!batch.names.iter().any(|c| c == "body")
                || batch.names.iter().any(|c| c == "hash"))
            && self
                .store
                .disk_unique_keys(collection)
                .is_some_and(|uk| uk.is_empty())
            && !self.catalog.fks.iter().any(|fk| fk.from_col == collection)
            && !self.store.fts_indexed(collection)
            && !self.store.dirty_fts_disk.contains_key(collection)
            && self
                .store
                .disk_engine_read()
                .is_none_or(|eng| !eng.table_has_dirty_overlay(collection));
        if clean_for_direct_segment && (self.store.is_native_disk() || self.persist.is_some()) {
            let total = self.total_rows();
            if total + n > self.quotas.max_rows {
                return Err(Error::runtime(format!(
                    "quota: rows {} > max_rows {}",
                    total + n,
                    self.quotas.max_rows
                )));
            }
            if self.store.is_native_disk() {
                self.store.bulk_load_native_disk_batch(collection, batch)?;
                self.store.r#gen = self.store.r#gen.saturating_add(1);
            } else {
                let p = self.persist.as_mut().expect("persist checked");
                self.store
                    .bulk_load_persisted_disk_batch(p, collection, batch)?;
            }
            self.reader_cache = None;
            return Ok(Some(Done {
                r#gen: self.store.r#gen,
                n,
            }));
        }
        if can_init_cold_table {
            // Smaller or constrained batch on a still-empty table stays on the regular path.
            return Ok(None);
        }
        let hashing_dim = if needs_embed {
            self.embedder.as_ref().and_then(|e| e.hashing_dim())
        } else {
            None
        };
        let rows = if !has_null
            && let Some((built_rows, _)) =
                dml::build_batch_insert_rows(batch, needs_embed, hashing_dim, now_ms())
        {
            built_rows
        } else {
            let mut rows = batch.to_rows();
            if has_null {
                for row in &mut rows {
                    row.retain(|_, cell| !matches!(cell, Cell::Null));
                }
            }
            rows
        };
        let plan = tx::dummy_dml_plan();
        Ok(self
            .cold_overlay_insert_rows(collection, rows, &[], 0, None, &plan, false)?
            .map(|h| h.done))
    }

    /// [`Self::insert_batch`] into an in-memory collection: the rows are built straight
    /// from the columns and run as an `InsertRows` statement, so they go through the same
    /// insert, commit, log and undo path as `insert` without a `Record` per row.
    fn insert_batch_rows(
        &mut self,
        collection: &str,
        batch: &RecordBatch,
    ) -> Result<Option<Done>, Error> {
        if self.store.is_disk_backed(collection) || self.cold_program_packs.is_some() {
            return Ok(None);
        }
        let Some(has_null) = self.check_batch_types(collection, batch)? else {
            return Ok(None);
        };
        let needs_embed = self.embedder.is_some()
            && self
                .catalog
                .collection(collection)
                .is_some_and(|c| c.has_vec());
        let hashing_dim = if needs_embed {
            self.embedder.as_ref().and_then(|e| e.hashing_dim())
        } else {
            None
        };
        let now = now_ms();
        let (rows, shape) = if !has_null
            && let Some(built) = dml::build_batch_insert_rows(batch, needs_embed, hashing_dim, now)
        {
            built
        } else {
            let mut rows = batch.to_rows();
            if has_null {
                for row in &mut rows {
                    row.retain(|_, cell| !matches!(cell, Cell::Null));
                }
            }
            let shape = dml::BuiltShape {
                cpu_budget: None,
                // Without nulls every row has the batch's fields, in one sorted order.
                all_uniform: !has_null,
                all_embedded: !needs_embed,
                needs_id: rows
                    .iter()
                    .any(|r| r.get("id").and_then(Cell::text).is_none()),
                lossless_cols: false,
                hashing_dim,
                now,
            };
            (rows, shape)
        };
        let n = rows.len();
        let prepared = self.prepare_stmts_checked(vec![Stmt::InsertRows {
            collection: collection.to_string(),
            rows: n,
        }])?;
        self.pending_insert_rows = Some((rows, shape));
        let result = self.run_prepared_ext(&prepared, false);
        // Never leave rows staged for a later statement, whatever happened.
        self.pending_insert_rows = None;
        Ok(Some(result?.done))
    }

    /// Keep a cold collection physically ordered by `field` (pass `None` to stop).
    /// Range filters on the cluster key then skip most zone-map blocks. Requires the
    /// collection to be in the disk tier already.
    pub fn set_cluster_key(&mut self, collection: &str, field: Option<&str>) -> Result<(), Error> {
        self.require_ddl_col(Some(collection))?;
        self.store.set_disk_cluster_key(collection, field)
    }

    /// Compact a cold collection now: checkpoint, reclaim deleted rows, merge its segments
    /// and, when a cluster key is declared, rewrite it in key order across segments.
    pub fn compact_collection(&mut self, collection: &str) -> Result<(), Error> {
        self.require_ddl_col(Some(collection))?;
        if !self.store.is_disk_backed(collection) {
            return Err(Error::runtime(format!(
                "compact: {collection} is not in the disk tier"
            )));
        }
        self.store
            .disk_compact_requests
            .push(collection.to_string());
        self.checkpoint()
    }

    /// Cluster key declared for a cold collection, if any.
    pub fn cluster_key(&self, collection: &str) -> Option<String> {
        self.store.disk_cluster_key(collection)
    }

    /// Keep a columnar mirror of `fields` of an in-memory collection, so filters on
    /// them scan dense codes instead of rows. The mirror is rebuilt on the first read
    /// after any write; it is not persisted. An empty `fields` drops the declaration.
    pub fn declare_columns(&mut self, collection: &str, fields: &[&str]) -> Result<(), Error> {
        self.require_ddl_col(Some(collection))?;
        if !self.store.collections.contains_key(collection) || self.store.is_disk_backed(collection)
        {
            return Err(Error::runtime(format!(
                "declare columns: no in-memory collection `{collection}`"
            )));
        }
        self.reader_cache = None;
        self.col_mirrors
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(collection);
        if fields.is_empty() {
            self.declared_cols.remove(collection);
        } else {
            self.declared_cols.insert(
                collection.to_string(),
                fields.iter().map(|f| (*f).to_string()).collect(),
            );
        }
        Ok(())
    }

    /// Enable or disable dynamic `Catalog`-driven columnar SoA mirroring across all typed
    /// collections in memory (`ColMirror` + `Column::Dict`).
    pub fn enable_catalog_columns(&mut self, enabled: bool) {
        let changed = self.catalog_soa != enabled;
        self.catalog_soa = enabled;
        self.reader_cache = None;
        if changed && let Ok(mut cache) = self.col_mirrors.write() {
            cache.clear();
        }
    }

    pub(crate) fn get_or_build_mirror(&self, name: &str) -> Option<Arc<mirror::ColMirror>> {
        if self.store.is_disk_backed(name)
            || (name == "facts" && self.store.facts_rows_stale)
            || (name == "docs" && self.store.has_deferred_doc_ops())
        {
            return None;
        }
        let rows = self.store.collections.get(name)?;
        let auto_custom_soa = !self.declared_cols.contains_key(name)
            && (self.catalog_soa
                || (rows.len() >= 256
                    && !matches!(name, "docs" | "orders" | "users" | "facts" | "catalog")));
        let force_text_dict = self.catalog_soa;
        let epoch = self.store.collections.epoch();
        if (self.declared_cols.contains_key(name) || auto_custom_soa)
            && let Ok(cache) = self.col_mirrors.read()
            && let Some(m) = cache.get(name)
            && m.epoch == epoch
            && m.len == rows.len()
            && m.force_text_dict == force_text_dict
        {
            return Some(Arc::clone(m));
        }
        let cat_fields: Option<Vec<String>> = if auto_custom_soa {
            let col_def = self.catalog.collection(name)?;
            let fs: Vec<String> = col_def
                .fields
                .iter()
                .filter(|(_, fi)| fi.ty != crate::catalog::Type::Vec)
                .map(|(fname, _)| fname.clone())
                .collect();
            (!fs.is_empty()).then_some(fs)
        } else {
            None
        };
        let fields: &[String] = match (self.declared_cols.get(name), &cat_fields) {
            (Some(f), _) => f.as_slice(),
            (None, Some(cf)) => cf.as_slice(),
            (None, None) => return None,
        };
        let mut cache = self.col_mirrors.write().unwrap_or_else(|e| e.into_inner());
        match cache.get(name) {
            Some(m)
                if m.epoch == epoch
                    && m.len == rows.len()
                    && m.force_text_dict == force_text_dict =>
            {
                Some(Arc::clone(m))
            }
            _ => {
                let m = Arc::new(mirror::ColMirror::build(
                    rows,
                    fields,
                    epoch,
                    force_text_dict,
                ));
                cache.insert(name.to_string(), Arc::clone(&m));
                Some(m)
            }
        }
    }

    /// Positions of the rows of `name` matching `pred`, read from the declared mirror.
    pub(crate) fn mirror_select(&self, name: &str, pred: &Pred, now: i64) -> Option<Vec<usize>> {
        self.get_or_build_mirror(name)?.select(pred, now)
    }

    /// Count of the rows of `name` matching `pred`, read from the declared mirror.
    pub(crate) fn mirror_count(&self, name: &str, pred: &Pred, now: i64) -> Option<usize> {
        self.get_or_build_mirror(name)?.count(pred, now)
    }

    /// Register an incrementally maintained materialized `summarize` view (`P2.3`).
    ///
    /// Subsequent matching queries via [`Db::run`], [`ReadDb::run`], or
    /// [`Db::query_materialized_view`] fold only newly appended rows (`O(Δrows)`) whenever
    /// no in-place updates/deletes occurred on the target collection.
    pub fn create_materialized_view(
        &mut self,
        name: impl Into<String>,
        query_src: &str,
    ) -> Result<(), Error> {
        let name = name.into();
        let view = Arc::new(matview::MaterializedSummarizeView::compile(
            query_src,
            &self.catalog,
        )?);
        self.require_ddl_col(Some(&view.collection))?;
        self.require_read_col(&view.collection)?;
        let _ = view.evaluate(&self.store, &self.quotas, false)?;
        self.mat_views
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(name, view);
        self.reader_cache = None;
        Ok(())
    }

    pub fn drop_materialized_view(&mut self, name: &str) -> bool {
        let col_opt = self
            .mat_views
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .map(|v| v.collection.clone());
        if self.require_ddl_col(col_opt.as_deref()).is_err() {
            return false;
        }
        let removed = self
            .mat_views
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(name)
            .is_some();
        if removed {
            self.reader_cache = None;
        }
        removed
    }

    pub fn materialized_view_names(&self) -> Vec<String> {
        self.mat_views
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .cloned()
            .collect()
    }

    pub fn materialized_view_stats(&self, name: &str) -> Option<MaterializedViewStats> {
        self.mat_views
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .map(|v| v.stats())
    }

    pub fn query_materialized_view(&self, name: &str) -> Result<Vec<Row>, Error> {
        let view = self
            .mat_views
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .cloned()
            .ok_or_else(|| Error::runtime(format!("unknown materialized view: {name}")))?;
        self.require_read_col(&view.collection)?;
        view.evaluate(&self.store, &self.quotas, false)?
            .ok_or_else(|| {
                Error::runtime(format!(
                    "materialized view '{name}' unavailable on cold/deferred collection"
                ))
            })
    }

    pub(crate) fn try_materialized_view_query(
        &self,
        q: &Query,
        allow_implicit_take: bool,
    ) -> Result<Option<Vec<Row>>, Error> {
        let matched = {
            let guard = self.mat_views.read().unwrap_or_else(|e| e.into_inner());
            if guard.is_empty() {
                return Ok(None);
            }
            guard.values().find(|v| v.matches_query(q)).cloned()
        };
        match matched {
            Some(view) => view.evaluate(&self.store, &self.quotas, allow_implicit_take),
            None => Ok(None),
        }
    }

    /// Create an augmented time-range interval overlap index over `[start_field, end_field]`
    /// (`Type::Time` or `Type::I64`) on `collection` (`P2.3`).
    pub fn create_interval_index(
        &mut self,
        collection: &str,
        start_field: &str,
        end_field: &str,
    ) -> Result<(), Error> {
        self.require_ddl_col(Some(collection))?;
        let Some(cdef) = self.catalog.collection(collection) else {
            return Err(Error::new(format!("unknown collection: {collection}")));
        };
        for f in [start_field, end_field] {
            let Some(fi) = cdef.fields.get(f) else {
                return Err(Error::new(format!("unknown field {collection}.{f}")));
            };
            if !matches!(
                fi.ty,
                crate::catalog::Type::Time | crate::catalog::Type::I64 | crate::catalog::Type::Var
            ) {
                return Err(Error::new(format!(
                    "interval index field {collection}.{f} must be time or i64"
                )));
            }
        }
        let mut list = self
            .interval_indexes
            .write()
            .unwrap_or_else(|e| e.into_inner());
        list.retain(|ix| {
            !(ix.collection == collection
                && ix.start_field == start_field
                && ix.end_field == end_field)
        });
        let idx = Arc::new(matview::IntervalOverlapIndex::new(
            collection.to_string(),
            start_field.to_string(),
            end_field.to_string(),
        ));
        let _ = idx.select_overlapping(&self.store, i64::MIN, true, i64::MAX, true);
        list.push(idx);
        drop(list);
        self.reader_cache = None;
        Ok(())
    }

    pub fn drop_interval_index(
        &mut self,
        collection: &str,
        start_field: &str,
        end_field: &str,
    ) -> bool {
        if self.require_ddl_col(Some(collection)).is_err() {
            return false;
        }
        let mut list = self
            .interval_indexes
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let before = list.len();
        list.retain(|ix| {
            !(ix.collection == collection
                && ix.start_field == start_field
                && ix.end_field == end_field)
        });
        let removed = list.len() != before;
        drop(list);
        if removed {
            self.reader_cache = None;
        }
        removed
    }

    /// Directly return rows in `collection` whose `[start_field, end_field]` overlaps
    /// inclusive `[query_start, query_end]` (`start <= query_end && end >= query_start`).
    pub fn query_interval_overlap(
        &self,
        collection: &str,
        start_field: &str,
        end_field: &str,
        query_start: i64,
        query_end: i64,
    ) -> Result<Vec<Row>, Error> {
        if let Some(policy) = &self.capability_policy {
            policy.check_stmt_allowed("query", Some(collection))?;
        }
        let idx = {
            let list = self
                .interval_indexes
                .read()
                .unwrap_or_else(|e| e.into_inner());
            list.iter()
                .find(|ix| {
                    ix.collection == collection
                        && ix.start_field == start_field
                        && ix.end_field == end_field
                })
                .cloned()
        }
        .ok_or_else(|| {
            Error::runtime(format!(
                "no interval index registered on {collection}[{start_field}, {end_field}]"
            ))
        })?;
        let Some(pos) = idx.select_overlapping(&self.store, query_end, false, query_start, false)
        else {
            return Err(Error::runtime(format!(
                "interval index on {collection} unavailable on cold/deferred collection"
            )));
        };
        let Some(rows) = self.store.collections.get(collection) else {
            return Ok(Vec::new());
        };
        let col_filter = self
            .catalog
            .collection(collection)
            .and_then(|c| c.filter.as_ref());
        let now = if col_filter.is_some() { now_ms() } else { 0 };
        Ok(pos
            .into_iter()
            .filter_map(|i| rows.get(i))
            .filter(|r| col_filter.is_none_or(|pred| crate::eval::eval_pred(pred, r, now)))
            .cloned()
            .collect())
    }

    pub(crate) fn has_matching_interval_index(
        &self,
        collection: &str,
        pred: &Pred,
        now: i64,
    ) -> bool {
        let list = self
            .interval_indexes
            .read()
            .unwrap_or_else(|e| e.into_inner());
        list.iter().any(|ix| {
            ix.collection == collection
                && matview::extract_interval_bounds(pred, &ix.start_field, &ix.end_field, now)
                    .is_some()
        })
    }

    pub(crate) fn interval_index_select(
        &self,
        collection: &str,
        pred: &Pred,
        now: i64,
    ) -> Option<Vec<usize>> {
        let (idx, bounds) = {
            let list = self
                .interval_indexes
                .read()
                .unwrap_or_else(|e| e.into_inner());
            if list.is_empty() {
                return None;
            }
            list.iter().find_map(|ix| {
                if ix.collection != collection {
                    return None;
                }
                let b =
                    matview::extract_interval_bounds(pred, &ix.start_field, &ix.end_field, now)?;
                Some((Arc::clone(ix), b))
            })?
        };
        idx.select_overlapping(&self.store, bounds.0, bounds.1, bounds.2, bounds.3)
    }

    /// Begin an interactive ACID transaction.
    pub fn transaction(&mut self) -> Result<Transaction<'_>, Error> {
        if !self.store.fts_deferred_doc_swaps.is_empty() {
            self.store.flush_fts_deferred_docs();
        }
        let base_gen = self.store.r#gen;
        let base_next_id = self.store.next_id;
        tx::mark_db_tx_open(self);
        Ok(Transaction {
            db: self,
            base_gen,
            base_next_id,
            committed: false,
            suppress_close_mark: false,
            undo: Undo::None,
            cat_backup: None,
            packs: Vec::new(),
            schema_changed: false,
            disk_savepoint: false,
            mutation_count: 0,
            journal_bytes: 0,
        })
    }

    // ========================================================================
    // D11 / D12 / D13 Public Schema, Constraint, Named Parameter & Batch APIs
    // ========================================================================

    /// Active database-wide [`crate::catalog::SchemaMode`] (`Permissive` by default) (`LIN-0495`).
    #[inline]
    pub fn schema_mode(&self) -> crate::catalog::SchemaMode {
        self.catalog.schema_mode()
    }

    /// Set the database-wide [`crate::catalog::SchemaMode`] (`Permissive` vs `Strict`) (`LIN-0495`).
    pub fn set_schema_mode(&mut self, mode: crate::catalog::SchemaMode) {
        self.catalog.set_schema_mode(mode);
        self.clear_plan_cache();
        self.reader_cache = None;
    }

    /// Builder-style [`crate::catalog::SchemaMode`] setter (`LIN-0495`).
    pub fn with_schema_mode(mut self, mode: crate::catalog::SchemaMode) -> Self {
        self.set_schema_mode(mode);
        self
    }

    /// Validate a [`Row`] against `collection`'s schema, nullability, union types, and active [`crate::catalog::SchemaMode`] (`LIN-0493`..`LIN-0495`).
    pub fn validate_row(&self, collection: &str, row: &Row) -> Result<(), Error> {
        let col = self.catalog.collection(collection).ok_or_else(|| {
            Error::missing_schema(format!("unknown collection: {collection}"))
                .with_collection(collection)
        })?;
        let mode = col.effective_schema_mode(&self.catalog);
        col.validate_row(row, mode, false)
    }

    /// Insert pre-built [`Row`]s into `collection`, enforcing active [`crate::catalog::SchemaMode`],
    /// [`crate::catalog::FieldNullability`], [`crate::catalog::UnionType`], and named constraints (`LIN-0493`..`LIN-0495`).
    pub fn insert_rows_checked(
        &mut self,
        collection: &str,
        mut rows: Vec<Row>,
    ) -> Result<Done, Error> {
        if let Some(policy) = &self.capability_policy {
            policy.check_stmt_allowed("insert", Some(collection))?;
        }
        if self.read_only {
            return Err(Error::permission_denied(
                "read-only database: writes not allowed",
            ));
        }
        if self.follower {
            return Err(Error::runtime(
                "follower: read-only — apply_wal for replication, open primary for writes",
            ));
        }
        let col = self
            .catalog
            .collection(collection)
            .ok_or_else(|| {
                Error::missing_schema(format!("unknown collection: {collection}"))
                    .with_collection(collection)
            })?
            .clone();
        if col.append_only {
            return Err(Error::check(format!(
                "{collection} is append-only; use `append`"
            )));
        }
        if rows.is_empty() {
            return Ok(Done {
                r#gen: self.store.r#gen,
                n: 0,
            });
        }
        let mode = col.effective_schema_mode(&self.catalog);
        for row in &rows {
            col.validate_row(row, mode, false)?;
        }
        // In Permissive mode, strip undeclared extra fields only if passing through typed batch,
        // OR preserve them via `insert_bulk_built`! Using `insert_bulk_built` directly preserves
        // dynamic extra fields in `Permissive` mode while `validate_row` above rejected them in `Strict` mode!
        let prev_next_id = self.store.next_id;
        for row in &mut rows {
            if row.get("id").and_then(Cell::text).is_none() {
                row.insert("id", Cell::text_arc(self.store.alloc_id()));
            }
        }
        let base_gen = self.store.r#gen;
        let undo = if self.store.is_disk_backed(collection) {
            Undo::Full(Box::new(self.store.mem_backup()))
        } else {
            Undo::Append(self.store.append_mark())
        };
        if self.store.is_disk_backed(collection) {
            self.store.try_promote_disk_col(collection)?;
        }
        let n = rows.len();
        let needs_embed = self.embedder.is_some() && col.has_vec();
        let shape = dml::BuiltShape {
            cpu_budget: None,
            all_uniform: false,
            all_embedded: !needs_embed,
            needs_id: false,
            lossless_cols: false,
            hashing_dim: None,
            now: now_ms(),
        };
        match self.insert_bulk_built(collection, rows, shape, None, &[], false, false) {
            Ok((_, new_edges, _)) => {
                if self.is_durable() {
                    let start = self.store.collection(collection).len() - n;
                    let inserted = &self.store.collection(collection)[start..];
                    let pack = crate::persist::rows_to_insert_pack(
                        collection.to_string(),
                        inserted,
                        new_edges,
                    );
                    if let Some(p) = self.persist.as_mut() {
                        if let Err(e) = self.store.durable_commit(p, pack) {
                            self.store.next_id = prev_next_id;
                            self.rollback(undo, None, base_gen);
                            return Err(e);
                        }
                    } else if self.store.is_native_disk()
                        && let Err(e) = self.store.commit_pack_to_native_disk(&pack)
                    {
                        self.store.next_id = prev_next_id;
                        self.rollback(undo, None, base_gen);
                        return Err(e);
                    }
                }
                self.store.r#gen += 1;
                self.reader_cache = None;
                Ok(Done {
                    r#gen: self.store.r#gen,
                    n,
                })
            }
            Err(e) => {
                self.store.next_id = prev_next_id;
                self.rollback(undo, None, base_gen);
                Err(e)
            }
        }
    }

    pub(crate) fn persist_schema_constraint(
        &mut self,
        constraint: crate::constraints::NamedConstraint,
    ) -> Result<(), Error> {
        let pack = Pack::SchemaConstraint {
            constraint: constraint.clone(),
        };
        if let Some(p) = self.persist.as_mut() {
            self.store.durable_commit(p, pack)?;
        }
        if self.store.is_native_disk()
            && let Some(d) = self.store.disk.as_mut()
        {
            let eng = d.engine_mut();
            eng.manifest
                .constraints
                .insert(constraint.name.clone(), constraint.clone());
            eng.save_tombstones_and_manifest()?;
        }
        self.store
            .extra_constraints
            .insert(constraint.name.clone(), constraint);
        self.catalog.refresh_hash();
        let cat_hash = self.catalog.hash_str().to_string();
        self.store.r#gen = self.store.r#gen.saturating_add(1);
        if let Some(p) = self.persist.as_mut() {
            p.catalog_hash = cat_hash;
            self.store.maybe_checkpoint(p)?;
        }
        self.clear_plan_cache();
        self.reader_cache = None;
        Ok(())
    }

    /// Register a [`crate::constraints::NamedConstraint`] on this database (`LIN-0421`, `LIN-0429`).
    ///
    /// - `Immediate` / `Deferred`: validates all existing rows in `collection` immediately.
    /// - `Novalidate`: registers without scanning historical rows (`validated = false`).
    pub fn add_constraint(
        &mut self,
        mut constraint: crate::constraints::NamedConstraint,
    ) -> Result<(), Error> {
        if self.read_only || self.follower {
            return Err(Error::permission_denied(
                "cannot add constraint on a read-only or follower database",
            ));
        }
        if let Some(policy) = &self.capability_policy {
            policy.check_stmt_allowed("ddl", Some(&constraint.collection))?;
        }
        crate::constraints::validate_constraint_schema(&constraint, &self.catalog)?;
        if constraint.mode == crate::constraints::ConstraintValidationMode::Novalidate {
            constraint.validated = false;
        } else {
            crate::constraints::verify_full_constraint(self, &constraint, now_ms())?;
            constraint.validated = true;
        }
        self.catalog
            .constraints
            .insert(constraint.name.clone(), constraint.clone());
        if let Err(e) = self.persist_schema_constraint(constraint.clone()) {
            self.catalog.constraints.remove(&constraint.name);
            self.catalog.refresh_hash();
            return Err(e);
        }
        Ok(())
    }

    /// Remove a named constraint from the catalog (`LIN-0421`).
    pub fn drop_constraint(
        &mut self,
        name: &str,
    ) -> Result<crate::constraints::NamedConstraint, Error> {
        if self.read_only || self.follower {
            return Err(Error::permission_denied(
                "cannot drop constraint on a read-only or follower database",
            ));
        }
        if let Some(policy) = &self.capability_policy {
            let collection = self
                .catalog
                .constraints
                .get(name)
                .map(|c| c.collection.as_str());
            policy.check_stmt_allowed("ddl", collection)?;
        }
        let removed = self.catalog.constraints.remove(name).ok_or_else(|| {
            Error::not_found(format!("unknown constraint `{name}`")).with_constraint(name)
        })?;
        let pack = Pack::DropConstraint {
            name: name.to_string(),
        };
        if let Some(p) = self.persist.as_mut()
            && let Err(e) = self.store.durable_commit(p, pack)
        {
            self.catalog
                .constraints
                .insert(removed.name.clone(), removed);
            self.catalog.refresh_hash();
            return Err(e);
        }
        if self.store.is_native_disk()
            && let Some(d) = self.store.disk.as_mut()
        {
            let eng = d.engine_mut();
            let prev = eng.manifest.constraints.remove(name);
            if let Err(e) = eng.save_tombstones_and_manifest() {
                if let Some(p) = prev {
                    eng.manifest.constraints.insert(p.name.clone(), p);
                }
                self.catalog
                    .constraints
                    .insert(removed.name.clone(), removed);
                self.catalog.refresh_hash();
                return Err(e);
            }
        }
        self.store.extra_constraints.remove(name);
        self.catalog.refresh_hash();
        let cat_hash = self.catalog.hash_str().to_string();
        self.store.r#gen = self.store.r#gen.saturating_add(1);
        if let Some(p) = self.persist.as_mut() {
            p.catalog_hash = cat_hash;
            self.store.maybe_checkpoint(p)?;
        }
        self.clear_plan_cache();
        self.reader_cache = None;
        Ok(removed)
    }

    /// Look up a [`crate::constraints::NamedConstraint`] by name.
    pub fn constraint(&self, name: &str) -> Option<&crate::constraints::NamedConstraint> {
        self.catalog.constraints.get(name)
    }

    /// Begin an online two-phase constraint rollout (`AddNotValid`) (`LIN-0430`).
    pub fn stage_constraint_not_valid(
        &mut self,
        constraint: crate::constraints::NamedConstraint,
    ) -> Result<crate::constraints::StagedConstraintMigration, Error> {
        crate::constraints::StagedConstraintMigration::add_not_valid(self, constraint)
    }

    /// Run chunked validation over an existing named constraint and emit per-chunk
    /// [`crate::constraints::ValidationProgressReceipt`]s (`LIN-0432`).
    pub fn validate_constraint_chunked(
        &self,
        name: &str,
        chunk_size: usize,
    ) -> Result<Vec<crate::constraints::ValidationProgressReceipt>, Error> {
        let c = self.catalog.constraints.get(name).ok_or_else(|| {
            Error::not_found(format!("unknown constraint `{name}`")).with_constraint(name)
        })?;
        let mut mig = crate::constraints::StagedConstraintMigration::new_inspector(
            c.name.clone(),
            c.collection.clone(),
        );
        mig.validate_all_batched(self, chunk_size)
    }

    /// Validate and promote a `Novalidate` constraint to `validated = true` (`LIN-0430`).
    pub fn mark_constraint_validated(
        &mut self,
        name: &str,
        target_mode: crate::constraints::ConstraintValidationMode,
    ) -> Result<crate::constraints::ValidationProgressReceipt, Error> {
        let col = self
            .catalog
            .constraints
            .get(name)
            .ok_or_else(|| {
                Error::not_found(format!("unknown constraint `{name}`")).with_constraint(name)
            })?
            .collection
            .clone();
        let mut mig =
            crate::constraints::StagedConstraintMigration::new_inspector(name.to_string(), col);
        mig.mark_validated(self, target_mode)
    }

    /// Prepare a named-parameter template (`:param_name` or `$param_name`) (`LIN-0458`).
    pub fn prepare_named(&self, template: &str) -> Result<PreparedNamed, Error> {
        if template.len() > self.quotas.max_query_bytes {
            return Err(Error::resource_limit(format!(
                "query length {} exceeds max_query_bytes quota {}",
                template.len(),
                self.quotas.max_query_bytes
            )));
        }
        let stmts = parse::parse_statement_batch_with_limits(
            template,
            self.quotas.max_query_bytes,
            self.quotas.max_ast_depth,
        )?;
        let ast_bytes = crate::ast::estimate_ast_bytes(&stmts);
        if ast_bytes > self.quotas.max_ast_bytes {
            return Err(Error::resource_limit(format!(
                "prepared AST size {ast_bytes} exceeds max_ast_bytes quota {}",
                self.quotas.max_ast_bytes
            )));
        }
        self.check_capability_stmts(&stmts)?;
        let _re_guard = crate::eval::RegexQuotaScope::enter(self.quotas.max_regex_bytes);
        let (_, staged) = check::check_program(&stmts, &self.catalog)?;
        let plan_cat = staged.as_ref().unwrap_or(&self.catalog);
        let plan = Arc::new(plan::plan_program(&stmts, plan_cat)?);
        let (param_names, expectations) = check::collect_param_expectations(&stmts, &self.catalog);
        let writes = stmts.iter().any(stmt_writes);
        let append_only = writes && stmts.iter().all(|s| stmt_append_only(s) || !stmt_writes(s));
        let schema = stmts.iter().any(stmt_schema);

        Ok(PreparedNamed {
            template: template.to_string(),
            stmts: Arc::from(stmts),
            plan,
            catalog_snapshot: self.catalog.clone(),
            catalog_hash: self.catalog.runtime_hash_u64(),
            writes,
            append_only,
            schema,
            param_names,
            expectations,
        })
    }

    /// Prepare, validate, bind, and run a named-parameter query/DML template (`LIN-0458`).
    pub fn query_named(
        &mut self,
        template: &str,
        params: &[(&str, Value)],
    ) -> Result<Handle, Error> {
        let prep = self.prepare_named(template)?;
        prep.query(self, params)
    }

    /// Prepare, validate, bind, and execute a named-parameter DML template (`LIN-0458`).
    pub fn execute_named(
        &mut self,
        template: &str,
        params: &[(&str, Value)],
    ) -> Result<Done, Error> {
        let prep = self.prepare_named(template)?;
        prep.execute(self, params)
    }

    /// Execute a `;`-separated multi-statement batch atomically (all-or-nothing) (`LIN-0459`).
    pub fn execute_batch(&mut self, src: &str) -> Result<BatchExecutionReceipt, Error> {
        let t0 = Instant::now();
        if self.read_only {
            return Err(Error::permission_denied(
                "read-only database: batch writes not allowed",
            ));
        }
        if src.len() > self.quotas.max_query_bytes {
            return Err(Error::resource_limit(format!(
                "batch length {} exceeds max_query_bytes quota {}",
                src.len(),
                self.quotas.max_query_bytes
            )));
        }
        let stmts = parse::parse_statement_batch_with_limits(
            src,
            self.quotas.max_query_bytes,
            self.quotas.max_ast_depth,
        )?;
        let ast_bytes = crate::ast::estimate_ast_bytes(&stmts);
        if ast_bytes > self.quotas.max_ast_bytes {
            return Err(Error::resource_limit(format!(
                "batch AST size {ast_bytes} exceeds max_ast_bytes quota {}",
                self.quotas.max_ast_bytes
            )));
        }
        // Validate the full batch AST against staged catalog transitions upfront.
        check::check_program(&stmts, &self.catalog)?;

        let base_generation = self.store.r#gen;
        let statement_count = stmts.len();
        let mut summaries = Vec::with_capacity(statement_count);
        let mut total_rows_affected = 0usize;
        let mut last_rows = Vec::new();

        // If the batch uses `let` bindings across statements, execute as one atomic program inside `tx`;
        // otherwise execute statement-by-statement inside `tx` to capture exact per-statement summaries!
        let has_let = stmts.iter().any(|s| matches!(s, Stmt::Let { .. }));
        {
            let mut tx = self.transaction()?;
            if has_let {
                let prep = tx.db.prepare_stmts_checked(stmts)?;
                let h = tx.run_prepared(&prep)?;
                total_rows_affected = h.done.n;
                summaries.push(StatementExecutionSummary {
                    index: 0,
                    rows_affected: h.done.n,
                    rows_returned: h.rows.len(),
                    generation: h.done.r#gen,
                    message: h.message.clone(),
                });
                last_rows = h.into_rows();
            } else {
                for (idx, stmt) in stmts.into_iter().enumerate() {
                    let is_query = matches!(stmt, Stmt::Query(_) | Stmt::IdbSlice { .. });
                    let prep = tx.db.prepare_stmts_checked(vec![stmt])?;
                    let h = tx.run_prepared(&prep)?;
                    if !is_query {
                        total_rows_affected = total_rows_affected.saturating_add(h.done.n);
                    }
                    summaries.push(StatementExecutionSummary {
                        index: idx,
                        rows_affected: h.done.n,
                        rows_returned: h.rows.len(),
                        generation: h.done.r#gen,
                        message: h.message.clone(),
                    });
                    last_rows = h.into_rows();
                }
            }
            tx.commit()?;
        }

        let committed_generation = self.store.r#gen;
        let elapsed_us = u64::try_from(t0.elapsed().as_micros()).unwrap_or(u64::MAX);
        Ok(BatchExecutionReceipt {
            statement_count,
            total_rows_affected,
            statements: summaries,
            last_rows,
            base_generation,
            committed_generation,
            elapsed_us,
        })
    }

    /// Execute a closure inside an interactive transaction, committing on success
    /// and rolling back if an error is returned or a panic occurs.
    pub fn transaction_fn<T, F>(&mut self, f: F) -> Result<T, Error>
    where
        F: FnOnce(&mut Transaction<'_>) -> Result<T, Error>,
    {
        let mut tx = self.transaction()?;
        let res = f(&mut tx)?;
        tx.commit()?;
        Ok(res)
    }

    /// Execute multiple independent interactive transactions sequentially while coalescing
    /// their durable WAL flushes into a single `SyncMode::Full` sync barrier.
    pub fn transactions_group_sync<T, I, F>(&mut self, txs: I) -> Vec<Result<T, Error>>
    where
        I: IntoIterator<Item = F>,
        F: FnOnce(&mut Transaction<'_>) -> Result<T, Error>,
    {
        let list: Vec<F> = txs.into_iter().collect();
        let n = list.len();
        let savepoint = if n > 1
            && self
                .persist
                .as_ref()
                .is_some_and(|p| p.sync == SyncMode::Full)
        {
            let p = self.persist.as_ref().unwrap();
            Some((
                Box::new(self.store.mem_backup()),
                Box::new(self.catalog.clone()),
                self.store.r#gen,
                p.log_bytes,
                p.wal_index.len(),
                p.writes_since_snapshot,
            ))
        } else {
            None
        };
        let mut out: Vec<Result<T, Error>> = Vec::with_capacity(n);
        let synced = self.with_group_sync(n, |db| {
            for f in list {
                out.push(db.transaction_fn(f));
            }
        });
        if let Err(err) = synced {
            let mut returned_err = err.clone();
            if let Some((
                mem_bak,
                cat_bak,
                base_gen,
                saved_log_bytes,
                saved_idx_len,
                saved_writes,
            )) = savepoint
            {
                self.rollback(Undo::Full(mem_bak), Some(cat_bak), base_gen);
                if let Some(p) = self.persist.as_mut() {
                    if let Err(trunc_err) =
                        p.rollback_to_offset(saved_log_bytes, crate::persist::SyncMode::Full)
                    {
                        returned_err = Error::runtime(format!(
                            "group commit sync failed ({err}); WAL rollback truncate also failed: {trunc_err}"
                        ));
                    } else {
                        p.wal_index.truncate(saved_idx_len);
                        p.writes_since_snapshot = saved_writes;
                        if saved_log_bytes == 0 {
                            p.has_segment_packs = false;
                        }
                    }
                }
            }
            for r in &mut out {
                if r.is_ok() {
                    *r = Err(returned_err.clone());
                }
            }
        }
        out
    }

    pub fn explain_as(&mut self, src: &str, graph: Option<GraphFmt>) -> Result<String, Error> {
        let stmts = parse::parse_program_with_limits(
            src,
            self.quotas.max_query_bytes,
            self.quotas.max_ast_depth,
        )?;
        self.explain_stmts(stmts, graph, Some(src))
    }

    /// Explain a program already parsed as AST.
    pub fn explain_stmt(&mut self, stmt: Stmt, graph: Option<GraphFmt>) -> Result<String, Error> {
        self.explain_stmts(vec![stmt], graph, None)
    }

    pub fn explain_stmts(
        &mut self,
        stmts: Vec<Stmt>,
        graph: Option<GraphFmt>,
        run_src: Option<&str>,
    ) -> Result<String, Error> {
        self.check_capability_stmts(&stmts)?;
        let _re_guard = crate::eval::RegexQuotaScope::enter(self.quotas.max_regex_bytes);
        let (_, staged) = check::check_program(&stmts, &self.catalog)?;
        let plan_cat = staged.as_ref().unwrap_or(&self.catalog);
        let mut plan = plan::plan_program(&stmts, plan_cat)?;
        if let Some(fmt) = graph {
            plan.explain = match fmt {
                GraphFmt::Mermaid => crate::ast::ExplainKind::Graph,
                GraphFmt::Dot => crate::ast::ExplainKind::Dot,
            };
        }
        let mut ctx = ExplainCtx {
            r#gen: Some(self.store.r#gen),
            sizes: explain::CollectionSizes::from_store(&self.store, plan_cat),
            ..ExplainCtx::default()
        };
        if plan.explain == crate::ast::ExplainKind::Run {
            let handle = if let Some(src) = run_src {
                self.run(src)?
            } else {
                self.run_stmts(stmts)?
            };
            ctx.stats = Some(RunStats {
                rows: handle.done.n,
                ms: handle.ms,
            });
            ctx.r#gen = Some(handle.done.r#gen);
            return Ok(explain::format_with(&handle.plan, &ctx));
        }
        Ok(explain::format_with(&plan, &ctx))
    }

    pub(crate) fn exec_query(
        &self,
        q: &Query,
        bindings: &BTreeMap<String, Vec<Row>>,
    ) -> Result<Vec<Row>, Error> {
        self.exec_query_lim(q, bindings, true)
    }

    /// Stable index-order top-k for an equality prefix followed by the sort column.
    fn ordered_index_top_k(&self, q: &Query, now: i64) -> Option<Vec<Row>> {
        let Source::Collection(name) = &q.source else {
            return None;
        };
        let [
            Step::Filter(pred),
            middle @ ..,
            Step::Take { n: Some(limit) },
        ] = q.steps.as_slice()
        else {
            return None;
        };
        if self.store.is_disk_backed(name) || (name == "docs" && self.store.has_deferred_doc_ops())
        {
            return None;
        }
        let (sorts, mut skip) = match middle {
            [sorts @ .., Step::Skip { n }] => (sorts, (*n).max(0) as usize),
            sorts => (sorts, 0),
        };
        let Step::Sort { desc, .. } = sorts.first()? else {
            return None;
        };
        let schema = self.catalog.collection(name)?;
        // Successive stable sorts make the last sort the most significant key.
        let sort_keys = sorts
            .iter()
            .rev()
            .map(|step| {
                let Step::Sort {
                    field,
                    desc: direction,
                } = step
                else {
                    return None;
                };
                let key = field.leaf()?;
                (direction == desc
                    && matches!(
                        schema.field(key)?.ty,
                        crate::catalog::Type::I64 | crate::catalog::Type::Time
                    ))
                .then_some(key)
            })
            .collect::<Option<Vec<_>>>()?;
        let (access, covered) = self.catalog.indexes_on(name).into_iter().find_map(|def| {
            let prefix = def.fields.len().checked_sub(sort_keys.len())?;
            if prefix == 0 || def.fields[prefix..] != sort_keys[..] {
                return None;
            }
            let (mut uses, covered) = crate::index::pick_from_indexes(&[def], pred)?;
            if uses.len() != 1 {
                return None;
            }
            let access = uses.pop()?;
            (access.eqs.len() == prefix).then_some((access, covered))
        })?;
        let index = self.store.indexes.get(&access.def.label())?;
        let limit = (*limit).max(0) as usize;
        let mut rows = Vec::new();
        if limit > 0 {
            let mut slots = eval::PredSlots::new(pred);
            index.seek_ordered_limit(&access, now, *desc, |pos| {
                if let Some(row) = self.store.get_by_idx(name, pos)
                    && (covered || slots.eval(row, now))
                {
                    if skip > 0 {
                        skip -= 1;
                    } else {
                        rows.push(row.clone());
                    }
                }
                rows.len() < limit
            });
        }
        Some(rows)
    }

    fn exec_query_lim(
        &self,
        q: &Query,
        bindings: &BTreeMap<String, Vec<Row>>,
        allow_implicit_take: bool,
    ) -> Result<Vec<Row>, Error> {
        let mut q = crate::catalog::with_catalog_filter(q, &self.catalog);
        if q.needs_simplify() {
            q.to_mut().simplify_predicates();
        }
        let q = &*q;
        let now = if query_needs_now(q, &self.catalog) {
            now_ms()
        } else {
            0
        };

        let has_alloc_budget = self.quotas.max_query_alloc_bytes.is_some();
        let gpu_filter = self.uses_gpu_filter(q)
            || self.uses_gpu_count(q)
            || self.uses_gpu_join(q)
            || self.uses_gpu_sort(q)
            || self.uses_gpu_graph(q);
        if !gpu_filter {
            if bindings.is_empty()
                && let Some(rows) = self.ordered_index_top_k(q, now)
            {
                self.check_query_alloc_rows(&rows, 0, "ordered_index_top_k")?;
                return Ok(rows);
            }
            if let Some(rows) = self.try_point_get(q) {
                self.check_query_alloc_rows(&rows, 0, "point_get")?;
                return Ok(rows);
            }
            if let Some(rows) = self.try_filter_count(q, bindings, now) {
                self.check_query_alloc_rows(&rows, 0, "filter_count")?;
                return Ok(rows);
            }
            if has_alloc_budget
                && let Some(rows) =
                    self.try_streaming_sort_top_k(q, bindings, now, allow_implicit_take)?
            {
                return Ok(rows);
            }
            if !has_alloc_budget {
                if let Some(rows) = self.try_agg(q, bindings, now)? {
                    return Ok(rows);
                }
                if bindings.is_empty()
                    && let Some(rows) = self.try_materialized_view_query(q, allow_implicit_take)?
                {
                    return Ok(rows);
                }
                if let Some(rows) = self.try_summarize_fast(q, bindings, now)? {
                    return Ok(rows);
                }
                if let Some(rows) = self.try_filter_project(q, bindings, now) {
                    return Ok(rows);
                }
                if let Some(rows) = self.try_fts_search(q, bindings)? {
                    return Ok(rows);
                }
                if let Some(rows) = self.try_join_project(q, bindings, now) {
                    return Ok(rows);
                }
                if let Some(rows) = self.try_join_agg(q, bindings, now)? {
                    return Ok(rows);
                }
                if let Some(rows) = self.try_window_project(q, bindings, now) {
                    return Ok(rows);
                }
                if let Some(batch) = self.try_sort_project_batch(q, bindings, now) {
                    return Ok(batch.into_rows());
                }
            }
        }

        let mut primary: Cow<'_, str> = Cow::Borrowed(check::collection_of(&q.source));
        let mut implicit_take = true;
        let mut saw_agg = false;
        let first_filter = match q.steps.first() {
            Some(Step::Filter(p)) if !gpu_filter => Some(p),
            _ => None,
        };
        let simple_scan = q.steps.iter().all(|s| {
            matches!(
                s,
                Step::Filter(_)
                    | Step::Project(_)
                    | Step::Without(_)
                    | Step::Skip { .. }
                    | Step::Take { .. }
            )
        });
        let project_fields_step = {
            let can_project_source = (first_filter.is_some()
                && matches!(q.steps.get(1), Some(Step::Project(_)))
                && q.steps
                    .iter()
                    .skip(2)
                    .all(|step| matches!(step, Step::Skip { .. } | Step::Take { .. })))
                || (matches!(q.steps.first(), Some(Step::Project(_)))
                    && q.steps
                        .iter()
                        .skip(1)
                        .all(|step| matches!(step, Step::Skip { .. } | Step::Take { .. })));
            if simple_scan && can_project_source {
                q.steps.iter().find_map(|s| match s {
                    Step::Project(f) => Some(f.as_slice()),
                    _ => None,
                })
            } else {
                None
            }
        };
        let without_fields_step = {
            let can_exclude_source = (first_filter.is_some()
                && matches!(q.steps.get(1), Some(Step::Without(_)))
                && q.steps
                    .iter()
                    .skip(2)
                    .all(|step| matches!(step, Step::Skip { .. } | Step::Take { .. })))
                || (matches!(q.steps.first(), Some(Step::Without(_)))
                    && q.steps
                        .iter()
                        .skip(1)
                        .all(|step| matches!(step, Step::Skip { .. } | Step::Take { .. })));
            if simple_scan && can_exclude_source {
                q.steps.iter().find_map(|s| match s {
                    Step::Without(f) => Some(f.as_slice()),
                    _ => None,
                })
            } else {
                None
            }
        };

        let scan_limit: Option<usize> = if !gpu_filter && simple_scan && first_filter.is_none() {
            let mut skip_n = 0usize;
            let mut take_n: Option<usize> = None;
            let mut explicit_take_all = false;
            for s in &q.steps {
                match s {
                    Step::Skip { n } => skip_n = skip_n.saturating_add((*n).max(0) as usize),
                    Step::Take { n: None } => explicit_take_all = true,
                    Step::Take { n: Some(n) } => {
                        take_n = Some((*n).max(0) as usize);
                        break;
                    }
                    _ => {}
                }
            }
            if let Some(t) = take_n {
                Some(skip_n.saturating_add(t))
            } else if allow_implicit_take && !explicit_take_all {
                Some(skip_n.saturating_add(50))
            } else {
                None
            }
        } else {
            None
        };

        let mut rows = match &q.source {
            Source::Page(uri) => {
                if let Some(policy) = &self.capability_policy {
                    policy.check_stmt_allowed("get", Some("docs"))?;
                }
                self.store
                    .project_by_key("docs", "uri", uri, None)
                    .into_iter()
                    .filter(|r| self.row_passes_col_filter("docs", r, now))
                    .collect()
            }
            Source::Catalog => self.scan_catalog(),
            Source::Collection(name) => {
                if let Some(bound) = bindings.get(name) {
                    bound.clone()
                } else if let Some(pred) = first_filter
                    && let Some((field, key)) = point_key(pred)
                    && (field == "id" || (field == "uri" && name == "docs"))
                {
                    let simple_eq = matches!(
                        pred,
                        Pred::Cmp {
                            op: CmpOp::Eq,
                            value: Value::String(_),
                            ..
                        }
                    );
                    if self.store.is_disk_backed(name) {
                        let proj_names = project_fields_step.map(field_names).or_else(|| {
                            without_fields_step
                                .and_then(|wf| self.cold_without_kept(name, wf))
                                .filter(|kept| !kept.is_empty())
                        });
                        let want_proj = if simple_eq {
                            proj_names.as_deref()
                        } else {
                            None
                        };
                        if let Some(row) = self.store.project_by_key(name, field, key, want_proj) {
                            if !simple_eq && !eval_pred(pred, &row, now) {
                                Vec::new()
                            } else if !simple_eq
                                && project_fields_step.is_some()
                                && let Some(ref fs) = proj_names
                            {
                                vec![project_fields(&row, fs)]
                            } else {
                                vec![row]
                            }
                        } else {
                            Vec::new()
                        }
                    } else if let Some(idx) = self.store.point_index(name, field, key) {
                        let has_col_rls = self
                            .catalog
                            .collection(name)
                            .and_then(|c| c.filter.as_ref())
                            .is_some();
                        if simple_eq
                            && !has_col_rls
                            && project_fields_step.is_none()
                            && matches!(q.steps.get(1), Some(Step::Graph { .. } | Step::Hop { .. }))
                        {
                            static ID_URI_FIELDS: std::sync::LazyLock<[String; 2]> =
                                std::sync::LazyLock::new(|| ["id".to_string(), "uri".to_string()]);
                            self.store
                                .project_by_key(name, field, key, Some(&*ID_URI_FIELDS))
                                .into_iter()
                                .collect()
                        } else {
                            self.fetch_idxs_filtered(
                                name,
                                std::slice::from_ref(&idx),
                                pred,
                                now,
                                project_fields_step,
                                simple_eq,
                            )
                        }
                    } else {
                        Vec::new()
                    }
                } else if let Some(pred) = first_filter
                    && !self.store.is_disk_backed(name)
                    && let Some(idxs) = self.interval_index_select(name, pred, now)
                {
                    self.fetch_idxs_filtered(name, &idxs, pred, now, project_fields_step, false)
                } else if let Some(pred) = first_filter
                    && !self.store.is_disk_backed(name)
                    && let Some((uses, covered)) =
                        crate::index::pick_index_with_coverage(&self.catalog, name, pred)
                {
                    if covered
                        && name == "docs"
                        && let Some(pfs) = project_fields_step
                    {
                        let pnames = field_names(pfs);
                        if let Some(rows) = self.try_docs_direct_id_title(
                            pred,
                            Some(&uses),
                            true,
                            now,
                            &pnames,
                            None,
                        ) {
                            rows
                        } else if let Some(idxs) = self.store.index_seek(name, &uses, now) {
                            self.fetch_idxs_filtered(
                                name,
                                &idxs,
                                pred,
                                now,
                                project_fields_step,
                                covered,
                            )
                        } else {
                            self.filter_scan(name, pred, now, project_fields_step)
                        }
                    } else if let Some(idxs) = self.store.index_seek(name, &uses, now) {
                        self.fetch_idxs_filtered(
                            name,
                            &idxs,
                            pred,
                            now,
                            project_fields_step,
                            covered,
                        )
                    } else if let Some(idxs) = self.mirror_select(name, pred, now) {
                        self.fetch_idxs_filtered(name, &idxs, pred, now, project_fields_step, true)
                    } else {
                        self.filter_scan(name, pred, now, project_fields_step)
                    }
                } else if let Some(pred) = first_filter {
                    let col_len = self.store.get_col_count(name);
                    if col_len > self.quotas.max_execution_work {
                        return Err(Error::runtime(format!(
                            "query execution work {} exceeds max_execution_work quota {}",
                            col_len, self.quotas.max_execution_work
                        )));
                    }
                    if let Some(wf) = without_fields_step
                        && let Some(rows) = self.scan_cold_without(name, wf, Some(pred), now, None)
                    {
                        rows
                    } else if let Some(idxs) = self.mirror_select(name, pred, now) {
                        self.fetch_idxs_filtered(name, &idxs, pred, now, project_fields_step, true)
                    } else {
                        self.filter_scan(name, pred, now, project_fields_step)
                    }
                } else if let Some(fields) = project_fields_step {
                    self.scan_projected(name, fields, scan_limit)
                } else if let Some(wf) = without_fields_step
                    && let Some(rows) = self.scan_cold_without(name, wf, None, now, scan_limit)
                {
                    rows
                } else {
                    self.scan(name, scan_limit)
                }
            }
        };

        let mut skip_first_filter = first_filter.is_some()
            && matches!(&q.source, Source::Collection(n) if bindings.get(n).is_none());
        let mut skip_first_project = project_fields_step.is_some()
            && matches!(&q.source, Source::Collection(n) if bindings.get(n).is_none());

        let mut work = rows.len();
        if work > self.quotas.max_execution_work {
            return Err(Error::runtime(format!(
                "query execution work {} exceeds max_execution_work quota {}",
                work, self.quotas.max_execution_work
            )));
        }
        // When the query consists solely of streaming `Filter`/`Count`/`Sum`/`Min`/`Max`/`Avg`/`Summarize`
        // over an in-memory collection without materializing rows downstream, only check post-step working set;
        // otherwise check initial scan working-set allocation immediately.
        let pure_single_agg_tail = q.steps.first().is_some_and(|s| {
            matches!(
                s,
                Step::Count { .. }
                    | Step::Sum { .. }
                    | Step::Min { .. }
                    | Step::Max { .. }
                    | Step::Avg { .. }
                    | Step::Summarize { .. }
                    | Step::ArgExtremum { .. }
            )
        });
        if has_alloc_budget && !pure_single_agg_tail {
            self.check_query_alloc_rows(&rows, 0, "scan")?;
        }

        let eff_agg_bytes = self.quotas.effective_aggregate_bytes();

        for (step_idx, step) in q.steps.iter().enumerate() {
            check_active_query_guard()?;
            work = work.saturating_add(rows.len());
            if work > self.quotas.max_execution_work {
                return Err(Error::runtime(format!(
                    "query execution work {} exceeds max_execution_work quota {}",
                    work, self.quotas.max_execution_work
                )));
            }
            match step {
                Step::Filter(pred) => {
                    if skip_first_filter {
                        skip_first_filter = false;
                        continue;
                    }
                    #[cfg(feature = "gpu")]
                    if let Some(mask) = self.gpu_filter_mask(pred, &rows, now)? {
                        let mut mask = mask.into_iter();
                        rows.retain(|_| mask.next().expect("one GPU mask per row"));
                        continue;
                    }
                    let mut slots = eval::PredSlots::new(pred);
                    rows.retain(|r| slots.eval(r, now));
                }
                Step::Project(fields) => {
                    if skip_first_project {
                        skip_first_project = false;
                        continue;
                    }
                    rows = project_owned(rows, fields);
                    if has_alloc_budget {
                        self.check_query_alloc_rows(&rows, 0, "project")?;
                    }
                }
                Step::Without(fields) => {
                    rows = without_rows(rows, fields);
                    if has_alloc_budget {
                        self.check_query_alloc_rows(&rows, 0, "without")?;
                    }
                }
                Step::Join {
                    left,
                    collection,
                    on,
                } => {
                    if has_alloc_budget && !rows.is_empty() {
                        let right_rows = self.store.collection(collection);
                        if !right_rows.is_empty() {
                            let sample_n = right_rows.len().min(16);
                            let avg_r = right_rows[..sample_n]
                                .iter()
                                .map(crate::store::row_byte_size)
                                .sum::<usize>()
                                / sample_n;
                            let build_est = right_rows
                                .len()
                                .min(rows.len().saturating_mul(4))
                                .saturating_mul(avg_r.max(24));
                            self.check_query_alloc_rows(&rows, build_est, "join")?;
                        }
                    }
                    #[cfg(feature = "gpu")]
                    let right_has_filter = !q.ignore_filter
                        && self
                            .catalog
                            .collection(collection)
                            .and_then(|c| c.filter.as_ref())
                            .is_some();
                    #[cfg(feature = "gpu")]
                    if self.gpu.is_some() && !right_has_filter {
                        rows = self.gpu_join_rows(&primary, rows, collection, on, *left)?;
                        if has_alloc_budget {
                            self.check_query_alloc_rows(&rows, 0, "join")?;
                        }
                        continue;
                    }
                    rows = self.join_rows(
                        &primary,
                        rows,
                        collection,
                        on,
                        *left,
                        q.ignore_filter,
                        now,
                    )?;
                    if has_alloc_budget {
                        self.check_query_alloc_rows(&rows, 0, "join")?;
                    }
                }
                Step::Hop { rel, depth } => {
                    rows = self.hop(&primary, &rows, rel, depth.unwrap_or(1))?;
                    if let Some(tc) = self
                        .catalog
                        .rel(rel)
                        .and_then(|r| r.to_col.as_deref())
                        .filter(|&c| c != "any")
                    {
                        primary = Cow::Owned(tc.to_string());
                    }
                    if has_alloc_budget {
                        self.check_query_alloc_rows(&rows, 0, "hop")?;
                    }
                }
                Step::Graph { rel, depth } => {
                    rows = self.graph_edges(&rows, rel, depth.unwrap_or(1))?;
                    primary = Cow::Borrowed("edges");
                    if has_alloc_budget {
                        self.check_query_alloc_rows(&rows, 0, "graph")?;
                    }
                }
                Step::Match { kind, start, hops } => {
                    rows = self.match_path(&primary, rows, *kind, start.as_deref(), hops)?;
                    if has_alloc_budget {
                        self.check_query_alloc_rows(&rows, 0, "match")?;
                    }
                }
                Step::ShortestPath {
                    rel,
                    goal,
                    weighted,
                    max_depth,
                } => {
                    let goal_s = eval::value_text(goal, now);
                    let budget = graph_ops::GraphPathBudget {
                        max_depth: max_depth.unwrap_or(64),
                        ..graph_ops::GraphPathBudget::default()
                    };
                    let mut out = Vec::new();
                    let mut id_slot = crate::store::row::FieldSlot::new("id");
                    let mut uri_slot = crate::store::row::FieldSlot::new("uri");
                    let col_for_sp = if primary.is_empty() {
                        "docs"
                    } else {
                        primary.as_ref()
                    };
                    for r in &rows {
                        let start_opt = id_slot
                            .get(r)
                            .and_then(Cell::text)
                            .or_else(|| uri_slot.get(r).and_then(Cell::text));
                        let Some(start_s) = start_opt else {
                            continue;
                        };
                        if *weighted {
                            if let Some(p) = self.shortest_property_path(
                                col_for_sp,
                                rel,
                                start_s,
                                &goal_s,
                                budget,
                            )? {
                                let mut mr = Row::new();
                                mr.insert("from", Cell::from_text(start_s));
                                mr.insert("to", Cell::from_text(&goal_s));
                                mr.insert("hops", Cell::Int(p.nodes.len().saturating_sub(1) as i64));
                                mr.insert("cost", Cell::Float(p.total_cost));
                                mr.insert("path", Cell::from_text(&p.nodes.join(" -> ")));
                                out.push(mr);
                            }
                        } else if let Some(exp) = self.shortest_unweighted_path(
                            rel,
                            start_s,
                            &goal_s,
                            budget,
                            &|k| {
                                q.ignore_filter
                                    || !self.has_active_graph_rls(col_for_sp)
                                    || self.vertex_passes_rls(col_for_sp, k, now)
                            },
                            &|_, _| true,
                        )? {
                            let nodes: Vec<&str> =
                                exp.path.iter().filter_map(Cell::text).collect();
                            let hops_n = nodes.len().saturating_sub(1);
                            let mut mr = Row::new();
                            mr.insert("from", Cell::from_text(start_s));
                            mr.insert("to", Cell::from_text(&goal_s));
                            mr.insert("hops", Cell::Int(hops_n as i64));
                            mr.insert("cost", Cell::Float(hops_n as f64));
                            mr.insert("path", Cell::from_text(&nodes.join(" -> ")));
                            out.push(mr);
                        }
                    }
                    rows = out;
                    primary = Cow::Borrowed("");
                    if has_alloc_budget {
                        self.check_query_alloc_rows(&rows, 0, "shortest_path")?;
                    }
                }
                Step::GraphAlgo(op) => {
                    implicit_take = false;
                    saw_agg = true;
                    match op {
                        crate::ast::GraphAlgoOp::PageRank {
                            rel,
                            damping_bits,
                            iters,
                        } => {
                            let mut cfg = crate::graph_analytics::PageRankConfig::default();
                            if let Some(bits) = damping_bits {
                                cfg.damping = f64::from_bits(*bits);
                            }
                            if let Some(it) = iters {
                                cfg.max_iters = *it;
                            }
                            let ranked = self.pagerank(rel, cfg, usize::MAX)?;
                            let mut out = Vec::with_capacity(ranked.len());
                            for rv in ranked {
                                let mut mr = Row::new();
                                mr.insert("id", Cell::Text(Arc::clone(&rv.vertex)));
                                mr.insert("vertex", Cell::Text(rv.vertex));
                                mr.insert("score", Cell::Float(rv.score));
                                out.push(mr);
                            }
                            rows = out;
                        }
                        crate::ast::GraphAlgoOp::ConnectedComponents { rel } => {
                            let Some(rel) = rel.as_deref() else {
                                return Err(Error::runtime(
                                    "graph_algo connected_components requires a relation name (no implicit `wikilink` default)",
                                ));
                            };
                            let rep = self.connected_components(rel)?;
                            let mut out = Vec::with_capacity(rep.assignments.len());
                            for (v, comp) in rep.assignments {
                                let mut mr = Row::new();
                                mr.insert("id", Cell::Text(Arc::clone(&v)));
                                mr.insert("vertex", Cell::Text(v));
                                mr.insert("component", Cell::Int(comp as i64));
                                out.push(mr);
                            }
                            rows = out;
                        }
                        crate::ast::GraphAlgoOp::WcojTriangles {
                            rel_ab,
                            rel_bc,
                            rel_ac,
                        } => {
                            let tris = self.wcoj_triangles(rel_ab, rel_bc, rel_ac, None)?;
                            let mut out = Vec::with_capacity(tris.len());
                            for (a, b, c) in tris {
                                let mut mr = Row::new();
                                mr.insert("a", Cell::Text(a));
                                mr.insert("b", Cell::Text(b));
                                mr.insert("c", Cell::Text(c));
                                out.push(mr);
                            }
                            rows = out;
                        }
                    }
                    primary = Cow::Borrowed("");
                    if has_alloc_budget {
                        self.check_query_alloc_rows(&rows, 0, "graph_algo")?;
                    }
                }
                Step::GraphRag { query, rel } => {
                    let col_for_rag = if primary.is_empty() {
                        "docs"
                    } else {
                        primary.as_ref()
                    };
                    let eff_rel = rel.as_deref().unwrap_or("wikilink");
                    let hits = self.graph_rag(
                        col_for_rag,
                        query,
                        eff_rel,
                        &crate::graph_analytics::GraphRagConfig::default(),
                        200,
                    )?;
                    let mut out = Vec::with_capacity(hits.len());
                    for hit in hits {
                        let mut mr = hit.row;
                        mr.insert("_score", Cell::Float(hit.total_score));
                        mr.insert("_bm25_score", Cell::Float(hit.bm25_score));
                        mr.insert("_vec_score", Cell::Float(hit.vec_score));
                        mr.insert("_graph_ppr_score", Cell::Float(hit.graph_ppr_score));
                        mr.insert(
                            "highlighted_snippet",
                            Cell::from_text(&hit.highlighted_snippet),
                        );
                        out.push(mr);
                    }
                    rows = out;
                    if has_alloc_budget {
                        self.check_query_alloc_rows(&rows, 0, "graph_rag")?;
                    }
                }
                Step::Search { mode, query } => {
                    if matches!(mode, crate::ast::SearchMode::Vec)
                        && let crate::ast::Source::Collection(collection) = &q.source
                        && !bindings.contains_key(collection)
                        && !self.store.is_disk_backed(collection)
                        && step_idx > 0
                        && q.steps[..step_idx]
                            .iter()
                            .all(|s| matches!(s, Step::Filter(_)))
                        && let Some(Step::Take { n: Some(n) }) = q.steps[step_idx + 1..]
                            .iter()
                            .find(|step| !matches!(step, Step::Project(_) | Step::Without(_)))
                        && *n > 0
                    {
                        rows =
                            self.search_filtered_vectors(collection, &rows, query, *n as usize)?;
                    } else {
                        rows = self.search_rows(&rows, *mode, query)?;
                    }
                    if has_alloc_budget {
                        self.check_query_alloc_rows(&rows, 0, "search")?;
                    }
                }
                Step::Count { by } => {
                    implicit_take = false;
                    saw_agg = true;
                    #[cfg(feature = "gpu")]
                    if let Some(result) = self.gpu_count_rows(&rows, by.as_ref())? {
                        rows = result;
                        primary = Cow::Borrowed("");
                        if has_alloc_budget {
                            self.check_query_alloc_rows(&rows, 0, "count")?;
                        }
                        continue;
                    }
                    rows = match by {
                        Some(by) => agg_count(&rows, by, eff_agg_bytes, self.quotas.spill_enabled)?,
                        None => vec![hits_row(rows.len() as i64)],
                    };
                    primary = Cow::Borrowed("");
                    if has_alloc_budget {
                        self.check_query_alloc_rows(&rows, 0, "count")?;
                    }
                }
                Step::Sum { field, by } => {
                    implicit_take = false;
                    saw_agg = true;
                    #[cfg(feature = "gpu")]
                    if let Some(result) = self.gpu_sum_rows(&rows, field, by.as_ref())? {
                        rows = result;
                        primary = Cow::Borrowed("");
                        if has_alloc_budget {
                            self.check_query_alloc_rows(&rows, 0, "sum")?;
                        }
                        continue;
                    }
                    rows = agg_sum(
                        &rows,
                        field,
                        by.as_ref(),
                        eff_agg_bytes,
                        self.quotas.spill_enabled,
                    )?;
                    primary = Cow::Borrowed("");
                    if has_alloc_budget {
                        self.check_query_alloc_rows(&rows, 0, "sum")?;
                    }
                }
                Step::Min { field, by } => {
                    implicit_take = false;
                    saw_agg = true;
                    rows = agg_min(
                        &rows,
                        field,
                        by.as_ref(),
                        eff_agg_bytes,
                        self.quotas.spill_enabled,
                    )?;
                    primary = Cow::Borrowed("");
                    if has_alloc_budget {
                        self.check_query_alloc_rows(&rows, 0, "min")?;
                    }
                }
                Step::Max { field, by } => {
                    implicit_take = false;
                    saw_agg = true;
                    rows = agg_max(
                        &rows,
                        field,
                        by.as_ref(),
                        eff_agg_bytes,
                        self.quotas.spill_enabled,
                    )?;
                    primary = Cow::Borrowed("");
                    if has_alloc_budget {
                        self.check_query_alloc_rows(&rows, 0, "max")?;
                    }
                }
                Step::Avg { field, by } => {
                    implicit_take = false;
                    saw_agg = true;
                    rows = agg_avg(
                        &rows,
                        field,
                        by.as_ref(),
                        eff_agg_bytes,
                        self.quotas.spill_enabled,
                    )?;
                    primary = Cow::Borrowed("");
                    if has_alloc_budget {
                        self.check_query_alloc_rows(&rows, 0, "avg")?;
                    }
                }
                Step::Summarize { specs, by } => {
                    implicit_take = false;
                    saw_agg = true;
                    let sum_f64_flags = agg::sum_f64_flags_for(
                        self.catalog.collections.get(primary.as_ref()),
                        specs,
                    );
                    rows = agg::agg_summarize(
                        &rows,
                        None,
                        now,
                        specs,
                        by,
                        &sum_f64_flags,
                        eff_agg_bytes,
                    )?;
                    primary = Cow::Borrowed("");
                    if has_alloc_budget {
                        self.check_query_alloc_rows(&rows, 0, "summarize")?;
                    }
                }
                Step::ArgExtremum { is_max, order, by } => {
                    implicit_take = false;
                    saw_agg = true;
                    rows =
                        agg::agg_arg_extremum(&rows, None, now, *is_max, order, by, eff_agg_bytes)?;
                    if has_alloc_budget {
                        self.check_query_alloc_rows(&rows, 0, "arg_extremum")?;
                    }
                }
                Step::Sort { field, desc } => {
                    #[cfg(feature = "gpu")]
                    if let Some(gpu) = &self.gpu {
                        if has_alloc_budget {
                            self.check_query_alloc_rows(
                                &rows,
                                rows.len().saturating_mul(24),
                                "sort",
                            )?;
                        }
                        let key = field.as_str();
                        let cells: Vec<&Cell> = rows
                            .iter()
                            .map(|row| row.get(&key).unwrap_or(&Cell::Null))
                            .collect();
                        let indices = gpu.sort_indices(&cells, *desc)?;
                        let mut source: Vec<Option<Row>> = rows.into_iter().map(Some).collect();
                        rows = indices
                            .into_iter()
                            .map(|i| source[i].take().expect("GPU sort permutation"))
                            .collect();
                        continue;
                    }
                    let mut look_skip = 0usize;
                    let mut look_take: Option<usize> = None;
                    let mut explicit_take_all = false;
                    let mut j = step_idx + 1;
                    while j < q.steps.len() {
                        match &q.steps[j] {
                            Step::Skip { n } => {
                                look_skip = look_skip.saturating_add((*n).max(0) as usize);
                                j += 1;
                            }
                            Step::Project(_) | Step::Without(_) => {
                                j += 1;
                            }
                            Step::Take { n: Some(n) } => {
                                look_take = Some((*n).max(0) as usize);
                                break;
                            }
                            Step::Take { n: None } => {
                                explicit_take_all = true;
                                break;
                            }
                            _ => break,
                        }
                    }
                    let top_k = if let Some(t) = look_take {
                        Some(look_skip.saturating_add(t))
                    } else if j == q.steps.len()
                        && allow_implicit_take
                        && implicit_take
                        && !saw_agg
                        && !explicit_take_all
                    {
                        Some(look_skip.saturating_add(50))
                    } else {
                        None
                    };
                    if has_alloc_budget {
                        let retained = top_k.map_or(rows.len(), |k| rows.len().min(k));
                        self.check_query_alloc_rows(&rows, retained.saturating_mul(24), "sort")?;
                    }
                    sort_rows_top_k(&mut rows, field, *desc, top_k);
                }
                Step::Window {
                    func,
                    field,
                    by,
                    order,
                    frame,
                    as_field,
                } => {
                    if has_alloc_budget {
                        self.check_query_alloc_rows(
                            &rows,
                            rows.len().saturating_mul(32),
                            "window",
                        )?;
                    }
                    rows = eval_window(
                        rows,
                        func,
                        field.as_ref(),
                        by,
                        order,
                        frame.as_ref(),
                        as_field,
                    );
                    if has_alloc_budget {
                        self.check_query_alloc_rows(&rows, 0, "window")?;
                    }
                }
                Step::Skip { n } => {
                    let n = (*n).max(0) as usize;
                    if n >= rows.len() {
                        rows.clear();
                    } else if n > 0 {
                        rows.drain(0..n);
                    }
                }
                Step::Take { n } => {
                    implicit_take = false;
                    if let Some(n) = n {
                        let n = (*n).max(0) as usize;
                        if rows.len() > n {
                            rows.truncate(n);
                        }
                    }
                }
                Step::Union(rhs) => {
                    let mut right = self.exec_query_lim(rhs, bindings, false)?;
                    rows.append(&mut right);
                    if has_alloc_budget {
                        self.check_query_alloc_rows(&rows, 0, "union")?;
                    }
                }
            }
        }

        if allow_implicit_take && implicit_take && !saw_agg && rows.len() > 50 {
            rows.truncate(50);
        }
        Ok(rows)
    }

    /// Bounded-memory streaming `Top-K` execution for `[Filter*] -> Sort -> [Project/Without/Skip]* -> Take(k)`
    /// over an in-memory collection (`LIN-0349`, `LIN-0350`). Retains at most `skip + k` rows
    /// instead of cloning the full source collection.
    fn try_streaming_sort_top_k(
        &self,
        q: &Query,
        bindings: &BTreeMap<String, Vec<Row>>,
        now: i64,
        allow_implicit_take: bool,
    ) -> Result<Option<Vec<Row>>, Error> {
        let Source::Collection(name) = &q.source else {
            return Ok(None);
        };
        if bindings.contains_key(name)
            || self.store.is_disk_backed(name)
            || (name == "docs" && self.store.has_deferred_doc_ops())
            || (name == "facts" && self.store.facts_rows_stale)
        {
            return Ok(None);
        }
        let Some(sort_idx) = q.steps.iter().position(|s| matches!(s, Step::Sort { .. })) else {
            return Ok(None);
        };
        if !q.steps[..sort_idx]
            .iter()
            .all(|s| matches!(s, Step::Filter(_)))
        {
            return Ok(None);
        }
        let Step::Sort { field, desc } = &q.steps[sort_idx] else {
            return Ok(None);
        };
        let tail = &q.steps[sort_idx + 1..];
        if !tail.iter().all(|s| {
            matches!(
                s,
                Step::Project(_) | Step::Without(_) | Step::Skip { .. } | Step::Take { .. }
            )
        }) {
            return Ok(None);
        }
        let mut total_skip = 0usize;
        let mut explicit_take: Option<Option<usize>> = None;
        for s in tail {
            match s {
                Step::Skip { n } if explicit_take.is_none() => {
                    total_skip = total_skip.saturating_add((*n).max(0) as usize);
                }
                Step::Take { n: Some(k) } => {
                    let k = (*k).max(0) as usize;
                    explicit_take = Some(Some(match explicit_take {
                        Some(Some(prev)) => prev.min(k),
                        _ => k,
                    }));
                }
                Step::Take { n: None } => {
                    explicit_take = Some(None);
                }
                _ => {}
            }
        }
        let keep_k = match explicit_take {
            Some(Some(k)) => total_skip.saturating_add(k),
            Some(None) => return Ok(None), // `take all` is an unbounded sort
            None if allow_implicit_take => total_skip.saturating_add(50),
            None => return Ok(None),
        };
        let col = self.store.collection(name);
        if col.len() > self.quotas.max_execution_work {
            return Err(Error::runtime(format!(
                "query execution work {} exceeds max_execution_work quota {}",
                col.len(),
                self.quotas.max_execution_work
            )));
        }
        if keep_k == 0 || col.is_empty() {
            return Ok(Some(Vec::new()));
        }

        let mut filter_slots: Vec<eval::PredSlots> = q.steps[..sort_idx]
            .iter()
            .filter_map(|s| match s {
                Step::Filter(p) => Some(eval::PredSlots::new(p)),
                _ => None,
            })
            .collect();
        let sort_key = field.as_str();
        let mut key_slot = crate::store::row::FieldSlot::new(&sort_key);
        static NULL_SORT_CELL: Cell = Cell::Null;

        // Maintain bounded vector of `(row_idx)` of size <= `keep_k` ordered from best to worst.
        let mut winners: Vec<usize> = Vec::with_capacity(keep_k.min(col.len()));
        let cmp_idx = |a_idx: usize, b_idx: usize, key_slot: &mut crate::store::row::FieldSlot| {
            let ca = key_slot.get(&col[a_idx]).unwrap_or(&NULL_SORT_CELL);
            let cb = key_slot.get(&col[b_idx]).unwrap_or(&NULL_SORT_CELL);
            let ord = if *desc {
                eval::cmp_sort(cb, ca)
            } else {
                eval::cmp_sort(ca, cb)
            };
            ord.then_with(|| a_idx.cmp(&b_idx))
        };

        for (idx, row) in col.iter().enumerate() {
            if !filter_slots.iter_mut().all(|fs| fs.eval(row, now)) {
                continue;
            }
            if winners.len() < keep_k {
                let pos = winners.partition_point(|&w| {
                    cmp_idx(w, idx, &mut key_slot) == std::cmp::Ordering::Less
                });
                winners.insert(pos, idx);
            } else if let Some(&worst) = winners.last()
                && cmp_idx(idx, worst, &mut key_slot) == std::cmp::Ordering::Less
            {
                winners.pop();
                let pos = winners.partition_point(|&w| {
                    cmp_idx(w, idx, &mut key_slot) == std::cmp::Ordering::Less
                });
                winners.insert(pos, idx);
            }
        }

        let index_scratch_bytes = winners
            .len()
            .saturating_mul(std::mem::size_of::<usize>() + 16);
        self.check_query_alloc_bytes(index_scratch_bytes, "top_k_sort")?;

        let (mut rows, tail_rest): (Vec<Row>, &[Step]) = match tail.first() {
            Some(Step::Project(fields)) => {
                let names: SmallVec<[Cow<'_, str>; 8]> =
                    fields.iter().map(Field::as_cow_str).collect();
                let mut proj = SliceRowProjector::new(&names);
                let projected: Vec<Row> =
                    winners.into_iter().map(|i| proj.project(&col[i])).collect();
                (projected, &tail[1..])
            }
            _ => (winners.into_iter().map(|i| col[i].clone()).collect(), tail),
        };
        self.check_query_alloc_rows(&rows, index_scratch_bytes, "top_k_sort")?;

        for s in tail_rest {
            match s {
                Step::Project(fields) => {
                    rows = project_owned(rows, fields);
                }
                Step::Without(fields) => {
                    rows = without_rows(rows, fields);
                }
                Step::Skip { n } => {
                    let n = (*n).max(0) as usize;
                    if n >= rows.len() {
                        rows.clear();
                    } else if n > 0 {
                        rows.drain(0..n);
                    }
                }
                Step::Take { n: Some(n) } => {
                    let n = (*n).max(0) as usize;
                    if rows.len() > n {
                        rows.truncate(n);
                    }
                }
                Step::Take { n: None } => {}
                _ => unreachable!(),
            }
        }
        if explicit_take.is_none() && allow_implicit_take && rows.len() > 50 {
            rows.truncate(50);
        }
        self.check_query_alloc_rows(&rows, 0, "top_k_sort")?;
        Ok(Some(rows))
    }

    pub(super) fn filter_scan(
        &self,
        name: &str,
        pred: &Pred,
        now: i64,
        project: Option<&[Field]>,
    ) -> Vec<Row> {
        let names = project.map(field_names);
        if self.store.is_disk_backed(name)
            && let Some(eng) = self.store.disk_engine_read()
        {
            let proj_refs: Option<Vec<&str>> = names
                .as_ref()
                .map(|fs| fs.iter().map(String::as_str).collect());
            if let Ok(mut rows) =
                eng.query_filter(name, Some(pred), None, proj_refs.as_deref(), now)
            {
                if let Some(ref fs) = names {
                    for row in &mut rows {
                        if row.len() < fs.len() {
                            for f in fs {
                                if !row.contains_key(f.as_str()) {
                                    row.insert(f.as_str(), Cell::Null);
                                }
                            }
                        }
                    }
                }
                return rows;
            }
        }
        if name == "docs"
            && let Pred::Contains { field, needle } = pred
            && field.leaf() == Some("title")
            && let Some(ns) = names.as_deref()
            && let Some(rows) = self.store.scan_docs_hot_project(ns, Some(needle.as_str()))
        {
            return rows;
        }
        let col = self.store.collection(name);
        if col.len() >= agg::PAR_AGG_MIN_ROWS {
            let threads = std::thread::available_parallelism()
                .map(|p| p.get())
                .unwrap_or(1)
                .min(8)
                .min((col.len() + agg::PAR_AGG_CHUNK_ROWS - 1) / agg::PAR_AGG_CHUNK_ROWS);
            if threads > 1 {
                let chunk_size = (col.len() + threads - 1) / threads;
                let names_ref = names.as_deref();
                let chunks: Vec<Vec<Row>> = std::thread::scope(|scope| {
                    let mut handles = Vec::with_capacity(threads);
                    for chunk in col.chunks(chunk_size) {
                        handles.push(scope.spawn(move || {
                            let mut local = Vec::new();
                            let mut slots = eval::PredSlots::new(pred);
                            let mut proj = names_ref.map(crate::store::RowProjector::new);
                            for r in chunk {
                                if slots.eval(r, now) {
                                    local.push(match proj.as_mut() {
                                        Some(p) => p.project(r),
                                        None => r.clone(),
                                    });
                                }
                            }
                            local
                        }));
                    }
                    handles.into_iter().map(|h| h.join().unwrap()).collect()
                });
                let total: usize = chunks.iter().map(Vec::len).sum();
                let mut out = Vec::with_capacity(total);
                for chunk in chunks {
                    out.extend(chunk);
                }
                return out;
            }
        }
        let mut out = Vec::new();
        let mut slots = eval::PredSlots::new(pred);
        let mut proj = names.as_deref().map(crate::store::RowProjector::new);
        for r in col {
            if slots.eval(r, now) {
                out.push(match proj.as_mut() {
                    Some(p) => p.project(r),
                    None => r.clone(),
                });
            }
        }
        out
    }

    /// Direct zero-`Vec<usize>` materialization of `docs | pred | { id, title }` straight from
    /// either `docs_wing` (`memchr`) or a single `LiveIndex` (`seek_ordered_limit` over `PostingList`),
    /// reusing pooled `id+title` `Vec<Row>` buffers when available.
    pub(crate) fn try_docs_direct_id_title(
        &self,
        pred: &Pred,
        uses: Option<&[crate::index::IndexUse]>,
        covered: bool,
        now: i64,
        names: &[String],
        limit: Option<usize>,
    ) -> Option<Vec<Row>> {
        let is_id_title = names.len() == 2
            && ((names[0] == "id" && names[1] == "title")
                || (names[0] == "title" && names[1] == "id"));
        if !is_id_title || self.store.is_disk_backed("docs") || self.store.has_deferred_doc_ops() {
            return None;
        }
        let n = self.store.docs_id.len();
        if n != self.store.docs_title.len()
            || n != self.store.collections.get("docs").map_or(0, Vec::len)
        {
            return None;
        }
        if limit == Some(0) {
            return Some(Vec::new());
        }

        let docs_id = &self.store.docs_id;
        let docs_title = &self.store.docs_title;
        let shape = crate::store::shape_id_title();

        #[inline]
        fn write_or_push_id_title(
            rows: &mut Vec<Row>,
            offset: usize,
            reuse_len: usize,
            shape: &Arc<crate::store::RowShape>,
            id: &Arc<str>,
            title: &Arc<str>,
        ) {
            if offset < reuse_len {
                let row = &mut rows[offset];
                if row.shape_arc().is_some_and(|s| Arc::ptr_eq(s, shape))
                    && let [v1, v2] = row.cells_mut()
                {
                    if !matches!(v1, Cell::Text(a) if Arc::ptr_eq(a, id)) {
                        *v1 = Cell::Text(Arc::clone(id));
                    }
                    if !matches!(v2, Cell::Text(a) if Arc::ptr_eq(a, title)) {
                        *v2 = Cell::Text(Arc::clone(title));
                    }
                    return;
                }
                *row = Row::from_parts(
                    Arc::clone(shape),
                    [Cell::Text(Arc::clone(id)), Cell::Text(Arc::clone(title))],
                );
            } else {
                rows.push(Row::from_parts(
                    Arc::clone(shape),
                    [Cell::Text(Arc::clone(id)), Cell::Text(Arc::clone(title))],
                ));
            }
        }

        // Fast path A: `wing == "<target>"` directly over 1-byte `docs_wing` codes via `memchr`
        // without allocating an intermediate `Vec<usize>`.
        if uses.is_none()
            && let Pred::Cmp {
                field,
                op: CmpOp::Eq,
                value: Value::String(target),
            } = pred
            && field.leaf() == Some("wing")
            && self.store.docs_wing.len() == n
            && let Some((codes, dict)) = self.store.docs_wing.as_indices()
        {
            let Some(code) = dict
                .iter()
                .position(|v| v.as_ref() == target.as_ref())
                .map(|p| p as u8)
            else {
                return Some(Vec::new());
            };
            let max_take = limit.unwrap_or(usize::MAX);
            let mut rows = if limit.is_none() && n >= 1024 {
                crate::store::take_recycled_id_title_vec()
                    .unwrap_or_else(|| Vec::with_capacity((codes.len() / 2 + 16).min(codes.len())))
            } else {
                Vec::with_capacity(limit.unwrap_or(codes.len() / 2 + 16).min(codes.len()))
            };
            let reuse_len = rows.len();
            if limit.is_none() && reuse_len >= 32_768 {
                // Validate both halves before returning a recycled result: callers may
                // have changed its rows, and the buffer may originate from another Db.
                let mid = codes.len() / 2;
                let split = memchr::memchr_iter(code, &codes[..mid]).count();
                if split <= reuse_len {
                    let matches = |base: usize, keys: &[u8], cached: &[Row]| {
                        let mut cached = cached.iter();
                        for (offset, &key) in keys.iter().enumerate() {
                            if key != code {
                                continue;
                            }
                            let Some(row) = cached.next() else {
                                return false;
                            };
                            let i = base + offset;
                            if !row.shape_arc().is_some_and(|s| Arc::ptr_eq(s, shape))
                                || !matches!(row.cells_slice(), [Cell::Text(id), Cell::Text(title)]
                                    if Arc::ptr_eq(id, &docs_id[i]) && Arc::ptr_eq(title, &docs_title[i]))
                            {
                                return false;
                            }
                        }
                        cached.next().is_none()
                    };
                    let (first, last) = rows.split_at(split);
                    if std::thread::scope(|scope| {
                        let worker = scope.spawn(|| matches(0, &codes[..mid], first));
                        let tail_ok = matches(mid, &codes[mid..], last);
                        worker.join().unwrap() && tail_ok
                    }) {
                        return Some(rows);
                    }
                }
            }
            let mut emitted = 0usize;
            let mut emit = |i: usize| {
                write_or_push_id_title(
                    &mut rows,
                    emitted,
                    reuse_len,
                    shape,
                    &docs_id[i],
                    &docs_title[i],
                );
                emitted += 1;
            };
            // Dense matches make repeatedly searching for the next byte more expensive
            // than walking the dictionary codes once. The sample only selects the scan.
            let dense = limit.is_none()
                && codes.len() >= 1024
                && codes[..64].iter().filter(|&&value| value == code).count() >= 16;
            if dense {
                for (i, &value) in codes.iter().enumerate() {
                    if value == code {
                        emit(i);
                    }
                }
            } else {
                memchr::memchr_iter(code, codes)
                    .take(max_take)
                    .for_each(emit);
            }
            rows.truncate(emitted);
            return Some(rows);
        }

        // Fast path B: Covered single-index equality seek directly over `&PostingList` / `BTreeMap`
        // without allocating an intermediate `Vec<usize>`.
        if covered
            && let Some([use_]) = uses
            && use_.range.is_none()
            && let Some(live_idx) = self.store.indexes.get(&use_.def.label())
            && live_idx.def.collection == "docs"
        {
            let total = live_idx.seek_count(use_, now);
            let want = limit.map_or(total, |lim| total.min(lim));
            if want == 0 {
                return Some(Vec::new());
            }
            let mut rows = if limit.is_none() && want >= 1024 {
                crate::store::take_recycled_id_title_vec()
                    .unwrap_or_else(|| Vec::with_capacity(want))
            } else {
                Vec::with_capacity(want)
            };
            if rows.capacity() < want {
                rows.reserve(want - rows.len());
            }
            let reuse_len = rows.len();
            let mut emitted = 0usize;
            live_idx.seek_ordered_limit(use_, now, false, |i| {
                if i < n {
                    write_or_push_id_title(
                        &mut rows,
                        emitted,
                        reuse_len,
                        shape,
                        &docs_id[i],
                        &docs_title[i],
                    );
                    emitted += 1;
                }
                emitted < want
            });
            rows.truncate(emitted);
            return Some(rows);
        }

        None
    }

    pub(super) fn fetch_idxs_filtered(
        &self,
        name: &str,
        idxs: &[usize],
        pred: &Pred,
        now: i64,
        project: Option<&[Field]>,
        covered: bool,
    ) -> Vec<Row> {
        let names = project.map(field_names);
        if covered
            && name == "docs"
            && let Some(ns) = names.as_deref()
            && let Some(rows) = self.store.project_docs_hot(idxs, ns)
        {
            return rows;
        }
        let mut out = Vec::with_capacity(idxs.len());
        let mut slots = eval::PredSlots::new(pred);
        let mut proj = names.as_deref().map(crate::store::RowProjector::new);
        for &i in idxs {
            let Some(row) = self.store.get_by_idx(name, i) else {
                continue;
            };
            if !covered && !slots.eval(row, now) {
                continue;
            }
            out.push(match proj.as_mut() {
                Some(p) => p.project(row),
                None => row.clone(),
            });
        }
        out
    }

    fn scan_projected(&self, name: &str, fields: &[Field], limit: Option<usize>) -> Vec<Row> {
        if name == "catalog" {
            let mut r = self.scan_catalog();
            r = project(&r, fields);
            if let Some(lim) = limit {
                r.truncate(lim);
            }
            return r;
        }
        let names: SmallVec<[Cow<'_, str>; 8]> = fields.iter().map(Field::as_cow_str).collect();
        if self.store.is_disk_backed(name)
            && let Some(eng) = self.store.disk_engine_read()
        {
            if limit == Some(0) {
                return Vec::new();
            }
            let proj_refs: SmallVec<[&str; 8]> = names.iter().map(|s| s.as_ref()).collect();
            let cap = limit
                .unwrap_or_else(|| self.store.get_col_count(name))
                .min(self.store.get_col_count(name));
            let mut out = Vec::with_capacity(cap);
            let mut proj = SliceRowProjector::new(&names);
            let _ = eng.scan_projected(name, Some(&proj_refs), |r| {
                out.push(proj.project(r));
                if let Some(lim) = limit
                    && out.len() >= lim
                {
                    return Ok(false);
                }
                Ok(true)
            });
            return out;
        }
        let col = self.store.collection(name);
        let count = match limit {
            Some(lim) => lim.min(col.len()),
            None => col.len(),
        };
        let mut out = Vec::with_capacity(count);
        let mut proj = SliceRowProjector::new(&names);
        for r in col.iter().take(count) {
            out.push(proj.project(r));
        }
        out
    }

    fn scan(&self, name: &str, limit: Option<usize>) -> Vec<Row> {
        if name == "catalog" {
            let mut r = self.scan_catalog();
            if let Some(lim) = limit {
                r.truncate(lim);
            }
            return r;
        }
        if self.store.is_disk_backed(name)
            && let Some(eng) = self.store.disk_engine_read()
        {
            if limit == Some(0) {
                return Vec::new();
            }
            let cap = limit
                .unwrap_or_else(|| self.store.get_col_count(name))
                .min(self.store.get_col_count(name));
            let mut out = Vec::with_capacity(cap);
            let _ = eng.scan_projected(name, None, |r| {
                out.push(r.clone());
                if let Some(lim) = limit
                    && out.len() >= lim
                {
                    return Ok(false);
                }
                Ok(true)
            });
            return out;
        }
        let col = self.store.collection(name);
        match limit {
            Some(lim) => col[..lim.min(col.len())].to_vec(),
            None => col.to_vec(),
        }
    }

    fn cold_without_kept(&self, name: &str, w_fields: &[Field]) -> Option<Vec<String>> {
        if !self.store.is_disk_backed(name) || !w_fields.iter().all(|f| f.leaf().is_some()) {
            return None;
        }
        let eng = self.store.disk_engine_read()?;
        let excl: Vec<&str> = w_fields.iter().filter_map(Field::leaf).collect();
        Some(eng.table_columns_excluding(name, &excl))
    }

    fn scan_cold_without(
        &self,
        name: &str,
        w_fields: &[Field],
        pred: Option<&Pred>,
        now: i64,
        limit: Option<usize>,
    ) -> Option<Vec<Row>> {
        let kept = self.cold_without_kept(name, w_fields)?;
        let eng = self.store.disk_engine_read()?;
        let kept_refs: Vec<&str> = kept.iter().map(String::as_str).collect();
        if let Some(p) = pred {
            eng.query_filter(name, Some(p), limit, Some(&kept_refs), now)
                .ok()
        } else {
            if limit == Some(0) {
                return Some(Vec::new());
            }
            let cap = limit
                .unwrap_or_else(|| self.store.get_col_count(name))
                .min(self.store.get_col_count(name));
            let mut out = Vec::with_capacity(cap);
            eng.scan_projected(name, Some(&kept_refs), |r| {
                out.push(r.clone());
                if let Some(lim) = limit
                    && out.len() >= lim
                {
                    return Ok(false);
                }
                Ok(true)
            })
            .ok()?;
            Some(out)
        }
    }

    fn scan_catalog(&self) -> Vec<Row> {
        let mut rows = Vec::with_capacity(self.catalog.collections.len() + self.catalog.rels.len());
        for name in self.catalog.collections.keys() {
            rows.push(meta_row("col", name));
        }
        for name in self.catalog.rels.keys() {
            rows.push(meta_row("rel", name));
        }
        rows
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        if self.persist.is_some() || self.store.is_native_disk() {
            let _ = self.close();
        }
    }
}

impl ReadDb {
    #[cfg(feature = "gpu")]
    pub fn gpu_cache_stats(&self) -> Result<crate::gpu::GpuCacheStats, Error> {
        self.inner.gpu_cache_stats()
    }

    #[cfg(feature = "gpu")]
    pub fn gpu(&self) -> Option<&Arc<crate::gpu::GpuCompute>> {
        self.inner.gpu()
    }

    #[cfg(feature = "gpu")]
    pub fn gpu_adapter_report(&self) -> Option<crate::gpu::GpuAdapterReport> {
        self.inner.gpu_adapter_report()
    }

    pub fn stats(&self) -> Stats {
        self.inner.stats()
    }

    pub(crate) fn as_db(&self) -> &Db {
        &self.inner
    }

    pub fn r#gen(&self) -> u64 {
        self.inner.store.r#gen
    }

    #[inline]
    pub(crate) fn get_cached_prepared(&self, src: &str) -> Option<Prepared> {
        self.plan_cache
            .read()
            .ok()
            .and_then(|guard| guard.get(src).cloned())
    }

    pub(crate) fn prepare_with_stmts(
        &self,
        src: &str,
        stmts: Vec<Stmt>,
    ) -> Result<Prepared, Error> {
        if let Some(p) = self.get_cached_prepared(src) {
            return Ok(p);
        }
        if src.len() > self.inner.quotas.max_query_bytes {
            return Err(Error::new(format!(
                "query length {} exceeds max_query_bytes quota {}",
                src.len(),
                self.inner.quotas.max_query_bytes
            )));
        }
        let mut prepared = self.inner.prepare_stmts(stmts)?;
        prepared.src = src.to_string();
        if let Ok(mut guard) = self.plan_cache.write() {
            if guard.len() >= 1024 {
                guard.clear();
            }
            guard.insert(src.to_string(), prepared.clone());
        }
        Ok(prepared)
    }

    pub fn prepare(&self, src: &str) -> Result<Prepared, Error> {
        if let Some(p) = self.get_cached_prepared(src) {
            return Ok(p);
        }
        let prepared = self.inner.prepare_uncached(src)?;
        if let Ok(mut guard) = self.plan_cache.write() {
            if guard.len() >= 1024 {
                guard.clear();
            }
            guard.insert(src.to_string(), prepared.clone());
        }
        Ok(prepared)
    }

    pub fn prepare_stmt(&self, stmt: Stmt) -> Result<Prepared, Error> {
        self.inner.prepare_stmt(stmt)
    }

    pub fn prepare_query(&self, q: &Query) -> Result<Prepared, Error> {
        let key = self.inner.query_cache_key(q);
        if let Ok(guard) = self.query_cache.read()
            && let Some(p) = guard.get(&key)
            && matches!(&*p.stmts, [Stmt::Query(cached)] if cached == q)
        {
            return Ok(p.clone());
        }
        let prepared = self.inner.prepare_stmt(Stmt::Query(q.clone()))?;
        if let Ok(mut guard) = self.query_cache.write() {
            if guard.len() >= 1024 {
                guard.clear();
            }
            guard.insert(key, prepared.clone());
        }
        Ok(prepared)
    }

    pub(crate) fn run_query(&self, q: &Query) -> Result<Handle, Error> {
        let key = self.inner.query_cache_key(q);
        if let Ok(guard) = self.query_cache.read()
            && let Some(prepared) = guard.get(&key)
            && matches!(&*prepared.stmts, [Stmt::Query(cached)] if cached == q)
        {
            return self.inner.run_prepared_readonly(prepared);
        }
        let prepared = self.prepare_query(q)?;
        self.inner.run_prepared_readonly(&prepared)
    }

    pub fn prepare_stmts(&self, stmts: Vec<Stmt>) -> Result<Prepared, Error> {
        self.inner.prepare_stmts(stmts)
    }

    pub fn run(&self, src: &str) -> Result<Handle, Error> {
        if let Ok(guard) = self.plan_cache.read()
            && let Some(prepared) = guard.get(src)
        {
            return self.inner.run_prepared_readonly(prepared);
        }
        let prepared = self.prepare(src)?;
        self.inner.run_prepared_readonly(&prepared)
    }

    pub fn scalar(&self, src: &str) -> Result<Cell, Error> {
        self.run(src)?.scalar()
    }

    pub fn run_stmt(&self, stmt: Stmt) -> Result<Handle, Error> {
        let prepared = self.prepare_stmt(stmt)?;
        self.run_prepared(&prepared)
    }

    pub fn run_stmts(&self, stmts: Vec<Stmt>) -> Result<Handle, Error> {
        let prepared = self.prepare_stmts(stmts)?;
        self.run_prepared(&prepared)
    }

    pub fn run_prepared(&self, prepared: &Prepared) -> Result<Handle, Error> {
        self.inner.run_prepared_readonly(prepared)
    }

    pub fn run_prepared_batch(&self, prepared: &Prepared) -> Result<RecordBatch, Error> {
        let result = self.run_prepared_batch_inner(prepared);
        self.inner.finish_cold_read(result)
    }

    fn run_prepared_batch_inner(&self, prepared: &Prepared) -> Result<RecordBatch, Error> {
        self.inner.check_capability_stmts(&prepared.stmts)?;
        if prepared.writes {
            return Err(Error::runtime("run_batch is read-only"));
        }
        if !prepared.is_stale_for(&self.inner)
            && self.inner.quotas.max_query_alloc_bytes.is_none()
            && prepared.stmts.len() == 1
            && let Stmt::Query(q) = &prepared.stmts[0]
            && let Some(batch) = self.inner.try_columnar_query_batch(q)
        {
            return Ok(batch);
        }
        let h = self.run_prepared(prepared)?;
        let batch = match &prepared.stmts[..] {
            [Stmt::Query(q)] => rows_to_query_batch(&h.rows, q),
            _ => rows_to_rough_batch(&h.rows),
        };
        self.inner.check_batch_alloc_quota(&batch)?;
        Ok(batch)
    }

    pub fn run_batch(&self, src: &str) -> Result<RecordBatch, Error> {
        if let Ok(guard) = self.plan_cache.read()
            && let Some(prepared) = guard.get(src)
        {
            return self.run_prepared_batch(prepared);
        }
        let prepared = self.prepare(src)?;
        self.run_prepared_batch(&prepared)
    }

    /// Execute multiple read-only queries concurrently in parallel across CPU cores
    /// against this shared zero-copy [`ReadDb`] snapshot.
    pub fn run_parallel<I, S>(&self, queries: I) -> Result<Vec<Handle>, Error>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut iter = queries.into_iter();
        let Some(first) = iter.next() else {
            return Ok(Vec::new());
        };
        let Some(second) = iter.next() else {
            return Ok(vec![self.run(first.as_ref())?]);
        };
        let mut owned: Vec<S> = Vec::with_capacity(iter.size_hint().0.saturating_add(2));
        owned.push(first);
        owned.push(second);
        owned.extend(iter);
        let n = owned.len();
        let threads = std::thread::available_parallelism()
            .map(|p| p.get())
            .unwrap_or(4)
            .min(n)
            .max(1);
        if threads <= 1 {
            return owned.iter().map(|q| self.run(q.as_ref())).collect();
        }
        let refs: Vec<&str> = owned.iter().map(S::as_ref).collect();
        let chunk_size = n.div_ceil(threads);
        let results: Vec<Result<Vec<Handle>, Error>> = std::thread::scope(|s| {
            let handles: Vec<_> = refs
                .chunks(chunk_size)
                .map(|chunk| {
                    let db = self;
                    s.spawn(move || -> Result<Vec<Handle>, Error> {
                        let mut out = Vec::with_capacity(chunk.len());
                        for &q in chunk {
                            out.push(db.run(q)?);
                        }
                        Ok(out)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| Err(Error::runtime("parallel query worker panicked")))
                })
                .collect()
        });
        let mut all = Vec::with_capacity(n);
        for r in results {
            all.extend(r?);
        }
        Ok(all)
    }

    /// Execute multiple pre-prepared read-only queries concurrently across CPU cores
    /// against this shared zero-copy [`ReadDb`] snapshot.
    pub fn run_prepared_parallel(&self, prepared: &[Prepared]) -> Result<Vec<Handle>, Error> {
        match prepared.len() {
            0 => Ok(Vec::new()),
            1 => Ok(vec![self.run_prepared(&prepared[0])?]),
            n => {
                let threads = std::thread::available_parallelism()
                    .map(|p| p.get())
                    .unwrap_or(4)
                    .min(n)
                    .max(1);
                if threads <= 1 {
                    return prepared.iter().map(|p| self.run_prepared(p)).collect();
                }
                let chunk_size = n.div_ceil(threads);
                let chunks: Vec<&[Prepared]> = prepared.chunks(chunk_size).collect();
                let results: Vec<Result<Vec<Handle>, Error>> = std::thread::scope(|s| {
                    let handles: Vec<_> = chunks
                        .into_iter()
                        .map(|chunk| {
                            let db = self;
                            s.spawn(move || -> Result<Vec<Handle>, Error> {
                                let mut out = Vec::with_capacity(chunk.len());
                                for p in chunk {
                                    out.push(db.run_prepared(p)?);
                                }
                                Ok(out)
                            })
                        })
                        .collect();
                    handles
                        .into_iter()
                        .map(|h| {
                            h.join().unwrap_or_else(|_| {
                                Err(Error::runtime("parallel query worker panicked"))
                            })
                        })
                        .collect()
                });
                let mut all = Vec::with_capacity(n);
                for r in results {
                    all.extend(r?);
                }
                Ok(all)
            }
        }
    }

    pub fn explain_as(&self, src: &str, graph: Option<GraphFmt>) -> Result<String, Error> {
        let stmts = parse::parse_program_with_limits(
            src,
            self.inner.quotas.max_query_bytes,
            self.inner.quotas.max_ast_depth,
        )?;
        self.explain_stmts(stmts, graph, Some(src))
    }

    pub fn explain_stmt(&self, stmt: Stmt, graph: Option<GraphFmt>) -> Result<String, Error> {
        self.explain_stmts(vec![stmt], graph, None)
    }

    pub fn explain_stmts(
        &self,
        stmts: Vec<Stmt>,
        graph: Option<GraphFmt>,
        run_src: Option<&str>,
    ) -> Result<String, Error> {
        self.inner.check_capability_stmts(&stmts)?;
        let _re_guard = crate::eval::RegexQuotaScope::enter(self.inner.quotas.max_regex_bytes);
        let (_, staged) = check::check_program(&stmts, &self.inner.catalog)?;
        let plan_cat = staged.as_ref().unwrap_or(&self.inner.catalog);
        let mut plan = plan::plan_program(&stmts, plan_cat)?;
        if let Some(fmt) = graph {
            plan.explain = match fmt {
                GraphFmt::Mermaid => crate::ast::ExplainKind::Graph,
                GraphFmt::Dot => crate::ast::ExplainKind::Dot,
            };
        }
        let mut ctx = ExplainCtx {
            r#gen: Some(self.inner.store.r#gen),
            sizes: explain::CollectionSizes::from_store(&self.inner.store, plan_cat),
            ..ExplainCtx::default()
        };
        if plan.explain == crate::ast::ExplainKind::Run {
            let handle = if let Some(src) = run_src {
                self.run(src)?
            } else {
                self.run_stmts(stmts)?
            };
            ctx.stats = Some(RunStats {
                rows: handle.done.n,
                ms: handle.ms,
            });
            ctx.r#gen = Some(handle.done.r#gen);
            return Ok(explain::format_with(&handle.plan, &ctx));
        }
        Ok(explain::format_with(&plan, &ctx))
    }
}

pub(crate) fn field_names(fields: &[Field]) -> Vec<String> {
    fields.iter().map(|f| f.as_str()).collect()
}

pub(crate) fn pack_affect_n(pack: Option<&Pack>) -> Option<usize> {
    match pack? {
        Pack::AppendFactsBulk { s, .. } => Some(s.len()),
        Pack::AppendEdgesBulk { rel, .. } => Some(rel.len()),
        Pack::InsertCols { n, .. } => Some(*n as usize),
        Pack::RegisterSegment { meta, .. } => Some(meta.row_count as usize),
        Pack::InsertBulk { rows, .. } => Some(rows.len()),
        Pack::Insert { .. } => Some(1),
        Pack::AppendFact { .. } | Pack::AppendEdge { .. } | Pack::DeleteEdge { .. } => Some(1),
        Pack::Update { rows, .. } | Pack::Delete { rows, .. } => Some(rows.len()),
        Pack::Batch { packs } => Some(packs.iter().filter_map(|p| pack_affect_n(Some(p))).sum()),
        _ => None,
    }
}

fn query_needs_now(q: &Query, catalog: &Catalog) -> bool {
    let mut saw_filter = false;
    for step in &q.steps {
        match step {
            Step::Filter(p) => {
                saw_filter = true;
                if pred_needs_now(p) {
                    return true;
                }
            }
            Step::Union(rhs) => {
                if query_needs_now(rhs, catalog) {
                    return true;
                }
            }
            Step::Match { hops, .. } => {
                for h in hops {
                    if h.edge_pred.as_ref().is_some_and(pred_needs_now)
                        || h.node_pred.as_ref().is_some_and(pred_needs_now)
                    {
                        return true;
                    }
                }
            }
            Step::ShortestPath { goal, .. } => {
                if eval::value_needs_now(goal) {
                    return true;
                }
            }
            _ => {}
        }
    }
    saw_filter
        && !catalog.indexes.is_empty()
        && catalog
            .indexes
            .values()
            .any(|ix| ix.pred.as_ref().is_some_and(pred_needs_now))
}

fn meta_row(kind: &str, name: &str) -> Row {
    static SHAPE: OnceLock<Arc<crate::store::RowShape>> = OnceLock::new();
    let shape = SHAPE.get_or_init(|| Row::shape_of(&["kind", "name"]));
    Row::from_parts(
        Arc::clone(shape),
        [Cell::text_arc(kind), Cell::text_arc(name)],
    )
}
