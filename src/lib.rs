#![cfg_attr(feature = "gpu", recursion_limit = "256")]
//! # Lin 1.0 — pipe database engine
//!
//! Embedded single-writer / multi-reader database, TCP/TLS primary/replica RPC server,
//! horizontally sharded cluster, and out-of-core `mmap` / S3 cold-tier engine with a
//! typed catalog, pipe query language, and cost-based planner.
//!
//! ## Stable public API (1.0 SemVer freeze)
//!
//! Breaking signature or semantic changes to these surfaces require a major version bump:
//! - [`Db`] & concurrency: [`Db::empty`], [`Db::fixture`], [`Db::open`], [`Db::open_with`],
//!   [`Db::open_read`], [`Db::open_follower`], [`Db::open_follower_with`], [`Db::bootstrap_follower`], [`Db::close`],
//!   [`Db::checkpoint`], [`Db::run`], [`Db::run_batch`], [`Db::insert_batch`], [`Db::execute`],
//!   [`Db::execute_batch`], [`Db::execute_returning`], [`Db::scalar`], [`Db::run_group`],
//!   [`Db::transaction`], [`Db::prepare`], [`Db::prepare_named`], [`Db::prepare_query`],
//!   [`Db::explain_as`], [`Db::reader`], [`Db::export_backup`], [`Db::import_backup`],
//!   [`Db::import_backup_into`],
//!   [`Db::stats`], [`Db::with_quotas`], [`Db::with_sync_mode`], [`Db::export_wal_since`],
//!   [`Db::apply_wal`], [`Db::with_embedder`], [`ReadDb`], [`SharedDb`], [`SharedTransaction`],
//!   [`Transaction`]
//! - Fluent, typed & columnar: [`Queryable`], [`BoundQueryable`], [`query`], [`QueryCursor`],
//!   [`ProjectedRow`], [`FromRow`], [`LinRow`], [`FromCell`], [`ToCell`], [`Col`], [`map_rows`],
//!   [`cell_get`], [`cell_opt`], [`RecordBatch`], [`Column`], [`Validity`]
//! - Cold tier, RPC, replication & sharding: [`DiskEngine`], [`ColdObjectStore`],
//!   [`FsObjectStore`], [`S3HttpObjectStore`], [`LinServer`], [`ServerClient`],
//!   [`ReplicaPoolClient`], [`ShardRouter`], [`ShardedCluster`], [`ship`]
//! - Feature `async` (default-on): [`AsyncDb`], [`AsyncReadDb`], `to_vec_async` /
//!   `stream_*` (offload via `spawn_blocking` + shared group-commit WAL sync barriers)
//! - Free functions & core types: [`parse`], [`parse_statement_batch`], [`compile`], [`run`],
//!   [`explain`], [`explain_as`], [`Handle`], [`Done`], [`Prepared`], [`PreparedNamed`],
//!   [`Error`], [`Row`], [`RowExt`], [`Cell`], [`Store`], [`Plan`], [`Stats`], [`ReopenPhases`],
//!   [`Quotas`], [`SyncMode`], [`OpenOpts`], [`Embedder`], [`HashingEmbedder`], [`VERSION`]
//!
//! Opt-in neural embedders (not default): feature `embed-ollama` ([`OllamaEmbedder`]),
//! `embed-onnx` ([`OnnxEmbedder`]). Fault-injection hooks (`persist::fault_fs`, `ship_faults`)
//! are intended for deterministic qualification and chaos testing.
//!
//! ## Search honesty
//!
//! Default `search` / `search hybrid` use **lex + local hashing vec** (feature-hash
//! embedder bound to catalog `embed_id`, not a neural model). `search vec` ranks by
//! cosine over stored `embedding` cells. Swap via [`Db::with_embedder`].
//! Opt-in neural backends: feature `embed-ollama` ([`OllamaEmbedder`]),
//! `embed-onnx` ([`OnnxEmbedder`]).
//!
//! ## Hot standby
//!
//! Primary: [`Db::open`] + [`Db::export_wal_since`] / [`ship::serve_blocking`].
//! Follower: [`Db::bootstrap_follower`] + [`ship::pull`] + [`Db::apply_wal`].
//! Concurrent readers: [`Db::open_read`] on the follower dir. Not multi-writer.

