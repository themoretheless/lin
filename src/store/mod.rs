//! In-memory multi-model storage engine (`Store`): row collections, secondary/FTS/HNSW index hooks, and MVCC snapshots.

pub mod checkpoint;
pub mod columnar;
pub mod edges;
pub mod graph_csr;
pub mod row;
pub mod rowmap;
pub mod value;

#[allow(unused_imports)]
pub use crate::catalog::catalog_hash;
pub(crate) use checkpoint::StoreOpenPhases;
pub use columnar::DictColumn;
pub use edges::{Edge, EdgeList};
pub use graph_csr::{CsrGraph, DiskGraphSegment, GraphView, RelCsr, RelId, Vid, VisitedBitset};
#[allow(unused_imports)]
pub(crate) use value::{
    cell_arc_or_empty, empty_arc_str, intern_wing, shape_id, shape_id_title, take_general_rows,
    take_recycled_id_title_vec, take_single_id_title_vec_with_arcs, wrap_single_row_vec,
};
#[allow(unused_imports)]
pub use value::{
    Cell, InlineStr, OwnedRowProjector, Row, RowExt, RowProjector, Shape as RowShape,
    acquire_orders_row, acquire_row, cell_from_arc_inline, compact_row, content_hash_arc,
    content_hash_inline, fnv1a64, now_ms, project_fields, release_general_rows,
    release_id_title_rows, release_orders_row, release_single_id_title_vec, row_byte_size,
    row_text,
};

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use rustc_hash::{FxHashMap, FxHashSet};

use crate::catalog::Catalog;
use crate::error::Error;
use crate::index::LiveIndex;
use crate::persist::{self, ColSnap, IndexSnap, Pack, RelSnap};

use columnar::{swap_pop_at, swap_push_at};
use edges::FactKey;
use value::{
    DocSeed, doc_row, docs_hot_field, next_docs_epoch, order_row, row_id_title, spo_key, user_row,
};

/// Minimum collection size to spill into columnar `DiskEngine` segments on `cold: true` checkpoint.
pub const COLD_MIN_ROWS: usize = 32;

#[inline]
pub(crate) fn order_total_tag(cell: Option<&Cell>) -> u8 {
    match cell {
        Some(Cell::Int(n)) if n.unsigned_abs() <= (1u64 << 53) => 0,
        Some(Cell::Float(_)) => 1,
        _ => 2,
    }
}

pub(crate) struct DiskColLazy {
    pub row_count: usize,
    pub materialized: OnceLock<LazyRows>,
}

/// Rows of a disk-backed collection read into memory on demand, plus a primary-key map
/// built the first time a caller needs to address them by `id`. Both are dropped together
/// whenever the collection's disk state changes.
#[derive(Default)]
/// A unique constraint checked against the disk engine: the key columns and, for a
/// partial index, the predicate selecting the rows it covers.
#[derive(Debug, Clone)]
pub(crate) struct DiskUniqueKey {
    pub fields: Vec<String>,
    pub pred: Option<crate::ast::Pred>,
    /// `true` for the implicit `docs.uri` uniqueness rule when no explicit `unique index`
    /// was declared: absent / non-text `uri` values do not conflict with each other.
    pub null_distinct: bool,
}

impl DiskUniqueKey {
    /// `collection[a,b]`, as the in-memory index labels itself in error messages.
    pub(crate) fn label(&self, collection: &str) -> String {
        format!("{collection}[{}]", self.fields.join(","))
    }

    /// True when every key column of `row` has a type this check reproduces: text, number
    /// (including `NaN`, which hashes as a null key part just like `IndexKey`), boolean,
    /// time, or no value. Only vectors remain unsupported.
    pub(crate) fn supports(&self, row: &Row) -> bool {
        self.fields
            .iter()
            .all(|f| !matches!(row.get(f), Some(Cell::Vec(_))))
    }

    /// Key of `row` under this constraint, with a type tag per column so that the text
    /// `"5"` and the integer `5` stay distinct. An absent column or `NaN` float is a null
    /// key part (`'0'`), matching the in-memory `IndexKey`. `None` when the row is outside
    /// the partial predicate, omits `docs.uri` under `null_distinct`, or has an unsupported type.
    pub(crate) fn indexed_text(&self, row: &Row, now: i64) -> Option<String> {
        use std::fmt::Write as _;
        if !self.supports(row)
            || self
                .pred
                .as_ref()
                .is_some_and(|p| !crate::eval::eval_pred(p, row, now))
        {
            return None;
        }
        if self.null_distinct
            && self.fields.len() == 1
            && row.get(&self.fields[0]).and_then(Cell::text).is_none()
        {
            return None;
        }
        let mut out = String::new();
        for (i, field) in self.fields.iter().enumerate() {
            if i > 0 {
                out.push('\u{1f}');
            }
            let cell = row.get(field).unwrap_or(&Cell::Null);
            match cell {
                Cell::Int(n) => {
                    let _ = write!(out, "i{n}");
                }
                // The in-memory index orders integers and floats on one numeric axis:
                // `5` and `5.0` are the same key, while `NaN` maps to the null key part.
                Cell::Float(x) => {
                    if x.is_nan() {
                        out.push('0');
                    } else if x.fract() == 0.0 && x.abs() < 9_007_199_254_740_992.0 {
                        let _ = write!(out, "i{}", *x as i64);
                    } else {
                        let _ = write!(out, "f{}", x.to_bits());
                    }
                }
                Cell::Bool(b) => {
                    let _ = write!(out, "b{b}");
                }
                Cell::Time(t) => {
                    let _ = write!(out, "T{t}");
                }
                Cell::Null => out.push('0'),
                other => {
                    out.push('t');
                    out.push_str(other.text()?);
                }
            }
        }
        Some(out)
    }
}

pub(crate) struct LazyRows {
    pub rows: Vec<Row>,
    by_id: OnceLock<FxHashMap<String, usize>>,
}

impl LazyRows {
    fn index_of(&self, id: &str) -> Option<usize> {
        self.by_id
            .get_or_init(|| {
                let mut map = FxHashMap::default();
                map.reserve(self.rows.len());
                for (i, r) in self.rows.iter().enumerate() {
                    if let Some(id) = row_text(r, "id") {
                        map.insert(id.to_string(), i);
                    }
                }
                map
            })
            .get(id)
            .copied()
    }
}

impl std::fmt::Debug for DiskColLazy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiskColLazy")
            .field("row_count", &self.row_count)
            .field("materialized", &self.materialized.get().is_some())
            .finish()
    }
}

pub(crate) struct StoreDiskTier {
    pub engine: Arc<crate::disk::DiskEngine>,
    pub tables: BTreeMap<String, DiskColLazy>,
    pub native_disk: bool,
    pub writer_lock: Option<Arc<std::fs::File>>,
    /// Sticky lazy-materialization failure. Legacy row-slice accessors cannot return
    /// `Result`, so query boundaries must check this instead of accepting empty rows.
    pub read_error: OnceLock<Error>,
}

impl StoreDiskTier {
    #[inline]
    pub(crate) fn engine_mut(&mut self) -> &mut crate::disk::DiskEngine {
        if Arc::strong_count(&self.engine) != 1 {
            self.engine = Arc::new(self.engine.fork_for_writer());
        }
        Arc::get_mut(&mut self.engine).expect("unique DiskEngine Arc")
    }
}

impl std::fmt::Debug for StoreDiskTier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreDiskTier")
            .field("tables", &self.tables.keys().collect::<Vec<_>>())
            .field("native_disk", &self.native_disk)
            .finish()
    }
}

/// Lazy FTS descriptor for cold collections: defers `fts/<name>.bin` deserialization
/// (and corrupt-file fallback rebuilds) until the first lexical or hybrid query, so
/// cold opens and cold point mutations that never search pay zero FTS load or drop cost.
#[derive(Debug)]
pub(crate) struct ColdFtsDisk {
    pub(crate) dir: std::path::PathBuf,
    pub(crate) generation: u64,
    pub(crate) expected_rows: u64,
    pub(crate) fields: Vec<String>,
    pub(crate) index: OnceLock<Arc<crate::fts::FtsIndex>>,
}

impl Clone for ColdFtsDisk {
    fn clone(&self) -> Self {
        let index = match self.index.get() {
            Some(arc) => {
                let cell = OnceLock::new();
                let _ = cell.set(Arc::clone(arc));
                cell
            }
            None => OnceLock::new(),
        };
        Self {
            dir: self.dir.clone(),
            generation: self.generation,
            expected_rows: self.expected_rows,
            fields: self.fields.clone(),
            index,
        }
    }
}

impl ColdFtsDisk {
    pub(crate) fn get_or_init(
        &self,
        eng: Option<&crate::disk::DiskEngine>,
        collection: &str,
    ) -> Arc<crate::fts::FtsIndex> {
        Arc::clone(self.index.get_or_init(|| {
            if let Ok((generation, file_rows, idx)) = crate::fts::read_fts(&self.dir, collection)
                && generation == self.generation
                && file_rows == self.expected_rows
                && idx.fields == self.fields
            {
                return Arc::new(idx);
            }
            let mut proj: Vec<&str> = Vec::with_capacity(self.fields.len() + 1);
            proj.push("id");
            for f in &self.fields {
                if f != "id" {
                    proj.push(f.as_str());
                }
            }
            let mut rows = Vec::new();
            if let Some(eng) = eng {
                let _ = eng.scan_projected(collection, Some(&proj), |row| {
                    rows.push(row.clone());
                    Ok(true)
                });
            }
            Arc::new(crate::fts::FtsIndex::build(&rows, &self.fields))
        }))
    }
}

pub(crate) enum FtsRef<'a> {
    Borrowed(&'a crate::fts::FtsIndex),
    Owned(Arc<crate::fts::FtsIndex>),
}

impl std::ops::Deref for FtsRef<'_> {
    type Target = crate::fts::FtsIndex;

    #[inline]
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Borrowed(r) => r,
            Self::Owned(a) => a,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct DeferredDocWingUpdate {
    pub idx: usize,
    pub prev_wing: Cell,
    pub new_wing: Arc<str>,
    pub ts: Cell,
}

#[derive(Debug)]
pub struct Store {
    pub r#gen: u64,
    pub embed_id: String,
    pub next_id: u64,
    pub collections: rowmap::RowMap,
    pub edges: EdgeList,
    pub extra_collections: BTreeMap<String, ColSnap>,
    pub extra_rels: BTreeMap<String, RelSnap>,
    pub extra_indexes: BTreeMap<String, IndexSnap>,
    pub extra_filters: BTreeMap<String, String>,
    pub extra_owned: BTreeMap<String, Vec<(String, String)>>,
    pub extra_constraints: BTreeMap<String, crate::constraints::NamedConstraint>,
    pub indexes: BTreeMap<String, LiveIndex>,
    /// collection → FTS postings (fields with catalog `fts`).
    pub(crate) fts: BTreeMap<String, crate::fts::FtsIndex>,
    /// collection → HNSW vector index (f32 or SQ8)
    pub(crate) hnsw: BTreeMap<String, crate::embed::VectorIndex>,
    pub(crate) filtered_hnsw_enabled: bool,
    /// collection → id → row index (O(1) Get / IndexSeek fetch).
    pub(crate) by_id: BTreeMap<String, FxHashMap<Arc<str>, usize>>,
    /// docs uri → row index.
    pub(crate) docs_by_uri: FxHashMap<Arc<str>, usize>,
    /// facts (s,p,o) → row index — O(1) append idempotency.
    pub(crate) facts_by_spo: FxHashMap<FactKey, usize>,
    /// O(1) Copy-on-Write dynamic edge set and forward/reverse adjacency index.
    pub(crate) graph_adj: edges::GraphAdjIndex,
    /// Optional zero-copy memory-mapped cold CSR+CSC graph segment (`LGRF\x01`).
    pub(crate) cold_graph: Option<Arc<DiskGraphSegment>>,

    // Hot collection metadata — always accessed during scans
    /// Count of rows per collection for quick bounds checking
    pub(crate) col_counts: FxHashMap<String, usize>,

    /// Parallel Arc columns for docs — contains scans + projected materialize
    /// without cloning full `BTreeMap` rows. Organized SoA (struct-of-arrays) for cache locality.
    pub(crate) docs_id: Vec<Arc<str>>,
    pub(crate) docs_title: Vec<Arc<str>>,
    docs_title_packed: OnceLock<Arc<(Vec<u8>, bool)>>,
    pub(crate) docs_epoch: u64,
    docs_layer: DictColumn,
    pub(crate) docs_wing: DictColumn,
    last_doc_id_idx: std::sync::atomic::AtomicUsize,
    pub(crate) docs_moved_ids: smallvec::SmallVec<[(Arc<str>, usize); 16]>,
    pub(crate) docs_moved_idxs: smallvec::SmallVec<[(usize, usize); 16]>,
    pub(crate) retired_doc_ids: smallvec::SmallVec<[Arc<str>; 16]>,
    pub(crate) retired_arcs: smallvec::SmallVec<[Arc<str>; 16]>,
    pub(crate) fts_deferred_doc_swaps: smallvec::SmallVec<[(usize, usize, usize); 8]>,
    pub(crate) deferred_doc_wing_updates: smallvec::SmallVec<[DeferredDocWingUpdate; 8]>,
    pub(crate) retired_rows: smallvec::SmallVec<[Row; 2]>,
    pub(crate) retired_cells: smallvec::SmallVec<[Cell; 8]>,
    /// SoA for orders / users — FK join + OLAP project without per-row maps.
    pub(crate) orders_id: Vec<Arc<str>>,
    pub(crate) orders_user_id: Vec<Arc<str>>,
    pub(crate) orders_total: Vec<f64>,
    pub(crate) orders_total_tag: Vec<u8>,
    users_id: Vec<Arc<str>>,
    users_email: Vec<Arc<str>>,
    /// Columnar facts (append hot path). `collections["facts"]` may lag until
    /// [`Self::ensure_facts_rows`].
    facts_s: Vec<Arc<str>>,
    facts_p: Vec<Arc<str>>,
    facts_o: Vec<Arc<str>>,
    /// When true, columnar facts are ahead of `collections["facts"]`.
    pub(crate) facts_rows_stale: bool,
    /// Columnar mmap disk tier (`DiskEngine`) for out-of-core / cold collections.
    pub(crate) disk: Option<StoreDiskTier>,
    /// Lazy checkpointed FTS descriptors for cold collections not yet queried.
    pub(crate) cold_fts_disk: BTreeMap<String, ColdFtsDisk>,
    /// FTS index field definitions for cold tables whose in-memory `fts` entry
    /// was invalidated by a zero-promote overlay mutation (rebuilt lazily on checkpoint).
    pub(crate) dirty_fts_disk: BTreeMap<String, Vec<String>>,
    /// Stashed FTS state while a `Transaction` savepoint is open over a cold overlay.
    /// Number of edges when the overlay savepoint began: overlay inserts only append
    /// edges, so a rollback truncates back to this length.
    pub(crate) overlay_savepoint_edges: Option<(Vec<Edge>, Option<Arc<DiskGraphSegment>>)>,
    pub(crate) overlay_savepoint_fts: Option<(
        BTreeMap<String, crate::fts::FtsIndex>,
        BTreeMap<String, ColdFtsDisk>,
        BTreeMap<String, Vec<String>>,
    )>,
    /// Cluster keys declared this session (`collection -> column`). The disk tier is
    /// attached read-only between checkpoints, so they are applied to the manifest by the
    /// next checkpoint; they also outlive a collection being promoted and spilled again.
    pub(crate) disk_cluster_keys: BTreeMap<String, String>,
    /// Cold collections whose segments the next checkpoint should rewrite (compaction).
    pub(crate) disk_compact_requests: Vec<String>,
    /// Data directory path when opened from disk (used to lazily attach `DiskEngine` when
    /// replaying `Pack::RegisterSegment` before any snapshot listed cold collections).
    pub(crate) data_dir: Option<std::path::PathBuf>,
}

/// Compact collection key for zero-allocation `AppendMark` snapshots.
#[derive(Debug, Clone)]
enum AppendColKey {
    Inline(InlineStr),
    Heap(Arc<str>),
}

impl AppendColKey {
    #[inline]
    fn from_name(s: &str) -> Self {
        match InlineStr::try_new(s) {
            Some(inl) => Self::Inline(inl),
            None => Self::Heap(Arc::from(s)),
        }
    }

    #[inline]
    fn as_str(&self) -> &str {
        match self {
            Self::Inline(inl) => inl.as_str(),
            Self::Heap(arc) => arc.as_ref(),
        }
    }
}

/// Cheap undo for append-only packs (insert / append) — no full store clone.
#[derive(Debug, Clone)]
pub struct AppendMark {
    next_id: u64,
    col_lens: smallvec::SmallVec<[(AppendColKey, usize); 6]>,
    edge_len: usize,
    facts_len: usize,
}

#[inline]
fn default_docs_fts() -> &'static crate::fts::FtsIndex {
    static DEFAULT_DOCS_FTS: OnceLock<crate::fts::FtsIndex> = OnceLock::new();
    DEFAULT_DOCS_FTS
        .get_or_init(|| crate::fts::FtsIndex::empty(&["body".to_string(), "title".to_string()]))
}

#[inline]
fn is_default_docs_fts_fields(cdef: &crate::catalog::Collection) -> bool {
    let mut it = cdef
        .fields
        .iter()
        .filter(|(_, f)| f.fts)
        .map(|(n, _)| n.as_str());
    matches!(
        (it.next(), it.next(), it.next()),
        (Some("body"), Some("title"), None)
    )
}

impl Store {
    pub fn empty(embed_id: impl Into<String>) -> Self {
        static DEFAULT_EMPTY_COLLECTIONS: OnceLock<Arc<BTreeMap<String, Vec<Row>>>> =
            OnceLock::new();
        static DEFAULT_EMPTY_COUNTS: OnceLock<FxHashMap<String, usize>> = OnceLock::new();

        let empty_cols = Arc::clone(DEFAULT_EMPTY_COLLECTIONS.get_or_init(|| {
            let mut collections = BTreeMap::new();
            for name in ["docs", "users", "orders", "facts"] {
                collections.insert(name.into(), Vec::new());
            }
            Arc::new(collections)
        }));
        let col_counts = DEFAULT_EMPTY_COUNTS
            .get_or_init(|| {
                let mut m = FxHashMap::with_capacity_and_hasher(4, Default::default());
                m.insert("docs".to_string(), 0);
                m.insert("users".to_string(), 0);
                m.insert("orders".to_string(), 0);
                m.insert("facts".to_string(), 0);
                m
            })
            .clone();

        let edges = EdgeList::new();
        let init_graph_epoch = edges.epoch();
        Self {
            r#gen: 0,
            embed_id: embed_id.into(),
            next_id: 1,
            collections: rowmap::RowMap::from_arc(empty_cols),
            edges,
            extra_collections: BTreeMap::new(),
            extra_rels: BTreeMap::new(),
            extra_indexes: BTreeMap::new(),
            extra_filters: BTreeMap::new(),
            extra_owned: BTreeMap::new(),
            extra_constraints: BTreeMap::new(),
            indexes: BTreeMap::new(),
            fts: BTreeMap::new(),
            hnsw: BTreeMap::new(),
            filtered_hnsw_enabled: false,
            by_id: BTreeMap::new(),
            docs_by_uri: FxHashMap::default(),
            facts_by_spo: FxHashMap::default(),
            graph_adj: edges::GraphAdjIndex::empty_at(init_graph_epoch),
            cold_graph: None,
            col_counts,
            docs_id: Vec::new(),
            docs_title: Vec::new(),
            docs_title_packed: OnceLock::new(),
            docs_epoch: next_docs_epoch(),
            docs_layer: DictColumn::new(),
            docs_wing: DictColumn::new(),
            last_doc_id_idx: std::sync::atomic::AtomicUsize::new(usize::MAX),
            docs_moved_ids: smallvec::SmallVec::new(),
            docs_moved_idxs: smallvec::SmallVec::new(),
            retired_doc_ids: smallvec::SmallVec::new(),
            retired_arcs: smallvec::SmallVec::new(),
            fts_deferred_doc_swaps: smallvec::SmallVec::new(),
            deferred_doc_wing_updates: smallvec::SmallVec::new(),
            retired_rows: smallvec::SmallVec::new(),
            retired_cells: smallvec::SmallVec::new(),
            orders_id: Vec::new(),
            orders_user_id: Vec::new(),
            orders_total: Vec::new(),
            orders_total_tag: Vec::new(),
            users_id: Vec::new(),
            users_email: Vec::new(),
            facts_s: Vec::new(),
            facts_p: Vec::new(),
            facts_o: Vec::new(),
            facts_rows_stale: false,
            disk: None,
            cold_fts_disk: BTreeMap::new(),
            dirty_fts_disk: BTreeMap::new(),
            overlay_savepoint_fts: None,
            overlay_savepoint_edges: None,
            disk_cluster_keys: BTreeMap::new(),
            disk_compact_requests: Vec::new(),
            data_dir: None,
        }
    }

    #[inline]
    pub fn is_disk_backed(&self, name: &str) -> bool {
        self.disk
            .as_ref()
            .is_some_and(|d| d.tables.contains_key(name))
    }

    /// An already validated pack (WAL replay, follower apply, executor after its own checks)
    /// can be applied to the disk overlay whenever nothing tracks in-memory row positions.
    /// Scalar `LiveIndex`es of a disk-backed collection are empty placeholders, so they need
    /// no maintenance; an HNSW graph does.
    #[inline]
    pub fn can_apply_disk_overlay(&self, collection: &str) -> bool {
        self.is_disk_backed(collection) && !self.hnsw_tracks_rows(collection)
    }

    /// True when the HNSW graph of `collection` holds in-memory row positions that DML
    /// would have to maintain. A graph declared over a disk-backed collection is empty
    /// (vector search scans the rows instead), so it does not stand in the way of
    /// overlay writes.
    fn hnsw_tracks_rows(&self, collection: &str) -> bool {
        self.hnsw.get(collection).is_some_and(|h| !h.is_empty())
    }

    /// True when assigning `field` in an `update` needs the in-memory index: a column of a
    /// unique index whose definition cannot be checked against the disk engine (see
    /// [`Self::disk_unique_keys`]).
    pub(crate) fn unique_key_needs_memory(&self, collection: &str, field: &str) -> bool {
        // `id` is checked against the engine's primary index (see `cold_check_id_change`).
        field != "id"
            && self.field_in_unique_index(collection, field)
            && self.disk_unique_keys(collection).is_none()
    }

    /// Unique constraints of `collection` other than the primary key, including composite
    /// and partial indexes, plus `docs.uri` (unique by contract, with or without an index
    /// declared on it). `None` when a partial predicate cannot be reconstructed.
    pub(crate) fn disk_unique_keys(&self, collection: &str) -> Option<Vec<DiskUniqueKey>> {
        let mut out: Vec<DiskUniqueKey> = Vec::new();
        let mut add = |fields: &[String], pred: Option<crate::ast::Pred>, null_distinct: bool| {
            if fields.len() == 1 && fields[0] == "id" && pred.is_none() {
                return;
            }
            let label = pred.as_ref().map(|p| p.to_string());
            if let Some(existing) = out.iter_mut().find(|k| {
                k.fields == fields && k.pred.as_ref().map(|p| p.to_string()) == label
            }) {
                if !null_distinct {
                    existing.null_distinct = false;
                }
            } else {
                out.push(DiskUniqueKey {
                    fields: fields.to_vec(),
                    pred,
                    null_distinct,
                });
            }
        };
        for li in self.indexes.values() {
            if li.def.collection == collection && li.def.unique {
                add(&li.def.fields, li.def.pred.clone(), false);
            }
        }
        for ix in self.extra_indexes.values() {
            if ix.collection == collection && ix.unique {
                let pred = match &ix.pred_src {
                    Some(src) => Some(crate::parse::parse_pred_src(src).ok()?),
                    None => None,
                };
                add(&ix.fields, pred, false);
            }
        }
        if collection == "docs" {
            add(&["uri".to_string()], None, true);
        }
        Some(out)
    }