pub mod ast;
pub mod batch;
pub mod catalog;
mod check;
pub mod crc;
pub mod cursor;
pub mod disk;
pub mod embed;
pub mod embed_ann_mgr;
#[cfg(feature = "embed-ollama")]
mod embed_ollama;
#[cfg(feature = "embed-onnx")]
mod embed_onnx;
pub mod error;
mod eval;
mod exact_sum;
pub mod exec;
mod explain;
pub mod fts;
pub mod fts_engine;
#[cfg(feature = "gpu")]
pub mod gpu;
#[cfg(feature = "gpu")]
pub mod gpu_residency;
pub mod graph;
pub mod graph_analytics;
pub mod index;
pub mod index_ext;
mod parse;
pub mod persist;
mod plan;
pub mod store;
pub mod window;
mod work_steal;

pub mod cache;
pub mod cluster;
pub mod constraints;
pub mod io_formats;
pub mod mcp;
pub mod migration;
pub mod query;
pub mod row;
pub mod scalars;
pub mod security;
pub mod server;
pub mod ship;
pub mod ship_ext;
pub mod stats;
pub mod telemetry;

#[cfg(feature = "async")]
pub mod async_db;

use std::cell::RefCell;

pub use ast::{
    AggFunc, AggSpec, BinStep, CmpOp, DurUnit, Duration, ExplainKind, Field, GroupExpr, GroupKey,
    MatchHop, Pred, Query, SearchMode, Source, Step, Stmt, Value,
};
pub use batch::{
    BinaryColumn, BinaryColumnBuilder, BinaryRecordBatchExt, Column, RecordBatch, Validity,
};
pub use cursor::{ProjectedRow, QueryCursor};
pub use disk::{
    ColdObjectStore, CompactionReport, DiskColKind, DiskColSchema, DiskEngine, DiskManifest,
    DiskSegment, DiskTableSchema, DiskVecHit, DiskWalOp, FsObjectStore, HotCacheConfig,
    HotCacheStats, HotTierCache, MemoryObjectStore, MmapBm25Builder, MmapBm25Index, MmapVecCol,
    MmapVecIvf, ObjectStoreCounters, RemoteCacheConfig, RemoteSegEntry, RemoteSyncStats,
    S3Config, S3HttpObjectStore, SharedDiskEngine, is_disk_dir, pack_segment_dir,
    unpack_segment_dir,
};
pub use cache::{BloomFilter, HyperLogLog, S3FifoCache, S3FifoStats, SortedSet};
pub use cluster::{
    ClusterStats, ShardConfig, ShardRouter, ShardStrategy, ShardedCluster, jump_consistent_hash,
    pick_shard, shard_hash_cell, shard_hash_value,
};
pub use server::{
    ClientOpts, Consistency, ExecutionReceipt, FollowerSyncOpts, LinServer, NodeRole,
    PullSyncPayload, ReplicaPoolClient, ReplicaStatus, ServerClient, ServerConfig, ServerHandle,
    ServerRole, WorkloadGroup,
};
pub use ship::{
    LiveServeOpts, PullOpts, ReplicationQuorum, ShipPullResult, ShipPullStatus,
    ShipReplicaStatus, ShipWalHub, TlsClient, TlsServer, ack_durable_gen, pull_apply_and_ack,
};
pub use embed::{
    Embedder, HashingEmbedder, HnswIndex, HnswIndexSq8, VectorIndex, cosine, dequantize_sq8,
    dot_sq8, quantize_sq8,
};
#[cfg(feature = "embed-ollama")]
pub use embed_ollama::OllamaEmbedder;
#[cfg(feature = "embed-onnx")]
pub use embed_onnx::{EmbeddingModel, OnnxEmbedder};
pub use catalog::{FieldNullability, SchemaMode, UnionType};
pub use constraints::{
    CheckConstraint, ConstraintKind, ConstraintValidationMode, ConstraintViolationRecord,
    NamedConstraint, NullDistinctness, StagedConstraintMigration, StagedConstraintPhase,
    ValidationProgressReceipt,
};
pub use error::Error;
pub use exec::{
    BatchExecutionReceipt, BoundNamed, Db, Done, Handle, MaterializedViewStats, OpenConfig,
    OpenOpts, Prepared, PreparedNamed, Quotas, ReadDb, ReopenPhases, ReturningReceipt, SharedDb,
    SharedTransaction, StatementExecutionSummary, Stats, SyncMode, Transaction,
};
pub use fts::FuzzySearchConfig;
pub use fts_engine::{
    Bm25fConfig, FtsDslAtom, FtsDslClause, FtsDslOccur, FtsEngineV3, FtsScoredHit,
    FtsSegmentHealthReport, LsmFtsIndex, LsmFtsRun, MmapFtsSegment, TrigramIndex,
    fts_seg_bak_path, fts_seg_path, has_fts_v3_dsl, highlight_snippet, parse_fts_dsl,
    scrub_and_heal_fts_segment, streamvbyte_decode_deltas, streamvbyte_decode_u32,
    streamvbyte_encode_deltas, streamvbyte_encode_u32, write_fts_v3_redundant,
};
pub use persist::{
    ArchivedFrameEntry, LOG_MAGIC_ENCRYPTED, SNAPSHOT_ENCRYPTED_MAGIC, WalArchiveConfig,
    WalArchiveIndex, WalChainAuditReport, WalEncryptionConfig, WalHealReport,
    WalRedundancyConfig, chacha20_poly1305_open, chacha20_poly1305_seal,
    export_archived_wal_since, heal_wal_dir, read_archive_index, read_head_redundant,
    verify_wal_chain, write_head_redundant,
};
pub use security::{try_alloc_bytes, try_alloc_rows};
pub use graph::GraphFmt;
pub use graph_analytics::{
    ConnectedComponentsReport, EDGE_PROPS_COLLECTION, GraphRagConfig, GraphRagHit, PageRankConfig,
    PropertyGraphPath, RankedVertex,
};
pub use plan::Plan;
pub use stats::{PlanMemoryEstimate, estimate_plan_retained_bytes};
pub use query::{BoundFilter, BoundQueryable, Col, FilterArg, IntoFieldList, MatchPath, Queryable};
pub use row::{FromCell, FromRow, LinRow, ToCell, cell_get, cell_opt, map_rows};
pub use scalars::{
    BinaryPayload, ColType, Decimal128, DurationVal, FieldDescriptor, FieldId, FieldInterner,
    FieldInternerStats, InternPolicy, InternResult, InternedSymbol, RowVersionMeta,
    RowVersionTable, ScalarKind, TypedFieldTable, UuidVal, cas_version,
};
pub use store::{
    Cell, CsrGraph, DiskGraphSegment, Edge, EdgeList, GraphView, InlineStr, RelCsr, RelId, Row,
    RowExt, RowShape, Store, Vid, VisitedBitset,
};