    /// Unique constraints that an `update` assigning `fields` can violate: its key, or the
    /// predicate of a partial index, mentions one of them.
    pub(crate) fn unique_keys_assigned<'a>(
        &self,
        collection: &str,
        fields: impl Iterator<Item = &'a str>,
    ) -> Vec<DiskUniqueKey> {
        let assigned: Vec<&str> = fields.collect();
        let mut keys = self.disk_unique_keys(collection).unwrap_or_default();
        keys.retain(|k| {
            k.fields.iter().any(|f| assigned.contains(&f.as_str()))
                || k.pred.as_ref().is_some_and(|p| {
                    let mut used = Vec::new();
                    p.walk_fields(&mut used);
                    used.iter()
                        .any(|f| f.leaf().is_some_and(|leaf| assigned.contains(&leaf)))
                })
        });
        keys
    }

    /// True when a live row of the disk-backed `collection`, other than `exclude_id`, is
    /// indexed by `key` under the same key values as `row`.
    pub(crate) fn disk_unique_conflict(
        &self,
        collection: &str,
        key: &DiskUniqueKey,
        row: &Row,
        exclude_id: Option<&str>,
        now: i64,
    ) -> bool {
        use crate::ast::{CmpOp, Field, Pred, Value};
        let Some(eng) = self.disk_engine_read() else {
            return false;
        };
        // Common case, a single text key: one index lookup.
        if let ([field], None, None) = (key.fields.as_slice(), &key.pred, exclude_id)
            && let Some(text) = row.get(field).and_then(Cell::text)
        {
            return eng
                .count_by_eq(collection, field, &Cell::from_text(text))
                .is_ok_and(|n| n > 0);
        }
        // When a key column is NaN or absent/null on a float-capable column, both `Null`
        // and `NaN` map to the same `'0'` null key part in `IndexKey`; scan only the key
        // columns (+ predicate columns) to compare `indexed_text` directly without
        // materializing the cold collection.
        let has_nan_or_null_part = key.fields.iter().any(|f| match row.get(f) {
            None | Some(Cell::Null) => true,
            Some(Cell::Float(x)) => x.is_nan(),
            _ => false,
        });
        if has_nan_or_null_part
            && key.fields.iter().any(|f| {
                matches!(row.get(f), Some(Cell::Float(x)) if x.is_nan())
                    || eng.manifest.tables.get(collection).is_some_and(|sch| {
                        sch.columns.iter().any(|c| {
                            c.name == *f && matches!(c.kind, crate::disk::DiskColKind::Float64)
                        })
                    })
            })
        {
            let Some(want) = key.indexed_text(row, now) else {
                return false;
            };
            let mut proj: Vec<&str> = vec!["id"];
            for f in &key.fields {
                if !proj.contains(&f.as_str()) {
                    proj.push(f.as_str());
                }
            }
            if let Some(ref p) = key.pred {
                let mut used = Vec::new();
                p.walk_fields(&mut used);
                // If partial predicate uses nested dotted paths, project all columns.
                if used.iter().any(|uf| uf.leaf().is_none()) {
                    return eng
                        .query_filter(collection, Some(p), None, None, now)
                        .is_ok_and(|rows| {
                            rows.iter().any(|cand| {
                                (exclude_id.is_none()
                                    || cand.get("id").and_then(Cell::text) != exclude_id)
                                    && key.indexed_text(cand, now).as_deref()
                                        == Some(want.as_str())
                            })
                        });
                }
                for uf in &used {
                    if let Some(leaf) = uf.leaf()
                        && !proj.contains(&leaf)
                    {
                        proj.push(leaf);
                    }
                }
                return eng
                    .query_filter(collection, Some(p), None, Some(&proj), now)
                    .is_ok_and(|rows| {
                        rows.iter().any(|cand| {
                            (exclude_id.is_none()
                                || cand.get("id").and_then(Cell::text) != exclude_id)
                                && key.indexed_text(cand, now).as_deref() == Some(want.as_str())
                        })
                    });
            }
            let mut hit = false;
            let _ = eng.scan_projected(collection, Some(&proj), |cand| {
                if (exclude_id.is_none() || cand.get("id").and_then(Cell::text) != exclude_id)
                    && key.indexed_text(cand, now).as_deref() == Some(want.as_str())
                {
                    hit = true;
                }
                Ok(!hit)
            });
            return hit;
        }
        let mut pred: Option<Pred> = key.pred.clone();
        let and = |term: Pred, pred: &mut Option<Pred>| {
            *pred = Some(match pred.take() {
                Some(rest) => Pred::And(Box::new(term), Box::new(rest)),
                None => term,
            });
        };
        let cmp = |field: &str, op: CmpOp, value: Value| Pred::Cmp {
            field: Field::name(field),
            op,
            value,
        };
        for field in key.fields.iter().rev() {
            match row.get(field).unwrap_or(&Cell::Null) {
                // A number is matched as the range `[x, x]`: comparisons are numeric
                // across integer and float storage, while an equality lookup goes through
                // the type-strict index key and would miss a stored `5.0` for `5`.
                Cell::Int(n) => {
                    and(cmp(field, CmpOp::Le, Value::Int(*n)), &mut pred);
                    and(cmp(field, CmpOp::Ge, Value::Int(*n)), &mut pred);
                }
                Cell::Float(x) if !x.is_nan() => {
                    and(cmp(field, CmpOp::Le, Value::Float(*x)), &mut pred);
                    and(cmp(field, CmpOp::Ge, Value::Float(*x)), &mut pred);
                }
                Cell::Bool(b) => and(cmp(field, CmpOp::Eq, Value::Bool(*b)), &mut pred),
                Cell::Time(t) => and(cmp(field, CmpOp::Eq, Value::Timestamp(*t)), &mut pred),
                // No value: conflicts with another row that has none either.
                Cell::Null => and(
                    Pred::IsNull {
                        field: Field::name(field),
                        negated: false,
                    },
                    &mut pred,
                ),
                Cell::Float(_) | Cell::Vec(_) => return false,
                text => match text.text() {
                    Some(t) => and(cmp(field, CmpOp::Eq, Value::String(Arc::from(t))), &mut pred),
                    None => return false,
                },
            }
        }
        let Some(pred) = pred else {
            return false;
        };
        // Two hits are enough to see a row other than the excluded one.
        eng.query_filter(collection, Some(&pred), Some(2), Some(&["id"]), now)
            .is_ok_and(|rows| {
                rows.iter()
                    .any(|r| r.get("id").and_then(Cell::text) != exclude_id || exclude_id.is_none())
            })
    }

    /// True when `field` takes part in a unique index of `collection`.
    pub(crate) fn field_in_unique_index(&self, collection: &str, field: &str) -> bool {
        self.extra_indexes.values().any(|ix| {
            ix.collection == collection && ix.unique && ix.fields.iter().any(|f| f == field)
        }) || self.indexes.values().any(|li| {
            li.def.collection == collection
                && li.def.unique
                && li.def.fields.iter().any(|f| f == field)
        })
    }

    /// Read-only access to the live [`crate::fts::FtsIndex`] for `collection`, if indexed (`LIN-0936`).
    #[inline]
    pub fn fts_index(&self, collection: &str) -> Option<&crate::fts::FtsIndex> {
        self.fts.get(collection)
    }

    /// Current allocated capacity (in rows) of the in-memory `collection` vector (`LIN-0260`).
    #[inline]
    pub fn collection_capacity(&self, collection: &str) -> usize {
        self.collections.get(collection).map_or(0, |c| c.capacity())
    }

    #[inline]
    pub fn can_mutate_disk_overlay(&self, collection: &str) -> bool {
        self.is_disk_backed(collection)
            && !self.hnsw_tracks_rows(collection)
            && !self
                .extra_indexes
                .values()
                .any(|ix| ix.collection == collection && ix.unique)
            && !self
                .indexes
                .values()
                .any(|li| li.def.collection == collection && li.def.unique)
    }

    /// First live row of a disk-backed collection with `field == key`, read through the
    /// engine (segments + overlay) without promoting the collection into memory.
    pub(crate) fn disk_point_row(&self, collection: &str, field: &str, key: &str) -> Option<Row> {
        let eng = self.disk_engine_read()?;
        if field == "id" {
            return eng.get_by_id(collection, key).ok().flatten();
        }
        let mut found = None;
        let _ = eng.for_each_by_eq_projected(
            collection,
            field,
            &Cell::from_text(key),
            None,
            |row| {
                found = Some(row.clone());
                Ok(false)
            },
        );
        found
    }

    pub(crate) fn disk_point_row_skipping(
        &self,
        collection: &str,
        field: &str,
        key: &str,
        skip: &[&str],
    ) -> Option<Row> {
        if !skip.is_empty()
            && field == "id"
            && let Some(eng) = self.disk_engine_read()
        {
            return eng.get_by_id_skipping(collection, key, skip).ok().flatten();
        }
        self.disk_point_row(collection, field, key)
    }

    pub fn disk_has_key(&self, collection: &str, field: &str, key: &str) -> bool {
        let Some(eng) = self.disk_engine_read() else {
            return false;
        };
        if field == "id" {
            return eng.exists_by_id(collection, key);
        }
        let want_fields = ["id"];
        let mut found = false;
        let _ = eng.for_each_by_eq_projected(
            collection,
            field,
            &Cell::from_text(key),
            Some(&want_fields),
            |_| {
                found = true;
                Ok(false)
            },
        );
        if found {
            return true;
        }
        false
    }

    #[allow(dead_code)]
    pub(crate) fn apply_disk_overlay_ops(&mut self, ops: &[crate::disk::DiskWalOp]) -> Result<(), Error> {
        self.apply_disk_overlay_ops_owned(ops.to_vec())
    }

    pub(crate) fn apply_disk_overlay_ops_owned(
        &mut self,
        ops: Vec<crate::disk::DiskWalOp>,
    ) -> Result<(), Error> {
        if ops.is_empty() {
            return Ok(());
        }
        let mut touched: smallvec::SmallVec<[String; 4]> = smallvec::SmallVec::new();
        for op in &ops {
            let t = match op {
                crate::disk::DiskWalOp::EnsureTable { schema } => &schema.name,
                crate::disk::DiskWalOp::EnsureIndex { table, .. }
                | crate::disk::DiskWalOp::UpsertBatch { table, .. }
                | crate::disk::DiskWalOp::DeleteIds { table, .. } => table,
            };
            if !touched.iter().any(|x| x == t) {
                touched.push(t.clone());
            }
        }
        let Some(d) = self.disk.as_mut() else {
            return Ok(());
        };
        for t in &touched {
            if let Some(lazy) = d.tables.get_mut(t) {
                lazy.materialized = OnceLock::new();
            }
            if let Some(cold) = self.cold_fts_disk.remove(t) {
                self.dirty_fts_disk.insert(t.clone(), cold.fields.clone());
                if let Some((_, saved_cold, _)) = self.overlay_savepoint_fts.as_mut() {
                    saved_cold.entry(t.clone()).or_insert(cold);
                }
            }
            if let Some(fts_idx) = self.fts.remove(t) {
                self.dirty_fts_disk.insert(t.clone(), fts_idx.fields.clone());
                if let Some((saved_fts, _, _)) = self.overlay_savepoint_fts.as_mut() {
                    saved_fts.entry(t.clone()).or_insert(fts_idx);
                }
            }
        }
        {
            let eng = d.engine_mut();
            for op in ops {
                eng.apply_mem_overlay_op(op);
            }
            let counts: smallvec::SmallVec<[(String, usize); 4]> = touched
                .iter()
                .map(|t| (t.clone(), eng.count_table(t)))
                .collect();
            for (t, nrows) in counts {
                if let Some(lazy) = d.tables.get_mut(&t) {
                    lazy.row_count = nrows;
                }
                self.col_counts.insert(t, nrows);
            }
        }
        Ok(())
    }

    pub(crate) fn begin_disk_overlay_savepoint(&mut self) {
        if self.overlay_savepoint_fts.is_none() {
            self.overlay_savepoint_fts = Some((
                BTreeMap::new(),
                BTreeMap::new(),
                self.dirty_fts_disk.clone(),
            ));
        }
        if self.overlay_savepoint_edges.is_none() {
            self.overlay_savepoint_edges =
                Some((self.edges.to_vec(), self.cold_graph.clone()));
        }
        if let Some(d) = self.disk.as_mut() {
            d.engine_mut().begin_mem_savepoint();
        }
    }

    pub(crate) fn commit_disk_overlay_savepoint(&mut self) {
        self.overlay_savepoint_fts = None;
        self.overlay_savepoint_edges = None;
        if let Some(d) = self.disk.as_mut() {
            d.engine_mut().discard_mem_savepoint();
        }
    }

    pub(crate) fn rollback_disk_overlay_savepoint(&mut self) {
        if let Some((saved_fts, saved_cold, saved_dirty)) = self.overlay_savepoint_fts.take() {
            for (k, v) in saved_fts {
                self.fts.insert(k, v);
            }
            for (k, v) in saved_cold {
                self.cold_fts_disk.insert(k, v);
            }
            self.dirty_fts_disk = saved_dirty;
        }
        if let Some((saved_edges, saved_cold)) = self.overlay_savepoint_edges.take() {
            self.restore_edges_snapshot(saved_edges, saved_cold);
        }
        let Some(d) = self.disk.as_mut() else {
            return;
        };
        d.engine_mut().rollback_savepoint();
        let eng_ref = &*d.engine;
        for (t, lazy) in d.tables.iter_mut() {
            lazy.materialized = OnceLock::new();
            let nrows = eng_ref.count_table(t);
            lazy.row_count = nrows;
            self.col_counts.insert(t.clone(), nrows);
        }
    }

    #[inline]
    pub fn is_native_disk(&self) -> bool {
        self.disk
            .as_ref()
            .is_some_and(|d| d.native_disk && d.writer_lock.is_some())
    }

    #[inline]
    pub(crate) fn disk_engine_read(&self) -> Option<&crate::disk::DiskEngine> {
        self.disk.as_ref().map(|d| &*d.engine)
    }

    /// Declare (or clear) the column that the disk tier keeps `collection` ordered by.
    /// Applies to segments written from now on; existing ones are reordered by compaction.
    pub fn set_disk_cluster_key(&mut self, collection: &str, field: Option<&str>) -> Result<(), Error> {
        if !self.is_disk_backed(collection) {
            return Err(Error::runtime(format!(
                "cluster key: {collection} is not in the disk tier"
            )));
        }
        let Some(d) = self.disk.as_mut() else {
            return Err(Error::runtime("cluster key needs a disk tier (open with cold: true)"));
        };
        let eng = d.engine_mut();
        if eng.is_read_only() {
            // Cold tier: the attached engine is a read-only view. Record the key in memory
            // (so compaction-free readers see it) and let the next checkpoint persist it.
            eng.set_cluster_key_in_memory(collection, field)?;
        } else {
            eng.set_cluster_key(collection, field)?;
        }
        match field {
            Some(f) => self.disk_cluster_keys.insert(collection.to_string(), f.to_string()),
            None => self.disk_cluster_keys.insert(collection.to_string(), String::new()),
        };
        Ok(())
    }

    /// Cluster key of a disk-backed collection, if one is declared.
    pub fn disk_cluster_key(&self, collection: &str) -> Option<String> {
        if let Some(k) = self.disk_cluster_keys.get(collection) {
            return (!k.is_empty()).then(|| k.clone());
        }
        self.disk_engine_read()?
            .manifest
            .tables
            .get(collection)?
            .cluster_by
            .clone()
    }

    /// Promote a disk-backed collection into `collections` (`Vec<Row>`) with full row maps & secondary indexes,
    /// keeping the disk table untouched if scanning fails.
    pub fn try_promote_disk_col(&mut self, name: &str) -> Result<bool, Error> {
        let maybe_loaded: Option<(usize, Vec<Row>)> = if let Some(d) = self.disk.as_mut()
            && let Some(lazy) = d.tables.get_mut(name)
        {
            let rc = lazy.row_count;
            if let Some(existing) = std::mem::take(&mut lazy.materialized).into_inner() {
                Some((rc, existing.rows))
            } else {
                let mut out = Vec::with_capacity(rc);
                if let Err(error) = d.engine.scan_projected(name, None, |r| {
                    out.push(r.clone());
                    Ok(true)
                }) {
                    let _ = d.read_error.set(error.clone());
                    return Err(error);
                }
                Some((rc, out))
            }
        } else {
            None
        };
        let Some((_row_count, maybe_rows)) = maybe_loaded else {
            return Ok(false);
        };
        if let Some(d) = self.disk.as_mut() {
            d.tables.remove(name);
        }
        self.col_counts.insert(name.to_string(), maybe_rows.len());
        self.collections.insert(name.to_string(), maybe_rows);
        self.rebuild_row_maps_collection(name);
        self.rebuild_indexes_collection(name);
        // A vector index declared while the rows were on disk is empty: index the rows
        // now, or later inserts would leave a graph that knows only the new rows.
        match self.hnsw.get(name) {
            Some(crate::embed::VectorIndex::Sq8(_)) => self.build_hnsw_sq8(name, 16, 64),
            Some(_) => self.build_hnsw(name, 16, 64),
            None => {}
        }
        if let Some(cold) = self.cold_fts_disk.remove(name) {
            self.dirty_fts_disk.remove(name);
            let idx = if let Some(arc) = cold.index.into_inner() {
                Arc::try_unwrap(arc).unwrap_or_else(|a| (*a).clone())
            } else {
                match crate::fts::read_fts(&cold.dir, name) {
                    Ok((generation, file_rows, idx))
                        if generation == cold.generation
                            && file_rows == cold.expected_rows
                            && idx.fields == cold.fields =>
                    {
                        idx
                    }
                    _ => {
                        let rows = self.collection(name);
                        crate::fts::FtsIndex::build(rows, &cold.fields)
                    }
                }
            };
            self.fts.insert(name.to_string(), idx);
        } else if let Some(fields) = self.dirty_fts_disk.remove(name) {
            let rows = self.collection(name);
            self.fts
                .insert(name.to_string(), crate::fts::FtsIndex::build(rows, &fields));
        }
        Ok(true)
    }

    /// Promote a disk-backed collection into `collections` (`Vec<Row>`) with full row maps & secondary indexes.
    pub fn promote_disk_col(&mut self, name: &str) {
        let _ = self.try_promote_disk_col(name);
    }

    #[inline]
    pub fn promote_cold(&mut self, name: &str) {
        self.promote_disk_col(name);
    }

    /// Deep-copy the memory image (no durable handle). Used for read snapshots.
    pub fn clone_mem(&mut self) -> Self {
        self.flush_fts_deferred_docs();
        self.ensure_facts_rows();
        let disk_snap = self.disk.as_ref().map(|d| {
            let eng_snap = if !d.native_disk && d.engine.can_share_snapshot_arc() {
                Arc::clone(&d.engine)
            } else {
                Arc::new(d.engine.snapshot_view())
            };
            let mut tables = BTreeMap::new();
            for (k, v) in &d.tables {
                tables.insert(
                    k.clone(),
                    DiskColLazy {
                        row_count: v.row_count,
                        materialized: OnceLock::new(),
                    },
                );
            }
            let read_error = OnceLock::new();
            if let Some(error) = d.read_error.get() {
                let _ = read_error.set(error.clone());
            }
            StoreDiskTier {
                engine: eng_snap,
                tables,
                native_disk: d.native_disk,
                writer_lock: None,
                read_error,
            }
        });
        let docs_title_packed = OnceLock::new();
        if let Some(val) = self.docs_title_packed.get() {
            let _ = docs_title_packed.set(Arc::clone(val));
        }
        Self {
            r#gen: self.r#gen,
            embed_id: self.embed_id.clone(),
            next_id: self.next_id,
            collections: self.collections.clone(),
            edges: self.edges.clone(),
            extra_collections: self.extra_collections.clone(),
            extra_rels: self.extra_rels.clone(),
            extra_indexes: self.extra_indexes.clone(),
            extra_filters: self.extra_filters.clone(),
            extra_owned: self.extra_owned.clone(),
            extra_constraints: self.extra_constraints.clone(),
            indexes: self
                .indexes
                .iter()
                .map(|(k, v)| (k.clone(), v.clone_for_read()))
                .collect(),
            fts: self.fts.clone(),
            hnsw: self.hnsw.clone(),
            filtered_hnsw_enabled: self.filtered_hnsw_enabled,
            by_id: self.by_id.clone(),
            docs_by_uri: self.docs_by_uri.clone(),
            facts_by_spo: self.facts_by_spo.clone(),
            graph_adj: self.graph_adj.clone(),
            cold_graph: self.cold_graph.clone(),
            col_counts: self.col_counts.clone(),
            docs_id: self.docs_id.clone(),
            docs_title: self.docs_title.clone(),
            docs_title_packed,
            docs_epoch: self.docs_epoch,
            docs_layer: self.docs_layer.clone(),
            docs_wing: self.docs_wing.clone(),
            last_doc_id_idx: std::sync::atomic::AtomicUsize::new(
                self.last_doc_id_idx
                    .load(std::sync::atomic::Ordering::Relaxed),
            ),
            docs_moved_ids: self.docs_moved_ids.clone(),
            docs_moved_idxs: self.docs_moved_idxs.clone(),
            retired_doc_ids: self.retired_doc_ids.clone(),
            retired_arcs: smallvec::SmallVec::new(),
            fts_deferred_doc_swaps: smallvec::SmallVec::new(),
            deferred_doc_wing_updates: smallvec::SmallVec::new(),
            retired_rows: smallvec::SmallVec::new(),
            retired_cells: smallvec::SmallVec::new(),
            orders_id: self.orders_id.clone(),
            orders_user_id: self.orders_user_id.clone(),
            orders_total: self.orders_total.clone(),
            orders_total_tag: self.orders_total_tag.clone(),
            users_id: self.users_id.clone(),
            users_email: self.users_email.clone(),
            facts_s: self.facts_s.clone(),
            facts_p: self.facts_p.clone(),
            facts_o: self.facts_o.clone(),
            facts_rows_stale: false,
            disk: disk_snap,
            cold_fts_disk: self.cold_fts_disk.clone(),
            dirty_fts_disk: self.dirty_fts_disk.clone(),
            overlay_savepoint_fts: None,
            overlay_savepoint_edges: None,
            disk_cluster_keys: BTreeMap::new(),
            disk_compact_requests: Vec::new(),
            data_dir: self.data_dir.clone(),
        }
    }

    fn invalidate_disk_table_caches(&mut self, collection: &str) {
        if let Some(d) = self.disk.as_mut()
            && let Some(lazy) = d.tables.get_mut(collection)
        {
            lazy.materialized = OnceLock::new();
        }
        if let Some(cold) = self.cold_fts_disk.remove(collection) {
            self.dirty_fts_disk
                .insert(collection.to_string(), cold.fields.clone());
            if let Some((_, saved_cold, _)) = self.overlay_savepoint_fts.as_mut() {
                saved_cold.entry(collection.to_string()).or_insert(cold);
            }
        }
        if let Some(fts_idx) = self.fts.remove(collection) {
            self.dirty_fts_disk
                .insert(collection.to_string(), fts_idx.fields.clone());
            if let Some((saved_fts, _, _)) = self.overlay_savepoint_fts.as_mut() {
                saved_fts.entry(collection.to_string()).or_insert(fts_idx);
            }
        }
    }

    fn apply_disk_upsert_rows(
        &mut self,
        collection: &str,
        rows: Vec<Row>,
        write_disk_wal: bool,
    ) {
        if rows.is_empty() {
            return;
        }
        self.invalidate_disk_table_caches(collection);
        let has_savepoint = self.overlay_savepoint_fts.is_some();
        let Some(d) = self.disk.as_mut() else {
            return;
        };
        let use_wal = write_disk_wal && d.native_disk && d.writer_lock.is_some() && !has_savepoint;
        let nrows = {
            let eng = d.engine_mut();
            if use_wal && !eng.is_read_only() {
                let _ = eng.upsert_rows_mem_and_wal(collection, rows);
            } else {
                let _ = eng.upsert_rows_mem_only(collection, rows);
            }
            eng.count_table(collection)
        };
        if let Some(lazy) = d.tables.get_mut(collection) {
            lazy.row_count = nrows;
        }
        self.col_counts.insert(collection.to_string(), nrows);
    }

    fn apply_disk_delete_rows(
        &mut self,
        collection: &str,
        rows: &[Row],
        write_disk_wal: bool,
    ) {
        if rows.is_empty() {
            return;
        }
        let has_savepoint = self.overlay_savepoint_fts.is_some();
        let use_wal = self
            .disk
            .as_ref()
            .is_some_and(|d| write_disk_wal && d.native_disk && d.writer_lock.is_some() && !has_savepoint);
        if !use_wal
            && rows.len() == 1
            && let Some(id) = rows[0].get("id").and_then(Cell::text)
        {
            self.invalidate_disk_table_caches(collection);
            let Some(d) = self.disk.as_mut() else {
                return;
            };
            let nrows = {
                let eng = d.engine_mut();
                let _ = eng.delete_id_mem_only(collection, id);
                eng.count_table(collection)
            };
            if let Some(lazy) = d.tables.get_mut(collection) {
                lazy.row_count = nrows;
            }
            self.col_counts.insert(collection.to_string(), nrows);
            return;
        }
        let ids: Vec<String> = rows
            .iter()
            .filter_map(|r| r.get("id").and_then(Cell::text).map(str::to_string))
            .collect();
        if ids.is_empty() {
            return;
        }
        self.invalidate_disk_table_caches(collection);
        let Some(d) = self.disk.as_mut() else {
            return;
        };
        let nrows = {
            let eng = d.engine_mut();
            if use_wal && !eng.is_read_only() {
                let _ = eng.delete_by_ids_mem_and_wal(collection, &ids);
            } else {
                let _ = eng.delete_by_ids_mem_only(collection, &ids);
            }
            eng.count_table(collection)
        };
        if let Some(lazy) = d.tables.get_mut(collection) {
            lazy.row_count = nrows;
        }
        self.col_counts.insert(collection.to_string(), nrows);
    }

    pub fn apply_pack(&mut self, pack: &Pack) {
        let _ = self.try_apply_pack_inner(pack, true);
    }

    pub fn apply_pack_mem_only(&mut self, pack: &Pack) {
        let _ = self.try_apply_pack_inner(pack, false);
    }

    pub(crate) fn try_apply_pack_mem_only(&mut self, pack: &Pack) -> Result<(), Error> {
        self.try_apply_pack_inner(pack, false)
    }

    fn try_apply_pack_inner(&mut self, pack: &Pack, write_disk_wal: bool) -> Result<(), Error> {
        match pack {
            Pack::Insert {
                collection,
                row,
                edges,
            } => {
                if self.can_apply_disk_overlay(collection) {
                    self.apply_disk_upsert_rows(collection, vec![row.clone()], write_disk_wal);
                    for e in edges {
                        let _ = self.append_edge_parts(&e.rel, &e.from, &e.to);
                    }
                    return Ok(());
                }
                let emb = row.get_str("embedding").and_then(|c| match c {
                    Cell::Vec(v) => Some(Arc::clone(v)),
                    _ => None,
                });
                self.collection_mut(collection).push(row.clone());
                let idx = self.collection(collection).len() - 1;
                // Update cache-friendly count tracking
                self.update_col_count(collection, 1);

                self.row_maps_register_row(collection, idx, row);
                let _ = self.index_insert_row(collection, idx, row);
                self.fts_insert_row(collection, idx, row);
                if let Some(v) = emb
                    && let Some(hnsw) = self.hnsw.get_mut(collection)
                {
                    hnsw.insert(idx, v);
                }
                for e in edges {
                    let _ = self.append_edge_parts(&e.rel, &e.from, &e.to);
                }
            }
            Pack::InsertBulk {
                collection,
                rows,
                edges,
            } => {
                if self.can_apply_disk_overlay(collection) {
                    self.apply_disk_upsert_rows(collection, rows.clone(), write_disk_wal);
                    for e in edges {
                        let _ = self.append_edge_parts(&e.rel, &e.from, &e.to);
                    }
                    return Ok(());
                }
                let start = self.collection(collection).len();
                let n = rows.len();
                self.collection_mut(collection).reserve(rows.len());
                self.row_maps_reserve(collection, rows.len());
                let _ = self.index_insert_slab(collection, start, rows);
                self.fts_insert_slab(collection, start, rows);
                self.hnsw_insert_slab(collection, start, rows);
                self.row_maps_register_slab(collection, start, rows);
                self.collection_mut(collection).extend(rows.iter().cloned());
                // Update cache-friendly count tracking
                self.update_col_count(collection, n as isize);
                for e in edges {
                    let _ = self.append_edge_parts(&e.rel, &e.from, &e.to);
                }
            }
            Pack::InsertCols {
                collection,
                fields,
                cols,
                n,
                edges,
            } => {
                if self.can_apply_disk_overlay(collection) {
                    if *n > 0 {
                        let rows = persist::cols_to_rows(fields, cols, *n as usize);
                        self.apply_disk_upsert_rows(collection, rows, write_disk_wal);
                    }
                    for e in edges {
                        let _ = self.append_edge_parts(&e.rel, &e.from, &e.to);
                    }
                    return Ok(());
                }
                let n = *n as usize;
                let rows = persist::cols_to_rows(fields, cols, n);
                let start = self.collection(collection).len();
                self.collection_mut(collection).reserve(rows.len());
                self.row_maps_reserve(collection, rows.len());
                let _ = self.index_insert_slab(collection, start, &rows);
                self.fts_insert_slab(collection, start, &rows);
                self.hnsw_insert_slab(collection, start, &rows);
                self.row_maps_register_slab(collection, start, &rows);
                self.collection_mut(collection).extend(rows);
                // Update cache-friendly count tracking
                self.update_col_count(collection, n as isize);
                for e in edges {
                    let _ = self.append_edge_parts(&e.rel, &e.from, &e.to);
                }
            }
            Pack::AppendFact { row } => {
                let _ = self.append_fact_row_no_ret(row);
            }
            Pack::AppendFactsBulk { s, p, o } => {
                let _ = self.append_facts_spo_bulk(s, p, o, false);
            }
            Pack::AppendEdge { rel, from, to } => {
                let _ = self.append_edge_parts(rel, from, to);
            }
            Pack::AppendEdgesBulk { rel, from, to } => {
                let n = rel.len().min(from.len()).min(to.len());
                self.edges.reserve(n);
                self.graph_adj.reserve(n);
                for i in 0..n {
                    let _ = self.append_edge_parts(&rel[i], &from[i], &to[i]);
                }
            }
            Pack::Update { collection, rows } => {
                if self.can_apply_disk_overlay(collection) {
                    self.apply_disk_upsert_rows(collection, rows.clone(), write_disk_wal);
                    return Ok(());
                }
                let mut new_rows = 0;
                for new in rows {
                    let idx = row_text(new, "id").and_then(|id| self.row_index(collection, id));
                    let new_emb = new.get_str("embedding").and_then(|c| match c {
                        Cell::Vec(v) => Some(Arc::clone(v)),
                        _ => None,
                    });
                    if let Some(i) = idx {
                        let before = std::mem::replace(
                            &mut self.collection_mut(collection)[i],
                            new.clone(),
                        );
                        let emb_changed =
                            before.get_str("embedding") != new.get_str("embedding");
                        self.row_maps_sync_updated(collection, i, &before, new);
                        let _ = self.index_update_row(collection, i, &before, new);
                        if collection == "docs" {
                            self.flush_fts_deferred_docs();
                        }
                        if let Some(fts) = self.fts.get_mut(collection) {
                            fts.sync_row(i, &before, new);
                        }
                        if emb_changed && let Some(hnsw) = self.hnsw.get_mut(collection) {
                            if let Some(v) = new_emb {
                                hnsw.insert(i, v);
                            } else {
                                hnsw.remove(i);
                            }
                        }
                        continue;
                    }
                    self.collection_mut(collection).push(new.clone());
                    let i = self.collection(collection).len() - 1;
                    new_rows += 1;
                    self.row_maps_register_row(collection, i, new);
                    let _ = self.index_insert_row(collection, i, new);
                    self.fts_insert_row(collection, i, new);
                    if let Some(v) = new_emb
                        && let Some(hnsw) = self.hnsw.get_mut(collection)
                    {
                        hnsw.insert(i, v);
                    }
                }
                // Update cache-friendly count tracking
                self.update_col_count(collection, new_rows as isize);
            }
            Pack::Reembed => {}
            Pack::RegisterSegment {
                collection,
                schema,
                meta,
            } => {
                self.apply_register_segment_pack(collection, schema.clone(), meta.clone())?;
            }
            Pack::Delete { collection, rows } => {
                if self.can_apply_disk_overlay(collection) {
                    self.apply_disk_delete_rows(collection, rows, write_disk_wal);
                    return Ok(());
                }
                let dead = self.dead_positions(collection, rows);
                self.delete_rows_at(collection, &dead);
            }
            Pack::DeleteEdge { rel, from, to } => {
                self.remove_edge(rel, from, to);
            }
            Pack::SchemaCol {
                name,
                append,
                fields,
            } => {
                self.extra_collections.insert(
                    name.clone(),
                    ColSnap {
                        name: name.clone(),
                        append_only: *append,
                        fields: fields.clone(),
                    },
                );
                self.collections.entry(name.clone()).or_default();
                self.col_counts.entry(name.clone()).or_insert(0);
            }
            Pack::SchemaRel {
                name,
                stub,
                reverse_of,
                from_col,
                to_col,
                fields,
            } => {
                self.extra_rels.insert(
                    name.clone(),
                    RelSnap {
                        name: name.clone(),
                        stub: *stub,
                        reverse_of: reverse_of.clone(),
                        from_col: from_col.clone(),
                        to_col: to_col.clone(),
                        fields: fields.clone(),
                    },
                );
            }
            Pack::SchemaIndex {
                collection,
                unique,
                fields,
                pred_src,
            } => {
                let snap = IndexSnap {
                    collection: collection.clone(),
                    unique: *unique,
                    fields: fields.clone(),
                    pred_src: pred_src.clone(),
                };
                let label = format!("{}[{}]", collection, fields.join(","));
                let def = index_def_of(&snap);
                self.extra_indexes.insert(label.clone(), snap);
                let mut live = LiveIndex::new(def);
                if !self.is_disk_backed(collection) {
                    for (i, row) in self.collection(collection).iter().enumerate() {
                        let _ = live.insert_at(i, row);
                    }
                }
                self.indexes.insert(label, live);
                if fields.iter().any(|f| f == "embedding") {
                    self.build_hnsw(collection, 16, 64);
                }
            }
            Pack::SchemaFilter {
                collection,
                pred_src,
            } => match pred_src {
                Some(src) => {
                    self.extra_filters.insert(collection.clone(), src.clone());
                }
                None => {
                    self.extra_filters.remove(collection);
                }
            },
            Pack::SchemaOwned { name, fields } => {
                self.extra_owned.insert(name.clone(), fields.clone());
            }
            Pack::Batch { packs } => {
                self.apply_pack_batch(packs, 0, write_disk_wal)?;
            }
            Pack::SchemaConstraint { constraint } => {
                self.extra_constraints
                    .insert(constraint.name.clone(), constraint.clone());
            }
            Pack::DropConstraint { name } => {
                self.extra_constraints.remove(name);
            }
        }
        Ok(())
    }

    fn apply_pack_batch(
        &mut self,
        packs: &[Pack],
        depth: usize,
        write_disk_wal: bool,
    ) -> Result<(), Error> {
        if depth > 64 {
            return Ok(());
        }
        for p in packs {
            if let Pack::Batch { packs: sub } = p {
                self.apply_pack_batch(sub, depth + 1, write_disk_wal)?;
            } else {
                self.try_apply_pack_inner(p, write_disk_wal)?;
            }
        }
        Ok(())
    }

    /// Snapshot memory state for rollback without promoting disk-backed collections;
    /// cold tables stay on disk behind an overlay savepoint.
    pub fn mem_backup(&mut self) -> MemBackup {
        self.flush_fts_deferred_docs();
        self.ensure_facts_rows();
        let disk_tables: Vec<String> = self
            .disk
            .as_ref()
            .map(|d| d.tables.keys().cloned().collect())
            .unwrap_or_default();
        let mut fts_cold = BTreeMap::new();
        for name in &disk_tables {
            if let Some(idx) = self.fts.get(name) {
                fts_cold.insert(name.clone(), idx.clone());
            }
        }
        let cold_fts_disk = self.cold_fts_disk.clone();
        let dirty_fts_disk = self.dirty_fts_disk.clone();
        let restore_overlay_fts = self.overlay_savepoint_fts.is_none();
        if !disk_tables.is_empty() {
            self.begin_disk_overlay_savepoint();
        }
        // Deletions bitmap is not persisted (snapshots are always compacted)
        MemBackup {
            r#gen: self.r#gen,
            embed_id: self.embed_id.clone(),
            next_id: self.next_id,
            collections: self.collections.share_arc(),
            edges: self.edges.clone(),
            cold_graph: self.cold_graph.clone(),
            extra_collections: self.extra_collections.clone(),
            extra_rels: self.extra_rels.clone(),
            extra_indexes: self.extra_indexes.clone(),
            extra_filters: self.extra_filters.clone(),
            extra_owned: self.extra_owned.clone(),
            extra_constraints: self.extra_constraints.clone(),
            hnsw: self.hnsw.clone(),
            disk_tables,
            fts_cold,
            cold_fts_disk,
            dirty_fts_disk,
            restore_overlay_fts,
        }
    }

    /// Snapshot full state for long-lived named memory pins by promoting disk tables into RAM
    /// so subsequent savepoints cannot interfere with the pin.
    pub fn mem_backup_pin(&mut self) -> MemBackup {
        self.flush_fts_deferred_docs();
        self.ensure_facts_rows();
        let disk_names: Vec<String> = self
            .disk
            .as_ref()
            .map(|d| d.tables.keys().cloned().collect())
            .unwrap_or_default();
        for name in disk_names {
            self.promote_disk_col(&name);
        }
        self.promote_cold_graph();
        self.promoted_mem_backup()
    }

    /// Strict variant for pins and migrations: refuse to capture a partial image after
    /// a cold segment read failure.
    pub fn try_mem_backup_pin(&mut self) -> Result<MemBackup, Error> {
        self.flush_fts_deferred_docs();
        self.ensure_facts_rows();
        self.check_cold_read_health()?;
        let disk_names: Vec<String> = self
            .disk
            .as_ref()
            .map(|d| d.tables.keys().cloned().collect())
            .unwrap_or_default();
        for name in disk_names {
            self.try_promote_disk_col(&name)?;
        }
        self.promote_cold_graph();
        Ok(self.promoted_mem_backup())
    }

    fn promoted_mem_backup(&self) -> MemBackup {
        MemBackup {
            r#gen: self.r#gen,
            embed_id: self.embed_id.clone(),
            next_id: self.next_id,
            collections: self.collections.share_arc(),
            edges: self.edges.clone(),
            cold_graph: self.cold_graph.clone(),
            extra_collections: self.extra_collections.clone(),
            extra_rels: self.extra_rels.clone(),
            extra_indexes: self.extra_indexes.clone(),
            extra_filters: self.extra_filters.clone(),
            extra_owned: self.extra_owned.clone(),
            extra_constraints: self.extra_constraints.clone(),
            hnsw: self.hnsw.clone(),
            disk_tables: Vec::new(),
            fts_cold: BTreeMap::new(),
            cold_fts_disk: BTreeMap::new(),
            dirty_fts_disk: BTreeMap::new(),
            restore_overlay_fts: false,
        }
    }

    pub fn mem_restore(&mut self, b: MemBackup) {
        self.r#gen = b.r#gen;
        self.embed_id = b.embed_id;
        self.next_id = b.next_id;
        self.collections = rowmap::RowMap::from_arc(b.collections);
        self.edges = b.edges;
        self.cold_graph = b.cold_graph;
        self.extra_collections = b.extra_collections;
        self.extra_rels = b.extra_rels;
        self.extra_indexes = b.extra_indexes;
        self.extra_filters = b.extra_filters;
        self.extra_owned = b.extra_owned;
        self.extra_constraints = b.extra_constraints;
        self.hnsw = b.hnsw;
        self.facts_rows_stale = false;
        if b.disk_tables.is_empty() {
            if let Some(d) = self.disk.as_mut() {
                d.tables.clear();
            }
            self.overlay_savepoint_fts = None;
            self.overlay_savepoint_edges = None;
        } else {
            self.rollback_disk_overlay_savepoint();
            if let Some(d) = self.disk.as_mut() {
                d.tables.clear();
                let eng = &*d.engine;
                for name in &b.disk_tables {
                    let nrows = eng.count_table(name);
                    d.tables.insert(
                        name.clone(),
                        DiskColLazy {
                            row_count: nrows,
                            materialized: OnceLock::new(),
                        },
                    );
                }
            }
            if b.restore_overlay_fts {
                for name in &b.disk_tables {
                    self.fts.remove(name);
                    self.cold_fts_disk.remove(name);
                }
                for (k, v) in b.fts_cold {
                    self.fts.insert(k, v);
                }
                for (k, v) in b.cold_fts_disk {
                    self.cold_fts_disk.insert(k, v);
                }
                self.dirty_fts_disk = b.dirty_fts_disk;
            }
        }
        self.rebuild_indexes();
        self.rebuild_row_maps();
        self.deferred_doc_wing_updates.clear();
        self.rebuild_all_fts_inplace();
        self.refresh_col_counts();
    }

    /// Mark lengths for append-only rollback (insert/append packs).
    pub fn append_mark(&self) -> AppendMark {
        let mut col_lens = smallvec::SmallVec::new();
        for (name, rows) in &self.collections {
            col_lens.push((AppendColKey::from_name(name), rows.len()));
        }
        AppendMark {
            next_id: self.next_id,
            col_lens,
            edge_len: self.edges.len(),
            facts_len: self.facts_s.len(),
        }
    }

    fn truncate_facts_to(&mut self, facts_len: usize) {
        if self.facts_s.len() > facts_len {
            for idx in (facts_len..self.facts_s.len()).rev() {
                let key = (
                    Arc::clone(&self.facts_s[idx]),
                    Arc::clone(&self.facts_p[idx]),
                    Arc::clone(&self.facts_o[idx]),
                );
                if self.facts_by_spo.get(&key) == Some(&idx) {
                    self.facts_by_spo.remove(&key);
                }
            }
            self.facts_s.truncate(facts_len);
            self.facts_p.truncate(facts_len);
            self.facts_o.truncate(facts_len);
            if !self.facts_rows_stale
                && let Some(f_rows) = self.collections.get_mut("facts")
            {
                f_rows.truncate(facts_len);
            }
            if let Some(c) = self.col_counts.get_mut("facts") {
                *c = facts_len;
            } else {
                self.col_counts.insert("facts".to_string(), facts_len);
            }
        } else if let Some(f_rows) = self.collections.get_mut("facts")
            && f_rows.len() > facts_len
        {
            f_rows.truncate(facts_len);
            if let Some(c) = self.col_counts.get_mut("facts") {
                *c = facts_len;
            } else {
                self.col_counts.insert("facts".to_string(), facts_len);
            }
        }
    }

    pub(crate) fn rollback_facts_append(&mut self, facts_len: usize) {
        self.truncate_facts_to(facts_len);
    }

    pub fn append_rollback(&mut self, mark: AppendMark) {
        self.next_id = mark.next_id;

        // 1. O(delta) edge rollback
        self.rollback_edges_to(mark.edge_len);

        // 2. O(delta) facts rollback
        self.truncate_facts_to(mark.facts_len);

        // 3. O(delta) collection row/index/map/FTS/HNSW rollback — collect only mutated collections
        let mut dirty: smallvec::SmallVec<[(AppendColKey, usize, usize); 2]> =
            smallvec::SmallVec::new();
        for (name, rows) in &self.collections {
            if name == "facts" {
                continue;
            }
            let cur_len = rows.len();
            if cur_len == 0 {
                continue;
            }
            let prev_len = mark
                .col_lens
                .iter()
                .find(|(n, _)| n.as_str() == name.as_str())
                .map(|(_, l)| *l)
                .unwrap_or(0);
            if cur_len > prev_len {
                dirty.push((AppendColKey::from_name(name), prev_len, cur_len));
            }
        }

        for (name_key, prev_len, cur_len) in dirty {
            let name = name_key.as_str();
            let delta = cur_len - prev_len;
            if name == "docs" {
                self.flush_fts_deferred_docs();
                self.invalidate_docs_cache();
                self.last_doc_id_idx
                    .store(usize::MAX, std::sync::atomic::Ordering::Relaxed);
            }
            let can_incremental = !(prev_len > 0 && delta > prev_len && cur_len > 1024)
                && match name {
                    "docs" => {
                        self.docs_id.len() == cur_len
                            && self.docs_moved_ids.is_empty()
                            && self.docs_moved_idxs.is_empty()
                    }
                    "orders" => self.orders_id.len() == cur_len,
                    "users" => self.users_id.len() == cur_len,
                    _ => true,
                };

            if can_incremental {
                let has_indexes = self.indexes.values().any(|i| i.def.collection == name);
                let has_fts = self.fts.contains_key(name);
                let has_hnsw = self.hnsw.contains_key(name);
                let is_docs = name == "docs";
                let soa_ids: Option<&[Arc<str>]> = match name {
                    "orders" => Some(&self.orders_id),
                    "users" => Some(&self.users_id),
                    "docs" => Some(&self.docs_id),
                    _ => None,
                };

                if !has_indexes
                    && !has_fts
                    && !has_hnsw
                    && !is_docs
                    && let Some(ids) = soa_ids
                {
                    if let Some(by_id) = self.by_id.get_mut(name) {
                        if prev_len == 0 {
                            by_id.clear();
                        } else {
                            for (offset, id_arc) in ids[prev_len..cur_len].iter().enumerate().rev()
                            {
                                let idx = prev_len + offset;
                                let id = id_arc.as_ref();
                                if !id.is_empty() && by_id.get(id) == Some(&idx) {
                                    by_id.remove(id);
                                }
                            }
                        }
                    }
                    if let Some(rows) = self.collections.get_mut(name) {
                        if name == "orders" && cur_len - prev_len <= 64 {
                            while rows.len() > prev_len {
                                if let Some(row) = rows.pop() {
                                    release_orders_row(row);
                                }
                            }
                        } else {
                            rows.truncate(prev_len);
                        }
                    }
                } else {
                    for idx in (prev_len..cur_len).rev() {
                        let Some(row) = self.collections.get_mut(name).and_then(|rows| rows.pop())
                        else {
                            break;
                        };
                        if let Some(id) = row_text(&row, "id")
                            && let Some(by_id) = self.by_id.get_mut(name)
                            && by_id.get(id) == Some(&idx)
                        {
                            by_id.remove(id);
                        }
                        if is_docs
                            && let Some(uri) = row_text(&row, "uri")
                            && self.docs_by_uri.get(uri) == Some(&idx)
                        {
                            self.docs_by_uri.remove(uri);
                        }
                        if has_indexes {
                            self.index_remove_row(name, idx, &row);
                        }
                        if has_fts && let Some(fts) = self.fts.get_mut(name) {
                            fts.remove_row(idx, &row);
                        }
                        if has_hnsw && let Some(hnsw) = self.hnsw.get_mut(name) {
                            hnsw.remove(idx);
                        }
                    }
                }

                match name {
                    "docs" => {
                        self.docs_id.truncate(prev_len);
                        self.docs_title.truncate(prev_len);
                        self.docs_layer.truncate(prev_len);
                        self.docs_wing.truncate(prev_len);
                        self.invalidate_docs_cache();
                    }
                    "orders" => {
                        self.orders_id.truncate(prev_len);
                        self.orders_user_id.truncate(prev_len);
                        self.orders_total.truncate(prev_len);
                        self.orders_total_tag.truncate(prev_len);
                    }
                    "users" => {
                        self.users_id.truncate(prev_len);
                        self.users_email.truncate(prev_len);
                    }
                    _ => {}
                }
                if let Some(c) = self.col_counts.get_mut(name) {
                    *c = prev_len;
                } else {
                    self.col_counts.insert(name.to_string(), prev_len);
                }
            } else {
                if let Some(rows) = self.collections.get_mut(name) {
                    rows.truncate(prev_len);
                }
                if let Some(c) = self.col_counts.get_mut(name) {
                    *c = prev_len;
                } else {
                    self.col_counts.insert(name.to_string(), prev_len);
                }
                self.rebuild_row_maps_collection(name);
                self.rebuild_indexes_collection(name);
                self.rebuild_fts_inplace(name);
                if let Some(hnsw) = self.hnsw.get_mut(name) {
                    for idx in (prev_len..cur_len).rev() {
                        hnsw.remove(idx);
                    }
                }
            }
        }
    }

    fn rebuild_all_fts_inplace(&mut self) {
        let names = self.fts.keys().cloned().collect::<Vec<_>>();
        for name in names {
            if self.is_disk_backed(&name) {
                continue;
            }
            self.rebuild_fts_inplace(&name);
        }
    }

    pub fn fixture(cat: &Catalog) -> Self {
        let mut s = Self::empty(cat.embed_id.clone());
        let now = now_ms();
        let overview = "e7c98d54-b4d6-4165-86e9-9b999e7ce9c3";
        let wal = "d-wal";
        let facts = "d-facts";

        s.collections.insert(
            "docs".into(),
            vec![
                doc_row(DocSeed {
                    id: overview,
                    uri: "wiki://rag-overview",
                    title: "RAG overview",
                    wing: "rag",
                    room: "wiki",
                    layer: "wiki",
                    body: "hybrid search and embedding identity",
                    snippet: "overview of rag",
                    ts: now - 86_400_000,
                }),
                doc_row(DocSeed {
                    id: wal,
                    uri: "raw://n/wal",
                    title: "write ahead wal",
                    wing: "rag",
                    room: "inbox",
                    layer: "raw",
                    body: "wal notes for the reducer",
                    snippet: "wal snippet",
                    ts: now - 7_200_000,
                }),
                doc_row(DocSeed {
                    id: facts,
                    uri: "wiki://lin-facts",
                    title: "Lin facts",
                    wing: "sys",
                    room: "meta",
                    layer: "wiki",
                    body: "catalog and facts",
                    snippet: "lin facts",
                    ts: now - 3 * 86_400_000,
                }),
            ],
        );
        s.collections.insert(
            "users".into(),
            vec![
                user_row("u1", "alice@lin.dev"),
                user_row("u2", "bob@lin.dev"),
            ],
        );
        s.collections.insert(
            "orders".into(),
            vec![
                order_row("o1", "u1", 150.0, now - 86_400_000),
                order_row("o2", "u2", 40.0, now - 2 * 86_400_000),
            ],
        );
        s.edges.push(Edge {
            rel: "wikilink".into(),
            from: wal.into(),
            to: overview.into(),
        });
        s.edges.push(Edge {
            rel: "tagged".into(),
            from: overview.into(),
            to: facts.into(),
        });
        s.next_id = 10;
        s.rebuild_row_maps();
        s.refresh_col_counts();
        s
    }

    pub fn alloc_id(&mut self) -> String {
        use std::fmt::Write as _;
        // "id-" plus up to 20 decimal digits of a u64: one allocation, exact capacity.
        let mut id = String::with_capacity(23);
        id.push_str("id-");
        let _ = write!(id, "{}", self.next_id);
        self.next_id = self.next_id.saturating_add(1);
        id
    }

    /// Release excess backing capacities across collections, mirrors, and lookup maps,
    /// returning approximate freed bytes (`D07`: `LIN-0260`).
    pub fn shrink_buffers_to_fit(&mut self) -> usize {
        if self.has_deferred_doc_ops() {
            self.flush_fts_deferred_docs();
        }
        let mut freed = 0usize;
        freed += (self.retired_rows.capacity().saturating_sub(0)) * std::mem::size_of::<Row>();
        self.retired_rows.clear();
        self.retired_rows.shrink_to_fit();
        freed += (self.retired_cells.capacity().saturating_sub(0)) * std::mem::size_of::<Cell>();
        self.retired_cells.clear();
        self.retired_cells.shrink_to_fit();
        freed +=
            (self.retired_arcs.capacity().saturating_sub(0)) * std::mem::size_of::<Arc<str>>();
        self.retired_arcs.clear();
        self.retired_arcs.shrink_to_fit();
        freed +=
            (self.retired_doc_ids.capacity().saturating_sub(0)) * std::mem::size_of::<Arc<str>>();
        self.retired_doc_ids.clear();
        self.retired_doc_ids.shrink_to_fit();

        for rows in self.collections.values_mut() {
            let excess = rows.capacity().saturating_sub(rows.len());
            freed = freed.saturating_add(excess * std::mem::size_of::<Row>());
            rows.shrink_to_fit();
        }

        #[inline]
        fn shrink_vec<T>(v: &mut Vec<T>) -> usize {
            let excess = v.capacity().saturating_sub(v.len());
            v.shrink_to_fit();
            excess * std::mem::size_of::<T>()
        }

        freed = freed.saturating_add(self.edges.shrink_to_fit());
        freed = freed.saturating_add(shrink_vec(&mut self.docs_id));
        freed = freed.saturating_add(shrink_vec(&mut self.docs_title));
        freed = freed.saturating_add(shrink_vec(&mut self.orders_id));
        freed = freed.saturating_add(shrink_vec(&mut self.orders_user_id));
        freed = freed.saturating_add(shrink_vec(&mut self.orders_total));
        freed = freed.saturating_add(shrink_vec(&mut self.orders_total_tag));
        freed = freed.saturating_add(shrink_vec(&mut self.users_id));
        freed = freed.saturating_add(shrink_vec(&mut self.users_email));
        freed = freed.saturating_add(shrink_vec(&mut self.facts_s));
        freed = freed.saturating_add(shrink_vec(&mut self.facts_p));
        freed = freed.saturating_add(shrink_vec(&mut self.facts_o));

        for m in self.by_id.values_mut() {
            let excess = m.capacity().saturating_sub(m.len());
            freed = freed.saturating_add(excess * std::mem::size_of::<(Arc<str>, usize)>());
            m.shrink_to_fit();
        }
        let uri_ex = self.docs_by_uri.capacity().saturating_sub(self.docs_by_uri.len());
        freed = freed.saturating_add(uri_ex * std::mem::size_of::<(Arc<str>, usize)>());
        self.docs_by_uri.shrink_to_fit();

        let spo_ex = self.facts_by_spo.capacity().saturating_sub(self.facts_by_spo.len());
        freed = freed.saturating_add(spo_ex * std::mem::size_of::<(FactKey, usize)>());
        self.facts_by_spo.shrink_to_fit();

        self.graph_adj.shrink_to_fit();
        freed
    }

    /// Facts row count (columnar or materialized).
    pub fn facts_len(&self) -> usize {
        self.facts_s
            .len()
            .max(self.collections.get("facts").map(|c| c.len()).unwrap_or(0))
    }

    /// Row count including columnar facts not yet materialized into `collections`.
    pub fn row_count(&self) -> usize {
        let mut n = 0usize;
        for (name, rows) in &self.collections {
            if name == "facts" && self.facts_rows_stale {
                n += self.facts_s.len();
            } else if rows.is_empty() {
                if let Some(d) = &self.disk
                    && let Some(c) = d.tables.get(name)
                {
                    n += c.row_count;
                }
            } else {
                n += rows.len();
            }
        }
        n
    }

    /// Materialize columnar facts into `collections["facts"]` (no-op if fresh).
    pub fn ensure_facts_rows(&mut self) {
        if !self.facts_rows_stale {
            return;
        }
        let n = self.facts_s.len();
        let shape = edges::facts_ops_shape();
        let facts = self.collections.entry("facts".into()).or_default();
        facts.clear();
        facts.reserve(n);
        for i in 0..n {
            facts.push(Row::from_parts(
                Arc::clone(shape),
                [
                    Cell::Text(Arc::clone(&self.facts_o[i])),
                    Cell::Text(Arc::clone(&self.facts_p[i])),
                    Cell::Text(Arc::clone(&self.facts_s[i])),
                ],
            ));
        }
        self.facts_rows_stale = false;
    }

    /// True when rows live in `collections` (not disk-only), so position-keyed
    /// journals can be replayed against it.
    pub fn has_collection(&self, name: &str) -> bool {
        self.collections.contains_key(name) && !self.is_disk_backed(name)
    }

    /// Rebuild the full-text index of a disk-backed collection that an overlay write
    /// dropped, from a scan of `id` and the indexed fields only (the rows are not
    /// materialized). Positions follow the engine's scan order, which is what the cold
    /// search paths map back to ids. No-op inside an overlay savepoint, whose rollback
    /// restores the index state itself.
    pub(crate) fn rebuild_dirty_disk_fts(&mut self, collection: &str) -> Result<(), Error> {
        if self.overlay_savepoint_fts.is_some() || !self.is_disk_backed(collection) {
            return Ok(());
        }
        let Some(fields) = self.dirty_fts_disk.get(collection).cloned() else {
            return Ok(());
        };
        let mut proj: Vec<&str> = Vec::with_capacity(fields.len() + 1);
        proj.push("id");
        proj.extend(fields.iter().map(String::as_str).filter(|f| *f != "id"));
        let mut rows = Vec::new();
        {
            let Some(eng) = self.disk_engine_read() else {
                return Ok(());
            };
            eng.scan_projected(collection, Some(&proj), |row| {
                rows.push(row.clone());
                Ok(true)
            })?;
        }
        self.fts
            .insert(collection.to_string(), crate::fts::FtsIndex::build(&rows, &fields));
        self.dirty_fts_disk.remove(collection);
        Ok(())
    }

    /// Whether `collection` has a live (or lazily attached cold) full-text index.
    pub fn fts_indexed(&self, collection: &str) -> bool {
        self.fts.contains_key(collection)
            || self.cold_fts_disk.contains_key(collection)
            || self.dirty_fts_disk.contains_key(collection)
    }

    pub(crate) fn fts_fields(&self, collection: &str) -> Option<Vec<String>> {
        if let Some(idx) = self.fts.get(collection) {
            return Some(idx.fields.clone());
        }
        if let Some(cold) = self.cold_fts_disk.get(collection) {
            return Some(cold.fields.clone());
        }
        self.dirty_fts_disk.get(collection).cloned()
    }

    pub(crate) fn fts_get(&self, collection: &str) -> Option<FtsRef<'_>> {
        if let Some(idx) = self.fts.get(collection) {
            return Some(FtsRef::Borrowed(idx));
        }
        let cold = self.cold_fts_disk.get(collection)?;
        if let Some(arc) = cold.index.get() {
            return Some(FtsRef::Owned(Arc::clone(arc)));
        }
        let eng = self.disk_engine_read();
        Some(FtsRef::Owned(cold.get_or_init(eng.as_deref(), collection)))
    }

    pub(crate) fn fts_get_with_engine(
        &self,
        collection: &str,
        eng: Option<&crate::disk::DiskEngine>,
    ) -> Option<FtsRef<'_>> {
        if let Some(idx) = self.fts.get(collection) {
            return Some(FtsRef::Borrowed(idx));
        }
        let cold = self.cold_fts_disk.get(collection)?;
        Some(FtsRef::Owned(cold.get_or_init(eng, collection)))
    }

    /// Whether some reader has pulled a disk-backed collection's rows into memory
    /// (see [`Self::collection`]). False for collections that are not disk-backed.
    pub fn disk_rows_materialized(&self, name: &str) -> bool {
        self.disk
            .as_ref()
            .and_then(|d| d.tables.get(name))
            .is_some_and(|lazy| lazy.materialized.get().is_some())
    }

    pub fn collection(&self, name: &str) -> &[Row] {
        if let Some(d) = &self.disk
            && let Some(lazy) = d.tables.get(name)
        {
            return Self::lazy_rows(d, lazy, name).rows.as_slice();
        }
        self.collections
            .get(name)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    /// Fallible counterpart to the legacy row-slice accessor. Unlike [`Self::collection`],
    /// this reports cold-tier decode/I/O failures instead of exposing the compatibility
    /// empty slice used by legacy internal callers.
    pub fn try_collection(&self, name: &str) -> Result<&[Row], Error> {
        let rows = self.collection(name);
        self.check_cold_read_health()?;
        Ok(rows)
    }

    /// Return a previously recorded lazy cold-read failure at execution boundaries.
    pub(crate) fn check_cold_read_health(&self) -> Result<(), Error> {
        if let Some(error) = self.disk.as_ref().and_then(|d| d.read_error.get()) {
            return Err(error.clone());
        }
        Ok(())
    }

    /// Cache-friendly row count lookup (O(1) via FxHashMap / DiskColLazy, avoids materializing disk tables)
    #[inline]
    pub fn get_col_count(&self, collection: &str) -> usize {
        if collection == "facts" && self.facts_rows_stale {
            return self.facts_s.len();
        }
        if let Some(d) = &self.disk
            && let Some(lazy) = d.tables.get(collection)
        {
            return lazy.row_count;
        }
        if let Some(&c) = self.col_counts.get(collection) {
            return c;
        }
        self.collections.get(collection).map_or(0, Vec::len)
    }

    /// Update cached count after single-row insert/delete
    #[inline]
    pub(crate) fn update_col_count(&mut self, collection: &str, delta: isize) {
        if let Some(count) = self.col_counts.get_mut(collection) {
            if let Some(new_count) = count.checked_add_signed(delta) {
                *count = new_count;
            }
        } else {
            let current = self.collections.get(collection).map_or(0, Vec::len);
            if let Some(new_count) = current.checked_add_signed(delta) {
                self.col_counts.insert(collection.to_string(), new_count);
            }
        }
    }

    /// Rebuild counts from scratch (used after bulk operations or snapshot restore)
    pub fn refresh_col_counts(&mut self) {
        self.col_counts.clear();
        for name in self.collections.keys() {
            let len = if name == "facts" && self.facts_rows_stale {
                self.facts_s.len()
            } else if let Some(d) = &self.disk
                && let Some(c) = d.tables.get(name)
            {
                c.row_count
            } else {
                self.collections.get(name).map(|v| v.len()).unwrap_or(0)
            };
            self.col_counts.insert(name.clone(), len);
        }
    }

    pub fn collection_mut(&mut self, name: &str) -> &mut Vec<Row> {
        if name == "facts" {
            self.ensure_facts_rows();
        }
        self.promote_disk_col(name);
        // Keep the existing-key path allocation-free without an early returned
        // mutable borrow that older borrow checkers extend into the entry path.
        if self.collections.contains_key(name) {
            self.collections.get_mut(name).expect("existing collection")
        } else {
            self.collections.entry(name.to_string()).or_default()
        }
    }

    /// Mutable access for tail-only append (`push` / `extend` / `reserve`), preserving
    /// `RowMap::rewrite_epoch` when the collection does not require disk promotion.
    pub(crate) fn collection_append_mut(&mut self, name: &str) -> &mut Vec<Row> {
        if name == "facts" {
            self.ensure_facts_rows();
        }
        if self.is_disk_backed(name) {
            self.promote_disk_col(name);
            return self.collection_mut(name);
        }
        self.collections.append_only_mut(name)
    }

    pub fn find_doc_key(&self, key: &str) -> Option<&Row> {
        self.get_by_id("docs", key).or_else(|| self.get_by_uri(key))
    }

    fn lazy_rows<'a>(d: &'a StoreDiskTier, lazy: &'a DiskColLazy, name: &str) -> &'a LazyRows {
        static EMPTY_LAZY_ROWS: OnceLock<LazyRows> = OnceLock::new();
        if let Some(cached) = lazy.materialized.get() {
            return cached;
        }
        let mut rows = Vec::with_capacity(lazy.row_count);
        if let Err(error) = d.engine.scan_projected(name, None, |r| {
            rows.push(r.clone());
            Ok(true)
        }) {
            let _ = d.read_error.set(error);
            return EMPTY_LAZY_ROWS.get_or_init(|| LazyRows {
                rows: Vec::new(),
                by_id: OnceLock::new(),
            });
        }
        let _ = lazy.materialized.set(LazyRows {
            rows,
            by_id: OnceLock::new(),
        });
        lazy.materialized.get().unwrap_or_else(|| {
            EMPTY_LAZY_ROWS.get_or_init(|| LazyRows {
                rows: Vec::new(),
                by_id: OnceLock::new(),
            })
        })
    }

    /// Position of the row with this `id` inside the lazily materialized rows of a
    /// disk-backed collection. Valid until the collection's disk state changes.
    fn disk_row_index(&self, collection: &str, id: &str) -> Option<usize> {
        let d = self.disk.as_ref()?;
        let lazy = d.tables.get(collection)?;
        Self::lazy_rows(d, lazy, collection).index_of(id)
    }

    pub fn get_by_id(&self, collection: &str, id: &str) -> Option<&Row> {
        let idx = self.row_index(collection, id)?;
        self.get_by_idx(collection, idx)
    }

    fn doc_uri_index(&self, uri: &str) -> Option<usize> {
        if self.is_disk_backed("docs") {
            return self
                .collection("docs")
                .iter()
                .position(|r| row_text(r, "uri") == Some(uri));
        }
        if let Some(mut idx) = self.docs_by_uri.get(uri).copied() {
            for &(from, to) in &self.docs_moved_idxs {
                if idx == to {
                    return None;
                } else if idx == from {
                    idx = to;
                }
            }
            return Some(idx);
        }
        if self.docs_by_uri.is_empty() && !self.docs_id.is_empty() {
            if let Some(rows) = self.collections.get("docs") {
                for (i, r) in rows.iter().enumerate() {
                    if row_text(r, "uri") == Some(uri) {
                        return Some(i);
                    }
                }
            }
        }
        None
    }

    pub fn get_by_uri(&self, uri: &str) -> Option<&Row> {
        let idx = self.doc_uri_index(uri)?;
        self.get_by_idx("docs", idx)
    }

    pub fn row_index(&self, collection: &str, id: &str) -> Option<usize> {
        // A disk-backed collection has none of the in-memory row maps below.
        if self.is_disk_backed(collection) {
            return self.disk_row_index(collection, id);
        }
        if collection == "docs" {
            let hint = self
                .last_doc_id_idx
                .load(std::sync::atomic::Ordering::Relaxed);
            if self.fts_deferred_doc_swaps.is_empty()
                && hint < self.docs_id.len()
                && self.docs_id[hint].as_ref() == id
            {
                return Some(hint);
            }
            for del_id in &self.retired_doc_ids {
                if del_id.as_ref() == id {
                    return None;
                }
            }
            for (moved_id, idx) in self.docs_moved_ids.iter().rev() {
                if moved_id.as_ref() == id {
                    return if *idx < self.docs_id.len() && self.docs_id[*idx].as_ref() == id {
                        self.last_doc_id_idx
                            .store(*idx, std::sync::atomic::Ordering::Relaxed);
                        Some(*idx)
                    } else {
                        None
                    };
                }
            }
            let mut idx = self.by_id.get(collection)?.get(id).copied()?;
            for &(from, to) in &self.docs_moved_idxs {
                if idx == to {
                    return None;
                } else if idx == from {
                    idx = to;
                }
            }
            if self.fts_deferred_doc_swaps.is_empty()
                && (!self.docs_moved_ids.is_empty()
                    || !self.docs_moved_idxs.is_empty()
                    || !self.retired_doc_ids.is_empty())
                && (idx >= self.docs_id.len() || self.docs_id[idx].as_ref() != id)
            {
                return None;
            }
            let docs_len = self
                .collections
                .get("docs")
                .map_or(0, Vec::len)
                .max(self.docs_id.len());
            if idx >= docs_len {
                return None;
            }
            self.last_doc_id_idx
                .store(idx, std::sync::atomic::Ordering::Relaxed);
            Some(idx)
        } else {
            self.by_id.get(collection)?.get(id).copied()
        }
    }

    /// Position of a row addressed by an `id` / `uri` point key, when the row
    /// maps cover that collection and field.
    pub fn point_index(&self, collection: &str, field: &str, key: &str) -> Option<usize> {
        match field {
            "id" => self.row_index(collection, key),
            "uri" if collection == "docs" => {
                let idx = self.doc_uri_index(key)?;
                self.get_by_idx("docs", idx)?;
                Some(idx)
            }
            _ => None,
        }
    }

    pub fn get_by_idx(&self, collection: &str, idx: usize) -> Option<&Row> {
        self.collection(collection).get(idx)
    }

    pub fn rows_by_idxs(&self, collection: &str, idxs: &[usize]) -> Vec<Row> {
        let rows = self.collection(collection);
        let mut out = Vec::with_capacity(idxs.len());
        for &i in idxs {
            if let Some(row) = rows.get(i) {
                out.push(row.clone());
            }
        }
        out
    }

    pub fn rows_by_ids(&self, collection: &str, ids: &[String]) -> Vec<Row> {
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(row) = self.get_by_id(collection, id) {
                out.push(row.clone());
            }
        }
        out
    }

    pub fn project_by_id(&self, collection: &str, id: &str, fields: &[String]) -> Option<Row> {
        if self.is_disk_backed(collection) {
            return self.project_by_key(collection, "id", id, Some(fields));
        }
        let row = self.get_by_id(collection, id)?;
        Some(project_fields(row, fields))
    }

    pub fn project_by_key(
        &self,
        collection: &str,
        field: &str,
        key: &str,
        fields: Option<&[String]>,
    ) -> Option<Row> {
        // A disk-backed collection has no in-memory row maps, whether or not some reader has
        // lazily materialized its rows: point lookups always go to the engine.
        if let Some(d) = &self.disk
            && d.tables.contains_key(collection)
        {
            let eng = &*d.engine;
            return match field {
                "id" => match fields {
                    Some(fs) if !fs.is_empty() => {
                        let refs: smallvec::SmallVec<[&str; 8]> =
                            fs.iter().map(String::as_str).collect();
                        eng.get_projected_by_id(collection, key, &refs)
                            .ok()
                            .flatten()
                    }
                    _ => eng.get_by_id(collection, key).ok().flatten(),
                },
                "uri" if collection == "docs" => {
                    let refs: Option<smallvec::SmallVec<[&str; 8]>> = fields
                        .filter(|fs| !fs.is_empty())
                        .map(|fs| fs.iter().map(String::as_str).collect());
                    let mut found = None;
                    let _ = eng.for_each_by_eq_projected(
                        "docs",
                        "uri",
                        &Cell::from_text(key),
                        refs.as_deref(),
                        |r| {
                            // Segment rows arrive projected, overlay (memtable) rows
                            // arrive whole: project those here.
                            found = Some(match refs.as_deref() {
                                Some(fs) if r.keys().any(|k| !fs.contains(&k.as_str())) => fs
                                    .iter()
                                    .filter_map(|&f| r.get(f).map(|c| (f, c.clone())))
                                    .collect(),
                                _ => r.clone(),
                            });
                            Ok(false)
                        },
                    );
                    found
                }
                _ => None,
            };
        }
        // docs hot project: columnar Arc clones, skip full BTreeMap row.
        if collection == "docs"
            && self.fts_deferred_doc_swaps.is_empty()
            && let Some(fs) = fields
            && !fs.is_empty()
            && fs.iter().all(|f| docs_hot_field(f))
        {
            let idx = match field {
                "id" => self.row_index("docs", key)?,
                "uri" => self.doc_uri_index(key)?,
                _ => return None,
            };
            return self.project_docs_hot_idx(idx, fs);
        }
        let row = match field {
            "id" => self.get_by_id(collection, key)?,
            "uri" if collection == "docs" => self.get_by_uri(key)?,
            _ => return None,
        };
        Some(match fields {
            Some(fs) if !fs.is_empty() => project_fields(row, fs),
            _ => row.clone(),
        })
    }

    #[inline]
    pub fn point_get_docs_id_title(&self, id: &str) -> Option<Row> {
        if let Some(d) = &self.disk
            && d.tables.contains_key("docs")
        {
            return d
                .engine
                .get_projected_by_id("docs", id, &["id", "title"])
                .ok()
                .flatten();
        }
        let idx = self.row_index("docs", id)?;
        if self.fts_deferred_doc_swaps.is_empty() && idx < self.docs_id.len() {
            Some(row_id_title(&self.docs_id[idx], &self.docs_title[idx]))
        } else {
            let row = self.get_by_idx("docs", idx)?;
            Some(project_fields(
                row,
                &[String::from("id"), String::from("title")],
            ))
        }
    }

    /// Single-row hot projection from parallel docs columns.
    pub fn project_docs_hot_idx(&self, i: usize, fields: &[String]) -> Option<Row> {
        if i >= self.docs_id.len() || !fields.iter().all(|f| docs_hot_field(f)) {
            return None;
        }
        if fields.is_empty() {
            return Some(Row::new());
        }
        if fields.len() == 2
            && ((fields[0] == "id" && fields[1] == "title")
                || (fields[0] == "title" && fields[1] == "id"))
        {
            return Some(row_id_title(&self.docs_id[i], &self.docs_title[i]));
        }
        let plan = columnar::DocHotPlan::new(fields);
        Some(plan.build_row(
            i,
            &self.docs_id,
            &self.docs_title,
            &self.docs_layer,
            &self.docs_wing,
        ))
    }

    pub fn rebuild_row_maps(&mut self) {
        self.ensure_facts_rows();
        self.by_id.retain(|k, _| self.collections.contains_key(k));
        self.docs_by_uri.clear();
        self.facts_by_spo.clear();
        let names: smallvec::SmallVec<[String; 4]> = self.collections.keys().cloned().collect();
        for name in &names {
            self.rebuild_row_maps_collection(name);
        }
        self.rebuild_edge_keys();
        // Keep columnar facts aligned with materialized rows.
        self.facts_s.clear();
        self.facts_p.clear();
        self.facts_o.clear();
        if let Some(facts) = self.collections.get("facts")
            && !facts.is_empty()
        {
            self.facts_s.reserve(facts.len());
            self.facts_p.reserve(facts.len());
            self.facts_o.reserve(facts.len());
            for row in facts {
                let (s, p, o) = spo_key(row)
                    .unwrap_or_else(|| (empty_arc_str(), empty_arc_str(), empty_arc_str()));
                self.facts_s.push(s);
                self.facts_p.push(p);
                self.facts_o.push(o);
            }
        }
        self.facts_rows_stale = false;
        self.refresh_col_counts();
    }

    /// Physical positions in `collection` whose row key matches any of `rows`.
    /// Resolves each target through the id/uri maps for an O(D) path, mirroring
    /// the Update write; falls back to a full scan only when a row's key can't be
    /// resolved through the maps (e.g. `facts` triples, or id-less rows).
    fn dead_positions(&self, collection: &str, rows: &[Row]) -> Vec<usize> {
        let n = self.collection(collection).len();
        let mut out: Vec<usize> = Vec::with_capacity(rows.len());
        let mut seen = rustc_hash::FxHashSet::default();
        for d in rows {
            let pos = row_text(d, "id")
                .and_then(|id| self.point_index(collection, "id", id))
                .or_else(|| {
                    row_text(d, "uri").and_then(|u| self.point_index(collection, "uri", u))
                });
            match pos {
                Some(p) if p < n && seen.insert(p) => out.push(p),
                Some(_) => {}
                None => {
                    for (i, r) in self.collection(collection).iter().enumerate() {
                        if same_row_key(collection, r, d) && seen.insert(i) {
                            out.push(i);
                        }
                    }
                }
            }
        }
        out
    }

    /// Swap-remove rows and update only the removed/moved index, FTS and map slots.
    /// Returns the removed rows in ascending order of their original requested positions.
    pub fn delete_rows_at(&mut self, collection: &str, dead: &[usize]) -> Vec<Row> {
        if collection == "docs" {
            self.flush_fts_deferred_docs();
        }
        let old_n = match self.collections.get(collection) {
            Some(rows) => rows.len(),
            None => return Vec::new(),
        };
        if old_n == 0 || dead.is_empty() {
            return Vec::new();
        }

        if dead.len() == 1 {
            let p = dead[0];
            if p >= old_n {
                return Vec::new();
            }
            self.update_col_count(collection, -1);
            let doomed = self.collections.get_mut(collection).unwrap().swap_remove(p);
            let last = old_n - 1;
            let has_hnsw = !self.hnsw.is_empty();
            if p != last {
                self.index_swap_remove_rows(collection, p, &doomed, last);
                if has_hnsw && let Some(hnsw) = self.hnsw.get_mut(collection) {
                    hnsw.remove(p);
                    hnsw.move_id(last, p);
                }
                self.move_deleted_tail(collection, last, p, Some(&doomed));
            } else {
                self.index_remove_row(collection, p, &doomed);
                if has_hnsw && let Some(hnsw) = self.hnsw.get_mut(collection) {
                    hnsw.remove(p);
                }
                self.fts_remove_row(collection, p, &doomed);
                self.row_maps_drop_keys(collection, &doomed);
                self.swap_pop_columns(collection, p, last + 1);
            }
            let new_n = old_n - 1;
            let soa_len = match collection {
                "docs" => self.docs_id.len(),
                "orders" => self.orders_id.len(),
                "users" => self.users_id.len(),
                _ => new_n,
            };
            if soa_len != new_n {
                self.rebuild_row_maps_collection(collection);
            }
            return vec![doomed];
        }

        let mut dead: Vec<usize> = dead.iter().copied().filter(|&d| d < old_n).collect();
        dead.sort_unstable();
        dead.dedup();
        if dead.is_empty() {
            return Vec::new();
        }

        // Cache-friendly count update (decrement by number of deleted rows)
        self.update_col_count(collection, -(dead.len() as isize));

        // Swap-remove, highest slot first: the last live row moves into each vacated
        // slot, so the array stays dense and only the doomed row's and the moved
        // row's index / FTS / map entries change. Positions are derived (maps,
        // postings and columnar arrays are rebuilt from the rows on restore), so row
        // order is not a contract — `sort` is the explicit remedy when one is needed.

        let has_hnsw = !self.hnsw.is_empty();
        let mut removed = Vec::with_capacity(dead.len());
        for &p in dead.iter().rev() {
            let last = match self.collections.get(collection) {
                Some(rows) if p < rows.len() => rows.len() - 1,
                _ => break,
            };

            let doomed = self.collections.get_mut(collection).unwrap().swap_remove(p);

            if p != last {
                self.index_swap_remove_rows(collection, p, &doomed, last);
                if has_hnsw && let Some(hnsw) = self.hnsw.get_mut(collection) {
                    hnsw.remove(p);
                    hnsw.move_id(last, p);
                }
                self.move_deleted_tail(collection, last, p, Some(&doomed));
            } else {
                self.index_remove_row(collection, p, &doomed);
                if has_hnsw && let Some(hnsw) = self.hnsw.get_mut(collection) {
                    hnsw.remove(p);
                }
                self.fts_remove_row(collection, p, &doomed);
                self.row_maps_drop_keys(collection, &doomed);
                self.swap_pop_columns(collection, p, last + 1);
            }
            removed.push(doomed);
        }

        let new_n = old_n - dead.len();
        let soa_len = match collection {
            "docs" => self.docs_id.len(),
            "orders" => self.orders_id.len(),
            "users" => self.users_id.len(),
            _ => new_n,
        };
        if soa_len != new_n {
            self.rebuild_row_maps_collection(collection);
        }
        removed.reverse();
        removed
    }

    #[inline]
    pub fn has_deferred_doc_ops(&self) -> bool {
        !self.fts_deferred_doc_swaps.is_empty() || !self.deferred_doc_wing_updates.is_empty()
    }

    pub fn flush_fts_deferred_docs(&mut self) {
        if !self.has_deferred_doc_ops() {
            return;
        }
        if !self.deferred_doc_wing_updates.is_empty() {
            let updates = std::mem::take(&mut self.deferred_doc_wing_updates);
            self.retired_cells.clear();
            for upd in updates {
                let new_cell = Cell::Text(Arc::clone(&upd.new_wing));
                for live_idx in self.indexes.values_mut() {
                    if live_idx.def.collection == "docs"
                        && live_idx.def.pred.is_none()
                        && !live_idx.def.unique
                    {
                        if live_idx.def.fields.len() == 1 && live_idx.def.fields[0] == "wing" {
                            let old_k =
                                Some(crate::index::LiveIndex::single_cell_key(&upd.prev_wing));
                            let new_k =
                                Some(crate::index::LiveIndex::single_cell_key(&new_cell));
                            let _ = live_idx.update_keys(upd.idx, old_k, new_k);
                        } else if live_idx.def.fields.len() == 2
                            && live_idx.def.fields[0] == "wing"
                            && live_idx.def.fields[1] == "ts"
                        {
                            let old_k = Some(crate::index::LiveIndex::two_cell_key(
                                &upd.prev_wing,
                                &upd.ts,
                            ));
                            let new_k = Some(crate::index::LiveIndex::two_cell_key(
                                &new_cell, &upd.ts,
                            ));
                            let _ = live_idx.update_keys(upd.idx, old_k, new_k);
                        }
                    }
                }
            }
        }
        if self.fts_deferred_doc_swaps.is_empty() {
            return;
        }
        let swaps = std::mem::take(&mut self.fts_deferred_doc_swaps);
        let retired_rows = std::mem::take(&mut self.retired_rows);
        self.retired_doc_ids.clear();
        self.retired_arcs.clear();
        self.retired_cells.clear();
        for (p, r_idx, last) in swaps {
            let old_n = last + 1;
            if let Some(doomed) = retired_rows.get(r_idx) {
                if p != last {
                    self.index_swap_remove_rows("docs", p, doomed, last);
                    if let Some(fts) = self.fts.get_mut("docs")
                        && let Some(docs) = self.collections.get("docs")
                        && let Some(tail) = docs.get(p)
                    {
                        fts.swap_remove_row_postings_only(p, doomed, last, tail);
                    }
                    if !self.docs_by_uri.is_empty() {
                        if let Some(dead_uri) = row_text(doomed, "uri") {
                            self.docs_by_uri.remove(dead_uri);
                        }
                        if let Some(docs) = self.collections.get("docs")
                            && let Some(tail) = docs.get(p)
                            && let Some(u_s) = row_text(tail, "uri")
                        {
                            if let Some(slot) = self.docs_by_uri.get_mut(u_s) {
                                *slot = p;
                            } else if let Some(uri) =
                                tail.get_str("uri").and_then(Cell::text_shared)
                            {
                                self.docs_by_uri.insert(uri, p);
                            }
                        }
                    }
                } else {
                    self.index_remove_row("docs", p, doomed);
                    if let Some(fts) = self.fts.get_mut("docs") {
                        fts.remove_row_postings_only(p, doomed);
                    }
                    if !self.docs_by_uri.is_empty()
                        && let Some(dead_uri) = row_text(doomed, "uri")
                    {
                        self.docs_by_uri.remove(dead_uri);
                    }
                }
                // Settle the id map and position translation here so `retired_doc_ids` stays
                // empty and subsequent deletes/inserts keep their fast paths enabled.
                if let Some(by_id) = self.by_id.get_mut("docs") {
                    if let Some(dead_id) = row_text(doomed, "id") {
                        by_id.remove(dead_id);
                    }
                    if p != last
                        && let Some(tail) = self.collections.get("docs").and_then(|docs| docs.get(p))
                        && let Some(tail_s) = row_text(tail, "id")
                    {
                        if let Some(slot) = by_id.get_mut(tail_s) {
                            *slot = p;
                        } else if let Some(tail_id) =
                            tail.get_str("id").and_then(Cell::text_shared)
                        {
                            by_id.insert(tail_id, p);
                        }
                    }
                }
            }
            if let Some(at) = self
                .docs_moved_idxs
                .iter()
                .position(|&(from, to)| from == last && to == p)
            {
                self.docs_moved_idxs.remove(at);
            }
            swap_pop_at(&mut self.docs_id, p, old_n);
            swap_pop_at(&mut self.docs_title, p, old_n);
            self.docs_layer.swap_pop_at(p, old_n);
            self.docs_wing.swap_pop_at(p, old_n);
        }
    }

    pub fn point_delete_docs_at_in_memory(
        &mut self,
        p: usize,
        precomputed_idx_keys: Option<&(crate::index::IndexKey, crate::index::IndexKey)>,
    ) {
        if self.has_deferred_doc_ops() {
            self.flush_fts_deferred_docs();
        }
        if self.fts_deferred_doc_swaps.is_empty() && !self.retired_rows.is_empty() {
            self.retired_rows.clear();
        }
        let old_n = match self.collections.get("docs") {
            Some(rows) => rows.len(),
            None => return,
        };
        if p >= old_n {
            return;
        }
        let last = old_n - 1;
        if p != last
            && self.hnsw.is_empty()
            && self.docs_id.len() == old_n
            && self.docs_title.len() == old_n
            && self.retired_rows.len() < self.retired_rows.inline_size()
            && self.fts_deferred_doc_swaps.is_empty()
            && self.docs_moved_idxs.len() < self.docs_moved_idxs.inline_size()
            && self.retired_doc_ids.len() < self.retired_doc_ids.inline_size()
            && self.retired_arcs.len() < self.retired_arcs.inline_size()
        {
            self.update_col_count("docs", -1);
            let doomed = self.collections.get_mut("docs").unwrap().swap_remove(p);
            let r_idx = self.retired_rows.len();
            self.retired_rows.push(doomed);
            self.fts_deferred_doc_swaps.push((p, r_idx, last));
            if let Some(fts) = self.fts.get_mut("docs") {
                fts.invalidate_v3();
            }
            let hint = self
                .last_doc_id_idx
                .load(std::sync::atomic::Ordering::Relaxed);
            if hint == last {
                self.last_doc_id_idx
                    .store(p, std::sync::atomic::Ordering::Relaxed);
            } else if hint == p {
                self.last_doc_id_idx
                    .store(usize::MAX, std::sync::atomic::Ordering::Relaxed);
            }
            self.docs_moved_idxs.push((last, p));
            self.invalidate_docs_cache();
            return;
        }
        self.flush_fts_deferred_docs();
        self.update_col_count("docs", -1);
        let doomed = self.collections.get_mut("docs").unwrap().swap_remove(p);
        let has_hnsw = !self.hnsw.is_empty();
        if p != last {
            if let Some((kd, kt)) = precomputed_idx_keys
                && self.indexes.len() == 1
                && let Some(live_idx) = self.indexes.values_mut().next()
                && live_idx.def.collection == "docs"
                && live_idx.def.pred.is_none()
            {
                live_idx.swap_remove_keys(p, kd, last, kt);
            } else {
                self.index_swap_remove_rows("docs", p, &doomed, last);
            }
            if has_hnsw && let Some(hnsw) = self.hnsw.get_mut("docs") {
                hnsw.remove(p);
                hnsw.move_id(last, p);
            }
            if !self.fts.is_empty()
                && let Some(fts) = self.fts.get_mut("docs")
            {
                let row = &self.collections["docs"][p];
                fts.swap_remove_row(p, &doomed, last, row);
            }
            let hint = self
                .last_doc_id_idx
                .load(std::sync::atomic::Ordering::Relaxed);
            if hint == last {
                self.last_doc_id_idx
                    .store(p, std::sync::atomic::Ordering::Relaxed);
            } else if hint == p {
                self.last_doc_id_idx
                    .store(usize::MAX, std::sync::atomic::Ordering::Relaxed);
            }
            if p < self.docs_id.len() && last < self.docs_id.len() && self.docs_moved_ids.len() < 16
            {
                self.docs_moved_ids
                    .push((Arc::clone(&self.docs_id[last]), p));
            } else {
                let row = &self.collections["docs"][p];
                let (dead_id_fast, tail_id_fast) =
                    if p < self.docs_id.len() && last < self.docs_id.len() {
                        (Some(&self.docs_id[p]), Some(&self.docs_id[last]))
                    } else {
                        (None, None)
                    };
                if let Some(map) = self.by_id.get_mut("docs") {
                    if let Some(dead_id) = dead_id_fast {
                        map.remove(dead_id.as_ref());
                    } else if let Some(dead_id) = row_text(&doomed, "id") {
                        map.remove(dead_id);
                    }
                    if let Some(tail_id) = tail_id_fast {
                        if let Some(slot) = map.get_mut(tail_id.as_ref()) {
                            *slot = p;
                        } else {
                            map.insert(Arc::clone(tail_id), p);
                        }
                    } else if let Some(id_s) = row_text(row, "id") {
                        if let Some(slot) = map.get_mut(id_s) {
                            *slot = p;
                        } else if let Some(id) = row.get("id").and_then(Cell::text_shared) {
                            map.insert(id, p);
                        }
                    }
                }
            }
            if !self.docs_by_uri.is_empty() {
                if let Some(dead_uri) = row_text(&doomed, "uri") {
                    self.docs_by_uri.remove(dead_uri);
                }
                let row = &self.collections["docs"][p];
                if let Some(u_s) = row_text(row, "uri") {
                    if let Some(slot) = self.docs_by_uri.get_mut(u_s) {
                        *slot = p;
                    } else if let Some(uri) = row.get("uri").and_then(Cell::text_shared) {
                        self.docs_by_uri.insert(uri, p);
                    }
                }
            }
            self.swap_pop_columns("docs", p, last + 1);
        } else {
            self.index_remove_row("docs", p, &doomed);
            if has_hnsw && let Some(hnsw) = self.hnsw.get_mut("docs") {
                hnsw.remove(p);
            }
            self.fts_remove_row("docs", p, &doomed);
            self.last_doc_id_idx
                .store(usize::MAX, std::sync::atomic::Ordering::Relaxed);
            if p < self.docs_id.len() && self.docs_moved_ids.len() < 16 {
                self.docs_moved_ids
                    .push((Arc::clone(&self.docs_id[p]), usize::MAX));
            } else {
                self.row_maps_drop_keys("docs", &doomed);
            }
            self.swap_pop_columns("docs", p, last + 1);
        }
        let new_n = old_n - 1;
        if self.docs_id.len() != new_n {
            self.rebuild_row_maps_collection("docs");
        }
        if self.retired_rows.len() < self.retired_rows.inline_size() {
            self.retired_rows.push(doomed);
        }
    }

    /// The collection already contains the moved row at `to`. Read it in place
    /// while editing disjoint derived indexes; retain only identity keys for
    /// the column/map step, avoiding a complete Row clone.
    fn move_deleted_tail(
        &mut self,
        collection: &str,
        from: usize,
        to: usize,
        doomed: Option<&Row>,
    ) {
        let row = &self.collections[collection][to];
        if !self.fts.is_empty() {
            if let Some(fts) = self.fts.get_mut(collection) {
                if let Some(doomed) = doomed {
                    fts.swap_remove_row(to, doomed, from, row);
                } else {
                    fts.move_row(from, to, row);
                }
            }
        }
        let is_docs = collection == "docs";
        if is_docs {
            let hint = self
                .last_doc_id_idx
                .load(std::sync::atomic::Ordering::Relaxed);
            if hint == from {
                self.last_doc_id_idx
                    .store(to, std::sync::atomic::Ordering::Relaxed);
            } else if hint == to {
                self.last_doc_id_idx
                    .store(usize::MAX, std::sync::atomic::Ordering::Relaxed);
            }
        }
        let (dead_id_fast, tail_id_fast) =
            if is_docs && to < self.docs_id.len() && from < self.docs_id.len() {
                (Some(&self.docs_id[to]), Some(&self.docs_id[from]))
            } else {
                (None, None)
            };
        let id_str = if tail_id_fast.is_none() {
            row_text(row, "id")
        } else {
            None
        };
        let has_uri_map = is_docs && !self.docs_by_uri.is_empty();
        let uri_str = if has_uri_map {
            row_text(row, "uri")
        } else {
            None
        };
        let spo = (collection == "facts").then(|| spo_key(row)).flatten();
        // Keep the original remove/register semantics for duplicate identities.
        if let Some(map) = self.by_id.get_mut(collection) {
            if let Some(dead_id) = dead_id_fast {
                map.remove(dead_id.as_ref());
            } else if let Some(doomed) = doomed
                && let Some(dead_id) = row_text(doomed, "id")
            {
                map.remove(dead_id);
            }
            if let Some(tail_id) = tail_id_fast {
                if let Some(slot) = map.get_mut(tail_id.as_ref()) {
                    *slot = to;
                } else {
                    map.insert(Arc::clone(tail_id), to);
                }
            } else if let Some(id_s) = id_str {
                if let Some(slot) = map.get_mut(id_s) {
                    *slot = to;
                } else if let Some(id) = row.get("id").and_then(Cell::text_shared) {
                    map.insert(id, to);
                }
            }
        }
        if has_uri_map {
            if let Some(doomed) = doomed
                && let Some(dead_uri) = row_text(doomed, "uri")
            {
                self.docs_by_uri.remove(dead_uri);
            }
            if let Some(u_s) = uri_str {
                if let Some(slot) = self.docs_by_uri.get_mut(u_s) {
                    *slot = to;
                } else if let Some(uri) = row.get("uri").and_then(Cell::text_shared) {
                    self.docs_by_uri.insert(uri, to);
                }
            }
        }
        if collection == "facts" {
            if let Some(doomed) = doomed
                && let Some(dead_spo) = spo_key(doomed)
            {
                self.facts_by_spo.remove(&dead_spo);
            }
            if let Some(spo) = spo {
                self.facts_by_spo.insert(spo, to);
            }
        }
        // These arrays are known parallel; swap-pop already transfers every
        // mirrored value, so registering the row again would duplicate the work.
        self.swap_pop_columns(collection, to, from + 1);
    }

    #[inline]
    fn invalidate_docs_cache(&mut self) {
        self.docs_title_packed.take();
        self.docs_epoch = next_docs_epoch();
    }

    /// Mirror [`swap_pop_at`] across the collection's columnar arrays, skipping
    /// columns that aren't parallel to the rows (the caller's length guard rebuilds).
    fn swap_pop_columns(&mut self, collection: &str, p: usize, len: usize) {
        if collection == "docs" {
            self.invalidate_docs_cache();
        }
        match collection {
            "docs" => {
                swap_pop_at(&mut self.docs_id, p, len);
                swap_pop_at(&mut self.docs_title, p, len);
                self.docs_layer.swap_pop_at(p, len);
                self.docs_wing.swap_pop_at(p, len);
            }
            "orders" => {
                swap_pop_at(&mut self.orders_id, p, len);
                swap_pop_at(&mut self.orders_user_id, p, len);
                swap_pop_at(&mut self.orders_total, p, len);
                swap_pop_at(&mut self.orders_total_tag, p, len);
            }
            "users" => {
                swap_pop_at(&mut self.users_id, p, len);
                swap_pop_at(&mut self.users_email, p, len);
            }
            "facts" => {
                swap_pop_at(&mut self.facts_s, p, len);
                swap_pop_at(&mut self.facts_p, p, len);
                swap_pop_at(&mut self.facts_o, p, len);
            }
            _ => {}
        }
    }

    /// Drop a row's `key → position` entries after its slot is vacated.
    fn row_maps_drop_keys(&mut self, collection: &str, row: &Row) {
        if collection == "docs" {
            self.last_doc_id_idx
                .store(usize::MAX, std::sync::atomic::Ordering::Relaxed);
        }
        if let Some(id) = row_text(row, "id")
            && let Some(map) = self.by_id.get_mut(collection)
        {
            map.remove(id);
        }
        if collection == "docs"
            && !self.docs_by_uri.is_empty()
            && let Some(uri) = row_text(row, "uri")
        {
            self.docs_by_uri.remove(uri);
        }
        if collection == "facts"
            && let Some(spo) = spo_key(row)
        {
            self.facts_by_spo.remove(&spo);
        }
    }

    /// [`Store::row_maps_register_row`] plus the `facts` key that helper ignores.
    fn swap_maps_register(&mut self, collection: &str, idx: usize, row: &Row) {
        // Inline: facts By_SPO lookup is only needed for triples
        if collection == "facts"
            && let Some(spo) = spo_key(row)
        {
            self.facts_by_spo.insert(spo, idx);
        } else {
            self.row_maps_register_row(collection, idx, row);
        }
    }

    /// Reverse in-place row mutations from a `Rows` undo journal. Positions never
    /// shift during an update, so each entry restores one row plus its own index /
    /// FTS / map slots — no whole-store clone, no per-collection rebuild.
    pub fn restore_rows(&mut self, journal: &[(String, usize, Row)]) {
        for (collection, idx, row) in journal.iter().rev() {
            let live = self
                .collections
                .get(collection)
                .is_some_and(|rows| *idx < rows.len());
            if !live {
                continue;
            }
            let old_row = std::mem::replace(
                &mut self.collections.get_mut(collection).unwrap()[*idx],
                row.clone(),
            );
            if let Some(fts) = self.fts.get_mut(collection) {
                fts.sync_row(*idx, &old_row, row);
            }
            self.row_maps_sync_updated(collection, *idx, &old_row, row);
            let _ = self.index_update_row(collection, *idx, &old_row, row);
        }
    }

    pub fn restore_row_owned(&mut self, collection: &str, idx: usize, row: Row) {
        let live = self
            .collections
            .get(collection)
            .is_some_and(|rows| idx < rows.len());
        if !live {
            return;
        }
        let old_row = std::mem::replace(
            &mut self.collections.get_mut(collection).unwrap()[idx],
            Row::new(),
        );
        if let Some(fts) = self.fts.get_mut(collection) {
            fts.sync_row(idx, &old_row, &row);
        }
        let identity_moved = row_text(&old_row, "id") != row_text(&row, "id")
            || row_text(&old_row, "uri") != row_text(&row, "uri");
        self.row_maps_sync_updated(collection, idx, &old_row, &row);
        let _ = self.index_update_row(collection, idx, &old_row, &row);
        self.collections.get_mut(collection).unwrap()[idx] = row;
        // Rolling back a rename: the row maps must be rebuilt from the restored row.
        if identity_moved {
            self.rebuild_row_maps_collection(collection);
        }
    }

    /// Inverse of [`Self::delete_rows_at`]: drop each removed row back into its old
    /// slot and push whatever the swap parked there onto the tail. Walking `positions`
    /// ascending reproduces the forward pass's intermediate lengths exactly, so
    /// `p == rows.len()` marks the slots that were the tail and need no push.
    pub fn restore_rows_at(&mut self, collection: &str, positions: &[usize], rows: &[Row]) {
        for (&p, doomed) in positions.iter().zip(rows) {
            let Some(current) = self.collections.get(collection) else {
                return;
            };
            let len = current.len();
            if p > len {
                continue;
            }
            if p < len {
                let moved = self.collections[collection][p].clone();
                self.index_remove_row(collection, p, &moved);
                self.fts_move_row(collection, p, len, &moved);
                self.row_maps_drop_keys(collection, &moved);
                if let Some(rows) = self.collections.get_mut(collection) {
                    rows.push(moved.clone());
                }
                let _ = self.index_insert_row(collection, len, &moved);
                self.swap_maps_register(collection, len, &moved);
            }
            if let Some(rows) = self.collections.get_mut(collection) {
                if p == rows.len() {
                    rows.push(doomed.clone());
                } else {
                    rows[p] = doomed.clone();
                }
            }
            let _ = self.index_insert_row(collection, p, doomed);
            self.fts_insert_row(collection, p, doomed);
            self.swap_maps_register(collection, p, doomed);
            // The slab's columns follow the rows array: the value at `p` moves to the
            // tail and the restored row takes `p`, which one swap-push expresses.
            if collection == "facts" {
                let get = |f: &str| cell_arc_or_empty(doomed.get_str(f));
                swap_push_at(&mut self.facts_s, p, len, get("s"));
                swap_push_at(&mut self.facts_p, p, len, get("p"));
                swap_push_at(&mut self.facts_o, p, len, get("o"));
            }
        }
        let n = self
            .collections
            .get(collection)
            .map_or(0, std::vec::Vec::len);
        self.col_counts.insert(collection.to_string(), n);
        let soa_len = match collection {
            "docs" => self.docs_id.len(),
            "orders" => self.orders_id.len(),
            "users" => self.users_id.len(),
            "facts" => self.facts_s.len(),
            _ => n,
        };
        if soa_len != n {
            self.rebuild_row_maps_collection(collection);
        }
    }

    pub fn rebuild_row_maps_collection(&mut self, collection: &str) {
        if collection == "docs" {
            self.invalidate_docs_cache();
        }
        self.by_id
            .entry(collection.to_string())
            .or_default()
            .clear();
        if collection == "docs" {
            self.docs_by_uri.clear();
            self.docs_id.clear();
            self.docs_title.clear();
            self.docs_layer.clear();
            self.docs_wing.clear();
            self.docs_moved_ids.clear();
            self.docs_moved_idxs.clear();
            self.retired_doc_ids.clear();
            self.fts_deferred_doc_swaps.clear();
            self.deferred_doc_wing_updates.clear();
        }
        if collection == "orders" {
            self.orders_id.clear();
            self.orders_user_id.clear();
            self.orders_total.clear();
            self.orders_total_tag.clear();
        }
        if collection == "users" {
            self.users_id.clear();
            self.users_email.clear();
        }
        if collection == "facts" {
            self.facts_by_spo.clear();
        }
        let Some(rows) = self.collections.get(collection) else {
            return;
        };
        let n = rows.len();
        if n == 0 {
            return;
        }

        let by_id_map = self.by_id.get_mut(collection).expect("by_id entry");
        by_id_map.reserve(n);

        if collection == "docs" {
            self.docs_by_uri.reserve(n);
            self.docs_id.reserve(n);
            self.docs_title.reserve(n);
            self.docs_layer.reserve(n);
            self.docs_wing.reserve(n);
            let first = &rows[0];
            let uniform = first.shape_arc().is_some_and(|fs| {
                rows[1..]
                    .iter()
                    .all(|r| r.shape_arc().is_some_and(|s| Arc::ptr_eq(s, fs)))
            });
            if uniform {
                let fshape = first.shape_arc().unwrap();
                let id_pos = fshape.position("id");
                let uri_pos = fshape.position("uri");
                let title_pos = fshape.position("title");
                let layer_pos = fshape.position("layer");
                let wing_pos = fshape.position("wing");
                for (i, row) in rows.iter().enumerate() {
                    let cells = row.cells_slice();
                    let id_arc = cell_arc_or_empty(id_pos.map(|p| &cells[p]));
                    let uri_arc = uri_pos.and_then(|p| cells[p].text_shared());
                    let title_arc = cell_arc_or_empty(title_pos.map(|p| &cells[p]));
                    if !id_arc.is_empty() {
                        by_id_map.insert(Arc::clone(&id_arc), i);
                    }
                    if let Some(uri) = uri_arc {
                        self.docs_by_uri.insert(uri, i);
                    }
                    self.docs_id.push(id_arc);
                    self.docs_title.push(title_arc);
                    self.docs_layer.push_cell(layer_pos.map(|p| &cells[p]));
                    self.docs_wing.push_cell(wing_pos.map(|p| &cells[p]));
                }
                return;
            }
            for (i, row) in rows.iter().enumerate() {
                let mut found: [Option<&Cell>; 5] = [None; 5];
                for (k, v) in row {
                    match k.as_str() {
                        "id" => found[0] = Some(v),
                        "uri" => found[1] = Some(v),
                        "title" => found[2] = Some(v),
                        "layer" => found[3] = Some(v),
                        "wing" => found[4] = Some(v),
                        _ => {}
                    }
                }
                if let Some(id_val) = found[0].and_then(Cell::text_shared) {
                    by_id_map.insert(Arc::clone(&id_val), i);
                    self.docs_id.push(id_val);
                } else {
                    self.docs_id.push(empty_arc_str());
                }
                if let Some(uri_val) = found[1].and_then(Cell::text_shared) {
                    self.docs_by_uri.insert(uri_val, i);
                }
                self.docs_title.push(cell_arc_or_empty(found[2]));
                self.docs_layer.push_cell(found[3]);
                self.docs_wing.push_cell(found[4]);
            }
            return;
        }

        if collection == "orders" {
            self.orders_id.reserve(n);
            self.orders_user_id.reserve(n);
            self.orders_total.reserve(n);
            self.orders_total_tag.reserve(n);
            let first = &rows[0];
            let uniform = first.shape_arc().is_some_and(|fs| {
                rows[1..]
                    .iter()
                    .all(|r| r.shape_arc().is_some_and(|s| Arc::ptr_eq(s, fs)))
            });
            if uniform {
                let fshape = first.shape_arc().unwrap();
                let id_pos = fshape.position("id");
                let uid_pos = fshape.position("user_id");
                let total_pos = fshape.position("total");
                for (i, row) in rows.iter().enumerate() {
                    let cells = row.cells_slice();
                    let id_arc = cell_arc_or_empty(id_pos.map(|p| &cells[p]));
                    let uid_arc = cell_arc_or_empty(uid_pos.map(|p| &cells[p]));
                    let total_cell = total_pos.map(|p| &cells[p]);
                    let total = total_cell.and_then(Cell::as_f64).unwrap_or(0.0);
                    let total_tag = order_total_tag(total_cell);
                    if !id_arc.is_empty() {
                        by_id_map.insert(Arc::clone(&id_arc), i);
                    }
                    self.orders_id.push(id_arc);
                    self.orders_user_id.push(uid_arc);
                    self.orders_total.push(total);
                    self.orders_total_tag.push(total_tag);
                }
                return;
            }
            for (i, row) in rows.iter().enumerate() {
                let mut id_cell = None;
                let mut uid_cell = None;
                let mut total = 0.0;
                let mut total_tag = 2u8;
                for (k, v) in row {
                    match k.as_str() {
                        "id" => id_cell = Some(v),
                        "user_id" => uid_cell = Some(v),
                        "total" => {
                            total = v.as_f64().unwrap_or(0.0);
                            total_tag = order_total_tag(Some(v));
                        }
                        _ => {}
                    }
                }
                if let Some(id_val) = id_cell.and_then(Cell::text_shared) {
                    by_id_map.insert(Arc::clone(&id_val), i);
                    self.orders_id.push(id_val);
                } else {
                    self.orders_id.push(empty_arc_str());
                }
                self.orders_user_id.push(cell_arc_or_empty(uid_cell));
                self.orders_total.push(total);
                self.orders_total_tag.push(total_tag);
            }
            return;
        }

        if collection == "users" {
            self.users_id.reserve(n);
            self.users_email.reserve(n);
            let first = &rows[0];
            let uniform = first.shape_arc().is_some_and(|fs| {
                rows[1..]
                    .iter()
                    .all(|r| r.shape_arc().is_some_and(|s| Arc::ptr_eq(s, fs)))
            });
            if uniform {
                let fshape = first.shape_arc().unwrap();
                let id_pos = fshape.position("id");
                let email_pos = fshape.position("email");
                for (i, row) in rows.iter().enumerate() {
                    let cells = row.cells_slice();
                    let id_arc = cell_arc_or_empty(id_pos.map(|p| &cells[p]));
                    let email_arc = cell_arc_or_empty(email_pos.map(|p| &cells[p]));
                    if !id_arc.is_empty() {
                        by_id_map.insert(Arc::clone(&id_arc), i);
                    }
                    self.users_id.push(id_arc);
                    self.users_email.push(email_arc);
                }
                return;
            }
            for (i, row) in rows.iter().enumerate() {
                let mut id_cell = None;
                let mut email_cell = None;
                for (k, v) in row {
                    match k.as_str() {
                        "id" => id_cell = Some(v),
                        "email" => email_cell = Some(v),
                        _ => {}
                    }
                }
                if let Some(id_val) = id_cell.and_then(Cell::text_shared) {
                    by_id_map.insert(Arc::clone(&id_val), i);
                    self.users_id.push(id_val);
                } else {
                    self.users_id.push(empty_arc_str());
                }
                self.users_email.push(cell_arc_or_empty(email_cell));
            }
            return;
        }

        if collection == "facts" {
            self.facts_by_spo.reserve(n);
            for (i, row) in rows.iter().enumerate() {
                if let Some(id_val) = row.get_str("id").and_then(Cell::text_shared) {
                    by_id_map.insert(id_val, i);
                }
                if let Some(spo) = spo_key(row) {
                    self.facts_by_spo.insert(spo, i);
                }
            }
            return;
        }

        for (i, row) in rows.iter().enumerate() {
            if let Some(id_val) = row.get_str("id").and_then(Cell::text_shared) {
                by_id_map.insert(id_val, i);
            }
        }
    }

    pub fn row_maps_register(&mut self, collection: &str, idx: usize) {
        if (collection == "docs" && idx > self.docs_id.len())
            || (collection == "orders" && idx > self.orders_id.len())
            || (collection == "users" && idx > self.users_id.len())
        {
            self.rebuild_row_maps_collection(collection);
            return;
        }
        if collection == "docs" {
            self.invalidate_docs_cache();
        }
        let Some(row) = self.collections.get(collection).and_then(|c| c.get(idx)) else {
            return;
        };
        Self::register_row_in_maps_inner(
            collection,
            idx,
            row,
            &mut self.by_id,
            &mut self.docs_by_uri,
            &mut self.docs_moved_ids,
            &mut self.retired_doc_ids,
            &mut self.docs_id,
            &mut self.docs_title,
            &mut self.docs_layer,
            &mut self.docs_wing,
            &mut self.orders_id,
            &mut self.orders_user_id,
            &mut self.orders_total,
            &mut self.orders_total_tag,
            &mut self.users_id,
            &mut self.users_email,
        );
    }

    /// Register maps/columns from an already-built row (avoids re-fetch).
    pub fn row_maps_register_row(&mut self, collection: &str, idx: usize, row: &Row) {
        if (collection == "docs" && idx > self.docs_id.len())
            || (collection == "orders" && idx > self.orders_id.len())
            || (collection == "users" && idx > self.users_id.len())
        {
            self.rebuild_row_maps_collection(collection);
            return;
        }
        if collection == "docs" {
            self.invalidate_docs_cache();
        }
        Self::register_row_in_maps_inner(
            collection,
            idx,
            row,
            &mut self.by_id,
            &mut self.docs_by_uri,
            &mut self.docs_moved_ids,
            &mut self.retired_doc_ids,
            &mut self.docs_id,
            &mut self.docs_title,
            &mut self.docs_layer,
            &mut self.docs_wing,
            &mut self.orders_id,
            &mut self.orders_user_id,
            &mut self.orders_total,
            &mut self.orders_total_tag,
            &mut self.users_id,
            &mut self.users_email,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn register_row_in_maps_inner(
        collection: &str,
        idx: usize,
        row: &Row,
        by_id: &mut BTreeMap<String, FxHashMap<Arc<str>, usize>>,
        docs_by_uri: &mut FxHashMap<Arc<str>, usize>,
        docs_moved_ids: &mut smallvec::SmallVec<[(Arc<str>, usize); 16]>,
        retired_doc_ids: &mut smallvec::SmallVec<[Arc<str>; 16]>,
        docs_id: &mut Vec<Arc<str>>,
        docs_title: &mut Vec<Arc<str>>,
        docs_layer: &mut DictColumn,
        docs_wing: &mut DictColumn,
        orders_id: &mut Vec<Arc<str>>,
        orders_user_id: &mut Vec<Arc<str>>,
        orders_total: &mut Vec<f64>,
        orders_total_tag: &mut Vec<u8>,
        users_id: &mut Vec<Arc<str>>,
        users_email: &mut Vec<Arc<str>>,
    ) {
        let id = row.get_str("id").and_then(Cell::text_shared);
        if let Some(ref id) = id {
            if collection == "docs" {
                if !docs_moved_ids.is_empty() {
                    docs_moved_ids.retain(|(k, _)| k != id);
                }
                if !retired_doc_ids.is_empty() {
                    retired_doc_ids.retain(|k| k != id);
                }
            }
            by_id_slot(by_id, collection).insert(Arc::clone(id), idx);
        }
        match collection {
            "docs" => {
                let title = cell_arc_or_empty(row.get_str("title"));
                let did = id.unwrap_or_else(empty_arc_str);
                if let Some(uri) = row.get_str("uri").and_then(Cell::text_shared) {
                    docs_by_uri.insert(uri, idx);
                }
                if idx == docs_id.len() {
                    docs_id.push(did);
                    docs_title.push(title);
                    docs_layer.push_cell(row.get_str("layer"));
                    docs_wing.push_cell(row.get_str("wing"));
                } else {
                    docs_id[idx] = did;
                    docs_title[idx] = title;
                    docs_layer.set_cell(idx, row.get_str("layer"));
                    docs_wing.set_cell(idx, row.get_str("wing"));
                }
            }
            "orders" => {
                let uid = cell_arc_or_empty(row.get_str("user_id"));
                let total_cell = row.get_str("total");
                let total = total_cell.and_then(Cell::as_f64).unwrap_or(0.0);
                let total_tag = order_total_tag(total_cell);
                let did = id.unwrap_or_else(empty_arc_str);
                if idx == orders_id.len() {
                    orders_id.push(did);
                    orders_user_id.push(uid);
                    orders_total.push(total);
                    orders_total_tag.push(total_tag);
                } else {
                    orders_id[idx] = did;
                    orders_user_id[idx] = uid;
                    orders_total[idx] = total;
                    orders_total_tag[idx] = total_tag;
                }
            }
            "users" => {
                let email = cell_arc_or_empty(row.get_str("email"));
                let did = id.unwrap_or_else(empty_arc_str);
                if idx == users_id.len() {
                    users_id.push(did);
                    users_email.push(email);
                } else {
                    users_id[idx] = did;
                    users_email[idx] = email;
                }
            }
            _ => {}
        }
    }

    /// Append-only slab: register `[start, start+rows.len())` from the given rows.
    pub fn row_maps_register_slab(&mut self, collection: &str, start: usize, rows: &[Row]) {
        if collection == "docs" {
            self.invalidate_docs_cache();
        }
        if rows.is_empty() {
            return;
        }
        self.row_maps_reserve(collection, rows.len());
        if collection == "docs" {
            if self.docs_id.len() != start {
                self.rebuild_row_maps_collection("docs");
                if self.docs_id.len() != start {
                    for (i, row) in rows.iter().enumerate() {
                        self.row_maps_register_row(collection, start + i, row);
                    }
                    return;
                }
            }
            let by_id = by_id_slot(&mut self.by_id, collection);
            let first = &rows[0];
            let uniform = first.shape_arc().is_some_and(|fs| {
                rows[1..]
                    .iter()
                    .all(|r| r.shape_arc().is_some_and(|s| Arc::ptr_eq(s, fs)))
            });
            if uniform {
                let fshape = first.shape_arc().unwrap();
                let id_pos = fshape.position("id");
                let uri_pos = fshape.position("uri");
                let title_pos = fshape.position("title");
                let layer_pos = fshape.position("layer");
                let wing_pos = fshape.position("wing");
                for (i, row) in rows.iter().enumerate() {
                    let idx = start + i;
                    let cells = row.cells_slice();
                    let id_arc = cell_arc_or_empty(id_pos.map(|p| &cells[p]));
                    let uri_arc = uri_pos.and_then(|p| cells[p].text_shared());
                    let title_arc = cell_arc_or_empty(title_pos.map(|p| &cells[p]));
                    if !id_arc.is_empty() {
                        by_id.insert(Arc::clone(&id_arc), idx);
                    }
                    if let Some(uri) = uri_arc {
                        self.docs_by_uri.insert(uri, idx);
                    }
                    self.docs_id.push(id_arc);
                    self.docs_title.push(title_arc);
                    self.docs_layer.push_cell(layer_pos.map(|p| &cells[p]));
                    self.docs_wing.push_cell(wing_pos.map(|p| &cells[p]));
                }
                return;
            }
            for (i, row) in rows.iter().enumerate() {
                let idx = start + i;
                let mut found: [Option<&Cell>; 5] = [None; 5];
                for (field, value) in row {
                    let slot = match field.as_str() {
                        "id" => 0,
                        "uri" => 1,
                        "title" => 2,
                        "layer" => 3,
                        "wing" => 4,
                        _ => continue,
                    };
                    found[slot] = Some(value);
                }
                if let Some(id) = found[0].and_then(Cell::text_shared) {
                    by_id.insert(Arc::clone(&id), idx);
                    self.docs_id.push(id);
                } else {
                    self.docs_id.push(empty_arc_str());
                }
                if let Some(uri) = found[1].and_then(Cell::text_shared) {
                    self.docs_by_uri.insert(uri, idx);
                }
                self.docs_title.push(cell_arc_or_empty(found[2]));
                self.docs_layer.push_cell(found[3]);
                self.docs_wing.push_cell(found[4]);
            }
            return;
        }
        if collection == "orders" && self.orders_id.len() == start {
            let by_id = by_id_slot(&mut self.by_id, collection);
            let first = &rows[0];
            let uniform = first.shape_arc().is_some_and(|fs| {
                rows[1..]
                    .iter()
                    .all(|r| r.shape_arc().is_some_and(|s| Arc::ptr_eq(s, fs)))
            });
            if uniform {
                let fshape = first.shape_arc().unwrap();
                let id_pos = fshape.position("id");
                let uid_pos = fshape.position("user_id");
                let total_pos = fshape.position("total");
                for (i, row) in rows.iter().enumerate() {
                    let idx = start + i;
                    let cells = row.cells_slice();
                    let id = cell_arc_or_empty(id_pos.map(|p| &cells[p]));
                    let uid = cell_arc_or_empty(uid_pos.map(|p| &cells[p]));
                    let total_cell = total_pos.map(|p| &cells[p]);
                    let total = total_cell.and_then(Cell::as_f64).unwrap_or(0.0);
                    let total_tag = order_total_tag(total_cell);
                    if !id.is_empty() {
                        by_id.insert(Arc::clone(&id), idx);
                    }
                    self.orders_id.push(id);
                    self.orders_user_id.push(uid);
                    self.orders_total.push(total);
                    self.orders_total_tag.push(total_tag);
                }
                return;
            }
            for (i, row) in rows.iter().enumerate() {
                let idx = start + i;
                let id = cell_arc_or_empty(row.get_str("id"));
                let uid = cell_arc_or_empty(row.get_str("user_id"));
                let total_cell = row.get_str("total");
                let total = total_cell.and_then(Cell::as_f64).unwrap_or(0.0);
                let total_tag = order_total_tag(total_cell);
                if !id.is_empty() {
                    by_id.insert(Arc::clone(&id), idx);
                }
                self.orders_id.push(id);
                self.orders_user_id.push(uid);
                self.orders_total.push(total);
                self.orders_total_tag.push(total_tag);
            }
            return;
        }
        if collection == "users" && self.users_id.len() == start {
            let by_id = by_id_slot(&mut self.by_id, collection);
            let first = &rows[0];
            let uniform = first.shape_arc().is_some_and(|fs| {
                rows[1..]
                    .iter()
                    .all(|r| r.shape_arc().is_some_and(|s| Arc::ptr_eq(s, fs)))
            });
            if uniform {
                let fshape = first.shape_arc().unwrap();
                let id_pos = fshape.position("id");
                let email_pos = fshape.position("email");
                for (i, row) in rows.iter().enumerate() {
                    let idx = start + i;
                    let cells = row.cells_slice();
                    let id = cell_arc_or_empty(id_pos.map(|p| &cells[p]));
                    let email = cell_arc_or_empty(email_pos.map(|p| &cells[p]));
                    if !id.is_empty() {
                        by_id.insert(Arc::clone(&id), idx);
                    }
                    self.users_id.push(id);
                    self.users_email.push(email);
                }
                return;
            }
            for (i, row) in rows.iter().enumerate() {
                let idx = start + i;
                let id = cell_arc_or_empty(row.get_str("id"));
                let email = cell_arc_or_empty(row.get_str("email"));
                if !id.is_empty() {
                    by_id.insert(Arc::clone(&id), idx);
                }
                self.users_id.push(id);
                self.users_email.push(email);
            }
            return;
        }
        if !matches!(collection, "docs" | "orders" | "users" | "facts") {
            let by_id = by_id_slot(&mut self.by_id, collection);
            for (i, row) in rows.iter().enumerate() {
                if let Some(id) = row.get_str("id").and_then(Cell::text_shared) {
                    by_id.insert(id, start + i);
                }
            }
            return;
        }
        for (i, row) in rows.iter().enumerate() {
            self.row_maps_register_row(collection, start + i, row);
        }
    }

    /// Reserve row-map capacity before a bulk insert.
    pub fn row_maps_reserve(&mut self, collection: &str, additional: usize) {
        self.by_id
            .entry(collection.to_string())
            .or_default()
            .reserve(additional);
        if collection == "docs" {
            if !self.docs_by_uri.is_empty() || additional < 512 {
                self.docs_by_uri.reserve(additional);
            }
            self.docs_id.reserve(additional);
            self.docs_title.reserve(additional);
            self.docs_layer.reserve(additional);
            self.docs_wing.reserve(additional);
        }
        if collection == "orders" {
            self.orders_id.reserve(additional);
            self.orders_user_id.reserve(additional);
            self.orders_total.reserve(additional);
            self.orders_total_tag.reserve(additional);
        }
        if collection == "users" {
            self.users_id.reserve(additional);
            self.users_email.reserve(additional);
        }
    }

    /// Sync maps / SoA after an **in-place** row update. Identity fields are immutable,
    /// so the normal path only rewrites the slots and keys of this one row; a moved
    /// `id`/`uri` (owned collections aside) falls back to rebuilding the collection.
    pub fn row_maps_sync_updated(
        &mut self,
        collection: &str,
        idx: usize,
        before: &Row,
        after: &Row,
    ) {
        if collection == "docs" {
            if before.get_str("title") != after.get_str("title") {
                self.invalidate_docs_cache();
            } else {
                self.docs_epoch = next_docs_epoch();
            }
        }
        let id = row_text(after, "id");
        let identity_moved =
            row_text(before, "id") != id || row_text(before, "uri") != row_text(after, "uri");
        let stale_slot = id.is_some_and(|key| self.row_index(collection, key) != Some(idx));
        if identity_moved || stale_slot {
            self.rebuild_row_maps_collection(collection);
            return;
        }
        // Identity keys already address this slot. Re-inserting them would
        // allocate fresh id/uri strings for every non-identity field update.
        match collection {
            "docs"
                if idx < self.docs_title.len()
                    && idx < self.docs_layer.len()
                    && idx < self.docs_wing.len() =>
            {
                self.docs_title[idx] = cell_arc_or_empty(after.get_str("title"));
                self.docs_layer.set_cell(idx, after.get_str("layer"));
                self.docs_wing.set_cell(idx, after.get_str("wing"));
            }
            "orders"
                if idx < self.orders_user_id.len()
                    && idx < self.orders_total.len()
                    && idx < self.orders_total_tag.len() =>
            {
                self.orders_user_id[idx] = cell_arc_or_empty(after.get_str("user_id"));
                let total_cell = after.get_str("total");
                self.orders_total[idx] = total_cell.and_then(Cell::as_f64).unwrap_or(0.0);
                self.orders_total_tag[idx] = order_total_tag(total_cell);
            }
            "users" if idx < self.users_email.len() => {
                self.users_email[idx] = cell_arc_or_empty(after.get_str("email"));
            }
            "docs" | "orders" | "users" => self.rebuild_row_maps_collection(collection),
            _ => {}
        }
    }

    #[inline]
    pub fn sync_docs_wing_only(&mut self, idx: usize, wing: Arc<str>) {
        if idx < self.docs_wing.len() {
            self.docs_wing.set(idx, intern_wing(wing));
        }
    }

    #[inline]
    pub fn sync_docs_wing_str(&mut self, idx: usize, wing: &str) {
        if idx < self.docs_wing.len() {
            self.docs_wing.set_str(idx, wing);
        }
    }

    pub fn index_insert_at(&mut self, collection: &str, row_idx: usize) -> Result<(), Error> {
        if self.indexes.is_empty() {
            return Ok(());
        }
        let Some(row) = self.collections.get(collection).and_then(|c| c.get(row_idx)) else {
            return Ok(());
        };
        for idx in self.indexes.values_mut() {
            if idx.def.collection == collection
                && let Err(e) = idx.insert_at(row_idx, row)
            {
                return Err(Error::runtime(e));
            }
        }
        Ok(())
    }

    pub fn index_insert_row(
        &mut self,
        collection: &str,
        row_idx: usize,
        row: &Row,
    ) -> Result<(), Error> {
        for idx in self.indexes.values_mut() {
            if idx.def.collection == collection
                && let Err(e) = idx.insert_at(row_idx, row)
            {
                return Err(Error::runtime(e));
            }
        }
        Ok(())
    }

    /// Batch secondary-index inserts for a freshly appended slab `[start, start+rows.len())`.
    pub fn index_insert_slab(
        &mut self,
        collection: &str,
        start: usize,
        rows: &[Row],
    ) -> Result<(), Error> {
        if rows.is_empty() {
            return Ok(());
        }
        for idx in self.indexes.values_mut() {
            if idx.def.collection == collection {
                if rows.len() > 1 {
                    if let Err(e) = idx.insert_slab_batch(start, rows) {
                        return Err(Error::runtime(e));
                    }
                } else if let Err(e) = idx.insert_at_new(start, &rows[0]) {
                    return Err(Error::runtime(e));
                }
            }
        }
        Ok(())
    }

    pub fn maintain_insert_slab(
        &mut self,
        collection: &str,
        start: usize,
        built: &[Row],
    ) -> Result<(), Error> {
        if collection == "docs" {
            self.flush_fts_deferred_docs();
        }
        self.collection_append_mut(collection).reserve(built.len());
        self.row_maps_reserve(collection, built.len());
        let has_unique = self
            .indexes
            .values()
            .any(|idx| idx.def.collection == collection && idx.def.unique);
        if collection == "docs"
            && built.len() >= 256
            && !has_unique
            && self.docs_id.len() == start
            && self.fts.contains_key(collection)
        {
            self.invalidate_docs_cache();
            let indexes = &mut self.indexes;
            let fts_opt = self.fts.get_mut(collection);
            let hnsw_opt = self.hnsw.get_mut(collection);
            let by_id = by_id_slot(&mut self.by_id, collection);
            let docs_by_uri = &mut self.docs_by_uri;
            let docs_id = &mut self.docs_id;
            let docs_title = &mut self.docs_title;
            let docs_layer = &mut self.docs_layer;
            let docs_wing = &mut self.docs_wing;

            let has_fts = fts_opt.is_some();
            let ((), idx_res, ()) = crate::work_steal::steal3(
                crate::work_steal::StealLane::MaintFts,
                has_fts,
                move || {
                    if let Some(fts) = fts_opt {
                        fts.append_slab(start, built);
                    }
                },
                crate::work_steal::StealLane::MaintIdx,
                move || -> Result<(), Error> {
                    for idx in indexes.values_mut() {
                        if idx.def.collection == collection
                            && let Err(e) = idx.insert_slab_batch_no_reverse(start, built)
                        {
                            return Err(Error::runtime(e));
                        }
                    }
                    Ok(())
                },
                move || {
                    if let Some(hnsw) = hnsw_opt {
                        for (i, row) in built.iter().enumerate() {
                            if let Some(Cell::Vec(v)) = row.get_str("embedding") {
                                hnsw.insert(start + i, v.clone());
                            }
                        }
                    }

                    let keep_uri = !docs_by_uri.is_empty() || built.len() < 512;
                    let first = &built[0];
                    let same_shape = first.shape_arc().is_some_and(|fs| {
                        built[1..]
                            .iter()
                            .all(|r| r.shape_arc().is_some_and(|s| Arc::ptr_eq(s, fs)))
                    });
                    if same_shape {
                        let fshape = first.shape_arc().unwrap();
                        let id_pos = fshape.position("id");
                        let uri_pos = if keep_uri { fshape.position("uri") } else { None };
                        let title_pos = fshape.position("title");
                        let layer_pos = fshape.position("layer");
                        let wing_pos = fshape.position("wing");
                        for (i, row) in built.iter().enumerate() {
                            let idx = start + i;
                            let cells = row.cells_slice();
                            let id_arc = cell_arc_or_empty(id_pos.map(|p| &cells[p]));
                            let uri_arc = uri_pos.and_then(|p| cells[p].text_shared());
                            let title_arc = cell_arc_or_empty(title_pos.map(|p| &cells[p]));

                            if !id_arc.is_empty() {
                                by_id.insert(Arc::clone(&id_arc), idx);
                            }
                            if let Some(uri) = uri_arc {
                                docs_by_uri.insert(uri, idx);
                            }
                            docs_id.push(id_arc);
                            docs_title.push(title_arc);
                            docs_layer.push_cell(layer_pos.map(|p| &cells[p]));
                            docs_wing.push_cell(wing_pos.map(|p| &cells[p]));
                        }
                    } else {
                        for (i, row) in built.iter().enumerate() {
                            let idx = start + i;
                            let mut found: [Option<&Cell>; 5] = [None; 5];
                            for (field, value) in row {
                                let slot = match field.as_str() {
                                    "id" => 0,
                                    "uri" if keep_uri => 1,
                                    "title" => 2,
                                    "layer" => 3,
                                    "wing" => 4,
                                    _ => continue,
                                };
                                found[slot] = Some(value);
                            }
                            if let Some(id) = found[0].and_then(Cell::text_shared) {
                                by_id.insert(Arc::clone(&id), idx);
                                docs_id.push(id);
                            } else {
                                docs_id.push(empty_arc_str());
                            }
                            if let Some(uri) = found[1].and_then(Cell::text_shared) {
                                docs_by_uri.insert(uri, idx);
                            }
                            docs_title.push(cell_arc_or_empty(found[2]));
                            docs_layer.push_cell(found[3]);
                            docs_wing.push_cell(found[4]);
                        }
                    }
                },
            );
            return idx_res;
        }
        self.index_insert_slab(collection, start, built)?;
        self.fts_insert_slab(collection, start, built);
        self.hnsw_insert_slab(collection, start, built);
        self.row_maps_register_slab(collection, start, built);
        Ok(())
    }

    /// Swap-remove one row's index entries, moving `last` into `p`.
    pub fn index_swap_remove(&mut self, collection: &str, p: usize, last: usize) {
        if self.indexes.is_empty() {
            return;
        }
        for idx in self.indexes.values_mut() {
            if idx.def.collection == collection {
                idx.swap_remove_at(p, last);
            }
        }
    }

    /// Swap-remove one row's index entries given `doomed` and the moved `tail` row now at `p`.
    pub fn index_swap_remove_rows(
        &mut self,
        collection: &str,
        p: usize,
        doomed: &Row,
        last: usize,
    ) {
        if self.indexes.is_empty() {
            return;
        }
        let Some(tail) = self.collections.get(collection).and_then(|c| c.get(p)) else {
            return;
        };
        for idx in self.indexes.values_mut() {
            if idx.def.collection == collection {
                idx.swap_remove_rows(p, doomed, last, tail);
            }
        }
    }

    /// Update one row's index entries given `before` and `after`.
    pub fn index_update_row(
        &mut self,
        collection: &str,
        row_idx: usize,
        before: &Row,
        after: &Row,
    ) -> Result<(), Error> {
        if self.indexes.is_empty() {
            return Ok(());
        }
        for idx in self.indexes.values_mut() {
            if idx.def.collection == collection
                && let Err(e) = idx.update_row(row_idx, before, after)
            {
                return Err(Error::runtime(e));
            }
        }
        Ok(())
    }

    /// Drop a position from every index of `collection`.
    pub fn index_remove_at(&mut self, collection: &str, row_idx: usize) {
        if self.indexes.is_empty() {
            return;
        }
        let row = self
            .collections
            .get(collection)
            .and_then(|c| c.get(row_idx));
        for idx in self.indexes.values_mut() {
            if idx.def.collection == collection {
                if let Some(r) = row {
                    idx.remove_row(row_idx, r);
                } else {
                    idx.remove_at(row_idx);
                }
            }
        }
    }

    /// Drop one row's index entries, given the row itself.
    pub fn index_remove_row(&mut self, collection: &str, row_idx: usize, row: &Row) {
        if self.indexes.is_empty() {
            return;
        }
        for idx in self.indexes.values_mut() {
            if idx.def.collection == collection {
                idx.remove_row(row_idx, row);
            }
        }
    }

    pub fn rebuild_indexes(&mut self) {
        self.indexes.clear();
        self.deferred_doc_wing_updates.clear();
        let labels: smallvec::SmallVec<[String; 4]> = self.extra_indexes.keys().cloned().collect();
        if labels.len() >= 2 && self.collections.values().map(Vec::len).sum::<usize>() >= 2048 {
            let built: Vec<Option<(String, LiveIndex)>> = std::thread::scope(|s| {
                let store_ref = &*self;
                let handles: Vec<_> = labels
                    .iter()
                    .map(|label| {
                        let label = label.clone();
                        s.spawn(move || {
                            let snap = store_ref.extra_indexes.get(&label)?;
                            let def = index_def_of(snap);
                            let mut live = LiveIndex::new(def);
                            if !store_ref.is_disk_backed(&snap.collection) {
                                let rows = store_ref.collection(&snap.collection);
                                if rows.len() > 1 && live.def.pred.is_none() {
                                    let _ = live.insert_slab_batch_no_reverse(0, rows);
                                } else {
                                    for (i, row) in rows.iter().enumerate() {
                                        let _ = live.insert_at_new(i, row);
                                    }
                                }
                                #[cfg(feature = "parallel")]
                                live.build_bloom_filter();
                            }
                            Some((label, live))
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().ok().flatten())
                    .collect()
            });
            for (label, live) in built.into_iter().flatten() {
                self.indexes.insert(label, live);
            }
            return;
        }
        for label in labels {
            let Some(snap) = self.extra_indexes.get(&label) else {
                continue;
            };
            let def = index_def_of(snap);
            let mut live = LiveIndex::new(def);
            if !self.is_disk_backed(&snap.collection) {
                let rows = self.collection(&snap.collection);
                if rows.len() > 1 && live.def.pred.is_none() {
                    let _ = live.insert_slab_batch_no_reverse(0, rows);
                } else {
                    for (i, row) in rows.iter().enumerate() {
                        let _ = live.insert_at_new(i, row);
                    }
                }

                // Build bloom filter for fast negative lookups
                #[cfg(feature = "parallel")]
                live.build_bloom_filter();
            }

            self.indexes.insert(label, live);
        }
    }

    /// Load checkpointed posting lists when gen/nrows/fields match; ignore stale files.
    /// Cold disk-backed collections stay lazy until the first lexical or hybrid query.
    pub(super) fn try_load_fts(&mut self, dir: &Path, catalog: &crate::catalog::Catalog) {
        for cname in catalog.collections.keys() {
            let fields = crate::fts::fts_fields(catalog, cname);
            if fields.is_empty() {
                continue;
            }
            let nrows = self.get_col_count(cname) as u64;
            if self.is_disk_backed(cname) && !self.is_native_disk() {
                self.cold_fts_disk.insert(
                    cname.clone(),
                    ColdFtsDisk {
                        dir: dir.to_path_buf(),
                        generation: self.r#gen,
                        expected_rows: nrows,
                        fields,
                        index: OnceLock::new(),
                    },
                );
                continue;
            }
            match crate::fts::read_fts(dir, cname) {
                Ok((generation, file_rows, idx))
                    if generation == self.r#gen && file_rows == nrows && idx.fields == fields =>
                {
                    self.fts.insert(cname.clone(), idx);
                }
                _ => {}
            }
        }
    }

    pub(super) fn write_fts_files(&mut self, dir: &Path) -> Result<(), Error> {
        self.flush_fts_deferred_docs();
        let mut keep = Vec::new();
        let rows_per_collection: Vec<(String, u64)> = self
            .fts
            .keys()
            .map(|name| (name.clone(), self.get_col_count(name) as u64))
            .collect();
        let generation = self.r#gen;
        for (name, nrows) in rows_per_collection {
            if let Some(idx) = self.fts.get_mut(&name) {
                crate::fts::write_fts_ext(dir, &name, idx, generation, nrows, false)?;
            }
            keep.push(name);
        }
        let cold_entries: Vec<(String, u64)> = self
            .cold_fts_disk
            .keys()
            .map(|name| (name.clone(), self.get_col_count(name) as u64))
            .collect();
        if !cold_entries.is_empty() {
            let eng = self.disk_engine_read();
            for (name, nrows) in &cold_entries {
                if let Some(cold) = self.cold_fts_disk.get(name) {
                    let idx = cold.get_or_init(eng, name);
                    crate::fts::write_fts_readonly(dir, name, &idx, generation, *nrows, false)?;
                    keep.push(name.clone());
                }
            }
            for (name, nrows) in cold_entries {
                if let Some(cold) = self.cold_fts_disk.get_mut(&name) {
                    cold.dir = dir.to_path_buf();
                    cold.generation = generation;
                    cold.expected_rows = nrows;
                    cold.index = OnceLock::new();
                }
            }
        }
        crate::fts::prune_fts(dir, &keep)?;
        if !keep.is_empty() {
            persist::sync_dir_checked(&crate::fts::fts_dir(dir))?;
        }
        Ok(())
    }

    /// Rebuild FTS postings from catalog `fts` fields (memory / missing durable blob).
    pub fn rebuild_fts(&mut self, catalog: &crate::catalog::Catalog) {
        if !self.fts.is_empty() {
            self.fts.retain(|k, _| catalog.collections.contains_key(k));
        }
        if !self.cold_fts_disk.is_empty() {
            self.cold_fts_disk
                .retain(|k, _| catalog.collections.contains_key(k));
        }
        if !self.dirty_fts_disk.is_empty() {
            self.dirty_fts_disk
                .retain(|k, _| catalog.collections.contains_key(k));
        }
        for (cname, cdef) in &catalog.collections {
            if !cdef.has_fts() {
                if !self.fts.is_empty() {
                    self.fts.remove(cname);
                }
                if !self.cold_fts_disk.is_empty() {
                    self.cold_fts_disk.remove(cname);
                }
                if !self.dirty_fts_disk.is_empty() {
                    self.dirty_fts_disk.remove(cname);
                }
                continue;
            }
            if !self.cold_fts_disk.is_empty() {
                self.cold_fts_disk.remove(cname);
            }
            if !self.dirty_fts_disk.is_empty() {
                self.dirty_fts_disk.remove(cname);
            }
            let mut existing = if self.fts.is_empty() {
                None
            } else {
                self.fts.remove(cname)
            };
            if cname == "docs"
                && existing.is_none()
                && !self.is_disk_backed("docs")
                && self.collections.get("docs").is_none_or(Vec::is_empty)
                && is_default_docs_fts_fields(cdef)
            {
                self.fts.insert(cname.clone(), default_docs_fts().clone());
                continue;
            }
            let fields: Vec<String> = cdef
                .fields
                .iter()
                .filter(|(_, f)| f.fts)
                .map(|(n, _)| n.clone())
                .collect();
            let rows = self.collection(cname);
            let idx = if let Some(mut fts) = existing.take() {
                fts.rebuild_in_place(rows, &fields);
                fts
            } else if rows.is_empty() && cname == "docs" && fields == ["body", "title"] {
                default_docs_fts().clone()
            } else {
                crate::fts::FtsIndex::build(rows, &fields)
            };
            self.fts.insert(cname.clone(), idx);
        }
    }

    /// Rebuild only collections that have no live posting list.
    pub fn ensure_fts(&mut self, catalog: &crate::catalog::Catalog) {
        for (cname, cdef) in &catalog.collections {
            if !cdef.has_fts() {
                if !self.fts.is_empty() {
                    self.fts.remove(cname);
                }
                if !self.cold_fts_disk.is_empty() {
                    self.cold_fts_disk.remove(cname);
                }
                continue;
            }
            if self.fts.contains_key(cname) || self.cold_fts_disk.contains_key(cname) {
                continue;
            }
            if self.is_disk_backed(cname) {
                if self.get_col_count(cname) == 0 {
                    let idx = if cname == "docs" && is_default_docs_fts_fields(cdef) {
                        default_docs_fts().clone()
                    } else {
                        let fields: Vec<String> = cdef
                            .fields
                            .iter()
                            .filter(|(_, f)| f.fts)
                            .map(|(n, _)| n.clone())
                            .collect();
                        crate::fts::FtsIndex::build(&[], &fields)
                    };
                    self.fts.insert(cname.clone(), idx);
                    continue;
                }
                if self.is_native_disk() || self.dirty_fts_disk.contains_key(cname) {
                    continue;
                }
            } else if cname == "docs"
                && self.collections.get("docs").is_none_or(Vec::is_empty)
                && is_default_docs_fts_fields(cdef)
            {
                self.fts.insert(cname.clone(), default_docs_fts().clone());
                continue;
            }
            let fields: Vec<String> = cdef
                .fields
                .iter()
                .filter(|(_, f)| f.fts)
                .map(|(n, _)| n.clone())
                .collect();
            let rows = self.collection(cname);
            self.fts
                .insert(cname.clone(), crate::fts::FtsIndex::build(rows, &fields));
        }
    }

    pub fn rebuild_fts_collection(&mut self, catalog: &crate::catalog::Catalog, collection: &str) {
        let Some(cdef) = catalog.collections.get(collection) else {
            self.fts.remove(collection);
            self.cold_fts_disk.remove(collection);
            self.dirty_fts_disk.remove(collection);
            return;
        };
        if !cdef.has_fts() {
            self.fts.remove(collection);
            self.cold_fts_disk.remove(collection);
            self.dirty_fts_disk.remove(collection);
            return;
        };
        self.cold_fts_disk.remove(collection);
        self.dirty_fts_disk.remove(collection);
        if collection == "docs"
            && !self.is_disk_backed("docs")
            && self.collections.get("docs").is_none_or(Vec::is_empty)
            && is_default_docs_fts_fields(cdef)
        {
            self.fts
                .insert(collection.to_string(), default_docs_fts().clone());
            return;
        }
        let fields: Vec<String> = cdef
            .fields
            .iter()
            .filter(|(_, f)| f.fts)
            .map(|(n, _)| n.clone())
            .collect();
        let rows = self.collection(collection);
        self.fts.insert(
            collection.to_string(),
            crate::fts::FtsIndex::build(rows, &fields),
        );
    }

    pub fn fts_insert_at(&mut self, collection: &str, row_idx: usize) {
        if collection == "docs" {
            self.flush_fts_deferred_docs();
        }
        if let (Some(fts), Some(row)) = (
            self.fts.get_mut(collection),
            self.collections.get(collection).and_then(|c| c.get(row_idx)),
        ) {
            fts.insert_row(row_idx, row);
        }
    }

    /// Register one row's postings at `row_idx`, given the row itself.
    pub fn fts_insert_row(&mut self, collection: &str, row_idx: usize, row: &Row) {
        if collection == "docs" {
            self.flush_fts_deferred_docs();
        }
        if let Some(fts) = self.fts.get_mut(collection) {
            fts.insert_row(row_idx, row);
        }
    }

    pub fn fts_insert_slab(&mut self, collection: &str, start: usize, rows: &[Row]) {
        if collection == "docs" {
            self.flush_fts_deferred_docs();
        }
        let Some(fts) = self.fts.get_mut(collection) else {
            return;
        };
        fts.append_slab(start, rows);
    }

    pub fn hnsw_insert_slab(&mut self, collection: &str, start: usize, rows: &[Row]) {
        let Some(hnsw) = self.hnsw.get_mut(collection) else {
            return;
        };
        for (i, row) in rows.iter().enumerate() {
            if let Some(Cell::Vec(v)) = row.get("embedding") {
                hnsw.insert(start + i, v.clone());
            }
        }
    }

    pub fn build_hnsw(&mut self, collection: &str, m: usize, ef: usize) {
        let mut index = crate::embed::VectorIndex::new_f32(m, ef);
        if let Some(rows) = self.collections.get(collection) {
            for (i, row) in rows.iter().enumerate() {
                if let Some(Cell::Vec(v)) = row.get("embedding") {
                    index.insert(i, v.clone());
                }
            }
        }
        self.hnsw.insert(collection.to_string(), index);
    }

    pub fn build_hnsw_sq8(&mut self, collection: &str, m: usize, ef: usize) {
        let mut index = crate::embed::VectorIndex::new_sq8(m, ef);
        if let Some(rows) = self.collections.get(collection) {
            for (i, row) in rows.iter().enumerate() {
                if let Some(Cell::Vec(v)) = row.get("embedding") {
                    index.insert(i, v.clone());
                }
            }
        }
        self.hnsw.insert(collection.to_string(), index);
    }

    pub fn quantize_hnsw(&mut self, collection: &str) -> bool {
        if let Some(idx) = self.hnsw.get_mut(collection) {
            *idx = idx.to_sq8();
            true
        } else {
            false
        }
    }

    /// Resident memory in bytes of the HNSW index for `collection`, if built.
    pub fn hnsw_resident_memory(&self, collection: &str) -> Option<usize> {
        self.hnsw.get(collection).map(|idx| idx.resident_memory())
    }

    /// Drop the postings of the row currently at `row_idx`.
    pub fn fts_remove_at(&mut self, collection: &str, row_idx: usize) {
        if !self.fts.contains_key(collection) {
            return;
        }
        if collection == "docs" {
            self.flush_fts_deferred_docs();
        }
        if let (Some(fts), Some(row)) = (
            self.fts.get_mut(collection),
            self.collections.get(collection).and_then(|c| c.get(row_idx)),
        ) {
            fts.remove_row(row_idx, row);
        }
    }

    /// Drop one row's postings, given the row itself: only that row's tokens are
    /// visited, so the cost is per-row rather than per-vocabulary.
    pub fn fts_remove_row(&mut self, collection: &str, row_idx: usize, row: &Row) {
        if collection == "docs" {
            self.flush_fts_deferred_docs();
        }
        if let Some(fts) = self.fts.get_mut(collection) {
            fts.remove_row(row_idx, row);
        }
    }

    /// Re-point a row's postings between slots after a swap-move, tokenizing it
    /// once rather than once per edit.
    pub fn fts_move_row(&mut self, collection: &str, from: usize, to: usize, row: &Row) {
        if collection == "docs" {
            self.flush_fts_deferred_docs();
        }
        if let Some(fts) = self.fts.get_mut(collection) {
            fts.move_row(from, to, row);
        }
        if let Some(hnsw) = self.hnsw.get_mut(collection) {
            hnsw.move_id(from, to);
        }
    }

    /// Re-point a single row's postings after an in-place field update, given
    /// the row as it was before the write.
    pub fn fts_sync_at(&mut self, collection: &str, row_idx: usize, before: &Row) {
        if collection == "docs" {
            self.flush_fts_deferred_docs();
        }
        if let (Some(fts), Some(row)) = (
            self.fts.get_mut(collection),
            self.collections.get(collection).and_then(|c| c.get(row_idx)),
        ) {
            fts.sync_row(row_idx, before, row);
        }
    }

    /// Rebuild one collection's FTS using existing field list (after delete / compact).
    pub fn rebuild_fts_inplace(&mut self, collection: &str) {
        if !self.is_disk_backed(collection) {
            let rows = self
                .collections
                .get(collection)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if let Some(fts) = self.fts.get_mut(collection) {
                let fields = fts.fields.clone();
                fts.rebuild_in_place(rows, &fields);
            }
            return;
        }
        let Some(fields) = self.fts.get(collection).map(|f| f.fields.clone()) else {
            return;
        };
        let rows = self.collection(collection);
        self.fts.insert(
            collection.to_string(),
            crate::fts::FtsIndex::build(rows, &fields),
        );
    }

    pub fn rebuild_indexes_collection(&mut self, collection: &str) {
        if collection == "docs" {
            self.deferred_doc_wing_updates.clear();
        }
        let labels: smallvec::SmallVec<[String; 4]> = self
            .indexes
            .iter()
            .filter(|(_, idx)| idx.def.collection == collection)
            .map(|(k, _)| k.clone())
            .collect();
        if labels.is_empty() {
            return;
        }
        if !self.is_disk_backed(collection) {
            let rows = self
                .collections
                .get(collection)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            for label in labels {
                let def = if let Some(existing) = self.indexes.get(&label) {
                    existing.def.clone()
                } else if let Some(snap) = self.extra_indexes.get(&label) {
                    index_def_of(snap)
                } else {
                    continue;
                };
                let mut live = LiveIndex::new(def);
                if live.def.pred.is_none() {
                    let _ = live.insert_slab_batch_no_reverse(0, rows);
                } else {
                    for (i, row) in rows.iter().enumerate() {
                        let _ = live.insert_at(i, row);
                    }
                }
                self.indexes.insert(label, live);
            }
            return;
        }
        let rows = self.collection(collection).to_vec();
        for label in labels {
            let def = if let Some(existing) = self.indexes.get(&label) {
                existing.def.clone()
            } else if let Some(snap) = self.extra_indexes.get(&label) {
                index_def_of(snap)
            } else {
                continue;
            };
            let mut live = LiveIndex::new(def);
            if live.def.pred.is_none() {
                let _ = live.insert_slab_batch_no_reverse(0, &rows);
            } else {
                for (i, row) in rows.iter().enumerate() {
                    let _ = live.insert_at(i, row);
                }
            }
            self.indexes.insert(label, live);
        }
    }

    pub fn index_seek(
        &self,
        collection: &str,
        uses: &[crate::index::IndexUse],
        now: i64,
    ) -> Option<Vec<usize>> {
        // A disk-backed collection keeps only an empty placeholder `LiveIndex`; its secondary
        // indexes live in the disk engine. Report "no usable index" so callers scan instead
        // of trusting an empty seek result.
        if self.is_disk_backed(collection) || (collection == "docs" && self.has_deferred_doc_ops())
        {
            return None;
        }
        if uses.is_empty() {
            return None;
        }
        if uses.len() == 1 {
            let use_ = &uses[0];
            let idx = self.indexes.get(&use_.def.label())?;
            if idx.def.collection != collection {
                return None;
            }
            return Some(idx.seek_idxs(use_, now));
        }
        let mut out = Vec::new();
        let mut seen = FxHashSet::default();
        for use_ in uses {
            let idx = self.indexes.get(&use_.def.label())?;
            if idx.def.collection != collection {
                return None;
            }
            idx.seek_each(use_, now, |i| {
                if seen.insert(i) {
                    out.push(i);
                }
            });
        }
        Some(out)
    }

    pub fn index_seek_count(
        &self,
        collection: &str,
        uses: &[crate::index::IndexUse],
        now: i64,
    ) -> Option<usize> {
        // A disk-backed collection keeps only an empty placeholder `LiveIndex`; its secondary
        // indexes live in the disk engine. Report "no usable index" so callers scan instead
        // of trusting an empty seek result.
        if self.is_disk_backed(collection) || (collection == "docs" && self.has_deferred_doc_ops())
        {
            return None;
        }
        if uses.is_empty() {
            return None;
        }
        if uses.len() == 1 {
            let use_ = &uses[0];
            let idx = self.indexes.get(&use_.def.label())?;
            if idx.def.collection != collection {
                return None;
            }
            return Some(idx.seek_count(use_, now));
        }
        // Branches that all target one index with full-key equalities cannot overlap (one key per
        // row), so sum their posting cardinalities instead of materializing every position.
        let label = &uses[0].def.label();
        if uses[1..].iter().all(|u| u.def.label() == *label) {
            let idx = self.indexes.get(label)?;
            if idx.def.collection == collection
                && let Some(count) = idx.eq_union_count(uses, now)
            {
                return Some(count);
            }
        }
        // OR branches may overlap — dedupe via seek.
        Some(self.index_seek(collection, uses, now)?.len())
    }

    /// Count with early termination - returns None if count exceeds threshold
    pub fn index_seek_count_with_threshold(
        &self,
        collection: &str,
        uses: &[crate::index::IndexUse],
        now: i64,
        threshold: usize,
    ) -> Option<usize> {
        // A disk-backed collection keeps only an empty placeholder `LiveIndex`; its secondary
        // indexes live in the disk engine. Report "no usable index" so callers scan instead
        // of trusting an empty seek result.
        if self.is_disk_backed(collection) || (collection == "docs" && self.has_deferred_doc_ops())
        {
            return None;
        }
        if uses.is_empty() {
            return None;
        }
        if uses.len() == 1 {
            let use_ = &uses[0];
            let idx = self.indexes.get(&use_.def.label())?;
            if idx.def.collection != collection {
                return None;
            }
            return idx.seek_count_with_early_termination(use_, now, threshold);
        }
        // For multiple uses, fall back to full seek
        Some(self.index_seek(collection, uses, now)?.len())
    }
}


/// The id map of `collection`, created on first use. Looked up by `&str` first: the
/// `entry` form allocated the collection name on every insert statement.
#[inline]
fn by_id_slot<'a>(
    by_id: &'a mut BTreeMap<String, FxHashMap<Arc<str>, usize>>,
    collection: &str,
) -> &'a mut FxHashMap<Arc<str>, usize> {
    if !by_id.contains_key(collection) {
        by_id.insert(collection.to_string(), FxHashMap::default());
    }
    by_id.get_mut(collection).expect("slot inserted above")
}

/// The live definition of a persisted index. Its filter is stored as source text; one
/// that no longer parses is dropped, leaving the index unfiltered (every caller has
/// always treated it that way).
pub(crate) fn index_def_of(snap: &IndexSnap) -> crate::catalog::IndexDef {
    crate::catalog::IndexDef {
        collection: snap.collection.clone(),
        unique: snap.unique,
        fields: snap.fields.clone(),
        pred: snap
            .pred_src
            .as_deref()
            .and_then(|src| crate::parse::parse_pred_src(src).ok()),
        bitmap_card_field: None,
    }
}

#[derive(Clone)]
pub struct MemBackup {
    r#gen: u64,
    embed_id: String,
    next_id: u64,
    collections: Arc<BTreeMap<String, Vec<Row>>>,
    edges: EdgeList,
    cold_graph: Option<Arc<DiskGraphSegment>>,
    extra_collections: BTreeMap<String, ColSnap>,
    extra_rels: BTreeMap<String, RelSnap>,
    extra_indexes: BTreeMap<String, IndexSnap>,
    extra_filters: BTreeMap<String, String>,
    extra_owned: BTreeMap<String, Vec<(String, String)>>,
    extra_constraints: BTreeMap<String, crate::constraints::NamedConstraint>,
    hnsw: BTreeMap<String, crate::embed::VectorIndex>,
    disk_tables: Vec<String>,
    fts_cold: BTreeMap<String, crate::fts::FtsIndex>,
    cold_fts_disk: BTreeMap<String, ColdFtsDisk>,
    dirty_fts_disk: BTreeMap<String, Vec<String>>,
    restore_overlay_fts: bool,
}

fn same_row_key(collection: &str, a: &Row, b: &Row) -> bool {
    if collection == "facts" {
        return row_text(a, "s") == row_text(b, "s")
            && row_text(a, "p") == row_text(b, "p")
            && row_text(a, "o") == row_text(b, "o");
    }
    match (row_text(a, "id"), row_text(b, "id")) {
        (Some(x), Some(y)) => x == y,
        _ => row_text(a, "uri")
            .zip(row_text(b, "uri"))
            .is_some_and(|(x, y)| x == y),
    }
}

#[cfg(test)]
mod borrowed_delete_tests {
    use super::*;

    #[test]
    fn doc_slab_registration_matches_single_rows_with_missing_and_nontext_fields() {
        let rows = (0..64)
            .map(|i| {
                let mut row = Row::new();
                for field in ["id", "uri", "title", "layer", "wing", "extra"] {
                    match (i + field.len()) % 4 {
                        0 => {}
                        1 => {
                            row.insert(field, Cell::Null);
                        }
                        2 => {
                            row.insert(field, Cell::Int(i as i64));
                        }
                        _ => {
                            row.insert(field, Cell::text_arc(format!("{field}-{}", i % 9)));
                        }
                    }
                }
                row
            })
            .collect::<Vec<_>>();
        let mut slab = Store::empty("test/8");
        let mut scalar = Store::empty("test/8");
        slab.row_maps_register_slab("docs", 0, &rows);
        for (i, row) in rows.iter().enumerate() {
            scalar.row_maps_register_row("docs", i, row);
        }
        assert_eq!(slab.by_id, scalar.by_id);
        assert_eq!(slab.docs_by_uri, scalar.docs_by_uri);
        assert_eq!(slab.docs_id, scalar.docs_id);
        assert_eq!(slab.docs_title, scalar.docs_title);
        assert_eq!(slab.docs_layer, scalar.docs_layer);
        assert_eq!(slab.docs_wing, scalar.docs_wing);
    }
    use crate::catalog::IndexDef;

    fn seed(collection: &str, rows: Vec<Row>) -> Store {
        let mut store = Store::empty("test");
        store.collections.insert(collection.into(), rows);
        store.rebuild_row_maps();
        for field in ["id", "group"] {
            let mut index = LiveIndex::new(IndexDef {
                collection: collection.into(),
                fields: vec![field.into()],
                unique: field == "id",
                pred: None,
                bitmap_card_field: None,
            });
            for (pos, row) in store.collection(collection).iter().enumerate() {
                index.insert_at_new(pos, row).unwrap();
            }
            store.indexes.insert(field.into(), index);
        }
        let fields = vec!["body".into(), "title".into()];
        store.fts.insert(
            collection.into(),
            crate::fts::FtsIndex::build(store.collection(collection), &fields),
        );
        store
    }

    #[test]
    fn borrowed_moves_match_rebuilt_rows_maps_columns_indexes_and_fts() {
        for collection in ["docs", "orders", "users", "facts", "custom"] {
            let rows = (0..31)
                .map(|i| {
                    Row::from([
                        ("id", Cell::text_arc(format!("id{i}"))),
                        ("uri".into(), Cell::text_arc(format!("uri{i}"))),
                        ("title".into(), Cell::text_arc(format!("shared title{i}"))),
                        ("body".into(), Cell::text_arc(format!("shared unique{i}"))),
                        ("layer".into(), Cell::text_arc(format!("layer{i}"))),
                        ("wing".into(), Cell::text_arc(format!("wing{i}"))),
                        ("user_id".into(), Cell::text_arc(format!("user{i}"))),
                        ("total".into(), Cell::Float(i as f64 + 0.25)),
                        ("email".into(), Cell::text_arc(format!("mail{i}"))),
                        ("s".into(), Cell::text_arc(format!("s{i}"))),
                        ("p".into(), Cell::text_arc("tagged")),
                        ("o".into(), Cell::text_arc(format!("o{i}"))),
                        ("group".into(), Cell::Int(i % 3)),
                    ])
                })
                .collect::<Vec<_>>();
            let mut model = rows.clone();
            let mut store = seed(collection, rows);
            while !model.is_empty() {
                let dead = [0, model.len() / 3, model.len() / 3, usize::MAX];
                let mut valid = dead
                    .into_iter()
                    .filter(|&p| p < model.len())
                    .collect::<Vec<_>>();
                valid.sort_unstable();
                valid.dedup();
                for &pos in valid.iter().rev() {
                    model.swap_remove(pos);
                }
                store.delete_rows_at(collection, &dead);
                let expected = seed(collection, model.clone());
                assert_eq!(
                    store.collection(collection),
                    expected.collection(collection)
                );
                assert_eq!(store.by_id, expected.by_id);
                assert_eq!(store.docs_by_uri, expected.docs_by_uri);
                assert_eq!(store.facts_by_spo, expected.facts_by_spo);
                assert_eq!(store.docs_id, expected.docs_id);
                assert_eq!(store.docs_title, expected.docs_title);
                assert_eq!(store.docs_layer, expected.docs_layer);
                assert_eq!(store.docs_wing, expected.docs_wing);
                assert_eq!(store.orders_id, expected.orders_id);
                assert_eq!(store.orders_user_id, expected.orders_user_id);
                assert_eq!(store.orders_total, expected.orders_total);
                assert_eq!(store.orders_total_tag, expected.orders_total_tag);
                assert_eq!(store.users_id, expected.users_id);
                assert_eq!(store.users_email, expected.users_email);
                assert_eq!(store.facts_s, expected.facts_s);
                assert_eq!(store.facts_p, expected.facts_p);
                assert_eq!(store.facts_o, expected.facts_o);
                for (label, index) in &store.indexes {
                    let mut actual = (*index.forward).clone();
                    for positions in actual.values_mut() {
                        positions.sort_unstable();
                    }
                    assert_eq!(actual, *expected.indexes[label].forward);
                    assert_eq!(index.reverse, expected.indexes[label].reverse);
                }
                for query in std::iter::once("shared".to_string())
                    .chain((0..31).map(|i| format!("unique{i}")))
                {
                    assert_eq!(
                        store.fts[collection].candidate_idxs(&query),
                        expected.fts[collection].candidate_idxs(&query)
                    );
                }
            }
        }
    }

    #[test]
    fn nonparallel_columns_keep_the_rebuild_fallback() {
        let rows = (0..4)
            .map(|i| {
                Row::from([
                    ("id", Cell::text_arc(format!("id{i}"))),
                    ("title".into(), Cell::text_arc(format!("title{i}"))),
                    ("group".into(), Cell::Int(i)),
                ])
            })
            .collect::<Vec<_>>();
        let mut store = seed("docs", rows);
        store.docs_id.clear();
        store.docs_title.clear();
        store.docs_layer.clear();
        store.docs_wing.clear();
        store.delete_rows_at("docs", &[1]);
        let expected = seed("docs", store.collection("docs").to_vec());
        assert_eq!(store.docs_id, expected.docs_id);
        assert_eq!(store.docs_title, expected.docs_title);
        assert_eq!(store.by_id, expected.by_id);
    }

    #[test]
    fn sso_inline_str_and_cell_small_text_semantics() {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        // Size check: Cell must remain 24 bytes
        assert_eq!(std::mem::size_of::<Cell>(), 24);
        assert_eq!(std::mem::size_of::<InlineStr>(), 23);

        // Strings <= 22 bytes become SmallText
        let short = "user_12345";
        let c1 = Cell::from_text(short);
        assert!(matches!(c1, Cell::SmallText(_)));
        assert_eq!(c1.text(), Some(short));

        // Strings > 22 bytes become Text(Arc<str>)
        let long = "this is a very long string that exceeds 22 bytes";
        let c2 = Cell::from_text(long);
        assert!(matches!(c2, Cell::Text(_)));
        assert_eq!(c2.text(), Some(long));

        // Equality between SmallText and Text
        let c_arc = Cell::Text(std::sync::Arc::from(short));
        assert_eq!(c1, c_arc);
        assert_eq!(c_arc, c1);

        // Hashing consistency
        let mut h1 = DefaultHasher::new();
        c1.hash(&mut h1);
        let mut h2 = DefaultHasher::new();
        c_arc.hash(&mut h2);
        assert_eq!(h1.finish(), h2.finish());

        // Zero-cost clone_for_borrow
        let borrowed = c1.clone_for_borrow();
        assert_eq!(borrowed, c1);
        assert!(matches!(borrowed, Cell::SmallText(_)));

        // Serde roundtrip
        let serialized = serde_json::to_string(&c1).unwrap();
        let deserialized: Cell = serde_json::from_str(&serialized).unwrap();
        assert_eq!(c1, deserialized);

        // Boundary tests for 22 bytes exactly
        let s22 = "1234567890123456789012";
        assert_eq!(s22.len(), 22);
        let c22 = Cell::from_text(s22);
        assert!(matches!(c22, Cell::SmallText(_)));

        let s23 = "12345678901234567890123";
        assert_eq!(s23.len(), 23);
        let c23 = Cell::from_text(s23);
        assert!(matches!(c23, Cell::Text(_)));
    }

    #[test]
    fn cell_equality_and_hash_contract_across_all_variants() {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        fn hash_cell(c: &Cell) -> u64 {
            let mut h = DefaultHasher::new();
            c.hash(&mut h);
            h.finish()
        }

        let nan_q = Cell::Float(f64::from_bits(0x7ff8_0000_0000_0000));
        let nan_payload = Cell::Float(f64::from_bits(0x7ff8_0000_0000_0001));
        assert_eq!(nan_q, nan_q.clone());
        assert_eq!(hash_cell(&nan_q), hash_cell(&nan_q.clone()));
        assert_ne!(nan_q, nan_payload);

        // Int(1) and Float(1.0) are distinct Cell variants in Eq/Hash
        let int_one = Cell::Int(1);
        let float_one = Cell::Float(1.0);
        assert_ne!(int_one, float_one);
        assert_ne!(hash_cell(&int_one), hash_cell(&float_one));

        // Signed zeros have distinct bit representations in Cell::Float
        let pos_zero = Cell::Float(0.0);
        let neg_zero = Cell::Float(-0.0);
        assert_ne!(pos_zero, neg_zero);

        // SmallText and Text with identical UTF-8 content must be equal and have identical hashes
        let s_inline = Cell::from_text("group_key");
        let s_arc = Cell::Text(Arc::from("group_key"));
        assert_eq!(s_inline, s_arc);
        assert_eq!(hash_cell(&s_inline), hash_cell(&s_arc));

        // Every equal pair of cells must produce the exact same hash
        let samples = [
            Cell::Null,
            s_inline,
            s_arc,
            Cell::from_text("this string is longer than twenty-two bytes"),
            int_one,
            float_one,
            pos_zero,
            neg_zero,
            nan_q,
            Cell::Bool(true),
            Cell::Bool(false),
            Cell::Time(1_700_000_000_000),
            Cell::Vec(Arc::from([0.5_f32, -0.5_f32].as_slice())),
        ];
        for a in &samples {
            for b in &samples {
                if a == b {
                    assert_eq!(
                        hash_cell(a),
                        hash_cell(b),
                        "Hash/Eq mismatch for {a:?} and {b:?}"
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod empty_index_slab_tests {
    #[test]
    fn empty_index_slab_preserves_empty_and_populated_indexes() {
        for populated in [false, true] {
            let mut db = crate::Db::empty();
            db.run("index docs [wing, ts]").unwrap();
            if populated {
                db.run(r#"insert docs [{id:"a",uri:"a",wing:"rag",body:"first"},{id:"b",uri:"b",wing:"sys",body:"second"}]"#).unwrap();
            }
            let before = db.store.indexes.clone();
            let rows_before = db.store.collection("docs").to_vec();
            for collection in ["docs", "users", "missing"] {
                for start in [0, rows_before.len(), usize::MAX] {
                    db.store.index_insert_slab(collection, start, &[]).unwrap();
                    assert_eq!(db.store.indexes.len(), before.len());
                    for (label, index) in &before {
                        let after = &db.store.indexes[label];
                        assert_eq!(after.forward, index.forward);
                        assert_eq!(after.reverse, index.reverse);
                        assert_eq!(after.def.fields, index.def.fields);
                    }
                    assert_eq!(db.store.collection("docs"), rows_before);
                }
            }
        }
    }

    #[test]
    fn point_delete_docs_stays_on_deferred_fast_path_past_inline_limits() {
        let mut db = crate::Db::empty();
        db.run("index docs [wing]").unwrap();
        let rows: Vec<super::Row> = (0..64)
            .map(|i| {
                super::Row::from([
                    ("id", super::Cell::from_text(format!("d{i}"))),
                    ("uri", super::Cell::from_text(format!("u{i}"))),
                    ("title", super::Cell::from_text(format!("title {i}"))),
                    (
                        "wing",
                        super::Cell::from_text(if i % 2 == 0 { "rag" } else { "sys" }),
                    ),
                    ("body", super::Cell::from_text(format!("body token{i}"))),
                ])
            })
            .collect();
        db.store.collections.insert("docs".into(), rows);
        db.store.rebuild_row_maps();
        db.store.rebuild_indexes();
        db.store.rebuild_fts(&crate::catalog::fixture());

        // 25 consecutive point deletes (well past retired_rows=2 and retired_arcs=16).
        for step in 0..25 {
            let p = step % 5;
            db.store.point_delete_docs_at_in_memory(p, None);
            assert!(
                !db.store.fts_deferred_doc_swaps.is_empty(),
                "deferred swap should stay active at delete #{step}"
            );
        }
        db.store.flush_fts_deferred_docs();
        assert!(db.store.retired_rows.is_empty());
        assert!(db.store.retired_doc_ids.is_empty());
        assert!(db.store.retired_arcs.is_empty());
        assert_eq!(db.store.collection("docs").len(), 64 - 25);
        assert_eq!(db.store.docs_id.len(), 64 - 25);
        assert_eq!(db.store.by_id["docs"].len(), 64 - 25);
    }

    #[test]
    fn rowmap_cow_shares_until_mutated() {
        let mut store = super::Store::empty("test/8");
        store.collections.insert(
            "docs".into(),
            vec![super::Row::from([("id", super::Cell::from_text("d1"))])],
        );
        let snap = store.clone_mem();
        assert!(std::sync::Arc::ptr_eq(
            &store.collections.share_arc(),
            &snap.collections.share_arc()
        ));
        store
            .collection_mut("docs")
            .push(super::Row::from([("id", super::Cell::from_text("d2"))]));
        assert_eq!(snap.collection("docs").len(), 1);
        assert_eq!(store.collection("docs").len(), 2);
    }

    #[test]
    fn empty_store_shares_default_collections_and_fts_until_mutated() {
        let a = crate::Db::empty();
        let mut b = crate::Db::empty();
        assert!(std::sync::Arc::ptr_eq(
            &a.store.collections.share_arc(),
            &b.store.collections.share_arc()
        ));
        assert_eq!(a.store.fts["docs"].fields, vec!["body", "title"]);
        b.run(r#"insert docs { id: "d1", uri: "u1", title: "hello world", body: "alpha" }"#)
            .unwrap();
        assert!(a.store.collection("docs").is_empty());
        assert_eq!(b.store.collection("docs").len(), 1);
    }

    #[test]
    fn apply_pack_mem_only_skips_native_disk_wal_writes() {
        let tmp = std::env::temp_dir().join(format!(
            "lin-mem-only-test-{}-{}",
            std::process::id(),
            super::now_ms()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        let cat = crate::catalog::fixture();
        {
            let mut eng = crate::disk::DiskEngine::open(&tmp, false).unwrap();
            eng.upsert_rows_mem_and_wal(
                "docs",
                vec![super::Row::from([
                    ("id", super::Cell::from_text("d0")),
                    ("title", super::Cell::from_text("seed")),
                ])],
            )
            .unwrap();
            eng.checkpoint().unwrap();
        }
        let (mut store, _) = super::Store::open_native_disk(&tmp, &cat, false).unwrap();
        let wal_before = store.disk_engine_read().unwrap().wal_bytes;
        assert_eq!(wal_before, 0);

        let batch = super::Pack::Batch {
            packs: vec![
                super::Pack::Insert {
                    collection: "docs".into(),
                    row: super::Row::from([
                        ("id", super::Cell::from_text("d1")),
                        ("title", super::Cell::from_text("one")),
                    ]),
                    edges: Vec::new(),
                },
                super::Pack::Update {
                    collection: "docs".into(),
                    rows: vec![super::Row::from([
                        ("id", super::Cell::from_text("d0")),
                        ("title", super::Cell::from_text("seed-patched")),
                    ])],
                },
                super::Pack::Delete {
                    collection: "docs".into(),
                    rows: vec![super::Row::from([("id", super::Cell::from_text("d1"))])],
                },
            ],
        };
        store.apply_pack_mem_only(&batch);
        assert_eq!(store.disk_engine_read().unwrap().wal_bytes, 0);
        assert_eq!(store.get_col_count("docs"), 1);
        let d0 = store.disk_point_row("docs", "id", "d0").unwrap();
        assert_eq!(d0.get("title").and_then(super::Cell::text), Some("seed-patched"));
        assert!(store.disk_point_row("docs", "id", "d1").is_none());
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