#[cfg(feature = "async")]
pub use async_db::{AsyncDb, AsyncReadDb};

#[cfg(feature = "gpu")]
pub use gpu::{
    GpuAdapterReport, GpuCancelToken, GpuCompute, GpuReadbackFaultMode, GpuReadbackGuard,
};

#[cfg(feature = "derive")]
pub use lin_derive::LinRow;

/// Crate version string (same as `CARGO_PKG_VERSION`).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

thread_local! {
    static DEFAULT_DB: RefCell<Db> = RefCell::new(Db::fixture());
}

pub fn parse(src: &str) -> Result<Stmt, Error> {
    parse::parse(src)
}

pub fn parse_statement_batch(src: &str) -> Result<Vec<Stmt>, Error> {
    parse::parse_statement_batch(src)
}

pub fn parse_pred(src: &str) -> Result<Pred, Error> {
    parse::parse_pred_src(src)
}

/// Dialect comparison → [`Pred`]: `p!(coin > 300)`, `p!(wing == "rag")`.
#[macro_export]
macro_rules! p {
    ($field:ident > $val:expr) => {
        $crate::query::pred::gt(stringify!($field), $val)
    };
    ($field:ident < $val:expr) => {
        $crate::query::pred::lt(stringify!($field), $val)
    };
    ($field:ident >= $val:expr) => {
        $crate::query::pred::ge(stringify!($field), $val)
    };
    ($field:ident <= $val:expr) => {
        $crate::query::pred::le(stringify!($field), $val)
    };
    ($field:ident == $val:expr) => {
        $crate::query::pred::eq(stringify!($field), $val)
    };
    ($field:ident != $val:expr) => {
        $crate::query::pred::ne(stringify!($field), $val)
    };
}

pub fn compile(src: &str) -> Result<Plan, Error> {
    let stmts = parse::parse_program(src)?;
    let cat = catalog::fixture();
    let (_, staged) = check::check_program(&stmts, &cat)?;
    plan::plan_program(&stmts, staged.as_ref().unwrap_or(&cat))
}

pub fn explain(src: &str) -> Result<String, Error> {
    explain_as(src, None)
}

pub fn explain_graph(src: &str, fmt: GraphFmt) -> Result<String, Error> {
    explain_as(src, Some(fmt))
}

pub fn explain_as(src: &str, graph: Option<GraphFmt>) -> Result<String, Error> {
    let mut plan = compile(src)?;
    if let Some(fmt) = graph {
        plan.explain = match fmt {
            GraphFmt::Mermaid => ExplainKind::Graph,
            GraphFmt::Dot => ExplainKind::Dot,
        };
    }
    let mut ctx = explain::ExplainCtx::default();
    DEFAULT_DB.with_borrow(|db| {
        ctx.r#gen = Some(db.store.r#gen);
    });
    if plan.explain == ExplainKind::Run {
        let handle = run(src)?;
        ctx.stats = Some(explain::RunStats {
            rows: handle.done.n,
            ms: handle.ms,
        });
        ctx.r#gen = Some(handle.done.r#gen);
        return Ok(explain::format_with(&handle.plan, &ctx));
    }
    Ok(explain::format_with(&plan, &ctx))
}

pub fn run(src: &str) -> Result<Handle, Error> {
    DEFAULT_DB.with_borrow_mut(|db| db.run(src))
}

/// Active compile/runtime Cargo feature flags for `lin` (`LIN-0014`).
pub fn active_runtime_features() -> std::collections::BTreeMap<&'static str, bool> {
    std::collections::BTreeMap::from([
        ("derive", cfg!(feature = "derive")),
        ("async", cfg!(feature = "async")),
        ("gpu", cfg!(feature = "gpu")),
        ("parallel", cfg!(feature = "parallel")),
        ("compress-lz4", cfg!(feature = "compress-lz4")),
        ("compress-zstd", cfg!(feature = "compress-zstd")),
        ("compress-flate", cfg!(feature = "compress-flate")),
        ("compress-wal", cfg!(feature = "compress-wal")),
        ("embed-ollama", cfg!(feature = "embed-ollama")),
        ("embed-onnx", cfg!(feature = "embed-onnx")),
    ])
}

/// Capture `(steady_rss_bytes, peak_rss_bytes, cpu_time_ns)` for the current process (`LIN-0025`..`LIN-0027`).
pub fn process_rusage_snapshot() -> (u64, u64, u64) {
    #[cfg(unix)]
    {
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
        let (peak_rss_bytes, cpu_time_ns) = if rc == 0 {
            #[cfg(target_os = "macos")]
            let peak = (usage.ru_maxrss.max(0)) as u64;
            #[cfg(not(target_os = "macos"))]
            let peak = (usage.ru_maxrss.max(0) as u64).saturating_mul(1024);

            let user_ns = (usage.ru_utime.tv_sec.max(0) as u64)
                .saturating_mul(1_000_000_000)
                .saturating_add((usage.ru_utime.tv_usec.max(0) as u64).saturating_mul(1_000));
            let sys_ns = (usage.ru_stime.tv_sec.max(0) as u64)
                .saturating_mul(1_000_000_000)
                .saturating_add((usage.ru_stime.tv_usec.max(0) as u64).saturating_mul(1_000));
            (peak, user_ns.saturating_add(sys_ns))
        } else {
            (0, 0)
        };
        let steady_rss_bytes = read_current_rss_bytes().unwrap_or(peak_rss_bytes);
        (
            steady_rss_bytes,
            peak_rss_bytes.max(steady_rss_bytes),
            cpu_time_ns,
        )
    }
    #[cfg(not(unix))]
    {
        (0, 0, 0)
    }
}

#[cfg(unix)]
fn read_current_rss_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
        let resident_pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if page_size > 0 {
            return Some(resident_pages.saturating_mul(page_size as u64));
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        let pid = std::process::id().to_string();
        let out = std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &pid])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let kib: u64 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
        Some(kib.saturating_mul(1024))
    }
}
