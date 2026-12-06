//! Disk-backed out-of-core columnar LSM / Segment-Mmap Storage Engine (`DiskEngine`).
//!
//! Designed to scale seamlessly from megabytes to **500+ GiB** databases while keeping:
//! - **`open()` under ~5–15 ms** (pure `mmap` of segment files, zero eager row deserialization).
//! - **Constant low RAM footprint** (OS page cache manages cold/hot pages; no `Vec<Row>` full-corpus heap resident image).
//! - **O(1) Point Lookups & Secondary Index Seeks** directly on memory-mapped hash + sorted-key posting tables.
//! - **Two-Stage Out-of-Core Vector Search**: SIMD (`NEON` / scalar) + `rayon` scan over flat `mmap` `SQ8` (`i8`)
//!   quantized vectors for 4x SSD/memory-bandwidth reduction, followed by exact `mmap` `f32` cosine reranking
//!   of the top candidates — zero `VECTOR_SNAPSHOT` heap copies.
//! - **Append-Only MemTable + WAL + Incremental Segment Flush** (`checkpoint` writes only the new delta segment,
//!   never rewriting existing multi-gigabyte segments; deletes mark a durable tombstone bitset).

mod cache;
mod columns;
mod index;
pub mod remote;
mod segment;
#[cfg(test)]
mod tests;

use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, BinaryHeap};
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, RwLock};

use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

pub use cache::{ColdResidencyReport, EvictionReason, HotCacheConfig, HotCacheStats, HotTierCache};
pub use columns::{MmapVecCol, MmapVecIvf};
pub use index::{MmapBm25Builder, MmapBm25Index};
pub use remote::{
    ColdObjectStore, FsObjectStore, MemoryObjectStore, ObjectStoreCounters, RemoteCacheConfig,
    RemoteSegEntry, RemoteSyncStats, S3Config, S3HttpObjectStore, pack_segment_dir,
    unpack_segment_dir,
};
pub use segment::DiskSegment;

pub(crate) use columns::MmapCol;
use columns::{DICT_MIN_SEGMENT_ROWS, DICT_NULL_CODE, IVF_MIN_SEGMENT_VECS};
use index::{encode_index_cell_key, with_index_cell_key, with_text_index_key};
use segment::write_segment_to_disk;

use crate::embed::{cosine_with_q_norm, dot_sq8, l2_norm_f64, quantize_sq8};
use crate::error::Error;
use crate::persist::io_err;
use crate::store::{Cell, InlineStr, Row};

pub const DISK_DIR_MAGIC: &[u8; 8] = b"LINDISK\x01";
pub const MANIFEST_FILE: &str = "manifest.json";
/// On-disk format written by this build. Version 3 added `cluster_by` in table schemas
/// and per-column `.zmap` files; version 2 manifests are read and upgraded on the next
/// manifest write. A writable open refuses a newer version, because rewriting the
/// manifest would silently drop whatever that format added.
pub const DISK_FORMAT_VERSION: u32 = 3;
pub const WAL_FILE: &str = "wal.log";
pub const TOMBSTONES_FILE: &str = "tombstones.bin";
pub const SEGMENTS_DIR: &str = "segments";
pub const LOCK_FILE: &str = "LOCK";
pub const DISK_LOCK_FILE: &str = "DISK_LOCK";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompactionReport {
    pub tables_compacted: usize,
    pub old_segments_removed: usize,
    pub new_segments_written: usize,
    pub dead_rows_reclaimed: usize,
}

/// Column storage type tag on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiskColKind {
    Int64,
    Float64,
    Bool,
    Time64,
    /// Block-compressed UTF-8 strings (`col_<name>.loc` + `.boff` + `.bdat`).
    TextZstd,
    /// Adaptive dictionary-encoded UTF-8 strings (`col_<name>.dstr` + `.doff` + `.dord` `u16` ordinals).
    TextDict,
    /// Flat aligned `f32` vectors (`col_<name>.vf32`) + pre-quantized `i8` SQ8 vectors (`col_<name>.vsq8`).
    VecF32Sq8 {
        dim: u32,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiskColSchema {
    pub name: String,
    pub kind: DiskColKind,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiskTableSchema {
    pub name: String,
    pub columns: Vec<DiskColSchema>,
    pub indexed_fields: Vec<String>,
    /// Column whose order compaction imposes on the table's rows (see
    /// [`DiskEngine::set_cluster_key`]). Absent in manifests written before this field.
    #[serde(default)]
    pub cluster_by: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SegmentMeta {
    pub seg_id: u64,
    pub table: String,
    pub row_count: u32,
    pub columns: Vec<DiskColSchema>,
    pub indexed_fields: Vec<String>,
    /// Inclusive min/max for non-null integer and timestamp columns.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub integer_bounds: BTreeMap<String, (i64, i64)>,
    /// `(byte_len, crc32c)` per relative file name inside `segments/seg_XXXXXXXX/`.
    /// Empty for segments written before per-file checksums were added.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub file_crcs: BTreeMap<String, (u64, u32)>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiskManifest {
    pub version: u32,
    pub generation: u64,
    pub next_seg_id: u64,
    pub embed_id: String,
    pub tables: BTreeMap<String, DiskTableSchema>,
    pub segments: Vec<SegmentMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tombstones_crc: Option<(u64, u32)>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub constraints: BTreeMap<String, crate::constraints::NamedConstraint>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub catalog_collections: BTreeMap<String, crate::persist::ColSnap>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub catalog_rels: BTreeMap<String, crate::persist::RelSnap>,
}

/// Durable WAL entry for uncommitted/unflushed MemTable mutations.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum DiskWalOp {
    EnsureTable { schema: DiskTableSchema },
    EnsureIndex { table: String, field: String },
    UpsertBatch { table: String, rows: Vec<Row> },
    DeleteIds { table: String, ids: Vec<String> },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DiskWalFrame {
    generation: u64,
    ops: Vec<DiskWalOp>,
}

#[derive(Serialize)]
struct DiskWalFrameRef<'a> {
    generation: u64,
    ops: &'a [DiskWalOp],
}

#[derive(Clone, Default)]
pub(super) enum SegBlockCache<'s> {
    #[default]
    Empty,
    Raw {
        bidx: u32,
        bytes: &'s [u8],
        utf8_ok: bool,
    },
    Decoded {
        bidx: u32,
        bytes: Arc<[u8]>,
        utf8_ok: bool,
    },
}

/// Borrow a `&str` from column `pos` at `rid`, caching the raw or decoded Zstd text block
/// and its validated UTF-8 status inside `cache`.
#[inline]
pub(super) fn borrow_seg_str_cached<'a, 's: 'a>(
    seg: &'s DiskSegment,
    pos: usize,
    rid: u32,
    cache: &'a mut SegBlockCache<'s>,
) -> Result<Option<&'a str>, Error> {
    match &seg.cols[pos].1 {
        MmapCol::Dict(dc) => Ok(dc.get_str(rid)),
        MmapCol::Text(tc) => match tc.get_loc(rid) {
            None => Ok(None),
            Some((_, _, 0)) => Ok(Some("")),
            Some((bidx, in_off, len)) => {
                let s_off = in_off as usize;
                let e_off = s_off + (len as usize);
                let hit = match *cache {
                    SegBlockCache::Raw { bidx: lb, .. } => lb == bidx,
                    SegBlockCache::Decoded { bidx: lb, .. } => lb == bidx,
                    SegBlockCache::Empty => false,
                };
                if !hit {
                    if let Some((raw, utf8_ok)) = tc.raw_uncompressed_block_checked(bidx)? {
                        *cache = SegBlockCache::Raw {
                            bidx,
                            bytes: raw,
                            utf8_ok,
                        };
                    } else {
                        let (bytes, utf8_ok) = tc.decode_block_checked(bidx)?;
                        *cache = SegBlockCache::Decoded {
                            bidx,
                            bytes,
                            utf8_ok,
                        };
                    }
                }
                match *cache {
                    SegBlockCache::Raw { bytes, utf8_ok, .. } => {
                        columns::MmapTextCol::slice_block_str(bytes, utf8_ok, s_off, e_off)
                            .map(Some)
                    }
                    SegBlockCache::Decoded {
                        ref bytes, utf8_ok, ..
                    } => columns::MmapTextCol::slice_block_str(bytes, utf8_ok, s_off, e_off)
                        .map(Some),
                    SegBlockCache::Empty => unreachable!(),
                }
            }
        },
        _ => Ok(None),
    }
}

/// Decode one cell of a segment column, reusing the last decoded or raw text block (and its cached
/// block-level UTF-8 status) when consecutive rows fall into the same block.
#[inline]
pub(super) fn read_seg_cell<'s>(
    seg: &'s DiskSegment,
    pos: usize,
    rid: u32,
    cache: &mut SegBlockCache<'s>,
) -> Result<Cell, Error> {
    Ok(match &seg.cols[pos].1 {
        MmapCol::Text(tc) => match tc.get_loc(rid) {
            None => Cell::Null,
            Some((_, _, 0)) => Cell::SmallText(InlineStr::new_truncate("")),
            Some((bidx, in_off, len)) => {
                let s_off = in_off as usize;
                let e_off = s_off + (len as usize);
                match *cache {
                    SegBlockCache::Raw {
                        bidx: lb,
                        bytes,
                        utf8_ok,
                    } if lb == bidx => {
                        let s =
                            columns::MmapTextCol::slice_block_str(bytes, utf8_ok, s_off, e_off)?;
                        return Ok(Cell::from_text(s));
                    }
                    SegBlockCache::Decoded {
                        bidx: lb,
                        ref bytes,
                        utf8_ok,
                    } if lb == bidx => {
                        let s =
                            columns::MmapTextCol::slice_block_str(bytes, utf8_ok, s_off, e_off)?;
                        return Ok(Cell::from_text(s));
                    }
                    _ => {}
                }
                if let Some((raw, utf8_ok)) = tc.raw_uncompressed_block_checked(bidx)? {
                    *cache = SegBlockCache::Raw {
                        bidx,
                        bytes: raw,
                        utf8_ok,
                    };
                    let s = columns::MmapTextCol::slice_block_str(raw, utf8_ok, s_off, e_off)?;
                    return Ok(Cell::from_text(s));
                }
                let (bytes, utf8_ok) = tc.decode_block_checked(bidx)?;
                let s = columns::MmapTextCol::slice_block_str(&bytes, utf8_ok, s_off, e_off)?;
                let cell = Cell::from_text(s);
                *cache = SegBlockCache::Decoded {
                    bidx,
                    bytes,
                    utf8_ok,
                };
                cell
            }
        },
        other => other.get_cell(rid)?,
    })
}

/// Write a non-null segment cell directly into `slot`, reusing an existing `Cell::Text(Arc<str>)`
/// when the string bytes already match. Returns `Ok(false)` if the column value at `rid` is `Null`.
#[inline]
pub(super) fn write_seg_cell_in_place<'s>(
    seg: &'s DiskSegment,
    pos: usize,
    rid: u32,
    cache: &mut SegBlockCache<'s>,
    slot: &mut Cell,
) -> Result<bool, Error> {
    match &seg.cols[pos].1 {
        MmapCol::Fixed(fc) => {
            let c = fc.get_cell(rid);
            if matches!(c, Cell::Null) {
                return Ok(false);
            }
            *slot = c;
            Ok(true)
        }
        MmapCol::Dict(dc) => {
            let code = dc.code_at(rid);
            if code == DICT_NULL_CODE {
                return Ok(false);
            }
            let Some(arc) = dc.strings.get(code as usize) else {
                return Ok(false);
            };
            let s = arc.as_ref();
            if let Some(inline) = InlineStr::try_new(s) {
                *slot = Cell::SmallText(inline);
                return Ok(true);
            }
            if let Cell::Text(existing) = slot
                && (Arc::ptr_eq(existing, arc) || existing.as_ref() == s)
            {
                return Ok(true);
            }
            *slot = Cell::Text(Arc::clone(arc));
            Ok(true)
        }
        MmapCol::Text(_) => {
            let Some(s) = borrow_seg_str_cached(seg, pos, rid, cache)? else {
                return Ok(false);
            };
            if let Some(inline) = InlineStr::try_new(s) {
                *slot = Cell::SmallText(inline);
                return Ok(true);
            }
            if let Cell::Text(existing) = slot
                && existing.as_ref() == s
            {
                return Ok(true);
            }
            *slot = Cell::Text(Arc::from(s));
            Ok(true)
        }
        MmapCol::Vec(vc) => {
            let c = vc.get_cell(rid);
            if matches!(c, Cell::Null) {
                return Ok(false);
            }
            *slot = c;
            Ok(true)
        }
    }
}

/// A predicate compiled against one segment. Typed leaves read raw column data, so a row
/// is decided without decoding cells or building a `Row`; a subtree the columnar kernels
/// cannot reproduce (block-compressed text, regex, word match, nested fields, mixed-type
/// comparisons) stays a [`SegPred::Slow`] leaf evaluated by `eval_pred` over the
/// predicate's columns, and only for rows the typed part has not already decided.
/// Semantics mirror `eval_pred`, including nulls: comparisons, `in` and `~` are false on
/// a null, `!=` and `not` of those are true.
enum SegPred<'s> {
    Const(bool),
    And(Vec<SegPred<'s>>),
    Or(Vec<SegPred<'s>>),
    Not(Box<SegPred<'s>>),
    Cmp(
        &'s columns::MmapFixedCol,
        crate::ast::CmpOp,
        columns::FixedRhs,
    ),
    DictEq(&'s columns::MmapDictCol, u16),
    DictSet(&'s columns::MmapDictCol, Vec<bool>),
    FixedIsNull(&'s columns::MmapFixedCol),
    DictIsNull(&'s columns::MmapDictCol),
    TextIsNull(&'s columns::MmapTextCol),
    TextContains {
        col: &'s columns::MmapTextCol,
        needle: &'s str,
        finder: memchr::memmem::Finder<'s>,
        mask: Option<columns::TgramMask>,
    },
    TextHas {
        col: &'s columns::MmapTextCol,
        word: &'s str,
        case_insensitive: bool,
        mask: Option<columns::TgramMask>,
    },
    Slow(&'s crate::ast::Pred),
}

impl<'s> SegPred<'s> {
    fn eval(&self, rid: u32, slow: &mut SlowRow<'s>) -> bool {
        match self {
            SegPred::Const(b) => *b,
            SegPred::And(parts) => parts.iter().all(|p| p.eval(rid, slow)),
            SegPred::Or(parts) => parts.iter().any(|p| p.eval(rid, slow)),
            SegPred::Not(inner) => !inner.eval(rid, slow),
            SegPred::Cmp(fc, op, rhs) => fc.cmp_at(rid, *op, *rhs),
            SegPred::DictEq(dc, code) => dc.code_at(rid) == *code,
            SegPred::DictSet(dc, allowed) => allowed
                .get(dc.code_at(rid) as usize)
                .copied()
                .unwrap_or(false),
            SegPred::FixedIsNull(fc) => fc.is_null(rid),
            SegPred::DictIsNull(dc) => dc.code_at(rid) == DICT_NULL_CODE,
            SegPred::TextIsNull(tc) => tc.get_loc(rid).is_none(),
            SegPred::TextContains {
                col,
                needle,
                finder,
                mask,
            } => {
                let Some((bidx, off, len)) = col.get_loc(rid) else {
                    return false;
                };
                if needle.is_empty() {
                    return true;
                }
                if (len as usize) < needle.len() {
                    return false;
                }
                if let Some(m) = mask
                    && !col.block_may_match(bidx, m)
                {
                    return false;
                }
                let Some(bytes) = slow.text_slice(col, bidx, off, len) else {
                    return false;
                };
                finder.find(bytes).is_some()
            }
            SegPred::TextHas {
                col,
                word,
                case_insensitive,
                mask,
            } => {
                let Some((bidx, off, len)) = col.get_loc(rid) else {
                    return false;
                };
                if len == 0 || (!*case_insensitive && (len as usize) < word.len()) {
                    return false;
                }
                if let Some(m) = mask
                    && !col.block_may_match(bidx, m)
                {
                    return false;
                }
                let Some(bytes) = slow.text_slice(col, bidx, off, len) else {
                    return false;
                };
                let Ok(s) = std::str::from_utf8(bytes) else {
                    return false;
                };
                crate::eval::has_word(s, word, *case_insensitive)
            }
            SegPred::Slow(p) => slow.eval(p, rid),
        }
    }

    fn has_slow(&self) -> bool {
        match self {
            SegPred::Slow(_) => true,
            SegPred::And(parts) | SegPred::Or(parts) => parts.iter().any(Self::has_slow),
            SegPred::Not(inner) => inner.has_slow(),
            _ => false,
        }
    }

    fn cost(&self) -> u32 {
        match self {
            SegPred::Const(_) => 0,
            SegPred::FixedIsNull(_) | SegPred::DictIsNull(_) | SegPred::TextIsNull(_) => 1,
            SegPred::Cmp(..) | SegPred::DictEq(..) => 2,
            SegPred::DictSet(..) => 4,
            SegPred::TextContains { .. } => 20,
            SegPred::TextHas {
                case_insensitive, ..
            } => {
                if *case_insensitive {
                    40
                } else {
                    30
                }
            }
            SegPred::Not(inner) => inner.cost(),
            SegPred::And(parts) => parts
                .iter()
                .fold(0u32, |acc, p| acc.saturating_add(p.cost()))
                .max(1),
            SegPred::Or(parts) => parts
                .iter()
                .fold(0u32, |acc, p| acc.saturating_add(p.cost()))
                .saturating_add(2),
            SegPred::Slow(p) => 100u32.saturating_add(crate::eval::pred_leaf_cost(p)),
        }
    }
}

/// Decoded predicate columns of one row, for the [`SegPred::Slow`] leaves. The row is
/// decoded at most once per `rid`, and only when a slow leaf is actually reached. A
/// decode error is parked in `err` (the leaf then reports no match); the scan checks it
/// after every evaluation.
struct SlowRow<'a> {
    seg: &'a DiskSegment,
    /// (column name, position in the segment) sorted by column name.
    pos: Vec<(&'a str, usize)>,
    scratch: Row,
    blocks: Vec<SegBlockCache<'a>>,
    text_raw: Option<(usize, u32, &'a [u8])>,
    text_block: Option<(usize, u32, Arc<[u8]>)>,
    loaded: Option<u32>,
    err: Option<Error>,
    now_ms: i64,
}

impl<'a> SlowRow<'a> {
    fn new(seg: &'a DiskSegment, pred_cols: &[&'a str], now_ms: i64) -> Self {
        let mut pos: Vec<(&'a str, usize)> = pred_cols
            .iter()
            .filter_map(|&f| seg.col_pos.get(f).map(|&p| (f, p)))
            .collect();
        pos.sort_unstable_by(|a, b| a.0.cmp(b.0));
        pos.dedup_by(|a, b| a.0 == b.0);
        let scratch = if pos.is_empty() {
            Row::new()
        } else {
            let names: SmallVec<[&str; 8]> = pos.iter().map(|&(f, _)| f).collect();
            Row::from_parts(
                Row::shape_of(&names),
                std::iter::repeat_n(Cell::Null, pos.len()),
            )
        };
        let blocks = vec![SegBlockCache::default(); pos.len()];
        Self {
            seg,
            pos,
            scratch,
            blocks,
            text_raw: None,
            text_block: None,
            loaded: None,
            err: None,
            now_ms,
        }
    }

    fn text_slice(
        &mut self,
        col: &'a columns::MmapTextCol,
        bidx: u32,
        off: u32,
        len: u32,
    ) -> Option<&[u8]> {
        let key = col as *const columns::MmapTextCol as usize;
        let s = off as usize;
        let e = s + (len as usize);
        if let Some((rk, rb, raw)) = self.text_raw
            && rk == key
            && rb == bidx
        {
            if e > raw.len() {
                self.err = Some(io_err("corrupt in-block text slice"));
                return None;
            }
            return Some(&raw[s..e]);
        }
        if self
            .text_block
            .as_ref()
            .is_some_and(|(dk, db, _)| *dk == key && *db == bidx)
        {
            let block = &self.text_block.as_ref().unwrap().2;
            if e > block.len() {
                self.err = Some(io_err("corrupt in-block text slice"));
                return None;
            }
            return Some(&block[s..e]);
        }
        match col.raw_uncompressed_block(bidx) {
            Ok(Some(raw)) => {
                self.text_raw = Some((key, bidx, raw));
                if e > raw.len() {
                    self.err = Some(io_err("corrupt in-block text slice"));
                    return None;
                }
                return Some(&raw[s..e]);
            }
            Ok(None) => {}
            Err(err) => {
                self.err = Some(err);
                return None;
            }
        }
        match col.decode_block(bidx) {
            Ok(arc) => self.text_block = Some((key, bidx, arc)),
            Err(err) => {
                self.err = Some(err);
                return None;
            }
        }
        let (_, _, ref block) = *self.text_block.as_ref().unwrap();
        if e > block.len() {
            self.err = Some(io_err("corrupt in-block text slice"));
            return None;
        }
        Some(&block[s..e])
    }

    fn eval(&mut self, pred: &crate::ast::Pred, rid: u32) -> bool {
        if self.loaded != Some(rid) {
            self.loaded = None;
            let cells = self.scratch.cells_mut();
            for (ci, &(_, pos)) in self.pos.iter().enumerate() {
                match read_seg_cell(self.seg, pos, rid, &mut self.blocks[ci]) {
                    Ok(cell) => cells[ci] = cell,
                    Err(e) => {
                        self.err = Some(e);
                        return false;
                    }
                }
            }
            self.loaded = Some(rid);
        }
        crate::eval::eval_pred(pred, &self.scratch, self.now_ms)
    }

    /// The decoded value of predicate column `f`, when this row has been decoded.
    fn cell(&self, f: &str, rid: u32) -> Option<Cell> {
        if self.loaded == Some(rid) {
            self.scratch.get(f).cloned()
        } else {
            None
        }
    }
}

fn fold_seg_not<'s>(p: SegPred<'s>) -> SegPred<'s> {
    match p {
        SegPred::Const(b) => SegPred::Const(!b),
        other => SegPred::Not(Box::new(other)),
    }
}

/// Compile `pred` against `seg`. Subtrees with a leaf the columnar kernels cannot decide
/// become [`SegPred::Slow`]; under `and` / `or` terms are flattened and ordered by evaluation
/// cost so cheap columnar checks run before slow decoded-row or regex checks.
fn compile_seg_pred<'s>(
    seg: &'s DiskSegment,
    pred: &'s crate::ast::Pred,
    now_ms: i64,
) -> SegPred<'s> {
    use crate::ast::Pred;
    match pred {
        Pred::And(..) => {
            let mut terms = Vec::new();
            let mut stack = vec![pred];
            while let Some(p) = stack.pop() {
                if let Pred::And(a, b) = p {
                    stack.push(b);
                    stack.push(a);
                } else {
                    terms.push(p);
                }
            }
            let mut compiled = Vec::with_capacity(terms.len());
            for t in terms {
                let c = compile_seg_pred(seg, t, now_ms);
                match c {
                    SegPred::Const(false) => return SegPred::Const(false),
                    SegPred::Const(true) => {}
                    SegPred::And(inner) => compiled.extend(inner),
                    other => compiled.push(other),
                }
            }
            if compiled.is_empty() {
                return SegPred::Const(true);
            }
            if compiled.len() == 1 {
                return compiled.pop().unwrap();
            }
            compiled.sort_by_key(SegPred::cost);
            SegPred::And(compiled)
        }
        Pred::Or(..) => {
            let mut terms = Vec::new();
            let mut stack = vec![pred];
            while let Some(p) = stack.pop() {
                if let Pred::Or(a, b) = p {
                    stack.push(b);
                    stack.push(a);
                } else {
                    terms.push(p);
                }
            }
            let mut compiled = Vec::with_capacity(terms.len());
            for t in terms {
                let c = compile_seg_pred(seg, t, now_ms);
                match c {
                    SegPred::Const(true) => return SegPred::Const(true),
                    SegPred::Const(false) => {}
                    SegPred::Or(inner) => compiled.extend(inner),
                    other => compiled.push(other),
                }
            }
            if compiled.is_empty() {
                return SegPred::Const(false);
            }
            if compiled.len() == 1 {
                return compiled.pop().unwrap();
            }
            compiled.sort_by_key(SegPred::cost);
            SegPred::Or(compiled)
        }
        Pred::Not(inner) => fold_seg_not(compile_seg_pred(seg, inner, now_ms)),
        leaf => compile_seg_leaf(seg, leaf, now_ms).unwrap_or(SegPred::Slow(leaf)),
    }
}

/// `None` when the leaf needs decoded cells (block-compressed text, regex, word match,
/// nested fields, or a comparison whose types the columnar kernels do not reproduce).
fn compile_seg_leaf<'s>(
    seg: &'s DiskSegment,
    pred: &'s crate::ast::Pred,
    now_ms: i64,
) -> Option<SegPred<'s>> {
    use crate::ast::{CmpOp, Pred, Value};
    Some(match pred {
        Pred::Cmp { field, op, value } => match seg.col(field.leaf()?) {
            // Every value is null here: only `!=` holds.
            None => SegPred::Const(*op == CmpOp::Ne),
            Some(MmapCol::Fixed(fc)) => {
                let rhs = fc.fixed_rhs(&crate::eval::value_cell(value, now_ms))?;
                match op {
                    // `cmp_at` is false on null, but `null != x` is true.
                    CmpOp::Ne => fold_seg_not(SegPred::Cmp(fc, CmpOp::Eq, rhs)),
                    _ => SegPred::Cmp(fc, *op, rhs),
                }
            }
            Some(MmapCol::Dict(dc)) => {
                let want = pred_text_lit(value)?;
                let eq = match dc.find_code(want) {
                    Some(code) => SegPred::DictEq(dc, code),
                    None => SegPred::Const(false),
                };
                match op {
                    CmpOp::Eq => eq,
                    CmpOp::Ne => fold_seg_not(eq),
                    _ => return None,
                }
            }
            Some(_) => return None,
        },
        Pred::In { field, values } => {
            let texts: Vec<&str> = values
                .iter()
                .map(|v| match v {
                    Value::String(s) => Some(s.as_ref()),
                    _ => None,
                })
                .collect::<Option<_>>()?;
            match seg.col(field.leaf()?) {
                None => SegPred::Const(false),
                Some(MmapCol::Dict(dc)) => {
                    let allowed = TextSet::AnyOf(texts).allowed_codes(dc);
                    if allowed.iter().any(|&a| a) {
                        SegPred::DictSet(dc, allowed)
                    } else {
                        SegPred::Const(false)
                    }
                }
                Some(_) => return None,
            }
        }
        Pred::Contains { field, needle } => match seg.col(field.leaf()?) {
            None => SegPred::Const(false),
            Some(MmapCol::Dict(dc)) => {
                let allowed = TextSet::Contains(needle.as_str()).allowed_codes(dc);
                if allowed.iter().any(|&a| a) {
                    SegPred::DictSet(dc, allowed)
                } else {
                    SegPred::Const(false)
                }
            }
            Some(MmapCol::Text(tc)) => SegPred::TextContains {
                col: tc,
                needle: needle.as_str(),
                finder: memchr::memmem::Finder::new(needle.as_bytes()),
                mask: columns::query_tgram_mask_bytes(needle.as_bytes()),
            },
            Some(_) => return None,
        },
        Pred::Has { field, needle, ci } => match seg.col(field.leaf()?) {
            None => SegPred::Const(false),
            Some(MmapCol::Dict(dc)) => {
                let allowed: Vec<bool> = dc
                    .strings
                    .iter()
                    .map(|s| crate::eval::has_word(s.as_ref(), needle, *ci))
                    .collect();
                if allowed.iter().any(|&a| a) {
                    SegPred::DictSet(dc, allowed)
                } else {
                    SegPred::Const(false)
                }
            }
            Some(MmapCol::Text(tc)) => {
                if needle.is_empty()
                    || (!*ci && needle.chars().any(|c| !(c.is_alphanumeric() || c == '_')))
                {
                    SegPred::Const(false)
                } else {
                    SegPred::TextHas {
                        col: tc,
                        word: needle.as_str(),
                        case_insensitive: *ci,
                        mask: columns::query_tgram_mask(needle.as_str(), *ci),
                    }
                }
            }
            Some(_) => return None,
        },
        Pred::IsNull { field, negated } => {
            let is_null = match seg.col(field.leaf()?) {
                None => SegPred::Const(true),
                Some(MmapCol::Fixed(fc)) => SegPred::FixedIsNull(fc),
                Some(MmapCol::Dict(dc)) => SegPred::DictIsNull(dc),
                Some(MmapCol::Text(tc)) => SegPred::TextIsNull(tc),
                Some(_) => return None,
            };
            if *negated {
                fold_seg_not(is_null)
            } else {
                is_null
            }
        }
        _ => return None,
    })
}

/// One matching row of a filtered scan.
enum ScanHit<'a> {
    /// Requested columns, positionally (`Cell::Null` when absent).
    Cells(&'a [&'a str], &'a mut SmallVec<[Cell; 8]>),
    /// The whole row.
    Row(Row),
}

/// Top-level `AND` conjuncts of a predicate that can be evaluated on raw column data.
struct PredTerms<'a> {
    /// `leaf <range-op> value`: a zone-map block whose min/max cannot satisfy one of them
    /// cannot contain a matching row.
    ranges: Vec<(&'a str, crate::ast::CmpOp, Cell)>,
    /// `leaf == "text"`: a segment whose dictionary lacks the text cannot match.
    text_eqs: Vec<(&'a str, &'a str)>,
    /// `leaf in ["a", "b"]` and `leaf ~ "needle"`: on a dictionary column the set of
    /// matching codes is computed once per segment; an empty set rules the segment out.
    text_sets: Vec<(&'a str, TextSet<'a>)>,
    /// True when these conjuncts are the whole predicate, i.e. a row matches iff every
    /// term holds.
    exact: bool,
}

enum TextSet<'a> {
    AnyOf(Vec<&'a str>),
    Contains(&'a str),
}

impl TextSet<'_> {
    /// Which dictionary codes satisfy the term.
    fn allowed_codes(&self, dc: &columns::MmapDictCol) -> Vec<bool> {
        match self {
            TextSet::AnyOf(values) => dc
                .strings
                .iter()
                .map(|s| values.iter().any(|v| *v == s.as_ref()))
                .collect(),
            TextSet::Contains(needle) => {
                if needle.is_empty() {
                    return vec![true; dc.strings.len()];
                }
                let finder = memchr::memmem::Finder::new(needle.as_bytes());
                dc.strings
                    .iter()
                    .map(|s| finder.find(s.as_bytes()).is_some())
                    .collect()
            }
        }
    }
}

fn zone_prunable_terms(pred: &crate::ast::Pred, now_ms: i64) -> PredTerms<'_> {
    use crate::ast::{CmpOp, Pred, Value};
    fn walk<'a>(p: &'a Pred, now_ms: i64, out: &mut PredTerms<'a>) {
        match p {
            Pred::And(a, b) => {
                walk(a, now_ms, out);
                walk(b, now_ms, out);
            }
            Pred::Cmp { field, op, value } => match (field.leaf(), op, value) {
                (Some(name), CmpOp::Gt | CmpOp::Ge | CmpOp::Lt | CmpOp::Le, _) => {
                    out.ranges
                        .push((name, *op, crate::eval::value_cell(value, now_ms)));
                }
                (Some(name), CmpOp::Eq, Value::String(s)) => {
                    out.text_eqs.push((name, s.as_ref()));
                }
                _ => out.exact = false,
            },
            Pred::In { field, values } => {
                let texts: Option<Vec<&str>> = values
                    .iter()
                    .map(|v| match v {
                        Value::String(s) => Some(s.as_ref()),
                        _ => None,
                    })
                    .collect();
                match (field.leaf(), texts) {
                    (Some(name), Some(texts)) => out.text_sets.push((name, TextSet::AnyOf(texts))),
                    _ => out.exact = false,
                }
            }
            Pred::Contains { field, needle } => match field.leaf() {
                Some(name) => out
                    .text_sets
                    .push((name, TextSet::Contains(needle.as_str()))),
                None => out.exact = false,
            },
            _ => out.exact = false,
        }
    }
    let mut out = PredTerms {
        ranges: Vec::new(),
        text_eqs: Vec::new(),
        text_sets: Vec::new(),
        exact: true,
    };
    walk(pred, now_ms, &mut out);
    out
}

/// Position of a resumable scan ([`DiskEngine::scan_chunk`]).
#[derive(Debug, Default, Clone)]
pub(crate) struct DiskScanPos {
    seg: usize,
    rid: u32,
    mem: usize,
    done: bool,
}

fn cmp_dict_str(s: &str, op: crate::ast::CmpOp, rhs: &str) -> bool {
    use crate::ast::CmpOp;
    match op {
        CmpOp::Eq => s == rhs,
        CmpOp::Ne => s != rhs,
        CmpOp::Lt => s < rhs,
        CmpOp::Le => s <= rhs,
        CmpOp::Gt => s > rhs,
        CmpOp::Ge => s >= rhs,
    }
}

fn pred_text_lit(v: &crate::ast::Value) -> Option<&str> {
    match v {
        crate::ast::Value::String(s) => Some(s.as_ref()),
        crate::ast::Value::Name(s) => Some(s.as_str()),
        _ => None,
    }
}

/// Zone-map pruning plan of a predicate for one segment: which blocks provably hold no
/// matching row. Each node answers two questions about a block from min/max and the null
/// count alone: `none` (no row matches) and `all` (every row matches). `and` has no match
/// when either side has none, `or` only when both have none, and `not` swaps the two
/// answers, so ranges and dictionary predicates prune under any nesting of `and` / `or` / `not`.
enum ZonePrune<'s> {
    Never,
    Const(bool),
    Term(&'s columns::MmapFixedCol, crate::ast::CmpOp, Cell),
    /// `is null` on a fixed-width column (`is not null` is `Not` of it).
    IsNull(&'s columns::MmapFixedCol),
    DictEq(&'s columns::MmapDictCol, u16),
    DictSet(&'s columns::MmapDictCol, Vec<bool>),
    DictIsNull(&'s columns::MmapDictCol),
    And(Vec<ZonePrune<'s>>),
    Or(Vec<ZonePrune<'s>>),
    Not(Box<ZonePrune<'s>>),
}

impl<'s> ZonePrune<'s> {
    fn compile(seg: &'s DiskSegment, pred: &crate::ast::Pred, now_ms: i64) -> Self {
        let tree = Self::build(seg, pred, now_ms);
        // A tree with no decidable leaf (or trivially `Const(true)`) can never skip: drop it.
        if tree.has_term() && !matches!(tree, ZonePrune::Const(true)) {
            tree
        } else {
            ZonePrune::Never
        }
    }

    fn build(seg: &'s DiskSegment, pred: &crate::ast::Pred, now_ms: i64) -> Self {
        use crate::ast::{CmpOp, Pred};
        match pred {
            Pred::And(a, b) => {
                let mut parts = Vec::new();
                for side in [a, b] {
                    match Self::build(seg, side, now_ms) {
                        ZonePrune::Const(false) => return ZonePrune::Const(false),
                        ZonePrune::Const(true) => {}
                        ZonePrune::And(inner) => parts.extend(inner),
                        other => parts.push(other),
                    }
                }
                if parts.is_empty() {
                    ZonePrune::Const(true)
                } else if parts.len() == 1 {
                    parts.pop().unwrap()
                } else {
                    ZonePrune::And(parts)
                }
            }
            Pred::Or(a, b) => {
                let mut parts = Vec::new();
                for side in [a, b] {
                    match Self::build(seg, side, now_ms) {
                        ZonePrune::Const(true) => return ZonePrune::Const(true),
                        ZonePrune::Const(false) => {}
                        ZonePrune::Or(inner) => parts.extend(inner),
                        other => parts.push(other),
                    }
                }
                if parts.is_empty() {
                    ZonePrune::Const(false)
                } else if parts.len() == 1 {
                    parts.pop().unwrap()
                } else {
                    ZonePrune::Or(parts)
                }
            }
            Pred::Not(inner) => match Self::build(seg, inner, now_ms) {
                ZonePrune::Const(b) => ZonePrune::Const(!b),
                other => ZonePrune::Not(Box::new(other)),
            },
            Pred::IsNull { field, negated } => {
                let Some(name) = field.leaf() else {
                    return ZonePrune::Never;
                };
                if let Some(fc) = seg.fixed_col(name) {
                    if *negated {
                        ZonePrune::Not(Box::new(ZonePrune::IsNull(fc)))
                    } else {
                        ZonePrune::IsNull(fc)
                    }
                } else if let Some(dc) = seg.dict_col(name) {
                    if *negated {
                        ZonePrune::Not(Box::new(ZonePrune::DictIsNull(dc)))
                    } else {
                        ZonePrune::DictIsNull(dc)
                    }
                } else {
                    ZonePrune::Never
                }
            }
            Pred::Cmp { field, op, value } => {
                let Some(name) = field.leaf() else {
                    return ZonePrune::Never;
                };
                if let Some(fc) = seg.fixed_col(name) {
                    return ZonePrune::Term(fc, *op, crate::eval::value_cell(value, now_ms));
                }
                if let Some(dc) = seg.dict_col(name)
                    && let Some(rhs) = pred_text_lit(value)
                {
                    return match op {
                        CmpOp::Eq => match dc.find_code(rhs) {
                            Some(code) => ZonePrune::DictEq(dc, code),
                            None => ZonePrune::Const(false),
                        },
                        CmpOp::Ne => match dc.find_code(rhs) {
                            Some(code) => ZonePrune::Not(Box::new(ZonePrune::DictEq(dc, code))),
                            None => ZonePrune::Const(true),
                        },
                        _ => {
                            let allowed: Vec<bool> = dc
                                .strings
                                .iter()
                                .map(|s| cmp_dict_str(s.as_ref(), *op, rhs))
                                .collect();
                            if allowed.iter().any(|&a| a) {
                                ZonePrune::DictSet(dc, allowed)
                            } else {
                                ZonePrune::Const(false)
                            }
                        }
                    };
                }
                ZonePrune::Never
            }
            Pred::In { field, values } => {
                let Some(name) = field.leaf() else {
                    return ZonePrune::Never;
                };
                let Some(dc) = seg.dict_col(name) else {
                    return ZonePrune::Never;
                };
                let Some(texts) = values
                    .iter()
                    .map(pred_text_lit)
                    .collect::<Option<Vec<&str>>>()
                else {
                    return ZonePrune::Never;
                };
                let allowed = TextSet::AnyOf(texts).allowed_codes(dc);
                if allowed.iter().any(|&a| a) {
                    ZonePrune::DictSet(dc, allowed)
                } else {
                    ZonePrune::Const(false)
                }
            }
            Pred::Contains { field, needle } => {
                let Some(dc) = field.leaf().and_then(|n| seg.dict_col(n)) else {
                    return ZonePrune::Never;
                };
                let allowed = TextSet::Contains(needle.as_str()).allowed_codes(dc);
                if allowed.iter().any(|&a| a) {
                    ZonePrune::DictSet(dc, allowed)
                } else {
                    ZonePrune::Const(false)
                }
            }
            Pred::Has { field, needle, ci } => {
                let Some(dc) = field.leaf().and_then(|n| seg.dict_col(n)) else {
                    return ZonePrune::Never;
                };
                let allowed: Vec<bool> = dc
                    .strings
                    .iter()
                    .map(|s| crate::eval::has_word(s.as_ref(), needle, *ci))
                    .collect();
                if allowed.iter().any(|&a| a) {
                    ZonePrune::DictSet(dc, allowed)
                } else {
                    ZonePrune::Const(false)
                }
            }
            _ => ZonePrune::Never,
        }
    }

    fn has_term(&self) -> bool {
        match self {
            ZonePrune::Never => false,
            ZonePrune::Const(_)
            | ZonePrune::Term(..)
            | ZonePrune::IsNull(_)
            | ZonePrune::DictEq(..)
            | ZonePrune::DictSet(..)
            | ZonePrune::DictIsNull(_) => true,
            ZonePrune::And(parts) | ZonePrune::Or(parts) => parts.iter().any(Self::has_term),
            ZonePrune::Not(inner) => inner.has_term(),
        }
    }

    /// No row of block `bi` matches.
    fn skips(&self, bi: usize) -> bool {
        match self {
            ZonePrune::Never => false,
            ZonePrune::Const(b) => !*b,
            ZonePrune::Term(fc, op, rhs) => fc.zone_block_relation(bi, *op, rhs).0,
            ZonePrune::IsNull(fc) => fc.zone_block_null_relation(bi).0,
            ZonePrune::DictEq(dc, code) => dc.block_eq(bi, *code).0,
            ZonePrune::DictSet(dc, allowed) => dc.block_in_set(bi, allowed).0,
            ZonePrune::DictIsNull(dc) => dc.block_is_null(bi).0,
            ZonePrune::And(parts) => parts.iter().any(|p| p.skips(bi)),
            ZonePrune::Or(parts) => parts.iter().all(|p| p.skips(bi)),
            ZonePrune::Not(inner) => inner.all(bi),
        }
    }

    /// Every row of block `bi` matches.
    fn all(&self, bi: usize) -> bool {
        match self {
            ZonePrune::Never => false,
            ZonePrune::Const(b) => *b,
            ZonePrune::Term(fc, op, rhs) => fc.zone_block_relation(bi, *op, rhs).1,
            ZonePrune::IsNull(fc) => fc.zone_block_null_relation(bi).1,
            ZonePrune::DictEq(dc, code) => dc.block_eq(bi, *code).1,
            ZonePrune::DictSet(dc, allowed) => dc.block_in_set(bi, allowed).1,
            ZonePrune::DictIsNull(dc) => dc.block_is_null(bi).1,
            ZonePrune::And(parts) => parts.iter().all(|p| p.all(bi)),
            ZonePrune::Or(parts) => parts.iter().any(|p| p.all(bi)),
            ZonePrune::Not(inner) => inner.skips(bi),
        }
    }
}

/// Below this many rows a per-segment parallel scan costs more than it saves.
#[cfg(feature = "parallel")]
const PAR_SEGMENT_MIN_ROWS: u64 = 65_536;

// ============================================================================
// Mutable Delta MemTable (per collection) + Tombstone Bitsets
// ============================================================================

#[derive(Default, Clone)]
struct MemTable {
    /// Latest uncommitted/unflushed row version per primary key `id`.
    rows: Vec<Row>,
    by_id: FxHashMap<String, usize>,
    /// Bitset of overwritten/deleted row indices inside `rows` (`1` = dead).
    dead_bits: Vec<u64>,
    /// Secondary index in MemTable: `field -> encoded_key -> Vec<usize>`.
    sec: FxHashMap<String, FxHashMap<Vec<u8>, Vec<usize>>>,
    /// IDs explicitly deleted since last segment flush (masks any older segments).
    deleted_ids: FxHashSet<String>,
    /// Cached flag: `true` iff `!rows.is_empty() || !deleted_ids.is_empty()`.
    has_overlay: bool,
}

impl MemTable {
    #[inline]
    fn is_dead_mem(&self, idx: usize) -> bool {
        let w = idx >> 6;
        w < self.dead_bits.len() && ((self.dead_bits[w] >> (idx & 63)) & 1) != 0
    }

    #[inline]
    fn mark_dead_mem(&mut self, idx: usize) -> bool {
        let w = idx >> 6;
        if w >= self.dead_bits.len() {
            self.dead_bits.resize(w + 1, 0);
        }
        let mask = 1u64 << (idx & 63);
        if (self.dead_bits[w] & mask) == 0 {
            self.dead_bits[w] |= mask;
            true
        } else {
            false
        }
    }

    #[inline]
    fn unmark_dead_mem(&mut self, idx: usize) {
        let w = idx >> 6;
        if w < self.dead_bits.len() {
            self.dead_bits[w] &= !(1u64 << (idx & 63));
        }
    }

    #[inline]
    fn truncate_dead_bits(&mut self, rows_len: usize) {
        let keep_words = rows_len.div_ceil(64);
        if self.dead_bits.len() > keep_words {
            self.dead_bits.truncate(keep_words);
        }
        let rem = rows_len & 63;
        if rem != 0
            && let Some(last) = self.dead_bits.last_mut()
        {
            *last &= (1u64 << rem) - 1;
        }
    }

    fn rebuild_sec_for_field(&mut self, field: &str) {
        let mut fmap: FxHashMap<Vec<u8>, Vec<usize>> = FxHashMap::default();
        for (idx, row) in self.rows.iter().enumerate() {
            if self.is_dead_mem(idx) {
                continue;
            }
            if let Some(cell) = row.get(field) {
                with_index_cell_key(cell, |kslice| {
                    if let Some(vec) = fmap.get_mut(kslice) {
                        vec.push(idx);
                    } else {
                        fmap.insert(kslice.to_vec(), vec![idx]);
                    }
                });
            }
        }
        self.sec.insert(field.to_string(), fmap);
    }

    fn upsert_row(
        &mut self,
        row: Row,
        indexed_fields: &[String],
        mut undo: Option<&mut MemTableUndo>,
    ) -> bool {
        let Some(id_str) = row.get("id").and_then(Cell::text) else {
            return false;
        };
        let old_idx_opt = self.by_id.get(id_str).copied();
        // Fast path outside savepoint when updating an existing MemTable row: overwrite
        // `self.rows[old_idx]` in-place without growing `rows`, `dead_bits`, or rehashing `by_id`.
        if undo.is_none()
            && let Some(old_idx) = old_idx_opt
            && self
                .sec
                .keys()
                .all(|k| indexed_fields.iter().any(|f| f == k))
        {
            for field in indexed_fields {
                if field == "id" {
                    continue;
                }
                let old_cell = self.rows[old_idx].get(field);
                let new_cell = row.get(field);
                if old_cell == new_cell && self.sec.contains_key(field.as_str()) {
                    continue;
                }
                if let Some(oc) = old_cell
                    && let Some(fmap) = self.sec.get_mut(field.as_str())
                {
                    with_index_cell_key(oc, |kslice| {
                        if let Some(vec) = fmap.get_mut(kslice)
                            && let Some(pos) = vec.iter().position(|&x| x == old_idx)
                        {
                            vec.swap_remove(pos);
                        }
                    });
                }
                if let Some(nc) = new_cell {
                    with_index_cell_key(nc, |kslice| {
                        if let Some(fmap) = self.sec.get_mut(field.as_str()) {
                            if let Some(vec) = fmap.get_mut(kslice) {
                                vec.push(old_idx);
                            } else {
                                fmap.insert(kslice.to_vec(), vec![old_idx]);
                            }
                        } else {
                            let mut fmap = FxHashMap::default();
                            fmap.insert(kslice.to_vec(), vec![old_idx]);
                            self.sec.insert(field.clone(), fmap);
                        }
                    });
                }
            }
            self.rows[old_idx] = row;
            self.has_overlay = true;
            return true;
        }

        let was_deleted = !self.deleted_ids.is_empty() && self.deleted_ids.remove(id_str);
        if let Some(u) = undo.as_deref_mut() {
            u.record_id(id_str, old_idx_opt, was_deleted);
        }
        if let Some(old_idx) = old_idx_opt
            && self.mark_dead_mem(old_idx)
            && let Some(u) = undo.as_deref_mut()
            && old_idx < u.prev_rows_len
        {
            u.added_dead_mem.push(old_idx);
        }
        let new_idx = self.rows.len();
        for field in indexed_fields {
            if field == "id" {
                continue;
            }
            if let Some(cell) = row.get(field) {
                with_index_cell_key(cell, |kslice| {
                    if let Some(fmap) = self.sec.get_mut(field.as_str()) {
                        if let Some(vec) = fmap.get_mut(kslice) {
                            vec.push(new_idx);
                        } else {
                            fmap.insert(kslice.to_vec(), vec![new_idx]);
                        }
                    } else {
                        let mut fmap = FxHashMap::default();
                        fmap.insert(kslice.to_vec(), vec![new_idx]);
                        self.sec.insert(field.clone(), fmap);
                    }
                });
            }
        }
        if let Some(v) = self.by_id.get_mut(id_str) {
            *v = new_idx;
        } else {
            self.by_id.insert(id_str.to_string(), new_idx);
        }
        self.rows.push(row);
        self.has_overlay = true;
        true
    }

    fn delete_id(&mut self, id: &str, mut undo: Option<&mut MemTableUndo>) -> bool {
        let old_idx_opt = if self.by_id.is_empty() {
            None
        } else {
            self.by_id.remove(id)
        };
        let was_deleted = !self.deleted_ids.is_empty() && self.deleted_ids.contains(id);
        if let Some(u) = undo.as_deref_mut() {
            u.record_id(id, old_idx_opt, was_deleted);
        }
        if let Some(old_idx) = old_idx_opt
            && self.mark_dead_mem(old_idx)
            && let Some(u) = undo.as_deref_mut()
            && old_idx < u.prev_rows_len
        {
            u.added_dead_mem.push(old_idx);
        }
        if !was_deleted {
            self.deleted_ids.insert(id.to_string());
        }
        self.has_overlay = !self.rows.is_empty() || !self.deleted_ids.is_empty();
        old_idx_opt.is_some()
    }

    #[inline]
    fn live_count(&self) -> usize {
        self.by_id.len()
    }

    fn drain_live_rows(&mut self) -> Vec<Row> {
        let mut out = Vec::with_capacity(self.by_id.len());
        let taken = std::mem::take(&mut self.rows);
        for (idx, r) in taken.into_iter().enumerate() {
            if !self.is_dead_mem(idx) {
                out.push(r);
            }
        }
        self.by_id.clear();
        self.dead_bits.clear();
        self.sec.clear();
        self.deleted_ids.clear();
        self.has_overlay = false;
        out
    }
}

/// Bitset of tombstoned `row_id`s per `seg_id` (`u64` words).
#[derive(Default, Clone, Serialize, Deserialize)]
pub(crate) struct SegmentTombstones {
    /// `seg_id -> bitset words` (`1` = deleted).
    words_by_seg: BTreeMap<u64, Vec<u64>>,
    /// Cached count of set bits per segment.
    dead_counts: BTreeMap<u64, u32>,
}

impl SegmentTombstones {
    #[inline(always)]
    fn word_is_dead(words: &[u64], row_id: u32) -> bool {
        let w = (row_id as usize) >> 6;
        let b = row_id & 63;
        w < words.len() && (words[w] & (1u64 << b)) != 0
    }

    /// Returns the tombstone words slice for `seg_id` only when at least one row is dead.
    #[inline]
    fn live_words(&self, seg_id: u64) -> Option<&[u64]> {
        if self.words_by_seg.is_empty() || self.dead_count(seg_id) == 0 {
            return None;
        }
        self.words_by_seg.get(&seg_id).map(Vec::as_slice)
    }

    #[inline]
    fn is_dead(&self, seg_id: u64, row_id: u32) -> bool {
        if self.words_by_seg.is_empty() {
            return false;
        }
        let Some(words) = self.words_by_seg.get(&seg_id) else {
            return false;
        };
        Self::word_is_dead(words, row_id)
    }

    #[inline]
    fn mark_dead(&mut self, seg_id: u64, row_id: u32, seg_row_count: u32) -> bool {
        let n_words = ((seg_row_count as usize) + 63) >> 6;
        let words = self
            .words_by_seg
            .entry(seg_id)
            .or_insert_with(|| vec![0u64; n_words]);
        let w = (row_id as usize) >> 6;
        if w >= words.len() {
            words.resize(w + 1, 0);
        }
        let mask = 1u64 << (row_id & 63);
        if (words[w] & mask) == 0 {
            words[w] |= mask;
            *self.dead_counts.entry(seg_id).or_insert(0) += 1;
            true
        } else {
            false
        }
    }

    #[inline]
    fn dead_count(&self, seg_id: u64) -> u32 {
        self.dead_counts.get(&seg_id).copied().unwrap_or(0)
    }

    #[inline]
    fn unmark_dead(&mut self, seg_id: u64, row_id: u32) {
        let Some(words) = self.words_by_seg.get_mut(&seg_id) else {
            return;
        };
        let w = (row_id as usize) >> 6;
        let mask = 1u64 << (row_id & 63);
        if w < words.len() && (words[w] & mask) != 0 {
            words[w] &= !mask;
            if let Some(cnt) = self.dead_counts.get_mut(&seg_id) {
                *cnt = cnt.saturating_sub(1);
            }
        }
    }

    pub(crate) fn merge_from(&mut self, other: &SegmentTombstones) {
        for (&seg_id, other_words) in &other.words_by_seg {
            let words = self.words_by_seg.entry(seg_id).or_default();
            if words.len() < other_words.len() {
                words.resize(other_words.len(), 0);
            }
            for (w, &ow) in words.iter_mut().zip(other_words.iter()) {
                *w |= ow;
            }
            let count: u32 = words.iter().map(|w| w.count_ones()).sum();
            self.dead_counts.insert(seg_id, count);
        }
    }
}

#[derive(Clone)]
struct MemTableUndo {
    existed_before: bool,
    prev_rows_len: usize,
    entries: SmallVec<[(String, Option<usize>, bool); 2]>,
    large_seen: Option<FxHashSet<String>>,
    added_dead_mem: SmallVec<[usize; 2]>,
}

impl MemTableUndo {
    #[inline]
    fn new(existed_before: bool, prev_rows_len: usize) -> Self {
        Self {
            existed_before,
            prev_rows_len,
            entries: SmallVec::new(),
            large_seen: None,
            added_dead_mem: SmallVec::new(),
        }
    }

    #[inline]
    fn record_id(&mut self, id: &str, prev_idx: Option<usize>, was_deleted: bool) {
        if let Some(ref mut set) = self.large_seen {
            if !set.contains(id) {
                let owned = id.to_string();
                set.insert(owned.clone());
                self.entries.push((owned, prev_idx, was_deleted));
            }
            return;
        }
        if self.entries.iter().any(|(k, _, _)| k == id) {
            return;
        }
        let owned = id.to_string();
        self.entries.push((owned, prev_idx, was_deleted));
        if self.entries.len() > 8 {
            let mut set = FxHashSet::with_capacity_and_hasher(16, Default::default());
            for (k, _, _) in &self.entries {
                set.insert(k.clone());
            }
            self.large_seen = Some(set);
        }
    }
}

#[derive(Clone)]
pub struct DiskSavepoint {
    saved_tables: Option<BTreeMap<String, DiskTableSchema>>,
    memtable_undos: SmallVec<[(String, MemTableUndo); 2]>,
    added_tombstones: SmallVec<[(u64, u32); 4]>,
    pending_wal_ops: Vec<DiskWalOp>,
    added_dirty_overlay: SmallVec<[String; 2]>,
}

// ============================================================================
// Out-of-Core DiskEngine + L1 In-Memory HotTierCache
// ============================================================================

struct CachedJoinDim {
    gen_key: u64,
    table: String,
    fields: Vec<String>,
    map: Arc<FxHashMap<Box<str>, SmallVec<[Cell; 8]>>>,
}

pub struct DiskEngine {
    dir: PathBuf,
    pub manifest: DiskManifest,
    /// `table_name -> ordered Vec<Arc<DiskSegment>>` (oldest first, newest last).
    segments: BTreeMap<String, Vec<Arc<DiskSegment>>>,
    memtables: BTreeMap<String, MemTable>,
    /// Cached flag: `true` iff at least one table in `memtables` has `has_overlay == true`.
    has_any_overlay: bool,
    tombstones: SegmentTombstones,
    hot_cache: Arc<HotTierCache>,
    active_savepoint: Option<DiskSavepoint>,
    /// Bumped on every in-memory overlay mutation and savepoint rollback.
    overlay_epoch: u64,
    dirty_overlay: FxHashSet<String>,
    wal_file: Option<File>,
    wal_buf: Vec<u8>,
    pub(crate) wal_bytes: u64,
    sync_full: bool,
    read_only: bool,
    disk_lock: Option<File>,
    /// Shared with the store checkpoint: `true` while the checkpoint holds the FENCE file
    /// exclusively. Readers are already excluded then, so obsolete segment dirs may be
    /// removed without re-probing (a fresh flock probe would fail against our own lock).
    fence_exclusive_held: Arc<AtomicBool>,
    pub(crate) remote_tier: Option<remote::RemoteTier>,
    join_dim_cache: Mutex<Option<CachedJoinDim>>,
}

/// RAII guard marking that the checkpoint currently holds the FENCE lock exclusively;
/// while alive, `safe_remove_seg_dir` skips the flock probe.
pub(crate) struct FenceExclusiveGuard {
    flag: Arc<AtomicBool>,
}

impl Drop for FenceExclusiveGuard {
    fn drop(&mut self) {
        self.flag.store(false, std::sync::atomic::Ordering::Release);
    }
}

impl DiskEngine {
    /// Called by the store checkpoint right after acquiring the exclusive FENCE lock.
    /// The returned guard owns a shared handle and must be dropped before the fence
    /// itself is released.
    pub(crate) fn mark_fence_exclusive_held(&self) -> FenceExclusiveGuard {
        self.fence_exclusive_held
            .store(true, std::sync::atomic::Ordering::Release);
        FenceExclusiveGuard {
            flag: Arc::clone(&self.fence_exclusive_held),
        }
    }
}

#[cfg(unix)]
fn flock_nb_file(f: &File, exclusive: bool) -> std::io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let op = if exclusive {
        libc::LOCK_EX | libc::LOCK_NB
    } else {
        libc::LOCK_SH | libc::LOCK_NB
    };
    let rc = unsafe { libc::flock(f.as_raw_fd(), op) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(unix))]
fn flock_nb_file(_f: &File, _exclusive: bool) -> std::io::Result<()> {
    Ok(())
}

fn acquire_disk_writer_lock(dir: &Path) -> Result<File, Error> {
    let path = dir.join(DISK_LOCK_FILE);
    let f = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .map_err(io_err)?;
    flock_nb_file(&f, true).map_err(|e| {
        if e.kind() == std::io::ErrorKind::WouldBlock {
            Error::runtime("disk engine directory is already locked by another writer")
        } else {
            io_err(e)
        }
    })?;
    Ok(f)
}

/// Safely unlink an obsolete segment directory only if no external reader holds shared `FENCE`.
///
/// `fence_held` means the caller (the store checkpoint) already holds the FENCE lock
/// exclusively: no reader can be attached, so removal is unconditionally safe. Without it we
/// probe with a fresh non-blocking exclusive flock; a failure means *someone* (possibly a
/// reader, possibly our own checkpoint fence) holds it, and we leave the directory in place.
fn safe_remove_seg_dir(dir: &Path, seg_id: u64, fence_held: bool) {
    let seg_dir = dir.join(SEGMENTS_DIR).join(format!("seg_{seg_id:08}"));
    if fence_held {
        let _ = fs::remove_dir_all(&seg_dir);
        return;
    }
    let fence_path = dir.join(crate::persist::FENCE_NAME);
    if fence_path.exists() {
        let Ok(f) = OpenOptions::new().read(true).write(true).open(&fence_path) else {
            return;
        };
        if flock_nb_file(&f, true).is_err() {
            return;
        }
        let _ = fs::remove_dir_all(&seg_dir);
    } else {
        let _ = fs::remove_dir_all(&seg_dir);
    }
}

#[derive(Debug, Clone)]
pub struct DiskVecHit {
    pub seg_id: u64,
    pub row_id: u32,
    pub score: f32,
}

/// Detect whether `dir` is an initialized `DiskEngine` directory.
pub fn is_disk_dir(dir: &Path) -> bool {
    dir.is_dir() && dir.join(MANIFEST_FILE).is_file()
}

impl DiskEngine {
    /// Open or create a read-write `DiskEngine` directory in ~2–10 ms (`mmap` only, zero bulk RAM load).
    pub fn open(dir: impl AsRef<Path>, sync_full: bool) -> Result<Self, Error> {
        Self::open_with_hot_cache(dir, sync_full, HotCacheConfig::default())
    }

    pub fn open_with_hot_cache(
        dir: impl AsRef<Path>,
        sync_full: bool,
        hot_cfg: HotCacheConfig,
    ) -> Result<Self, Error> {
        let dir = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir).map_err(io_err)?;
        fs::create_dir_all(dir.join(SEGMENTS_DIR)).map_err(io_err)?;
        let disk_lock = acquire_disk_writer_lock(&dir)?;

        let manifest_path = dir.join(MANIFEST_FILE);
        // Without the manifest, segments on disk are unreachable; starting a fresh, empty
        // manifest over them would silently drop the tables (and the next checkpoint
        // would make that permanent).
        if !manifest_path.exists()
            && fs::read_dir(dir.join(SEGMENTS_DIR)).is_ok_and(|mut entries| {
                entries
                    .any(|e| e.is_ok_and(|e| e.file_name().to_string_lossy().starts_with("seg_")))
            })
        {
            return Err(Error::runtime(format!(
                "disk manifest missing in '{}' while segments exist; refusing to start empty",
                dir.display()
            )));
        }
        let manifest: DiskManifest = if manifest_path.exists() {
            let bytes = fs::read(&manifest_path).map_err(io_err)?;
            let m: DiskManifest = serde_json::from_slice(&bytes).map_err(io_err)?;
            if m.version > DISK_FORMAT_VERSION {
                return Err(Error::runtime(format!(
                    "disk format version {} in '{}' is newer than this build supports ({}); \
                     open it read-only or upgrade lin",
                    m.version,
                    dir.display(),
                    DISK_FORMAT_VERSION
                )));
            }
            m
        } else {
            let m = DiskManifest {
                version: DISK_FORMAT_VERSION,
                generation: 0,
                next_seg_id: 1,
                embed_id: "nomic-embed-text/768".into(),
                tables: BTreeMap::new(),
                segments: Vec::new(),
                tombstones_crc: None,
                constraints: BTreeMap::new(),
                catalog_collections: BTreeMap::new(),
                catalog_rels: BTreeMap::new(),
            };
            let bytes = serde_json::to_vec_pretty(&m).map_err(io_err)?;
            let tmp_manifest = dir.join(format!("{MANIFEST_FILE}.init.{}.tmp", std::process::id()));
            {
                let mut f = File::create(&tmp_manifest).map_err(io_err)?;
                f.write_all(&bytes).map_err(io_err)?;
                if sync_full {
                    crate::persist::durable_sync(&f).map_err(crate::persist::io_err_from_os)?;
                }
            }
            fs::rename(&tmp_manifest, &manifest_path).map_err(|e| {
                let _ = fs::remove_file(&tmp_manifest);
                io_err(e)
            })?;
            if sync_full {
                crate::persist::sync_dir_checked(&dir)?;
            }
            m
        };

        let tomb_path = dir.join(TOMBSTONES_FILE);
        let tombstones = Self::load_verified_tombstones(&tomb_path, manifest.tombstones_crc)?;

        let mut segments: BTreeMap<String, Vec<Arc<DiskSegment>>> = BTreeMap::new();
        for seg_meta in &manifest.segments {
            let seg_dir = dir
                .join(SEGMENTS_DIR)
                .join(format!("seg_{:08}", seg_meta.seg_id));
            let opened = DiskSegment::open(&seg_dir, seg_meta.clone())?;
            segments
                .entry(seg_meta.table.clone())
                .or_default()
                .push(Arc::new(opened));
        }

        let wal_path = dir.join(WAL_FILE);
        let wal_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&wal_path)
            .map_err(io_err)?;

        let mut engine = Self {
            dir,
            manifest,
            segments,
            memtables: BTreeMap::new(),
            has_any_overlay: false,
            tombstones,
            hot_cache: Arc::new(HotTierCache::new(hot_cfg)),
            active_savepoint: None,
            overlay_epoch: 0,
            dirty_overlay: FxHashSet::default(),
            wal_file: Some(wal_file),
            wal_buf: Vec::with_capacity(16 * 1024),
            wal_bytes: 0,
            sync_full,
            read_only: false,
            disk_lock: Some(disk_lock),
            fence_exclusive_held: Arc::new(AtomicBool::new(false)),
            remote_tier: None,
            join_dim_cache: Mutex::new(None),
        };
        engine.replay_wal()?;
        Ok(engine)
    }

    /// Open a read-only `DiskEngine` handle (`mmap` shared OS pages + bounded L1 Hot Cache).
    pub fn open_read_only(dir: impl AsRef<Path>) -> Result<Self, Error> {
        Self::open_read_only_with_hot_cache(dir, HotCacheConfig::default())
    }

    pub fn open_read_only_with_hot_cache(
        dir: impl AsRef<Path>,
        hot_cfg: HotCacheConfig,
    ) -> Result<Self, Error> {
        let dir = dir.as_ref().to_path_buf();
        let manifest_path = dir.join(MANIFEST_FILE);
        if !manifest_path.exists() {
            return Err(Error::runtime(format!(
                "disk manifest not found in '{}'",
                dir.display()
            )));
        }
        let manifest: DiskManifest =
            serde_json::from_slice(&fs::read(&manifest_path).map_err(io_err)?).map_err(io_err)?;
        let tomb_path = dir.join(TOMBSTONES_FILE);
        let tombstones = Self::load_verified_tombstones(&tomb_path, manifest.tombstones_crc)?;
        let mut segments: BTreeMap<String, Vec<Arc<DiskSegment>>> = BTreeMap::new();
        for seg_meta in &manifest.segments {
            let seg_dir = dir
                .join(SEGMENTS_DIR)
                .join(format!("seg_{:08}", seg_meta.seg_id));
            let opened = DiskSegment::open(&seg_dir, seg_meta.clone())?;
            segments
                .entry(seg_meta.table.clone())
                .or_default()
                .push(Arc::new(opened));
        }
        let mut engine = Self {
            dir: dir.clone(),
            manifest,
            segments,
            memtables: BTreeMap::new(),
            has_any_overlay: false,
            tombstones,
            hot_cache: Arc::new(HotTierCache::new(hot_cfg)),
            active_savepoint: None,
            overlay_epoch: 0,
            dirty_overlay: FxHashSet::default(),
            wal_file: None,
            wal_buf: Vec::new(),
            wal_bytes: 0,
            sync_full: false,
            read_only: true,
            disk_lock: None,
            fence_exclusive_held: Arc::new(AtomicBool::new(false)),
            remote_tier: None,
            join_dim_cache: Mutex::new(None),
        };
        let wal_path = dir.join(WAL_FILE);
        if wal_path.exists() {
            let mut f = File::open(&wal_path).map_err(io_err)?;
            let _ = engine.replay_wal_from_file(&mut f, false)?;
        }
        Ok(engine)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Capture a zero-I/O point-in-time MVCC view of `self` (`O(#segments + MemTable)` in microseconds).
    pub fn snapshot_view(&self) -> Self {
        Self {
            dir: self.dir.clone(),
            manifest: self.manifest.clone(),
            segments: self.segments.clone(),
            memtables: self.memtables.clone(),
            has_any_overlay: self.has_any_overlay,
            tombstones: self.tombstones.clone(),
            hot_cache: Arc::new(HotTierCache::new(HotCacheConfig {
                enabled: false,
                max_bytes: 0,
                max_rows: 0,
                max_vec_queries: 0,
            })),
            active_savepoint: None,
            overlay_epoch: 0,
            dirty_overlay: self.dirty_overlay.clone(),
            wal_file: None,
            wal_buf: Vec::new(),
            wal_bytes: 0,
            sync_full: false,
            read_only: true,
            disk_lock: None,
            fence_exclusive_held: Arc::new(AtomicBool::new(false)),
            remote_tier: self.remote_tier.clone(),
            join_dim_cache: Mutex::new(None),
        }
    }

    /// Fork a writer handle preserving active [`HotCacheConfig`] (`A-15`) when `StoreDiskTier::engine_mut` detaches from a shared `Arc`.
    pub(crate) fn fork_for_writer(&self) -> Self {
        let mut copy = self.snapshot_view();
        copy.hot_cache = Arc::new(HotTierCache::new(self.hot_cache.config()));
        copy.read_only = self.read_only;
        copy.sync_full = self.sync_full;
        copy
    }

    pub fn hot_cache_stats(&self) -> HotCacheStats {
        self.hot_cache.stats()
    }

    pub fn clear_hot_cache(&self) {
        self.hot_cache.clear_all();
    }

    pub fn set_sync_full(&mut self, sync_full: bool) {
        self.sync_full = sync_full;
    }

    pub fn flush_wal(&mut self) -> Result<(), Error> {
        if let Some(f) = self.wal_file.as_mut() {
            crate::persist::durable_sync(f)
                .or_else(|_| f.sync_data())
                .map_err(io_err)?;
        }
        Ok(())
    }

    /// Pre-warm up to `limit` live rows of `table` into the L1 in-memory HotTierCache.
    pub fn warm_table_into_hot_cache(
        &self,
        table: &str,
        limit: Option<usize>,
    ) -> Result<usize, Error> {
        let mut count = 0usize;
        self.scan_projected(table, None, |row| {
            if let Some(id) = row.get("id").and_then(Cell::text) {
                self.hot_cache.put_row(table, id, Arc::new(row.clone()));
                count += 1;
            }
            if let Some(max_n) = limit
                && count >= max_n
            {
                return Ok(false);
            }
            Ok(true)
        })?;
        Ok(count)
    }

    fn replay_wal(&mut self) -> Result<(), Error> {
        let Some(mut f) = self.wal_file.take() else {
            return Ok(());
        };
        let valid_end = self.replay_wal_from_file(&mut f, true)?;
        f.set_len(valid_end).map_err(io_err)?;
        f.seek(SeekFrom::End(0)).map_err(io_err)?;
        if valid_end == 0 {
            crate::persist::reserve_wal_space(&f, 256 * 1024, true);
        }
        self.wal_bytes = valid_end;
        self.wal_file = Some(f);
        Ok(())
    }

    fn replay_wal_from_file(&mut self, f: &mut File, writable: bool) -> Result<u64, Error> {
        const MAX_WAL_FRAME_BYTES: usize = 256 * 1024 * 1024;
        f.seek(SeekFrom::Start(0)).map_err(io_err)?;
        let mut reader = BufReader::new(f);
        let mut valid_pos = 0u64;
        let mut header = [0u8; 12]; // b"LWAL" (4B) + len: u32 (4B) + crc32: u32 (4B)
        let mut payload = Vec::new();
        loop {
            match reader.read_exact(&mut header) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(e) => return Err(io_err(e)),
            }
            if &header[0..4] != b"LWAL" {
                if header.iter().all(|&b| b == 0) {
                    let mut chunk = [0u8; 4096];
                    let mut all_zero = true;
                    loop {
                        match reader.read(&mut chunk) {
                            Ok(0) => break,
                            Ok(n) => {
                                if chunk[..n].iter().any(|&b| b != 0) {
                                    all_zero = false;
                                    break;
                                }
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                            Err(e) => return Err(io_err(e)),
                        }
                    }
                    if all_zero {
                        break;
                    }
                }
                return Err(io_err("corrupt disk wal frame header"));
            }
            let payload_len = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
            if payload_len > MAX_WAL_FRAME_BYTES {
                return Err(io_err("corrupt disk wal frame exceeds max length"));
            }
            let expected_crc = u32::from_le_bytes(header[8..12].try_into().unwrap());
            payload.resize(payload_len, 0);
            match reader.read_exact(&mut payload) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(e) => return Err(io_err(e)),
            }
            if crate::crc::hardware_crc32c(&payload) != expected_crc
                && crc32fast::hash(&payload) != expected_crc
            {
                return Err(io_err("corrupt disk wal frame crc mismatch"));
            }
            let frame = rmp_serde::from_slice::<DiskWalFrame>(&payload)
                .map_err(|e| io_err(format!("corrupt disk wal frame decode: {e}")))?;
            if frame.generation > self.manifest.generation {
                for op in frame.ops {
                    self.apply_op_in_memory(op);
                }
                self.manifest.generation = frame.generation;
            }
            valid_pos += 12 + (payload_len as u64);
        }
        let _ = writable;
        Ok(valid_pos)
    }

    fn append_wal_ops(&mut self, generation: u64, ops: &[DiskWalOp]) -> Result<(), Error> {
        let Some(f) = self.wal_file.as_mut() else {
            return Ok(());
        };
        let frame = DiskWalFrameRef { generation, ops };
        self.wal_buf.clear();
        self.wal_buf.extend_from_slice(&[0u8; 12]);
        rmp_serde::encode::write(&mut self.wal_buf, &frame).map_err(io_err)?;
        let payload_len = self.wal_buf.len() - 12;
        let crc = crate::crc::hardware_crc32c(&self.wal_buf[12..]);

        self.wal_buf[0..4].copy_from_slice(b"LWAL");
        self.wal_buf[4..8].copy_from_slice(&(payload_len as u32).to_le_bytes());
        self.wal_buf[8..12].copy_from_slice(&crc.to_le_bytes());

        f.write_all(&self.wal_buf).map_err(io_err)?;
        if self.sync_full {
            crate::persist::durable_sync(f)
                .or_else(|_| f.sync_data())
                .map_err(io_err)?;
        }
        self.wal_bytes += self.wal_buf.len() as u64;
        Ok(())
    }

    fn mark_segment_key_dead(&mut self, table: &str, id: &str) -> bool {
        let Some(segs) = self.segments.get(table) else {
            return false;
        };
        let mut newly_dead = SmallVec::<[(u64, u32); 2]>::new();
        with_text_index_key(id, |kbuf| {
            for seg in segs {
                let sid = seg.meta.seg_id;
                let nrows = seg.meta.row_count;
                seg.pk_index.for_each_key(kbuf, |rid| {
                    if self.tombstones.mark_dead(sid, rid, nrows) {
                        newly_dead.push((sid, rid));
                    }
                    true
                });
            }
        });
        let any_dead = !newly_dead.is_empty();
        if let Some(sp) = self.active_savepoint.as_mut() {
            sp.added_tombstones.extend(newly_dead);
        }
        any_dead
    }

    #[inline(always)]
    fn active_memtable(&self, table: &str) -> Option<&MemTable> {
        if !self.has_any_overlay {
            return None;
        }
        self.memtables.get(table).filter(|mt| mt.has_overlay)
    }

    #[inline(always)]
    fn active_memtable_rows(&self, table: &str) -> Option<&MemTable> {
        if !self.has_any_overlay {
            return None;
        }
        self.memtables.get(table).filter(|mt| !mt.by_id.is_empty())
    }

    #[inline]
    fn refresh_has_any_overlay(&mut self) {
        self.has_any_overlay = self.memtables.values().any(|mt| mt.has_overlay);
    }

    #[inline]
    fn mark_table_dirty_overlay(&mut self, table: &str) {
        if !self.dirty_overlay.contains(table) {
            let owned = table.to_owned();
            if let Some(sp) = self.active_savepoint.as_mut() {
                sp.added_dirty_overlay.push(owned.clone());
            }
            self.dirty_overlay.insert(owned);
        }
        self.overlay_epoch = self.overlay_epoch.wrapping_add(1);
    }

    #[inline]
    fn snapshot_tables_for_savepoint(&mut self) {
        if let Some(sp) = self.active_savepoint.as_mut()
            && sp.saved_tables.is_none()
        {
            sp.saved_tables = Some(self.manifest.tables.clone());
        }
    }

    #[inline]
    fn ensure_memtable_undo(&mut self, table: &str) {
        if let Some(sp) = self.active_savepoint.as_mut()
            && !sp.memtable_undos.iter().any(|(t, _)| t == table)
        {
            let (existed_before, prev_rows_len) = match self.memtables.get(table) {
                Some(mt) => (true, mt.rows.len()),
                None => (false, 0),
            };
            sp.memtable_undos.push((
                table.to_string(),
                MemTableUndo::new(existed_before, prev_rows_len),
            ));
        }
    }

    fn ensure_schema_columns_for_rows(&mut self, table: &str, rows: &[Row]) {
        let needs_schema_mut = match self.manifest.tables.get(table) {
            None => true,
            Some(t) => rows.iter().any(|row| {
                row.iter().any(|(k, cell)| {
                    if matches!(cell, Cell::Null) {
                        return false;
                    }
                    match t.columns.iter().find(|c| c.name == *k) {
                        None => true,
                        Some(existing) => {
                            if let Cell::Vec(v) = cell
                                && !v.is_empty()
                            {
                                !matches!(
                                    existing.kind,
                                    DiskColKind::VecF32Sq8 { dim } if dim == v.len() as u32
                                )
                            } else {
                                // A fraction arriving in an integer column widens it.
                                existing.kind == DiskColKind::Int64
                                    && matches!(cell, Cell::Float(_))
                            }
                        }
                    }
                })
            }),
        };
        if needs_schema_mut {
            self.snapshot_tables_for_savepoint();
            if let Some(t) = self.manifest.tables.get_mut(table) {
                for row in rows {
                    for (k, cell) in row {
                        if matches!(cell, Cell::Null) {
                            continue;
                        }
                        if let Some(existing) = t.columns.iter_mut().find(|c| c.name == *k) {
                            if let Cell::Vec(v) = cell
                                && !v.is_empty()
                            {
                                existing.kind = DiskColKind::VecF32Sq8 {
                                    dim: v.len() as u32,
                                };
                            } else if existing.kind == DiskColKind::Int64
                                && matches!(cell, Cell::Float(_))
                            {
                                existing.kind = DiskColKind::Float64;
                            }
                        } else {
                            let kind = match cell {
                                Cell::Int(_) => DiskColKind::Int64,
                                Cell::Float(_) => DiskColKind::Float64,
                                Cell::Bool(_) => DiskColKind::Bool,
                                Cell::Time(_) => DiskColKind::Time64,
                                Cell::Vec(v) => DiskColKind::VecF32Sq8 {
                                    dim: v.len() as u32,
                                },
                                Cell::Text(_) | Cell::SmallText(_) | Cell::Null => {
                                    DiskColKind::TextZstd
                                }
                            };
                            t.columns.push(DiskColSchema {
                                name: k.clone(),
                                kind,
                            });
                        }
                    }
                }
            } else {
                let inferred = infer_schema_from_rows(table, rows);
                self.manifest.tables.insert(table.to_string(), inferred);
            }
        }
    }

    fn apply_op_in_memory(&mut self, op: DiskWalOp) {
        self.overlay_epoch = self.overlay_epoch.wrapping_add(1);
        match op {
            DiskWalOp::EnsureTable { schema } => {
                self.snapshot_tables_for_savepoint();
                self.manifest
                    .tables
                    .entry(schema.name.clone())
                    .and_modify(|existing| {
                        for col in &schema.columns {
                            if !existing.columns.iter().any(|c| c.name == col.name) {
                                existing.columns.push(col.clone());
                            }
                        }
                        for idx in &schema.indexed_fields {
                            if !existing.indexed_fields.contains(idx) {
                                existing.indexed_fields.push(idx.clone());
                            }
                        }
                    })
                    .or_insert(schema);
            }
            DiskWalOp::EnsureIndex { table, field } => {
                self.ensure_memtable_undo(&table);
                if self
                    .manifest
                    .tables
                    .get(&table)
                    .is_some_and(|t| !t.indexed_fields.contains(&field))
                {
                    self.snapshot_tables_for_savepoint();
                    if let Some(t) = self.manifest.tables.get_mut(&table) {
                        t.indexed_fields.push(field.clone());
                    }
                }
                if let Some(mt) = self.memtables.get_mut(&table) {
                    mt.rebuild_sec_for_field(&field);
                }
            }
            DiskWalOp::UpsertBatch { table, rows } => {
                let _ = self.apply_upsert_rows_in_memory(&table, rows);
            }
            DiskWalOp::DeleteIds { table, ids } => {
                let _ = self.apply_delete_ids_in_memory(&table, &ids);
            }
        }
    }

    fn apply_upsert_rows_in_memory(&mut self, table: &str, rows: Vec<Row>) -> usize {
        if rows.is_empty() {
            return 0;
        }
        self.ensure_memtable_undo(table);
        self.ensure_schema_columns_for_rows(table, &rows);
        for row in &rows {
            if let Some(id) = row.get("id").and_then(Cell::text) {
                self.mark_segment_key_dead(table, id);
                self.hot_cache.invalidate_row(table, id);
            }
        }
        if !self.memtables.contains_key(table) {
            self.memtables.insert(table.to_owned(), MemTable::default());
        }
        let indexed_fields: &[String] = self
            .manifest
            .tables
            .get(table)
            .map(|t| t.indexed_fields.as_slice())
            .unwrap_or(&[]);
        let mt = self.memtables.get_mut(table).unwrap();
        let mut undo = self.active_savepoint.as_mut().and_then(|sp| {
            sp.memtable_undos
                .iter_mut()
                .find(|(t, _)| t == table)
                .map(|(_, u)| u)
        });
        let mut upserted = 0usize;
        for row in rows {
            if mt.upsert_row(row, indexed_fields, undo.as_deref_mut()) {
                upserted += 1;
            }
        }
        if mt.has_overlay {
            self.has_any_overlay = true;
        }
        upserted
    }

    fn apply_delete_ids_in_memory<S: AsRef<str>>(&mut self, table: &str, ids: &[S]) -> usize {
        if ids.is_empty() {
            return 0;
        }
        self.ensure_memtable_undo(table);
        let mut deleted = 0usize;
        if !self.memtables.contains_key(table) {
            self.memtables.insert(table.to_owned(), MemTable::default());
        }
        for id_ref in ids {
            let id = id_ref.as_ref();
            let seg_dead = self.mark_segment_key_dead(table, id);
            self.hot_cache.invalidate_row(table, id);
            let mt = self.memtables.get_mut(table).unwrap();
            let mut undo = self.active_savepoint.as_mut().and_then(|sp| {
                sp.memtable_undos
                    .iter_mut()
                    .find(|(t, _)| t == table)
                    .map(|(_, u)| u)
            });
            let mt_dead = mt.delete_id(id, undo.as_deref_mut());
            if seg_dead || mt_dead {
                deleted += 1;
            }
        }
        if self.memtables.get(table).is_some_and(|mt| mt.has_overlay) {
            self.has_any_overlay = true;
        }
        deleted
    }

    /// Upsert `rows` into `table`'s in-memory overlay (`MemTable` + tombstones + `hot_cache`
    /// invalidation + `dirty_overlay`) without writing or fsyncing `DiskEngine`'s `cold/wal`.
    /// Used when `Persist::log` already durably logged the mutation.
    pub fn upsert_rows_mem_only(&mut self, table: &str, rows: Vec<Row>) -> Result<usize, Error> {
        if rows.is_empty() {
            return Ok(0);
        }
        self.mark_table_dirty_overlay(table);
        Ok(self.apply_upsert_rows_in_memory(table, rows))
    }

    /// Single-row convenience wrapper around [`Self::upsert_rows_mem_only`].
    pub fn upsert_row_mem_only(&mut self, table: &str, row: Row) -> Result<usize, Error> {
        self.upsert_rows_mem_only(table, vec![row])
    }

    /// Delete `ids` in `table`'s in-memory overlay (`MemTable` + tombstones + `hot_cache`
    /// invalidation + `dirty_overlay`) without writing or fsyncing `DiskEngine`'s `cold/wal`.
    /// Used when `Persist::log` already durably logged the mutation.
    pub fn delete_by_ids_mem_only(&mut self, table: &str, ids: &[String]) -> Result<usize, Error> {
        if ids.is_empty() {
            return Ok(0);
        }
        self.mark_table_dirty_overlay(table);
        Ok(self.apply_delete_ids_in_memory(table, ids))
    }

    /// Single-ID borrowed slice convenience for [`Self::delete_by_ids_mem_only`] avoiding `String` allocation.
    pub fn delete_id_mem_only(&mut self, table: &str, id: &str) -> Result<usize, Error> {
        self.mark_table_dirty_overlay(table);
        Ok(self.apply_delete_ids_in_memory(table, &[id]))
    }

    /// Upsert `rows` durably into `DiskEngine`'s WAL and in-memory `MemTable` (standalone `DiskEngine` mode).
    pub fn upsert_rows_mem_and_wal(&mut self, table: &str, rows: Vec<Row>) -> Result<usize, Error> {
        if rows.is_empty() {
            return Ok(0);
        }
        let n = rows.len();
        self.commit_ops(vec![DiskWalOp::UpsertBatch {
            table: table.to_owned(),
            rows,
        }])?;
        Ok(n)
    }

    /// Delete `ids` durably in `DiskEngine`'s WAL and in-memory `MemTable` (standalone `DiskEngine` mode).
    pub fn delete_by_ids_mem_and_wal(
        &mut self,
        table: &str,
        ids: &[String],
    ) -> Result<usize, Error> {
        if ids.is_empty() {
            return Ok(0);
        }
        let n = ids.len();
        self.commit_ops(vec![DiskWalOp::DeleteIds {
            table: table.to_owned(),
            ids: ids.to_vec(),
        }])?;
        Ok(n)
    }

    /// Begin an interactive ACID transaction savepoint.
    pub fn begin_savepoint(&mut self) -> Result<(), Error> {
        if self.read_only {
            return Err(Error::runtime(
                "cannot begin transaction on read-only DiskEngine",
            ));
        }
        if self.active_savepoint.is_some() {
            return Err(Error::runtime(
                "nested DiskEngine savepoints are not supported",
            ));
        }
        self.active_savepoint = Some(DiskSavepoint {
            saved_tables: None,
            memtable_undos: SmallVec::new(),
            added_tombstones: SmallVec::new(),
            pending_wal_ops: Vec::new(),
            added_dirty_overlay: SmallVec::new(),
        });
        Ok(())
    }

    /// Start an in-memory overlay savepoint even when `self.read_only` (`cold: true` tier).
    pub fn begin_mem_savepoint(&mut self) {
        if self.active_savepoint.is_some() {
            return;
        }
        self.active_savepoint = Some(DiskSavepoint {
            saved_tables: None,
            memtable_undos: SmallVec::new(),
            added_tombstones: SmallVec::new(),
            pending_wal_ops: Vec::new(),
            added_dirty_overlay: SmallVec::new(),
        });
    }

    pub fn discard_mem_savepoint(&mut self) {
        self.active_savepoint = None;
    }

    pub fn apply_mem_overlay_op(&mut self, op: DiskWalOp) {
        let tbl: Option<&str> = match &op {
            DiskWalOp::EnsureTable { schema } => Some(schema.name.as_str()),
            DiskWalOp::EnsureIndex { table, .. }
            | DiskWalOp::UpsertBatch { table, .. }
            | DiskWalOp::DeleteIds { table, .. } => Some(table.as_str()),
        };
        if let Some(t) = tbl
            && !self.dirty_overlay.contains(t)
        {
            let owned = t.to_owned();
            if let Some(sp) = self.active_savepoint.as_mut() {
                sp.added_dirty_overlay.push(owned.clone());
            }
            self.dirty_overlay.insert(owned);
        }
        // Overlay writes do not advance `manifest.generation`, so cached query results
        // need their own epoch to go stale.
        self.overlay_epoch = self.overlay_epoch.wrapping_add(1);
        self.apply_op_in_memory(op);
    }

    /// Generation key for cached query results: durable generation mixed with the overlay epoch.
    #[inline]
    pub(crate) fn query_cache_gen(&self) -> u64 {
        self.manifest
            .generation
            .wrapping_add(self.overlay_epoch.wrapping_mul(0x9E37_79B9_7F4A_7C15))
    }

    #[inline]
    pub fn has_dirty_overlay(&self) -> bool {
        !self.dirty_overlay.is_empty()
    }

    #[inline]
    pub(crate) fn can_share_snapshot_arc(&self) -> bool {
        !self.has_any_overlay && self.active_savepoint.is_none() && self.disk_lock.is_none()
    }

    pub(crate) fn registered_table_snapshots(
        &self,
        tables: &FxHashSet<String>,
    ) -> Vec<(String, DiskTableSchema, Vec<SegmentMeta>)> {
        let mut out = Vec::new();
        for t in tables {
            if let Some(schema) = self.manifest.tables.get(t) {
                let segs: Vec<SegmentMeta> = self
                    .manifest
                    .segments
                    .iter()
                    .filter(|s| &s.table == t)
                    .cloned()
                    .collect();
                if !segs.is_empty() {
                    out.push((t.clone(), schema.clone(), segs));
                }
            }
        }
        out
    }

    #[inline]
    pub fn table_has_dirty_overlay(&self, table: &str) -> bool {
        self.dirty_overlay.contains(table)
    }

    pub(crate) fn drain_dirty_overlays(
        &mut self,
    ) -> (BTreeMap<String, Vec<Row>>, SegmentTombstones) {
        let mut out = BTreeMap::new();
        let tables: Vec<String> = self.dirty_overlay.drain().collect();
        for t in tables {
            if let Some(mt) = self.memtables.get_mut(&t) {
                let rows = mt.drain_live_rows();
                if !rows.is_empty() {
                    out.insert(t, rows);
                }
            }
        }
        self.refresh_has_any_overlay();
        (out, self.tombstones.clone())
    }

    pub(crate) fn merge_overlay_and_flush(
        &mut self,
        mem_rows: BTreeMap<String, Vec<Row>>,
        tombstones: &SegmentTombstones,
    ) -> Result<(), Error> {
        self.tombstones.merge_from(tombstones);
        for (table, rows) in mem_rows {
            if rows.is_empty() {
                continue;
            }
            let _ = self.ensure_schema_columns_for_rows(&table, &rows);
            for chunk in rows.chunks(65_536) {
                self.write_bulk_segment(&table, chunk)?;
            }
        }
        self.dirty_overlay.clear();
        Ok(())
    }

    pub fn has_active_savepoint(&self) -> bool {
        self.active_savepoint.is_some()
    }

    pub fn commit_savepoint(&mut self) -> Result<u64, Error> {
        let Some(sp) = self.active_savepoint.take() else {
            return Ok(self.manifest.generation);
        };
        if sp.pending_wal_ops.is_empty() {
            return Ok(self.manifest.generation);
        }
        let next_gen = self.manifest.generation + 1;
        self.append_wal_ops(next_gen, &sp.pending_wal_ops)?;
        self.manifest.generation = next_gen;

        let total_mem_rows: usize = self.memtables.values().map(MemTable::live_count).sum();
        if total_mem_rows >= 32_768 || self.wal_bytes >= 64 * 1024 * 1024 {
            self.checkpoint()?;
        }
        Ok(next_gen)
    }

    pub fn rollback_savepoint(&mut self) {
        let Some(sp) = self.active_savepoint.take() else {
            return;
        };
        self.overlay_epoch = self.overlay_epoch.wrapping_add(1);
        for t in sp.added_dirty_overlay {
            self.dirty_overlay.remove(&t);
        }
        if let Some(saved_tables) = sp.saved_tables {
            self.manifest.tables = saved_tables;
        }
        for (tbl, undo) in sp.memtable_undos {
            if !undo.existed_before {
                self.memtables.remove(&tbl);
                continue;
            }
            let remove_empty = if let Some(mt) = self.memtables.get_mut(&tbl) {
                mt.rows.truncate(undo.prev_rows_len);
                mt.truncate_dead_bits(undo.prev_rows_len);
                for idx in undo.added_dead_mem {
                    mt.unmark_dead_mem(idx);
                }
                for (id, prev_idx, was_del) in undo.entries {
                    match prev_idx {
                        Some(i) => {
                            mt.by_id.insert(id.clone(), i);
                        }
                        None => {
                            mt.by_id.remove(&id);
                        }
                    }
                    if was_del {
                        mt.deleted_ids.insert(id);
                    } else {
                        mt.deleted_ids.remove(&id);
                    }
                }
                mt.sec.clear();
                if let Some(schema) = self.manifest.tables.get(&tbl) {
                    for field in &schema.indexed_fields {
                        if field != "id" {
                            mt.rebuild_sec_for_field(field);
                        }
                    }
                }
                mt.has_overlay = !mt.rows.is_empty() || !mt.deleted_ids.is_empty();
                !mt.has_overlay
            } else {
                false
            };
            if remove_empty {
                self.memtables.remove(&tbl);
            }
        }
        self.refresh_has_any_overlay();
        for (sid, rid) in sp.added_tombstones {
            self.tombstones.unmark_dead(sid, rid);
        }
        self.hot_cache.clear_all();
    }

    /// Commit a batch of ACID operations atomically to WAL + MemTable (or stage into active savepoint).
    pub fn commit_ops(&mut self, ops: Vec<DiskWalOp>) -> Result<u64, Error> {
        if self.read_only {
            return Err(Error::runtime("cannot mutate read-only DiskEngine"));
        }
        if ops.is_empty() {
            return Ok(self.manifest.generation);
        }
        if self.active_savepoint.is_some() {
            for op in ops {
                if let Some(sp) = self.active_savepoint.as_mut() {
                    sp.pending_wal_ops.push(op.clone());
                }
                self.apply_op_in_memory(op);
            }
            return Ok(self.manifest.generation + 1);
        }
        let next_gen = self.manifest.generation + 1;
        self.append_wal_ops(next_gen, &ops)?;
        for op in ops {
            self.apply_op_in_memory(op);
        }
        self.manifest.generation = next_gen;

        let total_mem_rows: usize = self.memtables.values().map(MemTable::live_count).sum();
        if total_mem_rows >= 32_768 || self.wal_bytes >= 64 * 1024 * 1024 {
            self.checkpoint()?;
        }
        Ok(next_gen)
    }

    /// Incremental checkpoint: flushes ONLY dirty MemTable rows into new immutable mmap segments
    /// and persists updated tombstones + manifest, then truncates WAL to 0 bytes, drops any
    /// 100%-dead segments in `O(1)`, and merges small delta segments when safe.
    pub fn checkpoint(&mut self) -> Result<(), Error> {
        self.checkpoint_flush_only()?;
        if self.active_savepoint.is_none() {
            let _ = self.drop_fully_dead_segments(None);
            let _ = self.maybe_merge_small_delta_segments();
        }
        Ok(())
    }

    fn checkpoint_flush_only(&mut self) -> Result<(), Error> {
        if self.read_only {
            return Ok(());
        }
        let mut new_metas = Vec::new();
        let table_names: Vec<String> = self.memtables.keys().cloned().collect();
        for tname in table_names {
            let Some(mt) = self.memtables.get_mut(&tname) else {
                continue;
            };
            let mut rows = mt.drain_live_rows();
            if rows.is_empty() {
                continue;
            }
            let schema = self
                .manifest
                .tables
                .get(&tname)
                .cloned()
                .unwrap_or_else(|| infer_schema_from_rows(&tname, &rows));
            // A clustered table gets its delta segment written in key order right away.
            if let Some(key) = schema.cluster_by.as_deref() {
                sort_rows_by_cluster_key(&mut rows, key);
            }
            self.manifest
                .tables
                .entry(tname.clone())
                .or_insert_with(|| schema.clone());

            let seg_id = self.manifest.next_seg_id;
            self.manifest.next_seg_id += 1;
            let meta = write_segment_to_disk(&self.dir, seg_id, &schema, &rows)?;
            let seg_dir = self.dir.join(SEGMENTS_DIR).join(format!("seg_{seg_id:08}"));
            let opened = DiskSegment::open_newly_written(&seg_dir, meta.clone())?;
            self.segments
                .entry(tname)
                .or_default()
                .push(Arc::new(opened));
            new_metas.push(meta);
        }

        self.manifest.segments.extend(new_metas);
        self.dirty_overlay.clear();
        self.has_any_overlay = false;
        self.save_tombstones_and_manifest()?;

        if let Some(f) = self.wal_file.as_mut() {
            f.set_len(0).map_err(io_err)?;
            f.seek(SeekFrom::Start(0)).map_err(io_err)?;
            crate::persist::reserve_wal_space(f, 256 * 1024, true);
            if self.sync_full {
                crate::persist::durable_sync(f)
                    .or_else(|_| f.sync_all())
                    .map_err(io_err)?;
            }
        }
        self.wal_bytes = 0;
        if let Ok(mut guard) = self.join_dim_cache.lock() {
            *guard = None;
        }
        Ok(())
    }

    /// Reclaim segments whose every row is tombstoned (`O(1)` extent drop without rewriting
    /// live segments). Skipped while a transaction savepoint is active so rollback stays valid.
    fn drop_fully_dead_segments(
        /* SITE-A */
        &mut self,
        only_table: Option<&str>,
    ) -> Result<CompactionReport, Error> {
        if self.read_only || self.active_savepoint.is_some() {
            return Ok(CompactionReport::default());
        }
        let table_names: Vec<String> = match only_table {
            Some(t) => vec![t.to_string()],
            None => self.segments.keys().cloned().collect(),
        };
        let mut dead_ids: Vec<u64> = Vec::new();
        let mut dropped_arcs: Vec<Arc<DiskSegment>> = Vec::new();
        let mut dead_rows_reclaimed = 0usize;
        let mut tables_compacted = 0usize;

        for tname in table_names {
            let Some(segs) = self.segments.get(&tname) else {
                continue;
            };
            let any_dead = segs
                .iter()
                .any(|s| self.tombstones.dead_count(s.meta.seg_id) >= s.meta.row_count);
            if !any_dead {
                continue;
            }
            tables_compacted += 1;
            let mut kept = Vec::with_capacity(segs.len());
            for seg in segs.iter() {
                let sid = seg.meta.seg_id;
                let dc = self.tombstones.dead_count(sid);
                if dc >= seg.meta.row_count {
                    dead_ids.push(sid);
                    dead_rows_reclaimed += dc as usize;
                    dropped_arcs.push(Arc::clone(seg));
                } else {
                    kept.push(Arc::clone(seg));
                }
            }
            if kept.is_empty() {
                self.segments.remove(&tname);
            } else {
                self.segments.insert(tname, kept);
            }
        }

        if dead_ids.is_empty() {
            return Ok(CompactionReport::default());
        }

        let dead_set: FxHashSet<u64> = dead_ids.iter().copied().collect();
        self.manifest
            .segments
            .retain(|m| !dead_set.contains(&m.seg_id));
        for &sid in &dead_ids {
            self.tombstones.words_by_seg.remove(&sid);
            self.tombstones.dead_counts.remove(&sid);
        }
        self.manifest.generation += 1;
        self.hot_cache.clear_all();
        if let Ok(mut guard) = self.join_dim_cache.lock() {
            *guard = None;
        }
        self.save_tombstones_and_manifest()?;

        drop(dropped_arcs);
        for &sid in &dead_ids {
            safe_remove_seg_dir(
                &self.dir,
                sid,
                self.fence_exclusive_held
                    .load(std::sync::atomic::Ordering::Acquire),
            );
        }

        Ok(CompactionReport {
            tables_compacted,
            old_segments_removed: dead_ids.len(),
            new_segments_written: 0,
            dead_rows_reclaimed,
        })
    }

    fn maybe_merge_small_delta_segments(&mut self) -> Result<CompactionReport, Error> {
        let mut total = CompactionReport::default();
        if self.read_only || self.active_savepoint.is_some() {
            return Ok(total);
        }
        let table_names: Vec<String> = self.segments.keys().cloned().collect();
        for tname in table_names {
            let Some(segs) = self.segments.get(&tname) else {
                continue;
            };
            let small_indices: Vec<usize> = segs
                .iter()
                .enumerate()
                .filter(|(_, s)| s.meta.row_count < 8_192)
                .map(|(i, _)| i)
                .collect();
            if small_indices.len() < 10 {
                continue;
            }
            let Some(schema) = self.manifest.tables.get(&tname).cloned() else {
                continue;
            };

            let mut old_seg_ids: FxHashSet<u64> = FxHashSet::default();
            let mut dead_reclaimed = 0usize;
            let mut merged_rows: Vec<Row> = Vec::new();
            for &idx in &small_indices {
                let seg = &segs[idx];
                let sid = seg.meta.seg_id;
                old_seg_ids.insert(sid);
                dead_reclaimed += self.tombstones.dead_count(sid) as usize;
                for rid in 0..seg.meta.row_count {
                    if self.tombstones.is_dead(sid, rid) {
                        continue;
                    }
                    merged_rows.push(seg.materialize_row(rid)?);
                }
            }

            if let Some(key) = schema.cluster_by.as_deref() {
                sort_rows_by_cluster_key(&mut merged_rows, key);
            }
            let mut new_segs: Vec<Arc<DiskSegment>> = Vec::new();
            let mut new_metas: Vec<SegmentMeta> = Vec::new();
            for chunk in merged_rows.chunks(65_536) {
                let seg_id = self.manifest.next_seg_id;
                self.manifest.next_seg_id += 1;
                let meta = write_segment_to_disk(&self.dir, seg_id, &schema, chunk)?;
                let seg_dir = self.dir.join(SEGMENTS_DIR).join(format!("seg_{seg_id:08}"));
                let opened = DiskSegment::open_newly_written(&seg_dir, meta.clone())?;
                new_segs.push(Arc::new(opened));
                new_metas.push(meta);
            }

            if let Some(cur_segs) = self.segments.get_mut(&tname) {
                cur_segs.retain(|s| !old_seg_ids.contains(&s.meta.seg_id));
                cur_segs.extend(new_segs);
            }
            self.manifest
                .segments
                .retain(|m| !old_seg_ids.contains(&m.seg_id));
            self.manifest.segments.extend(new_metas.iter().cloned());
            for &sid in &old_seg_ids {
                self.tombstones.words_by_seg.remove(&sid);
                self.tombstones.dead_counts.remove(&sid);
            }
            self.manifest.generation += 1;
            self.hot_cache.clear_all();
            self.save_tombstones_and_manifest()?;
            for &sid in &old_seg_ids {
                safe_remove_seg_dir(
                    &self.dir,
                    sid,
                    self.fence_exclusive_held
                        .load(std::sync::atomic::Ordering::Acquire),
                );
            }
            total.tables_compacted += 1;
            total.old_segments_removed += old_seg_ids.len();
            total.new_segments_written += new_metas.len();
            total.dead_rows_reclaimed += dead_reclaimed;
        }
        Ok(total)
    }

    /// Compact `table` when it is worth it (dead rows, small or under-indexed segments).
    /// A table with a cluster key is rewritten in key order whenever it is compacted.
    pub fn compact_table(&mut self, table: &str, force: bool) -> Result<CompactionReport, Error> {
        let key = self
            .manifest
            .tables
            .get(table)
            .and_then(|t| t.cluster_by.clone());
        self.compact_table_impl(table, force, key.as_deref(), false)
    }

    /// Declare (or clear) the column that compaction orders `table` by. Existing segments
    /// are left as they are until the next compaction or [`Self::compact_table_clustered`].
    pub fn set_cluster_key(&mut self, table: &str, cluster_by: Option<&str>) -> Result<(), Error> {
        if self.read_only {
            return Err(Error::runtime("cannot alter read-only DiskEngine"));
        }
        self.set_cluster_key_in_memory(table, cluster_by)?;
        self.save_tombstones_and_manifest()
    }

    /// Validate and record the cluster key in the in-memory manifest only (the owner of a
    /// read-only view persists it through its own checkpoint).
    pub(crate) fn set_cluster_key_in_memory(
        &mut self,
        table: &str,
        cluster_by: Option<&str>,
    ) -> Result<(), Error> {
        let Some(schema) = self.manifest.tables.get_mut(table) else {
            return Err(Error::runtime(format!("unknown disk table: {table}")));
        };
        if let Some(key) = cluster_by
            && !schema.columns.iter().any(|c| c.name == key)
        {
            return Err(Error::runtime(format!(
                "cluster key {key} is not a column of {table}"
            )));
        }
        schema.cluster_by = cluster_by.map(str::to_string);
        Ok(())
    }

    /// Rewrite every segment of `table` with its live rows ordered by `cluster_by`
    /// (ascending, missing values last, ties in their previous order). Clustering makes the
    /// per-block min/max ranges of that column disjoint, so range filters on it skip most
    /// blocks. Only sort keys are held in memory; rows are re-read in sorted order.
    pub fn compact_table_clustered(
        &mut self,
        table: &str,
        cluster_by: &str,
    ) -> Result<CompactionReport, Error> {
        self.compact_table_impl(table, true, Some(cluster_by), true)
    }

    /// `always` rewrites the table even when nothing else calls for compaction.
    fn compact_table_impl(
        &mut self,
        table: &str,
        force: bool,
        cluster_by: Option<&str>,
        always: bool,
    ) -> Result<CompactionReport, Error> {
        if self.read_only {
            return Err(Error::runtime("cannot compact read-only DiskEngine"));
        }
        if self.active_savepoint.is_some() {
            return Err(Error::runtime(
                "cannot compact DiskEngine while a transaction savepoint is active",
            ));
        }
        self.checkpoint_flush_only()?;
        let dropped = self.drop_fully_dead_segments(Some(table))?;

        let Some(segs) = self.segments.get(table) else {
            return Ok(dropped);
        };
        if segs.is_empty() {
            return Ok(dropped);
        }
        let Some(schema) = self.manifest.tables.get(table).cloned() else {
            return Ok(dropped);
        };

        let mut total_rows = 0usize;
        let mut dead_rows = 0usize;
        let mut small_segs = 0usize;
        let mut missing_ivf = false;
        let mut missing_sec = false;
        let mut missing_dict = false;

        for seg in segs.iter() {
            let rc = seg.meta.row_count as usize;
            total_rows += rc;
            dead_rows += self.tombstones.dead_count(seg.meta.seg_id) as usize;
            if rc < 16_384 {
                small_segs += 1;
            }
            for col in &schema.columns {
                if let DiskColKind::VecF32Sq8 { dim } = col.kind
                    && dim > 0
                    && rc >= IVF_MIN_SEGMENT_VECS
                    && seg.vec_col(&col.name).is_some_and(|vc| vc.ivf.is_none())
                {
                    missing_ivf = true;
                }
            }
            if force && rc >= DICT_MIN_SEGMENT_ROWS {
                let sample_n = rc.min(128);
                for (cname, mcol) in &seg.cols {
                    if cname == "id" || cname == "content" {
                        continue;
                    }
                    if let MmapCol::Text(tc) = mcol {
                        let mut distinct: FxHashSet<String> = FxHashSet::default();
                        for r in 0..sample_n {
                            let _ = tc.with_str(r as u32, |opt| {
                                if let Some(s) = opt {
                                    distinct.insert(s.to_string());
                                }
                            });
                        }
                        if distinct.len() * 2 <= sample_n {
                            missing_dict = true;
                            break;
                        }
                    }
                }
            }
            for ix in &schema.indexed_fields {
                if ix != "id" && !seg.sec_indexes.contains_key(ix) {
                    missing_sec = true;
                }
            }
        }

        let should_compact = if force {
            dead_rows > 0
                || segs.len() > 1 && small_segs > 0
                || missing_ivf
                || missing_sec
                || missing_dict
        } else {
            (total_rows > 0 && dead_rows * 5 >= total_rows) || small_segs >= 2 || missing_sec
        };

        if !should_compact && !always {
            return Ok(dropped);
        }

        const TARGET_SEG_ROWS: usize = 65_536;
        let old_seg_ids: Vec<u64> = segs.iter().map(|s| s.meta.seg_id).collect();
        let old_segs_snapshot: Vec<Arc<DiskSegment>> = segs.clone();

        let mut new_segs: Vec<Arc<DiskSegment>> = Vec::new();
        let mut new_metas: Vec<SegmentMeta> = Vec::new();
        let mut batch: Vec<Row> = Vec::with_capacity(TARGET_SEG_ROWS.min(total_rows.max(1)));

        // Live rows in output order: segment order, or sorted by the cluster key.
        let mut order: Vec<(u32, u32)> = Vec::with_capacity(total_rows.saturating_sub(dead_rows));
        for (si, seg) in old_segs_snapshot.iter().enumerate() {
            let sid = seg.meta.seg_id;
            for rid in 0..seg.meta.row_count {
                if !self.tombstones.is_dead(sid, rid) {
                    order.push((si as u32, rid));
                }
            }
        }
        if let Some(key_field) = cluster_by {
            let mut keys: Vec<Cell> = Vec::with_capacity(order.len());
            for &(si, rid) in &order {
                keys.push(old_segs_snapshot[si as usize].get_cell(rid, key_field)?);
            }
            let mut perm: Vec<u32> = (0..order.len() as u32).collect();
            perm.sort_by(|&a, &b| {
                let (ka, kb) = (&keys[a as usize], &keys[b as usize]);
                match (matches!(ka, Cell::Null), matches!(kb, Cell::Null)) {
                    (true, true) => std::cmp::Ordering::Equal,
                    (true, false) => std::cmp::Ordering::Greater,
                    (false, true) => std::cmp::Ordering::Less,
                    (false, false) => crate::eval::cmp_sort(ka, kb),
                }
            });
            order = perm.into_iter().map(|i| order[i as usize]).collect();
        }
        for (si, rid) in order {
            batch.push(old_segs_snapshot[si as usize].materialize_row(rid)?);
            if batch.len() >= TARGET_SEG_ROWS {
                let seg_id = self.manifest.next_seg_id;
                self.manifest.next_seg_id += 1;
                let meta = write_segment_to_disk(&self.dir, seg_id, &schema, &batch)?;
                let seg_dir = self.dir.join(SEGMENTS_DIR).join(format!("seg_{seg_id:08}"));
                let opened = DiskSegment::open_newly_written(&seg_dir, meta.clone())?;
                new_segs.push(Arc::new(opened));
                new_metas.push(meta);
                batch.clear();
            }
        }
        if !batch.is_empty() {
            let seg_id = self.manifest.next_seg_id;
            self.manifest.next_seg_id += 1;
            let meta = write_segment_to_disk(&self.dir, seg_id, &schema, &batch)?;
            let seg_dir = self.dir.join(SEGMENTS_DIR).join(format!("seg_{seg_id:08}"));
            let opened = DiskSegment::open_newly_written(&seg_dir, meta.clone())?;
            new_segs.push(Arc::new(opened));
            new_metas.push(meta);
            batch.clear();
        }

        let old_id_set: FxHashSet<u64> = old_seg_ids.iter().copied().collect();
        let new_count = new_metas.len();
        if new_segs.is_empty() {
            self.segments.remove(table);
        } else {
            self.segments.insert(table.to_string(), new_segs);
        }
        self.manifest
            .segments
            .retain(|m| !old_id_set.contains(&m.seg_id));
        self.manifest.segments.extend(new_metas);
        for &sid in &old_seg_ids {
            self.tombstones.words_by_seg.remove(&sid);
            self.tombstones.dead_counts.remove(&sid);
        }
        self.manifest.generation += 1;
        self.hot_cache.clear_all();
        if let Ok(mut guard) = self.join_dim_cache.lock() {
            *guard = None;
        }
        self.save_tombstones_and_manifest()?;

        drop(old_segs_snapshot);
        for sid in &old_seg_ids {
            safe_remove_seg_dir(
                &self.dir,
                *sid,
                self.fence_exclusive_held
                    .load(std::sync::atomic::Ordering::Acquire),
            );
        }

        Ok(CompactionReport {
            tables_compacted: 1,
            old_segments_removed: old_seg_ids.len() + dropped.old_segments_removed,
            new_segments_written: new_count,
            dead_rows_reclaimed: dead_rows + dropped.dead_rows_reclaimed,
        })
    }

    pub fn compact_all(&mut self, force: bool) -> Result<CompactionReport, Error> {
        self.checkpoint_flush_only()?;
        let tables: Vec<String> = self.manifest.tables.keys().cloned().collect();
        let mut agg = CompactionReport::default();
        for t in tables {
            let r = self.compact_table(&t, force)?;
            agg.tables_compacted += r.tables_compacted;
            agg.old_segments_removed += r.old_segments_removed;
            agg.new_segments_written += r.new_segments_written;
            agg.dead_rows_reclaimed += r.dead_rows_reclaimed;
        }
        Ok(agg)
    }

    pub fn vacuum(&mut self) -> Result<CompactionReport, Error> {
        self.compact_all(true)
    }

    pub fn write_bulk_segment(&mut self, table: &str, rows: &[Row]) -> Result<(), Error> {
        if rows.is_empty() {
            return Ok(());
        }
        let schema = self
            .manifest
            .tables
            .get(table)
            .cloned()
            .unwrap_or_else(|| infer_schema_from_rows(table, rows));
        self.manifest
            .tables
            .entry(table.to_string())
            .or_insert_with(|| schema.clone());

        let seg_id = self.manifest.next_seg_id;
        self.manifest.next_seg_id += 1;
        let meta = write_segment_to_disk(&self.dir, seg_id, &schema, rows)?;
        let seg_dir = self.dir.join(SEGMENTS_DIR).join(format!("seg_{seg_id:08}"));
        let opened = DiskSegment::open_newly_written(&seg_dir, meta.clone())?;
        self.segments
            .entry(table.to_string())
            .or_default()
            .push(Arc::new(opened));
        self.manifest.segments.push(meta);
        self.manifest.generation += 1;
        Ok(())
    }

    /// Append the rows of a [`RecordBatch`](crate::batch::RecordBatch) as one new segment,
    /// encoding every column straight from the batch (no per-row maps are built).
    ///
    /// This is a bulk-load path, not an upsert: the batch needs an `id` column whose values
    /// are present, distinct, and not already live in `table`; otherwise nothing is written.
    /// Like [`Self::write_bulk_segment`], the manifest is updated in memory only; call
    /// [`Self::save_tombstones_and_manifest`] (or checkpoint) to make the segment durable.
    pub fn write_bulk_segment_batch(
        &mut self,
        table: &str,
        batch: &crate::batch::RecordBatch,
    ) -> Result<(), Error> {
        let n = batch.n();
        if n == 0 {
            return Ok(());
        }
        if batch.cols.iter().any(|c| c.len() != n) {
            return Err(Error::runtime("bulk batch: columns have different lengths"));
        }
        let Some(id_pos) = batch.names.iter().position(|c| c == "id") else {
            return Err(Error::runtime("bulk batch: missing `id` column"));
        };
        let mut seen: FxHashSet<&str> = FxHashSet::default();
        seen.reserve(n);
        let id_col = &batch.cols[id_pos];
        for i in 0..n {
            let Some(id) = id_col.text_at(i) else {
                return Err(Error::runtime("bulk batch: `id` must be text and present"));
            };
            if !seen.insert(id) || self.exists_by_id(table, id) {
                return Err(Error::runtime(format!("bulk batch: duplicate id: {id}")));
            }
        }
        let schema = match self.manifest.tables.get(table) {
            Some(existing) => {
                // Columns the table has not seen yet are added to its schema.
                let mut schema = existing.clone();
                for inferred in infer_schema_from_batch(table, batch).columns {
                    if !schema.columns.iter().any(|c| c.name == inferred.name) {
                        schema.columns.push(inferred);
                    }
                }
                schema
            }
            None => infer_schema_from_batch(table, batch),
        };
        self.manifest
            .tables
            .insert(table.to_string(), schema.clone());

        let seg_id = self.manifest.next_seg_id;
        self.manifest.next_seg_id += 1;
        let meta =
            segment::write_segment_from(&self.dir, seg_id, &schema, segment::SegSrc::Batch(batch))?;
        let seg_dir = self.dir.join(SEGMENTS_DIR).join(format!("seg_{seg_id:08}"));
        let opened = DiskSegment::open_newly_written(&seg_dir, meta.clone())?;
        self.segments
            .entry(table.to_string())
            .or_default()
            .push(Arc::new(opened));
        self.manifest.segments.push(meta);
        self.manifest.generation += 1;
        self.hot_cache.clear_all();
        Ok(())
    }

    /// Encodes `batch` into an immutable segment directory on disk without mutating `self`,
    /// returning `(schema, meta)` so the caller can durably log `Pack::RegisterSegment` first
    /// and then attach the segment via [`Self::attach_registered_segment`].
    ///
    /// The segment files and their directories are fsynced unconditionally, regardless of
    /// the configured `SyncMode`: the caller logs `Pack::RegisterSegment` immediately after
    /// this returns, and replaying that record requires the segment to be on stable
    /// storage — under `SyncMode::Normal` the WAL commit could otherwise become durable
    /// before the segment pages, so a crash would keep the registration but lose the
    /// segment. Bulk load is not a hot path, so the extra barrier is cheap insurance.
    pub(crate) fn prepare_bulk_segment_batch(
        &self,
        table: &str,
        batch: &crate::batch::RecordBatch,
    ) -> Result<(DiskTableSchema, SegmentMeta), Error> {
        let n = batch.n();
        if n == 0 {
            return Err(Error::runtime("bulk batch: empty batch"));
        }
        if batch.cols.iter().any(|c| c.len() != n) {
            return Err(Error::runtime("bulk batch: columns have different lengths"));
        }
        let Some(id_pos) = batch.names.iter().position(|c| c == "id") else {
            return Err(Error::runtime("bulk batch: missing `id` column"));
        };
        let mut seen: FxHashSet<&str> = FxHashSet::default();
        seen.reserve(n);
        let id_col = &batch.cols[id_pos];
        for i in 0..n {
            let Some(id) = id_col.text_at(i) else {
                return Err(Error::runtime("bulk batch: `id` must be text and present"));
            };
            if !seen.insert(id) || self.exists_by_id(table, id) {
                return Err(Error::runtime(format!("duplicate id: {id}")));
            }
        }
        let schema = match self.manifest.tables.get(table) {
            Some(existing) => {
                let mut schema = existing.clone();
                for inferred in infer_schema_from_batch(table, batch).columns {
                    if !schema.columns.iter().any(|c| c.name == inferred.name) {
                        schema.columns.push(inferred);
                    }
                }
                schema
            }
            None => infer_schema_from_batch(table, batch),
        };
        let seg_id = self.manifest.next_seg_id;
        let meta =
            segment::write_segment_from(&self.dir, seg_id, &schema, segment::SegSrc::Batch(batch))?;
        // Unconditional (any `SyncMode`): the WAL `RegisterSegment` commit that follows
        // must never become durable before the segment files it points at.
        let seg_dir = self.dir.join(SEGMENTS_DIR).join(format!("seg_{seg_id:08}"));
        if let Ok(entries) = fs::read_dir(&seg_dir) {
            for entry in entries.flatten() {
                if entry.file_type().map(|t| t.is_file()).unwrap_or(false)
                    && let Ok(f) = File::open(entry.path())
                {
                    let _ = crate::persist::durable_sync(&f).or_else(|_| f.sync_all());
                }
            }
        }
        crate::persist::sync_dir_checked(&seg_dir)?;
        crate::persist::sync_dir_checked(&self.dir.join(SEGMENTS_DIR))?;
        Ok((schema, meta))
    }

    /// Attaches a segment registered via `Pack::RegisterSegment`. Returns `Ok(false)` when
    /// `meta.seg_id` is already present in `self.manifest.segments` (idempotent WAL replay).
    pub(crate) fn attach_registered_segment(
        &mut self,
        table: &str,
        schema: DiskTableSchema,
        meta: SegmentMeta,
    ) -> Result<bool, Error> {
        if self
            .manifest
            .segments
            .iter()
            .any(|s| s.seg_id == meta.seg_id)
        {
            return Ok(false);
        }
        let seg_dir = self
            .dir
            .join(SEGMENTS_DIR)
            .join(format!("seg_{:08}", meta.seg_id));
        let opened = DiskSegment::open(&seg_dir, meta.clone())?;
        match self.manifest.tables.get_mut(table) {
            Some(existing) => {
                for col in schema.columns {
                    if !existing.columns.iter().any(|c| c.name == col.name) {
                        existing.columns.push(col);
                    }
                }
            }
            None => {
                self.manifest.tables.insert(table.to_string(), schema);
            }
        }
        self.segments
            .entry(table.to_string())
            .or_default()
            .push(Arc::new(opened));
        self.manifest.next_seg_id = self.manifest.next_seg_id.max(meta.seg_id.saturating_add(1));
        self.manifest.segments.push(meta);
        self.manifest.generation += 1;
        self.hot_cache.clear_all();
        Ok(true)
    }

    /// Reads all rows of a registered segment so `export_wal_since` can synthesize portable
    /// `Pack::InsertCols` frames for remote followers without shared disk storage.
    pub(crate) fn read_segment_rows(dir: &Path, meta: &SegmentMeta) -> Result<Vec<Row>, Error> {
        let seg_dir = dir
            .join(SEGMENTS_DIR)
            .join(format!("seg_{:08}", meta.seg_id));
        let seg = DiskSegment::open(&seg_dir, meta.clone())?;
        let mut out = Vec::with_capacity(meta.row_count as usize);
        let ncols = seg.name_order.len();
        let mut blocks: Vec<SegBlockCache<'_>> = vec![SegBlockCache::default(); ncols];
        for rid in 0..meta.row_count {
            let mut cells: SmallVec<[Cell; 8]> = SmallVec::with_capacity(ncols);
            let mut absent = 0usize;
            for (ci, &pos) in seg.name_order.iter().enumerate() {
                let cell = read_seg_cell(&seg, pos, rid, &mut blocks[ci])?;
                absent += usize::from(matches!(cell, Cell::Null));
                cells.push(cell);
            }
            let row = if absent == 0 {
                if ncols == 0 {
                    Row::new()
                } else {
                    Row::from_parts(Arc::clone(&seg.full_shape), cells)
                }
            } else if absent == ncols {
                Row::new()
            } else {
                let present_cols: SmallVec<[usize; 8]> = seg
                    .name_order
                    .iter()
                    .zip(cells.iter())
                    .filter(|(_, c)| !matches!(c, Cell::Null))
                    .map(|(&pos, _)| pos)
                    .collect();
                Row::from_sorted(
                    present_cols.iter().map(|&pos| seg.cols[pos].0.as_str()),
                    cells.into_iter().filter(|c| !matches!(c, Cell::Null)),
                )
            };
            out.push(row);
        }
        Ok(out)
    }

    pub(crate) fn save_tombstones_and_manifest_soft(&mut self) -> Result<(), Error> {
        let prev = self.sync_full;
        self.sync_full = false;
        let res = self.save_tombstones_and_manifest();
        self.sync_full = prev;
        res
    }

    fn load_verified_tombstones(
        tomb_path: &Path,
        expected: Option<(u64, u32)>,
    ) -> Result<SegmentTombstones, Error> {
        if !tomb_path.exists() {
            if expected.is_some() {
                return Err(Error::runtime(format!(
                    "missing cold tombstones file '{}'",
                    tomb_path.display()
                )));
            }
            return Ok(SegmentTombstones::default());
        }
        let bytes = fs::read(tomb_path).map_err(io_err)?;
        if let Some((exp_len, exp_crc)) = expected {
            let got_len = bytes.len() as u64;
            let got_crc = crate::crc::hardware_crc32c(&bytes);
            if got_len != exp_len || got_crc != exp_crc {
                return Err(Error::runtime(format!(
                    "corrupt cold tombstones '{}': expected (len={exp_len}, crc={exp_crc:#010x}), got (len={got_len}, crc={got_crc:#010x})",
                    tomb_path.display()
                )));
            }
        }
        rmp_serde::from_slice(&bytes).map_err(|e| {
            Error::runtime(format!(
                "corrupt cold tombstones '{}': {e}",
                tomb_path.display()
            ))
        })
    }

    pub fn save_tombstones_and_manifest(&self) -> Result<(), Error> {
        let tomb_tmp = self.dir.join("tombstones.bin.tmp");
        let tomb_bytes = rmp_serde::to_vec(&self.tombstones).map_err(io_err)?;
        let tomb_crc = (
            tomb_bytes.len() as u64,
            crate::crc::hardware_crc32c(&tomb_bytes),
        );
        {
            let mut f = File::create(&tomb_tmp).map_err(io_err)?;
            f.write_all(&tomb_bytes).map_err(io_err)?;
            if self.sync_full {
                crate::persist::durable_sync(&f)
                    .or_else(|_| f.sync_all())
                    .map_err(io_err)?;
            }
        }
        fs::rename(&tomb_tmp, self.dir.join(TOMBSTONES_FILE)).map_err(io_err)?;

        let man_tmp = self.dir.join("manifest.json.tmp");
        let mut stamped = self.manifest.clone();
        if stamped.version < DISK_FORMAT_VERSION {
            stamped.version = DISK_FORMAT_VERSION;
        }
        stamped.tombstones_crc = Some(tomb_crc);
        let man_bytes = serde_json::to_vec_pretty(&stamped).map_err(io_err)?;
        {
            let mut f = File::create(&man_tmp).map_err(io_err)?;
            f.write_all(&man_bytes).map_err(io_err)?;
            if self.sync_full {
                crate::persist::durable_sync(&f)
                    .or_else(|_| f.sync_all())
                    .map_err(io_err)?;
            }
        }
        fs::rename(&man_tmp, self.dir.join(MANIFEST_FILE)).map_err(io_err)?;
        if self.sync_full {
            crate::persist::sync_dir_checked(&self.dir).map_err(io_err)?;
        }
        Ok(())
    }

    /// Returns the sorted list of column names when every live row of `table` has the exact
    /// same non-null field set (no absent/null cells and no dotted nested keys). Returns
    /// `Some(Vec::new())` when `table` has zero live rows.
    pub(crate) fn uniform_non_null_columns(&self, table: &str) -> Option<Vec<String>> {
        if self.count_table(table) == 0 {
            return Some(Vec::new());
        }
        let mut expected: Option<Vec<String>> = None;
        if let Some(segs) = self.segments.get(table) {
            for seg in segs {
                let sid = seg.meta.seg_id;
                let dead = self.tombstones.dead_count(sid);
                if dead >= seg.meta.row_count {
                    continue;
                }
                let all_live = dead == 0;
                let mut seg_names: Vec<String> = seg.cols.iter().map(|(n, _)| n.clone()).collect();
                if seg_names.iter().any(|n| n.contains('.')) {
                    return None;
                }
                seg_names.sort_unstable();
                match &expected {
                    None => expected = Some(seg_names),
                    Some(exp) if exp != &seg_names => return None,
                    Some(_) => {}
                }
                for (_, mcol) in &seg.cols {
                    if mcol.has_live_null(seg.meta.row_count, all_live, |rid| {
                        !self.tombstones.is_dead(sid, rid)
                    }) {
                        return None;
                    }
                }
            }
        }
        if let Some(mt) = self.active_memtable_rows(table) {
            for (idx, row) in mt.rows.iter().enumerate() {
                if mt.is_dead_mem(idx) {
                    continue;
                }
                match &expected {
                    None => {
                        if row
                            .iter()
                            .any(|(k, c)| k.contains('.') || matches!(c, Cell::Null))
                        {
                            return None;
                        }
                        let mut names: Vec<String> = row.keys().cloned().collect();
                        names.sort_unstable();
                        expected = Some(names);
                    }
                    Some(exp) => {
                        if row.len() != exp.len()
                            || exp
                                .iter()
                                .any(|k| matches!(row.get(k), None | Some(Cell::Null)))
                        {
                            return None;
                        }
                    }
                }
            }
        }
        expected
    }

    // ========================================================================
    // O(1) Point Reads, Counts, Scans & Index Seeks
    // ========================================================================

    pub fn has_table(&self, table: &str) -> bool {
        self.manifest.tables.contains_key(table)
    }

    /// Exact live row count in O(#segments).
    pub fn count_table(&self, table: &str) -> usize {
        let mem_live = self
            .active_memtable_rows(table)
            .map_or(0, MemTable::live_count);
        let seg_live: usize = if let Some(segs) = self.segments.get(table) {
            segs.iter()
                .map(|s| {
                    (s.meta
                        .row_count
                        .saturating_sub(self.tombstones.dead_count(s.meta.seg_id)))
                        as usize
                })
                .sum()
        } else if self.remote_tier.is_some() {
            self.manifest
                .segments
                .iter()
                .filter(|m| m.table == table)
                .map(|m| {
                    (m.row_count
                        .saturating_sub(self.tombstones.dead_count(m.seg_id)))
                        as usize
                })
                .sum()
        } else {
            0
        };
        mem_live + seg_live
    }

    pub fn exists_by_id(&self, table: &str, id: &str) -> bool {
        if let Some(mt) = self.active_memtable(table) {
            if !mt.deleted_ids.is_empty() && mt.deleted_ids.contains(id) {
                return false;
            }
            if !mt.by_id.is_empty() && mt.by_id.contains_key(id) {
                return true;
            }
        }
        let Some(segs) = self.segments.get(table) else {
            return false;
        };
        with_text_index_key(id, |kbuf| {
            for seg in segs.iter().rev() {
                let sid = seg.meta.seg_id;
                let tomb_words = self.tombstones.live_words(sid);
                let mut found = false;
                seg.pk_index.for_each_key(kbuf, |rid| {
                    if tomb_words.is_none_or(|w| !SegmentTombstones::word_is_dead(w, rid)) {
                        found = true;
                        return false;
                    }
                    true
                });
                if found {
                    return true;
                }
            }
            false
        })
    }

    /// Map every segment of `table` to a partial result, returned in segment order.
    /// With the `parallel` feature, tables of at least [`PAR_SEGMENT_MIN_ROWS`] rows spread
    /// over several segments are scanned on the rayon pool; merging the ordered partials
    /// afterwards keeps the result identical to the sequential scan.
    fn map_segments<T: Send>(
        &self,
        table: &str,
        f: impl Fn(&DiskSegment) -> Result<T, Error> + Sync,
    ) -> Result<Vec<T>, Error> {
        let Some(segs) = self.segments.get(table) else {
            return Ok(Vec::new());
        };
        #[cfg(feature = "parallel")]
        {
            let rows: u64 = segs.iter().map(|s| u64::from(s.meta.row_count)).sum();
            if segs.len() > 1 && rows >= PAR_SEGMENT_MIN_ROWS {
                use rayon::prelude::*;
                return segs.par_iter().map(|seg| f(seg)).collect();
            }
        }
        segs.iter().map(|seg| f(seg)).collect()
    }

    /// Count rows matching a numeric/time comparison predicate (with optional `eq_field = eq_val`
    /// dictionary filter) directly via `FixedZoneMap` block skipping without materializing `Row`s.
    pub fn count_cmp_and_optional_eq(
        &self,
        table: &str,
        cmp_field: &str,
        op: crate::ast::CmpOp,
        rhs: &Cell,
        eq_filter: Option<(&str, &str)>,
        full_pred: &crate::ast::Pred,
        now_ms: i64,
    ) -> Result<Option<usize>, Error> {
        let (rhs_i64, rhs_f64) = match rhs {
            Cell::Int(i) | Cell::Time(i) => (Some(*i), Some(*i as f64)),
            Cell::Float(f) => (None, Some(*f)),
            _ => return Ok(None),
        };
        let partials =
            self.map_segments(table, |seg| -> Result<Option<usize>, Error> {
                let Some(fc) = seg.fixed_col(cmp_field) else {
                    return Ok(None);
                };
                let opt_dict = match eq_filter {
                    None => None,
                    Some((eq_field, eq_val)) => match seg.col(eq_field) {
                        Some(MmapCol::Dict(dc)) => {
                            let Some(code) = dc.find_code(eq_val) else {
                                // Segment dictionary doesn't contain eq_val: 0 rows can match.
                                return Ok(Some(0));
                            };
                            Some((dc, code))
                        }
                        _ => return Ok(None),
                    },
                };
                let sid = seg.meta.seg_id;
                let seg_all_live = self.tombstones.dead_count(sid) == 0;
                Ok(fc.count_cmp_with_opt_dict_eq(
                    op,
                    rhs_i64,
                    rhs_f64,
                    opt_dict,
                    seg_all_live,
                    |rid| !self.tombstones.is_dead(sid, rid),
                ))
            })?;
        let mut total = 0usize;
        for p in partials {
            let Some(n) = p else {
                return Ok(None);
            };
            total += n;
        }
        if let Some(mt) = self.active_memtable_rows(table) {
            for (idx, row) in mt.rows.iter().enumerate() {
                if !mt.is_dead_mem(idx) && crate::eval::eval_pred(full_pred, row, now_ms) {
                    total += 1;
                }
            }
        }
        Ok(Some(total))
    }

    /// Count live rows whose `field` string contains `needle` using block-level SIMD `memmem`.
    pub fn count_text_contains(
        &self,
        table: &str,
        field: &str,
        needle: &str,
    ) -> Result<Option<usize>, Error> {
        let partials = self.map_segments(table, |seg| -> Result<Option<usize>, Error> {
            let sid = seg.meta.seg_id;
            let has_dead = self.tombstones.dead_count(sid) > 0;
            Ok(match seg.col(field) {
                Some(MmapCol::Text(tc)) => {
                    Some(tc.count_contains_live(needle.as_bytes(), |rid| {
                        !has_dead || !self.tombstones.is_dead(sid, rid)
                    })?)
                }
                Some(MmapCol::Dict(dc)) => Some(dc.count_contains_live(needle.as_bytes(), |rid| {
                    !has_dead || !self.tombstones.is_dead(sid, rid)
                })),
                None => Some(0),
                _ => None,
            })
        })?;
        let mut total = 0usize;
        for p in partials {
            let Some(n) = p else {
                return Ok(None);
            };
            total += n;
        }
        if let Some(mt) = self.memtables.get(table) {
            let finder = memchr::memmem::Finder::new(needle.as_bytes());
            for (idx, row) in mt.rows.iter().enumerate() {
                if !mt.is_dead_mem(idx)
                    && row
                        .get(field)
                        .and_then(Cell::text)
                        .is_some_and(|s| finder.find(s.as_bytes()).is_some())
                {
                    total += 1;
                }
            }
        }
        Ok(Some(total))
    }

    /// Columnar `SUM(field)` across `MmapFixedCol` segments and live `MemTable` rows.
    pub fn sum_f64_col(&self, table: &str, field: &str) -> Result<Option<f64>, Error> {
        // Per-segment sums are added in segment order, exactly as the sequential scan does.
        let partials = self.map_segments(
            table,
            |seg| -> Result<Option<crate::exact_sum::ExactSum>, Error> {
                let Some(fc) = seg.fixed_col(field) else {
                    return Ok(if seg.col(field).is_none() {
                        Some(crate::exact_sum::ExactSum::default())
                    } else {
                        None
                    });
                };
                let sid = seg.meta.seg_id;
                let seg_all_live = self.tombstones.dead_count(sid) == 0;
                Ok(fc.sum_f64_live(seg_all_live, |rid| !self.tombstones.is_dead(sid, rid)))
            },
        )?;
        let mut total = crate::exact_sum::ExactSum::default();
        for p in partials {
            let Some(seg_sum) = p else {
                return Ok(None);
            };
            total.merge(seg_sum);
        }
        if let Some(mt) = self.active_memtable_rows(table) {
            for (idx, row) in mt.rows.iter().enumerate() {
                if !mt.is_dead_mem(idx) {
                    total.add_cell(row.get(field));
                }
            }
        }
        Ok(Some(total.value()))
    }

    fn accumulate_dict_sum_by(
        &self,
        seg: &DiskSegment,
        fc: &columns::MmapFixedCol,
        dc: &columns::MmapDictCol,
        is_int: bool,
        all_live: bool,
    ) -> (
        Vec<crate::exact_sum::ExactSum>,
        Vec<bool>,
        crate::exact_sum::ExactSum,
        bool,
    ) {
        let sid = seg.meta.seg_id;
        let rc = seg.meta.row_count.min(fc.row_count());
        let rc_usize = rc as usize;
        let nd = dc.strings.len();
        let mut ord_seen = vec![false; nd];
        let mut null_seen = false;

        if all_live && fc.all_non_null(rc) {
            let ords = &dc.ordinals_bytes()[..rc_usize * 2];
            let vals = &fc.values_bytes()[..rc_usize * 8];
            if is_int {
                let mut ord_int = vec![0i128; nd];
                let mut null_int = 0i128;
                for (oc, vc) in ords.chunks_exact(2).zip(vals.chunks_exact(8)) {
                    let code = u16::from_le_bytes([oc[0], oc[1]]);
                    let v = i64::from_le_bytes(vc.try_into().unwrap()) as i128;
                    if code == DICT_NULL_CODE {
                        null_seen = true;
                        null_int += v;
                    } else if let Some(slot) = ord_int.get_mut(code as usize) {
                        ord_seen[code as usize] = true;
                        *slot += v;
                    }
                }
                let ord_sums = ord_int
                    .into_iter()
                    .map(|i| crate::exact_sum::ExactSum::from_parts(i, 0.0, 0.0))
                    .collect();
                let null_sum = crate::exact_sum::ExactSum::from_parts(null_int, 0.0, 0.0);
                return (ord_sums, ord_seen, null_sum, null_seen);
            } else {
                let mut ord_sums = vec![crate::exact_sum::ExactSum::default(); nd];
                let mut null_sum = crate::exact_sum::ExactSum::default();
                for (oc, vc) in ords.chunks_exact(2).zip(vals.chunks_exact(8)) {
                    let code = u16::from_le_bytes([oc[0], oc[1]]);
                    let v = f64::from_le_bytes(vc.try_into().unwrap());
                    if code == DICT_NULL_CODE {
                        null_seen = true;
                        null_sum.add_f64(v);
                    } else if let Some(slot) = ord_sums.get_mut(code as usize) {
                        ord_seen[code as usize] = true;
                        slot.add_f64(v);
                    }
                }
                return (ord_sums, ord_seen, null_sum, null_seen);
            }
        }

        let mut ord_sums = vec![crate::exact_sum::ExactSum::default(); nd];
        let mut null_sum = crate::exact_sum::ExactSum::default();
        if is_int {
            for rid in 0..rc {
                if !all_live && self.tombstones.is_dead(sid, rid) {
                    continue;
                }
                let code = dc.code_at(rid);
                let acc = if code == DICT_NULL_CODE {
                    null_seen = true;
                    &mut null_sum
                } else if let Some(slot) = ord_sums.get_mut(code as usize) {
                    ord_seen[code as usize] = true;
                    slot
                } else {
                    continue;
                };
                if !fc.is_null(rid) {
                    acc.add_i64(fc.read_i64(rid));
                }
            }
        } else {
            for rid in 0..rc {
                if !all_live && self.tombstones.is_dead(sid, rid) {
                    continue;
                }
                let code = dc.code_at(rid);
                let acc = if code == DICT_NULL_CODE {
                    null_seen = true;
                    &mut null_sum
                } else if let Some(slot) = ord_sums.get_mut(code as usize) {
                    ord_seen[code as usize] = true;
                    slot
                } else {
                    continue;
                };
                if !fc.is_null(rid) {
                    acc.add_f64(fc.read_f64(rid));
                }
            }
        }
        (ord_sums, ord_seen, null_sum, null_seen)
    }

    pub(crate) fn sum_f64_by_col_entries(
        &self,
        table: &str,
        val_field: &str,
        by_field: &str,
    ) -> Result<Option<Vec<(Cell, f64)>>, Error> {
        let mt_empty = self.active_memtable_rows(table).is_none();
        if mt_empty
            && let Some(segs) = self.segments.get(table)
            && segs.len() == 1
        {
            let seg = &segs[0];
            if let Some(fc) = seg.fixed_col(val_field)
                && matches!(fc.kind(), DiskColKind::Float64 | DiskColKind::Int64)
                && let Some(MmapCol::Dict(dc)) = seg.col(by_field)
            {
                let is_int = fc.kind() == DiskColKind::Int64;
                let all_live = self.tombstones.dead_count(seg.meta.seg_id) == 0;
                let (ord_sums, ord_seen, null_sum, null_seen) =
                    self.accumulate_dict_sum_by(seg, fc, dc, is_int, all_live);
                let mut entries = Vec::with_capacity(ord_sums.len() + usize::from(null_seen));
                if null_seen {
                    entries.push((Cell::Null, null_sum.value()));
                }
                for (ci, (&sum_v, &seen)) in ord_sums.iter().zip(ord_seen.iter()).enumerate() {
                    if seen {
                        entries.push((dc.get_cell_by_code(ci as u16), sum_v.value()));
                    }
                }
                return Ok(Some(entries));
            }
        }
        Ok(self
            .sum_f64_by_col(table, val_field, by_field)?
            .map(|map| map.into_iter().collect()))
    }

    /// Columnar `SUM(val_field) GROUP BY by_field` using `MmapDictCol` ordinal indexing
    /// (zero per-row hash probes and zero `Row` allocations).
    pub fn sum_f64_by_col(
        &self,
        table: &str,
        val_field: &str,
        by_field: &str,
    ) -> Result<Option<FxHashMap<Cell, f64>>, Error> {
        enum TextBlockRef<'a> {
            Borrowed(&'a [u8]),
            Owned(Arc<[u8]>),
        }
        impl TextBlockRef<'_> {
            #[inline]
            fn as_slice(&self) -> &[u8] {
                match self {
                    Self::Borrowed(s) => s,
                    Self::Owned(a) => a,
                }
            }
        }

        // One partial map per segment (in parallel for large multi-segment tables), merged in
        // segment order so the float sums do not depend on scheduling.
        let partials = self.map_segments(
            table,
            |seg| -> Result<Option<FxHashMap<Cell, crate::exact_sum::ExactSum>>, Error> {
                let mut map: FxHashMap<Cell, crate::exact_sum::ExactSum> = FxHashMap::default();
                let Some(fc) = seg.fixed_col(val_field) else {
                    if seg.col(val_field).is_none() {
                        return Ok(Some(map));
                    }
                    return Ok(None);
                };
                let is_int = match fc.kind() {
                    DiskColKind::Float64 => false,
                    DiskColKind::Int64 => true,
                    _ => return Ok(None),
                };
                let sid = seg.meta.seg_id;
                let all_live = self.tombstones.dead_count(sid) == 0;
                let rc = seg.meta.row_count.min(fc.row_count());

                match seg.col(by_field) {
                    Some(MmapCol::Dict(dc)) => {
                        let (ord_sums, ord_seen, null_sum, null_seen) =
                            self.accumulate_dict_sum_by(seg, fc, dc, is_int, all_live);
                        if null_seen {
                            map.entry(Cell::Null).or_default().merge(null_sum);
                        }
                        for (ci, (&sum_v, &seen)) in
                            ord_sums.iter().zip(ord_seen.iter()).enumerate()
                        {
                            if seen {
                                let cell = dc.get_cell_by_code(ci as u16);
                                map.entry(cell).or_default().merge(sum_v);
                            }
                        }
                    }
                    Some(MmapCol::Text(tc)) => {
                        let mut blocks = Vec::with_capacity(tc.block_count as usize);
                        for b in 0..tc.block_count {
                            if let Some(raw) = tc.raw_uncompressed_block(b)? {
                                blocks.push(TextBlockRef::Borrowed(raw));
                            } else {
                                blocks.push(TextBlockRef::Owned(tc.decode_block(b)?));
                            }
                        }
                        let mut seg_map: FxHashMap<&str, crate::exact_sum::ExactSum> =
                            FxHashMap::default();
                        let mut null_sum: Option<crate::exact_sum::ExactSum> = None;
                        for rid in 0..rc {
                            if !all_live && self.tombstones.is_dead(sid, rid) {
                                continue;
                            }
                            let s_opt = match tc.get_loc(rid) {
                                None => None,
                                Some((_, _, 0)) => Some(""),
                                Some((bidx, in_off, len)) => {
                                    let block = blocks
                                        .get(bidx as usize)
                                        .ok_or_else(|| io_err("corrupt block index"))?
                                        .as_slice();
                                    let s_off = in_off as usize;
                                    let e_off = s_off + (len as usize);
                                    if e_off > block.len() {
                                        return Err(io_err("corrupt in-block text slice"));
                                    }
                                    Some(
                                        std::str::from_utf8(&block[s_off..e_off])
                                            .map_err(io_err)?,
                                    )
                                }
                            };
                            let acc = match s_opt {
                                Some(s) => seg_map.entry(s).or_default(),
                                None => null_sum.get_or_insert_with(Default::default),
                            };
                            if !fc.is_null(rid) {
                                if is_int {
                                    acc.add_i64(fc.read_i64(rid));
                                } else {
                                    acc.add_f64(fc.read_f64(rid));
                                }
                            }
                        }
                        for (k, sum_v) in seg_map {
                            map.entry(Cell::from_text(k)).or_default().merge(sum_v);
                        }
                        if let Some(ns) = null_sum {
                            map.entry(Cell::Null).or_default().merge(ns);
                        }
                    }
                    None => {
                        let seg_sum = fc
                            .sum_f64_live(all_live, |rid| !self.tombstones.is_dead(sid, rid))
                            .unwrap_or_default();
                        let live_cnt = seg
                            .meta
                            .row_count
                            .saturating_sub(self.tombstones.dead_count(sid));
                        if live_cnt > 0 {
                            map.entry(Cell::Null).or_default().merge(seg_sum);
                        }
                    }
                    _ => return Ok(None),
                }
                Ok(Some(map))
            },
        )?;
        let mut map: FxHashMap<Cell, crate::exact_sum::ExactSum> = FxHashMap::default();
        for partial in partials {
            let Some(partial) = partial else {
                return Ok(None);
            };
            if map.is_empty() {
                map = partial;
            } else {
                for (cell, v) in partial {
                    map.entry(cell).or_default().merge(v);
                }
            }
        }
        if let Some(mt) = self.active_memtable_rows(table) {
            for (idx, row) in mt.rows.iter().enumerate() {
                if mt.is_dead_mem(idx) {
                    continue;
                }
                let key = row
                    .get(by_field)
                    .map(Cell::clone_for_borrow)
                    .unwrap_or(Cell::Null);
                map.entry(key).or_default().add_cell(row.get(val_field));
            }
        }
        Ok(Some(map.into_iter().map(|(k, v)| (k, v.value())).collect()))
    }

    pub fn get_by_id(&self, table: &str, id: &str) -> Result<Option<Row>, Error> {
        self.get_by_id_inner(table, id, &[], true)
    }

    pub fn get_by_id_skipping(
        &self,
        table: &str,
        id: &str,
        skip: &[&str],
    ) -> Result<Option<Row>, Error> {
        if skip.is_empty() {
            return self.get_by_id(table, id);
        }
        self.get_by_id_inner(table, id, skip, false)
    }

    fn get_by_id_inner(
        &self,
        table: &str,
        id: &str,
        skip: &[&str],
        cache_hot: bool,
    ) -> Result<Option<Row>, Error> {
        if let Some(mt) = self.active_memtable(table) {
            if !mt.deleted_ids.is_empty() && mt.deleted_ids.contains(id) {
                return Ok(None);
            }
            if !mt.by_id.is_empty()
                && let Some(&idx) = mt.by_id.get(id)
            {
                return Ok(Some(mt.rows[idx].clone()));
            }
        }
        if let Some(cached) = self.hot_cache.get_row(table, id) {
            return Ok(Some((*cached).clone()));
        }
        let Some(segs) = self.segments.get(table) else {
            return Ok(None);
        };
        with_text_index_key(id, |kbuf| {
            for seg in segs.iter().rev() {
                let sid = seg.meta.seg_id;
                let tomb_words = self.tombstones.live_words(sid);
                let mut live_rid = None;
                seg.pk_index.for_each_key(kbuf, |rid| {
                    if tomb_words.is_none_or(|w| !SegmentTombstones::word_is_dead(w, rid)) {
                        live_rid = Some(rid);
                        return false;
                    }
                    true
                });
                if let Some(rid) = live_rid {
                    let row = seg.materialize_row_skipping(rid, skip)?;
                    if cache_hot {
                        self.hot_cache.put_row(table, id, Arc::new(row.clone()));
                    }
                    return Ok(Some(row));
                }
            }
            Ok(None)
        })
    }

    /// [`Self::get_by_id`] for many keys at once. Keys found in the memtable or the hot
    /// cache are answered from there; the rest are located through each segment's primary
    /// index (newest segment first, tombstoned rows skipped, as in `get_by_id`), then
    /// materialized in `(segment, row)` order, so rows sharing a compressed text block
    /// decode it once instead of once per key. Absent and deleted keys have no entry.
    pub fn get_many_by_id<'k>(
        &self,
        table: &str,
        ids: impl IntoIterator<Item = &'k str>,
    ) -> Result<FxHashMap<&'k str, Row>, Error> {
        let mut out: FxHashMap<&'k str, Row> = FxHashMap::default();
        let mut pending: Vec<&'k str> = Vec::new();
        let mt = self.active_memtable(table);
        for id in ids {
            if out.contains_key(id) {
                continue;
            }
            if let Some(mt) = mt {
                if !mt.deleted_ids.is_empty() && mt.deleted_ids.contains(id) {
                    continue;
                }
                if !mt.by_id.is_empty()
                    && let Some(&idx) = mt.by_id.get(id)
                {
                    out.insert(id, mt.rows[idx].clone());
                    continue;
                }
            }
            if let Some(cached) = self.hot_cache.get_row(table, id) {
                out.insert(id, (*cached).clone());
                continue;
            }
            pending.push(id);
        }
        let Some(segs) = self.segments.get(table) else {
            return Ok(out);
        };
        pending.sort_unstable();
        pending.dedup();
        let mut located: Vec<(usize, u32, &'k str)> = Vec::with_capacity(pending.len());
        for id in pending {
            with_text_index_key(id, |kbuf| {
                for (pos, seg) in segs.iter().enumerate().rev() {
                    let sid = seg.meta.seg_id;
                    let tomb_words = self.tombstones.live_words(sid);
                    let mut live_rid = None;
                    seg.pk_index.for_each_key(kbuf, |rid| {
                        if tomb_words.is_none_or(|w| !SegmentTombstones::word_is_dead(w, rid)) {
                            live_rid = Some(rid);
                            return false;
                        }
                        true
                    });
                    if let Some(rid) = live_rid {
                        located.push((pos, rid, id));
                        return;
                    }
                }
            });
        }
        located.sort_unstable_by_key(|&(pos, rid, _)| (pos, rid));
        for (pos, rid, id) in located {
            let row = segs[pos].materialize_row(rid)?;
            self.hot_cache.put_row(table, id, Arc::new(row.clone()));
            out.insert(id, row);
        }
        Ok(out)
    }

    pub fn get_arc_by_id(&self, table: &str, id: &str) -> Result<Option<Arc<Row>>, Error> {
        if let Some(mt) = self.active_memtable(table) {
            if !mt.deleted_ids.is_empty() && mt.deleted_ids.contains(id) {
                return Ok(None);
            }
            if !mt.by_id.is_empty()
                && let Some(&idx) = mt.by_id.get(id)
            {
                return Ok(Some(Arc::new(mt.rows[idx].clone())));
            }
        }
        if let Some(cached) = self.hot_cache.get_row(table, id) {
            return Ok(Some(cached));
        }
        let Some(segs) = self.segments.get(table) else {
            return Ok(None);
        };
        with_text_index_key(id, |kbuf| {
            for seg in segs.iter().rev() {
                let sid = seg.meta.seg_id;
                let tomb_words = self.tombstones.live_words(sid);
                let mut live_rid = None;
                seg.pk_index.for_each_key(kbuf, |rid| {
                    if tomb_words.is_none_or(|w| !SegmentTombstones::word_is_dead(w, rid)) {
                        live_rid = Some(rid);
                        return false;
                    }
                    true
                });
                if let Some(rid) = live_rid {
                    let arc = Arc::new(seg.materialize_row(rid)?);
                    self.hot_cache.put_row(table, id, Arc::clone(&arc));
                    return Ok(Some(arc));
                }
            }
            Ok(None)
        })
    }

    fn project_cached_row(src: &Row, fields: &[&str]) -> Row {
        if fields.len() == 1 {
            let f0 = fields[0];
            return match src.get(f0) {
                Some(c) if !matches!(c, Cell::Null) => {
                    Row::from_sorted(std::iter::once(f0), std::iter::once(c.clone_for_borrow()))
                }
                _ => Row::new(),
            };
        }
        if fields == ["id", "title"]
            && let (Some(cid), Some(ctitle)) = (src.get("id"), src.get("title"))
            && !matches!(cid, Cell::Null)
            && !matches!(ctitle, Cell::Null)
        {
            return Row::from_parts(
                Arc::clone(crate::store::shape_id_title()),
                [cid.clone_for_borrow(), ctitle.clone_for_borrow()],
            );
        }
        let mut present: SmallVec<[(&str, Cell); 8]> = SmallVec::with_capacity(fields.len());
        for &f in fields {
            if let Some(c) = src.get(f)
                && !matches!(c, Cell::Null)
            {
                present.push((f, c.clone_for_borrow()));
            }
        }
        if present.is_empty() {
            return Row::new();
        }
        present.sort_by(|a, b| a.0.cmp(b.0));
        if present.windows(2).any(|w| w[0].0 == w[1].0) {
            let mut deduped: SmallVec<[(&str, Cell); 8]> = SmallVec::with_capacity(present.len());
            for (k, v) in present {
                if let Some(last) = deduped.last_mut().filter(|(lk, _)| *lk == k) {
                    last.1 = v;
                } else {
                    deduped.push((k, v));
                }
            }
            present = deduped;
        }
        let names: SmallVec<[&str; 8]> = present.iter().map(|&(k, _)| k).collect();
        Row::from_sorted(names.into_iter(), present.into_iter().map(|(_, v)| v))
    }

    pub fn get_projected_by_id(
        &self,
        table: &str,
        id: &str,
        fields: &[&str],
    ) -> Result<Option<Row>, Error> {
        if let Some(mt) = self.active_memtable(table) {
            if !mt.deleted_ids.is_empty() && mt.deleted_ids.contains(id) {
                return Ok(None);
            }
            if !mt.by_id.is_empty()
                && let Some(&idx) = mt.by_id.get(id)
            {
                return Ok(Some(Self::project_cached_row(&mt.rows[idx], fields)));
            }
        }
        if let Some(cached) = self.hot_cache.get_row(table, id) {
            return Ok(Some(Self::project_cached_row(&cached, fields)));
        }
        let Some(segs) = self.segments.get(table) else {
            return Ok(None);
        };
        with_text_index_key(id, |kbuf| {
            for seg in segs.iter().rev() {
                let sid = seg.meta.seg_id;
                let tomb_words = self.tombstones.live_words(sid);
                let mut live_rid = None;
                seg.pk_index.for_each_key(kbuf, |rid| {
                    if tomb_words.is_none_or(|w| !SegmentTombstones::word_is_dead(w, rid)) {
                        live_rid = Some(rid);
                        return false;
                    }
                    true
                });
                if let Some(rid) = live_rid {
                    if self.hot_cache.is_enabled() && seg.can_cache_full_row {
                        let full = Arc::new(seg.materialize_row(rid)?);
                        let proj = Self::project_cached_row(&full, fields);
                        self.hot_cache.put_row(table, id, full);
                        return Ok(Some(proj));
                    }
                    return seg.materialize_projected(rid, fields).map(Some);
                }
            }
            Ok(None)
        })
    }

    /// Projected multi-key lookup ordered by `(segment, rid)` so lookups sharing a compressed
    /// column block decode it once instead of repeatedly in random order.
    pub fn get_many_projected_by_id<'k>(
        &self,
        table: &str,
        ids: impl IntoIterator<Item = &'k str>,
        fields: &[&str],
    ) -> Result<FxHashMap<&'k str, Row>, Error> {
        let mut out: FxHashMap<&'k str, Row> = FxHashMap::default();
        let mut pending: Vec<&'k str> = Vec::new();
        let mt = self.active_memtable(table);
        for id in ids {
            if out.contains_key(id) {
                continue;
            }
            if let Some(mt) = mt {
                if !mt.deleted_ids.is_empty() && mt.deleted_ids.contains(id) {
                    continue;
                }
                if !mt.by_id.is_empty()
                    && let Some(&idx) = mt.by_id.get(id)
                {
                    out.insert(id, Self::project_cached_row(&mt.rows[idx], fields));
                    continue;
                }
            }
            if let Some(cached) = self.hot_cache.get_row(table, id) {
                out.insert(id, Self::project_cached_row(&cached, fields));
                continue;
            }
            pending.push(id);
        }
        if pending.is_empty() {
            return Ok(out);
        }
        let Some(segs) = self.segments.get(table) else {
            return Ok(out);
        };
        pending.sort_unstable();
        pending.dedup();
        let mut located: Vec<(usize, u32, &'k str)> = Vec::with_capacity(pending.len());
        for id in pending {
            with_text_index_key(id, |kbuf| {
                for (pos, seg) in segs.iter().enumerate().rev() {
                    let sid = seg.meta.seg_id;
                    let mut live_rid = None;
                    seg.pk_index.for_each_key(kbuf, |rid| {
                        if !self.tombstones.is_dead(sid, rid) {
                            live_rid = Some(rid);
                            return false;
                        }
                        true
                    });
                    if let Some(rid) = live_rid {
                        located.push((pos, rid, id));
                        return;
                    }
                }
            });
        }
        located.sort_unstable_by_key(|&(pos, rid, _)| (pos, rid));
        let mut cur_seg: Option<(usize, segment::SegProjPlan<'_>)> = None;
        for (pos, rid, id) in located {
            if cur_seg.as_ref().is_none_or(|(p, _)| *p != pos) {
                cur_seg = Some((pos, segs[pos].prepare_projection(fields)));
            }
            let row = cur_seg.as_mut().unwrap().1.materialize(rid)?;
            out.insert(id, row);
        }
        Ok(out)
    }

    pub fn count_by_eq(&self, table: &str, field: &str, key: &Cell) -> Result<usize, Error> {
        if field == "id"
            && let Some(id_str) = key.text()
        {
            return Ok(usize::from(self.exists_by_id(table, id_str)));
        }
        let Some(total) = with_index_cell_key(key, |kbuf| -> Result<usize, Error> {
            let mut total = 0usize;
            if let Some(mt) = self.active_memtable_rows(table) {
                if let Some(fmap) = mt.sec.get(field) {
                    if let Some(idxs) = fmap.get(kbuf) {
                        for &idx in idxs {
                            if !mt.is_dead_mem(idx) {
                                total += 1;
                            }
                        }
                    }
                } else {
                    for (idx, row) in mt.rows.iter().enumerate() {
                        if !mt.is_dead_mem(idx) && row.get(field) == Some(key) {
                            total += 1;
                        }
                    }
                }
            }
            if let Some(segs) = self.segments.get(table) {
                for seg in segs {
                    let sid = seg.meta.seg_id;
                    let tomb_words = self.tombstones.live_words(sid);
                    if let Some(sec_idx) = seg.sec_indexes.get(field) {
                        sec_idx.for_each_key(kbuf, |rid| {
                            if tomb_words.is_none_or(|w| !SegmentTombstones::word_is_dead(w, rid)) {
                                total += 1;
                            }
                            true
                        });
                    } else {
                        for rid in 0..seg.meta.row_count {
                            if tomb_words.is_none_or(|w| !SegmentTombstones::word_is_dead(w, rid))
                                && seg.get_cell(rid, field)? == *key
                            {
                                total += 1;
                            }
                        }
                    }
                }
            }
            Ok(total)
        }) else {
            return Ok(0);
        };
        total
    }

    pub fn for_each_by_eq_projected(
        &self,
        table: &str,
        field: &str,
        key: &Cell,
        project_fields: Option<&[&str]>,
        mut visit: impl FnMut(&Row) -> Result<bool, Error>,
    ) -> Result<(), Error> {
        if field == "id"
            && let Some(id_str) = key.text()
        {
            let maybe_row = match project_fields {
                Some(fs) => self.get_projected_by_id(table, id_str, fs)?,
                None => self.get_by_id(table, id_str)?,
            };
            if let Some(r) = maybe_row {
                let _ = visit(&r)?;
            }
            return Ok(());
        }

        let mut kbuf = Vec::with_capacity(64);
        if !encode_index_cell_key(key, &mut kbuf) {
            return Ok(());
        }

        let cacheable = self.active_savepoint.is_none();
        let qhash = if cacheable {
            let mut h = 0xcbf2_9ce4_8422_2325u64;
            for &b in table.as_bytes() {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x100_0000_01b3);
            }
            h ^= 0xfe;
            for &b in field.as_bytes() {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x100_0000_01b3);
            }
            h ^= 0xfd;
            for &b in &kbuf {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x100_0000_01b3);
            }
            h ^= match project_fields {
                None => 0xaa,
                Some(fs) => {
                    let mut ph = 0x55u64;
                    for &f in fs {
                        for &b in f.as_bytes() {
                            ph ^= u64::from(b);
                            ph = ph.wrapping_mul(0x100_0000_01b3);
                        }
                        ph ^= 0xff;
                    }
                    ph
                }
            };
            h
        } else {
            0
        };

        if cacheable
            && let Some(cached) = self.hot_cache.get_sec_query(self.query_cache_gen(), qhash)
        {
            for row in cached.iter() {
                if !visit(row)? {
                    return Ok(());
                }
            }
            return Ok(());
        }

        let max_cached_rows: usize = if project_fields.is_some_and(|fs| fs.len() <= 4) {
            8_192
        } else {
            2_048
        };
        let mut collected: Option<Vec<Row>> = cacheable.then(Vec::new);

        if let Some(mt) = self.active_memtable_rows(table) {
            if let Some(fmap) = mt.sec.get(field) {
                if let Some(idxs) = fmap.get(&kbuf) {
                    for &idx in idxs {
                        if mt.is_dead_mem(idx) {
                            continue;
                        }
                        let out_row = match project_fields {
                            None => None,
                            Some(fs) => Some(Self::project_cached_row(&mt.rows[idx], fs)),
                        };
                        let row_ref = out_row.as_ref().unwrap_or(&mt.rows[idx]);
                        if let Some(buf) = collected.as_mut() {
                            if buf.len() < max_cached_rows {
                                buf.push(row_ref.clone());
                            } else {
                                collected = None;
                            }
                        }
                        if !visit(row_ref)? {
                            return Ok(());
                        }
                    }
                }
            } else {
                for (idx, row) in mt.rows.iter().enumerate() {
                    if mt.is_dead_mem(idx) {
                        continue;
                    }
                    if row.get(field) == Some(key) {
                        let out_row = match project_fields {
                            None => None,
                            Some(fs) => Some(Self::project_cached_row(row, fs)),
                        };
                        let row_ref = out_row.as_ref().unwrap_or(row);
                        if let Some(buf) = collected.as_mut() {
                            if buf.len() < max_cached_rows {
                                buf.push(row_ref.clone());
                            } else {
                                collected = None;
                            }
                        }
                        if !visit(row_ref)? {
                            return Ok(());
                        }
                    }
                }
            }
        }

        if let Some(segs) = self.segments.get(table) {
            for seg in segs {
                let sid = seg.meta.seg_id;
                let tomb_words = self.tombstones.live_words(sid);
                if let Some(sec_idx) = seg.sec_indexes.get(field) {
                    let mut matches = Vec::new();
                    sec_idx.for_each_key(&kbuf, |rid| {
                        if tomb_words.is_none_or(|w| !SegmentTombstones::word_is_dead(w, rid)) {
                            matches.push(rid);
                        }
                        true
                    });
                    if matches.len() > 1 {
                        matches.sort_unstable();
                    }
                    if collected.as_ref().is_some_and(|buf| {
                        buf.len().saturating_add(matches.len()) > max_cached_rows
                    }) {
                        collected = None;
                    }
                    match project_fields {
                        Some(fs) => {
                            let mut proj = seg.prepare_projection(fs);
                            let mut scratch = Row::new();
                            for rid in matches {
                                proj.materialize_into(rid, &mut scratch)?;
                                if let Some(buf) = collected.as_mut() {
                                    if buf.len() < max_cached_rows {
                                        buf.push(scratch.clone());
                                    } else {
                                        collected = None;
                                    }
                                }
                                if !visit(&scratch)? {
                                    return Ok(());
                                }
                            }
                        }
                        None => {
                            for rid in matches {
                                let row = seg.materialize_row(rid)?;
                                if let Some(buf) = collected.as_mut() {
                                    if buf.len() < max_cached_rows {
                                        buf.push(row.clone());
                                    } else {
                                        collected = None;
                                    }
                                }
                                if !visit(&row)? {
                                    return Ok(());
                                }
                            }
                        }
                    }
                } else {
                    let mut proj = project_fields.map(|fs| seg.prepare_projection(fs));
                    let mut scratch = Row::new();
                    for rid in 0..seg.meta.row_count {
                        if self.tombstones.is_dead(sid, rid) {
                            continue;
                        }
                        if seg.get_cell(rid, field)? == *key {
                            if let Some(ref mut p) = proj {
                                p.materialize_into(rid, &mut scratch)?;
                                if let Some(buf) = collected.as_mut() {
                                    if buf.len() < max_cached_rows {
                                        buf.push(scratch.clone());
                                    } else {
                                        collected = None;
                                    }
                                }
                                if !visit(&scratch)? {
                                    return Ok(());
                                }
                            } else {
                                let row = seg.materialize_row(rid)?;
                                if let Some(buf) = collected.as_mut() {
                                    if buf.len() < max_cached_rows {
                                        buf.push(row.clone());
                                    } else {
                                        collected = None;
                                    }
                                }
                                if !visit(&row)? {
                                    return Ok(());
                                }
                            }
                        }
                    }
                }
            }
        }

        if self.active_savepoint.is_none()
            && let Some(buf) = collected
        {
            self.hot_cache
                .put_sec_query(self.query_cache_gen(), qhash, Arc::from(buf));
        }
        Ok(())
    }

    /// Index lookup with a residual predicate and late materialization: candidates come
    /// from the secondary index on `field` exactly as in
    /// [`Self::for_each_by_eq_projected`], but a segment row is decided by the compiled
    /// predicate first (raw column data, plus the predicate's own columns for slow
    /// leaves) and its output columns are decoded only when it matches. `seen_seg` /
    /// `seen_mem` drop a row reached again through another key. Returns `Ok(false)` when
    /// `visit` asked to stop.
    #[allow(clippy::too_many_arguments)]
    fn index_eq_late(
        &self,
        table: &str,
        field: &str,
        key: &Cell,
        pred: &crate::ast::Pred,
        pred_cols: &[&str],
        out_fields: Option<&[&str]>,
        now_ms: i64,
        seen_seg: &mut FxHashSet<(u64, u32)>,
        seen_mem: &mut FxHashSet<usize>,
        mut visit: impl FnMut(Row) -> bool,
    ) -> Result<bool, Error> {
        let mut kbuf = Vec::with_capacity(64);
        if !encode_index_cell_key(key, &mut kbuf) {
            return Ok(true);
        }
        let cacheable =
            seen_seg.is_empty() && seen_mem.is_empty() && !crate::eval::pred_needs_now(pred);
        let qhash = if cacheable {
            use std::hash::{Hash, Hasher};
            let mut h = rustc_hash::FxHasher::default();
            0x4c41_5445_4944_5801u64.hash(&mut h);
            table.hash(&mut h);
            field.hash(&mut h);
            kbuf.hash(&mut h);
            pred.hash(&mut h);
            out_fields.hash(&mut h);
            h.finish()
        } else {
            0
        };
        if cacheable
            && let Some(cached) = self.hot_cache.get_sec_query(self.query_cache_gen(), qhash)
        {
            for row in cached.iter() {
                if !visit(row.clone()) {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        let max_cached_rows = 4096usize;
        let mut collected: Option<Vec<Row>> = cacheable.then(Vec::new);

        if let Some(mt) = self.active_memtable_rows(table) {
            let mut on_mem = |idx: usize, row: &Row| -> bool {
                if !seen_mem.insert(idx) || !crate::eval::eval_pred(pred, row, now_ms) {
                    return true;
                }
                let out_row = match out_fields {
                    None => row.clone(),
                    Some(fs) => Self::project_cached_row(row, fs),
                };
                if let Some(buf) = collected.as_mut() {
                    if buf.len() < max_cached_rows {
                        buf.push(out_row.clone());
                    } else {
                        collected = None;
                    }
                }
                visit(out_row)
            };
            if let Some(fmap) = mt.sec.get(field) {
                if let Some(idxs) = fmap.get(&kbuf) {
                    for &idx in idxs {
                        if !mt.is_dead_mem(idx) && !on_mem(idx, &mt.rows[idx]) {
                            return Ok(false);
                        }
                    }
                }
            } else {
                for (idx, row) in mt.rows.iter().enumerate() {
                    if !mt.is_dead_mem(idx) && row.get(field) == Some(key) && !on_mem(idx, row) {
                        return Ok(false);
                    }
                }
            }
        }
        if let Some(segs) = self.segments.get(table) {
            for seg in segs {
                let sid = seg.meta.seg_id;
                let compiled = compile_seg_pred(seg, pred, now_ms);
                let mut slow = SlowRow::new(
                    seg,
                    if compiled.has_slow() { pred_cols } else { &[] },
                    now_ms,
                );
                let mut proj = out_fields.map(|fs| seg.prepare_projection(fs));
                let mut check = |rid: u32| -> Result<bool, Error> {
                    if !seen_seg.insert((sid, rid)) {
                        return Ok(true);
                    }
                    let hit = compiled.eval(rid, &mut slow);
                    if let Some(e) = slow.err.take() {
                        return Err(e);
                    }
                    if !hit {
                        return Ok(true);
                    }
                    let out_row = match proj.as_mut() {
                        Some(p) => p.materialize(rid)?,
                        None => seg.materialize_row(rid)?,
                    };
                    if let Some(buf) = collected.as_mut() {
                        if buf.len() < max_cached_rows {
                            buf.push(out_row.clone());
                        } else {
                            collected = None;
                        }
                    }
                    Ok(visit(out_row))
                };
                if let Some(sec_idx) = seg.sec_indexes.get(field) {
                    let mut matches = Vec::new();
                    sec_idx.for_each_key(&kbuf, |rid| {
                        if !self.tombstones.is_dead(sid, rid) {
                            matches.push(rid);
                        }
                        true
                    });
                    matches.sort_unstable();
                    for rid in matches {
                        if !check(rid)? {
                            return Ok(false);
                        }
                    }
                } else {
                    for rid in 0..seg.meta.row_count {
                        if !self.tombstones.is_dead(sid, rid)
                            && seg.get_cell(rid, field)? == *key
                            && !check(rid)?
                        {
                            return Ok(false);
                        }
                    }
                }
            }
        }
        if self.active_savepoint.is_none()
            && let Some(buf) = collected
        {
            self.hot_cache
                .put_sec_query(self.query_cache_gen(), qhash, Arc::from(buf));
        }
        Ok(true)
    }

    pub(crate) fn get_or_preload_join_dim(
        &self,
        right_col: &str,
        right_refs: &[&str],
    ) -> Option<Arc<FxHashMap<Box<str>, SmallVec<[Cell; 8]>>>> {
        let gk = self.query_cache_gen();
        if let Ok(guard) = self.join_dim_cache.lock()
            && let Some(ref cached) = *guard
            && cached.gen_key == gk
            && cached.table == right_col
            && cached.fields.len() == right_refs.len()
            && cached
                .fields
                .iter()
                .zip(right_refs.iter())
                .all(|(a, b)| a.as_str() == *b)
        {
            return Some(Arc::clone(&cached.map));
        }
        let right_count = self.count_table(right_col);
        if right_count > 65_536 {
            return None;
        }
        let mut r_scan_cols: Vec<&str> = Vec::with_capacity(1 + right_refs.len());
        r_scan_cols.push("id");
        let r_slots: SmallVec<[usize; 8]> = right_refs
            .iter()
            .map(|&f| {
                if let Some(pos) = r_scan_cols.iter().position(|c| *c == f) {
                    pos
                } else {
                    r_scan_cols.push(f);
                    r_scan_cols.len() - 1
                }
            })
            .collect();
        let mut map: FxHashMap<Box<str>, SmallVec<[Cell; 8]>> =
            FxHashMap::with_capacity_and_hasher(right_count, Default::default());
        let ok = self
            .scan_cells(right_col, None, &r_scan_cols, 0, |_, r_cells| {
                if let Some(k) = r_cells[0].text() {
                    let key: Box<str> = k.into();
                    let vals: SmallVec<[Cell; 8]> = r_slots
                        .iter()
                        .map(|&idx| r_cells[idx].clone_for_borrow())
                        .collect();
                    map.insert(key, vals);
                }
                true
            })
            .ok()?;
        if !ok {
            return None;
        }
        let arc = Arc::new(map);
        if self.active_savepoint.is_none()
            && let Ok(mut guard) = self.join_dim_cache.lock()
        {
            *guard = Some(CachedJoinDim {
                gen_key: gk,
                table: right_col.to_string(),
                fields: right_refs.iter().map(|s| (*s).to_string()).collect(),
                map: Arc::clone(&arc),
            });
        }
        Some(arc)
    }

    pub(crate) fn join_lookup_preloaded_batch(
        &self,
        left_name: &str,
        filter: Option<&crate::ast::Pred>,
        on: &str,
        left_join: bool,
        names: Arc<[String]>,
        col_sources: &[Result<&str, usize>],
        right_col: &str,
        right_refs: &[&str],
        preloaded: &FxHashMap<Box<str>, SmallVec<[Cell; 8]>>,
        est_cap: usize,
        now_ms: i64,
    ) -> Result<Option<crate::batch::RecordBatch>, Error> {
        let mut pred_cols: Vec<&str> = Vec::new();
        if let Some(p) = filter {
            let mut pfields = Vec::new();
            p.walk_fields(&mut pfields);
            for pf in &pfields {
                let Some(name) = pf.leaf() else {
                    return Ok(None);
                };
                if !pred_cols.contains(&name) {
                    pred_cols.push(name);
                }
            }
        }

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum LeftColPlan {
            FixedF64,
            FixedI64,
            TextCells,
            Dynamic,
        }

        let mt_empty = self.active_memtable_rows(left_name).is_none();
        let segs_opt = self.segments.get(left_name);
        let segs: &[Arc<DiskSegment>] = segs_opt.map(Vec::as_slice).unwrap_or(&[]);

        let mut left_plans: SmallVec<[Option<LeftColPlan>; 8]> =
            SmallVec::with_capacity(col_sources.len());
        let mut cols: Vec<crate::batch::Column> = Vec::with_capacity(col_sources.len());
        let right_schema = self.manifest.tables.get(right_col);

        for src in col_sources {
            match *src {
                Ok(lf) => {
                    let plan = if mt_empty && !segs.is_empty() {
                        let mut kind: Option<LeftColPlan> = None;
                        let mut uniform = true;
                        for seg in segs {
                            let cur = match seg.col(lf) {
                                Some(MmapCol::Fixed(fc)) => match fc.kind() {
                                    DiskColKind::Float64 => LeftColPlan::FixedF64,
                                    DiskColKind::Int64 => LeftColPlan::FixedI64,
                                    _ => LeftColPlan::Dynamic,
                                },
                                Some(MmapCol::Dict(_) | MmapCol::Text(_)) => LeftColPlan::TextCells,
                                _ => LeftColPlan::Dynamic,
                            };
                            match kind {
                                None => kind = Some(cur),
                                Some(prev) if prev != cur => {
                                    uniform = false;
                                    break;
                                }
                                _ => {}
                            }
                        }
                        if uniform {
                            kind.unwrap_or(LeftColPlan::Dynamic)
                        } else {
                            LeftColPlan::Dynamic
                        }
                    } else {
                        LeftColPlan::Dynamic
                    };
                    left_plans.push(Some(plan));
                    cols.push(match plan {
                        LeftColPlan::FixedF64 => crate::batch::Column::Float {
                            vals: Vec::with_capacity(est_cap),
                            valid: crate::batch::Validity::default(),
                        },
                        LeftColPlan::FixedI64 => crate::batch::Column::Int {
                            vals: Vec::with_capacity(est_cap),
                            valid: crate::batch::Validity::default(),
                        },
                        LeftColPlan::TextCells => {
                            crate::batch::Column::Cells(Vec::with_capacity(est_cap))
                        }
                        LeftColPlan::Dynamic => crate::batch::Column::with_capacity(est_cap),
                    });
                }
                Err(r_idx) => {
                    left_plans.push(None);
                    let is_text = right_refs.get(r_idx).is_some_and(|rf| {
                        right_schema.is_some_and(|s| {
                            s.columns.iter().any(|c| {
                                c.name == *rf
                                    && matches!(
                                        c.kind,
                                        DiskColKind::TextDict | DiskColKind::TextZstd
                                    )
                            })
                        })
                    });
                    if is_text {
                        cols.push(crate::batch::Column::Cells(Vec::with_capacity(est_cap)));
                    } else {
                        cols.push(crate::batch::Column::with_capacity(est_cap));
                    }
                }
            }
        }

        let mut batch = crate::batch::RecordBatch { names, cols };
        let idx_pushdown: Option<(String, Vec<Vec<u8>>)> = filter.and_then(|p| {
            let (idx_field, keys) = self.extract_index_pushdown(left_name, p, now_ms)?;
            // Numeric equality spans distinct integer and float index encodings.
            if idx_field == "id" || keys.is_empty() || keys.len() > 64
                || keys.iter().any(|key| key.text().is_none())
            {
                return None;
            }
            let mut encoded = Vec::with_capacity(keys.len());
            for k in &keys {
                let mut kbuf = Vec::with_capacity(64);
                if !encode_index_cell_key(k, &mut kbuf) {
                    return None;
                }
                encoded.push(kbuf);
            }
            Some((idx_field, encoded))
        });
        let terms = match filter {
            Some(p) => zone_prunable_terms(p, now_ms),
            None => PredTerms {
                ranges: Vec::new(),
                text_eqs: Vec::new(),
                text_sets: Vec::new(),
                exact: true,
            },
        };

        enum SegLeftSrc<'s> {
            FixedF64(&'s columns::MmapFixedCol),
            FixedI64(&'s columns::MmapFixedCol),
            Cell {
                field: &'s str,
                pos: Option<usize>,
                in_slow: bool,
                block: SegBlockCache<'s>,
            },
        }

        'segments: for seg in segs {
            let sid = seg.meta.seg_id;
            let n = seg.meta.row_count as usize;
            let has_dead = self.tombstones.dead_count(sid) > 0;
            for &(f, want) in &terms.text_eqs {
                match seg.col(f) {
                    None => continue 'segments,
                    Some(MmapCol::Dict(dc)) if dc.find_code(want).is_none() => {
                        continue 'segments;
                    }
                    Some(_) => {}
                }
            }
            for (f, set) in &terms.text_sets {
                match seg.col(f) {
                    None => continue 'segments,
                    Some(MmapCol::Dict(dc)) if !set.allowed_codes(dc).iter().any(|&a| a) => {
                        continue 'segments;
                    }
                    Some(_) => {}
                }
            }

            let compiled: SegPred<'_> = match filter {
                None => SegPred::Const(true),
                Some(p) => compile_seg_pred(seg, p, now_ms),
            };
            let mut slow = SlowRow::new(
                seg,
                if compiled.has_slow() { &pred_cols } else { &[] },
                now_ms,
            );
            let zone_prune = match filter {
                Some(p) => ZonePrune::compile(seg, p, now_ms),
                None => ZonePrune::Never,
            };

            let code_to_right: Option<Vec<Option<&[Cell]>>> = match seg.col(on) {
                Some(MmapCol::Dict(dc)) => Some(
                    dc.strings
                        .iter()
                        .map(|s| preloaded.get(s.as_ref()).map(SmallVec::as_slice))
                        .collect(),
                ),
                _ => None,
            };
            let on_dict = match seg.col(on) {
                Some(MmapCol::Dict(dc)) => Some(dc),
                _ => None,
            };
            let on_pos = seg.col_pos.get(on).copied();

            let mut seg_lefts: SmallVec<[Option<SegLeftSrc<'_>>; 8]> =
                SmallVec::with_capacity(col_sources.len());
            for (ci, src) in col_sources.iter().enumerate() {
                match *src {
                    Ok(lf) => {
                        let slot = match left_plans[ci] {
                            Some(LeftColPlan::FixedF64) => match seg.fixed_col(lf) {
                                Some(fc) => SegLeftSrc::FixedF64(fc),
                                None => SegLeftSrc::Cell {
                                    field: lf,
                                    pos: seg.col_pos.get(lf).copied(),
                                    in_slow: slow.pos.iter().any(|&(pf, _)| pf == lf),
                                    block: SegBlockCache::default(),
                                },
                            },
                            Some(LeftColPlan::FixedI64) => match seg.fixed_col(lf) {
                                Some(fc) => SegLeftSrc::FixedI64(fc),
                                None => SegLeftSrc::Cell {
                                    field: lf,
                                    pos: seg.col_pos.get(lf).copied(),
                                    in_slow: slow.pos.iter().any(|&(pf, _)| pf == lf),
                                    block: SegBlockCache::default(),
                                },
                            },
                            _ => SegLeftSrc::Cell {
                                field: lf,
                                pos: seg.col_pos.get(lf).copied(),
                                in_slow: slow.pos.iter().any(|&(pf, _)| pf == lf),
                                block: SegBlockCache::default(),
                            },
                        };
                        seg_lefts.push(Some(slot));
                    }
                    Err(_) => seg_lefts.push(None),
                }
            }

            let has_slow = compiled.has_slow();
            let mut on_block = SegBlockCache::default();
            let mut sel_rids: Vec<u32> = Vec::with_capacity(if has_slow {
                0
            } else {
                columns::ZONE_BLOCK_ROWS
            });
            let mut sel_right: Vec<Option<&[Cell]>> = Vec::with_capacity(if has_slow {
                0
            } else {
                columns::ZONE_BLOCK_ROWS
            });

            let fc_block_no_nulls =
                |fc: &columns::MmapFixedCol, bi: usize, blk_len: usize| -> bool {
                    match fc.zones() {
                        columns::FixedZoneMap::Int(blks) => {
                            blks.get(bi).is_some_and(|b| b.non_null as usize == blk_len)
                        }
                        columns::FixedZoneMap::Float(blks) => {
                            blks.get(bi).is_some_and(|b| b.non_null as usize == blk_len)
                        }
                        columns::FixedZoneMap::None => false,
                    }
                };

            // OPT-03 (`Amendment 11`): When a secondary index `.ht` covers an equality/`in` filter
            // on `seg` and `!has_slow`, gather candidate `rid`s directly from `sec_idx` instead of
            // scanning every non-pruned zone block!
            if !has_slow
                && let Some((ref idx_f, ref enc_keys)) = idx_pushdown
                && let Some(sec_idx) = seg.sec_indexes.get(idx_f.as_str())
            {
                let mut cand_rids: Vec<u32> = Vec::new();
                for kbuf in enc_keys {
                    sec_idx.for_each_key(kbuf, |rid| {
                        if !has_dead || !self.tombstones.is_dead(sid, rid) {
                            cand_rids.push(rid);
                        }
                        true
                    });
                }
                if cand_rids.is_empty() {
                    continue 'segments;
                }
                if cand_rids.len() > 1 {
                    cand_rids.sort_unstable();
                    cand_rids.dedup();
                }

                // Group sorted `cand_rids` by `ZONE_BLOCK_ROWS` block `bi` so `fc_block_no_nulls`
                // and block caches retain exact block locality:
                let mut cpos = 0usize;
                while cpos < cand_rids.len() {
                    let bi = (cand_rids[cpos] as usize) / columns::ZONE_BLOCK_ROWS;
                    let start = bi * columns::ZONE_BLOCK_ROWS;
                    let end = (start + columns::ZONE_BLOCK_ROWS).min(n);
                    let blk_len = end - start;
                    let mut cend = cpos + 1;
                    while cend < cand_rids.len()
                        && (cand_rids[cend] as usize) < end
                    {
                        cend += 1;
                    }
                    if !zone_prune.skips(bi) {
                        let all_pred_match =
                            matches!(compiled, SegPred::Const(true)) || zone_prune.all(bi);
                        sel_rids.clear();
                        sel_right.clear();
                        if let (Some(dc), Some(table)) = (on_dict, code_to_right.as_deref()) {
                            for &rid in &cand_rids[cpos..cend] {
                                if !all_pred_match && !compiled.eval(rid, &mut slow) {
                                    if let Some(e) = slow.err.take() {
                                        return Err(e);
                                    }
                                    continue;
                                }
                                if let Some(e) = slow.err.take() {
                                    return Err(e);
                                }
                                let code = dc.code_at(rid);
                                let right_cells = if code == DICT_NULL_CODE {
                                    None
                                } else {
                                    table.get(code as usize).copied().flatten()
                                };
                                if right_cells.is_some() || left_join {
                                    sel_rids.push(rid);
                                    sel_right.push(right_cells);
                                }
                            }
                        } else {
                            for &rid in &cand_rids[cpos..cend] {
                                if !all_pred_match && !compiled.eval(rid, &mut slow) {
                                    if let Some(e) = slow.err.take() {
                                        return Err(e);
                                    }
                                    continue;
                                }
                                if let Some(e) = slow.err.take() {
                                    return Err(e);
                                }
                                let right_cells = seg
                                    .borrow_col_str_cached(on_pos, rid, &mut on_block)?
                                    .and_then(|k| preloaded.get(k).map(SmallVec::as_slice));
                                if right_cells.is_some() || left_join {
                                    sel_rids.push(rid);
                                    sel_right.push(right_cells);
                                }
                            }
                        }

                        if !sel_rids.is_empty() {
                            let hit_cnt = sel_rids.len();
                            for (col_i, src) in col_sources.iter().enumerate() {
                                match *src {
                                    Ok(_) => match seg_lefts[col_i].as_mut().unwrap() {
                                        SegLeftSrc::FixedF64(fc) => {
                                            let no_nulls = fc_block_no_nulls(fc, bi, blk_len);
                                            if no_nulls
                                                && let crate::batch::Column::Float { vals, valid } =
                                                    &mut batch.cols[col_i]
                                                && valid.null_count() == 0
                                            {
                                                let (_, prev_len, _) = valid.raw_parts();
                                                vals.extend(
                                                    sel_rids.iter().map(|&rid| fc.read_f64(rid)),
                                                );
                                                *valid = crate::batch::Validity::from_raw_parts(
                                                    Vec::new(),
                                                    prev_len + hit_cnt,
                                                    0,
                                                )?;
                                            } else {
                                                for &rid in &sel_rids {
                                                    let v = (!fc.is_null(rid))
                                                        .then(|| fc.read_f64(rid));
                                                    batch.cols[col_i].push_float_opt(v);
                                                }
                                            }
                                        }
                                        SegLeftSrc::FixedI64(fc) => {
                                            let no_nulls = fc_block_no_nulls(fc, bi, blk_len);
                                            if no_nulls
                                                && let crate::batch::Column::Int { vals, valid } =
                                                    &mut batch.cols[col_i]
                                                && valid.null_count() == 0
                                            {
                                                let (_, prev_len, _) = valid.raw_parts();
                                                vals.extend(
                                                    sel_rids.iter().map(|&rid| fc.read_i64(rid)),
                                                );
                                                *valid = crate::batch::Validity::from_raw_parts(
                                                    Vec::new(),
                                                    prev_len + hit_cnt,
                                                    0,
                                                )?;
                                            } else {
                                                for &rid in &sel_rids {
                                                    let v = (!fc.is_null(rid))
                                                        .then(|| fc.read_i64(rid));
                                                    batch.cols[col_i].push_int_opt(v);
                                                }
                                            }
                                        }
                                        SegLeftSrc::Cell { pos, block, .. } => match *pos {
                                            Some(p) => match &seg.cols[p].1 {
                                                MmapCol::Dict(dc) => {
                                                    if let crate::batch::Column::Cells(cvec) =
                                                        &mut batch.cols[col_i]
                                                    {
                                                        cvec.extend(
                                                            sel_rids
                                                                .iter()
                                                                .map(|&rid| dc.get_cell(rid)),
                                                        );
                                                    } else {
                                                        for &rid in &sel_rids {
                                                            batch.cols[col_i]
                                                                .push(dc.get_cell(rid));
                                                        }
                                                    }
                                                }
                                                _ => {
                                                    if let crate::batch::Column::Cells(cvec) =
                                                        &mut batch.cols[col_i]
                                                    {
                                                        cvec.reserve(hit_cnt);
                                                        for &rid in &sel_rids {
                                                            cvec.push(read_seg_cell(
                                                                seg, p, rid, block,
                                                            )?);
                                                        }
                                                    } else {
                                                        for &rid in &sel_rids {
                                                            batch.cols[col_i].push(read_seg_cell(
                                                                seg, p, rid, block,
                                                            )?);
                                                        }
                                                    }
                                                }
                                            },
                                            None => {
                                                for _ in 0..hit_cnt {
                                                    batch.cols[col_i].push(Cell::Null);
                                                }
                                            }
                                        },
                                    },
                                    Err(r_idx) => {
                                        if let crate::batch::Column::Cells(cvec) =
                                            &mut batch.cols[col_i]
                                        {
                                            cvec.extend(sel_right.iter().map(|rc| {
                                                rc.and_then(|r| {
                                                    r.get(r_idx).map(Cell::clone_for_borrow)
                                                })
                                                .unwrap_or(Cell::Null)
                                            }));
                                        } else {
                                            for &rc in &sel_right {
                                                let cell = rc
                                                    .and_then(|r| {
                                                        r.get(r_idx).map(Cell::clone_for_borrow)
                                                    })
                                                    .unwrap_or(Cell::Null);
                                                batch.cols[col_i].push(cell);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    cpos = cend;
                }
                continue 'segments;
            }

            let mut start = 0usize;
            while start < n {
                let end = (start + columns::ZONE_BLOCK_ROWS).min(n);
                let blk_len = end - start;
                let bi = start / columns::ZONE_BLOCK_ROWS;
                if !zone_prune.skips(bi) {
                    let all_pred_match = !has_slow
                        && (matches!(compiled, SegPred::Const(true)) || zone_prune.all(bi));
                    if has_slow {
                        for idx in start..end {
                            let rid = idx as u32;
                            if has_dead && self.tombstones.is_dead(sid, rid) {
                                continue;
                            }
                            if !compiled.eval(rid, &mut slow) {
                                if let Some(e) = slow.err.take() {
                                    return Err(e);
                                }
                                continue;
                            }
                            if let Some(e) = slow.err.take() {
                                return Err(e);
                            }
                            let right_cells = match (on_dict, code_to_right.as_deref()) {
                                (Some(dc), Some(table)) => {
                                    let code = dc.code_at(rid);
                                    if code == DICT_NULL_CODE {
                                        None
                                    } else {
                                        table.get(code as usize).copied().flatten()
                                    }
                                }
                                _ => seg
                                    .borrow_col_str_cached(on_pos, rid, &mut on_block)?
                                    .and_then(|k| preloaded.get(k).map(SmallVec::as_slice)),
                            };
                            if right_cells.is_none() && !left_join {
                                continue;
                            }
                            for (col_i, src) in col_sources.iter().enumerate() {
                                match *src {
                                    Ok(_) => match seg_lefts[col_i].as_mut().unwrap() {
                                        SegLeftSrc::FixedF64(fc) => {
                                            let v = (!fc.is_null(rid)).then(|| fc.read_f64(rid));
                                            batch.cols[col_i].push_float_opt(v);
                                        }
                                        SegLeftSrc::FixedI64(fc) => {
                                            let v = (!fc.is_null(rid)).then(|| fc.read_i64(rid));
                                            batch.cols[col_i].push_int_opt(v);
                                        }
                                        SegLeftSrc::Cell {
                                            field,
                                            pos,
                                            in_slow,
                                            block,
                                        } => {
                                            let decoded = if *in_slow {
                                                slow.cell(field, rid)
                                            } else {
                                                None
                                            };
                                            let cell = if let Some(c) = decoded {
                                                c
                                            } else if let Some(p) = *pos {
                                                read_seg_cell(seg, p, rid, block)?
                                            } else {
                                                Cell::Null
                                            };
                                            batch.cols[col_i].push(cell);
                                        }
                                    },
                                    Err(r_idx) => {
                                        let cell = right_cells
                                            .and_then(|r| r.get(r_idx).map(Cell::clone_for_borrow))
                                            .unwrap_or(Cell::Null);
                                        batch.cols[col_i].push(cell);
                                    }
                                }
                            }
                        }
                    } else {
                        sel_rids.clear();
                        sel_right.clear();
                        if let (Some(dc), Some(table)) = (on_dict, code_to_right.as_deref()) {
                            if !has_dead && all_pred_match {
                                let ord_slice = &dc.ordinals_bytes()[start * 2..end * 2];
                                for (off_i, oc) in ord_slice.chunks_exact(2).enumerate() {
                                    let code = u16::from_le_bytes([oc[0], oc[1]]);
                                    let right_cells = if code == DICT_NULL_CODE {
                                        None
                                    } else {
                                        table.get(code as usize).copied().flatten()
                                    };
                                    if right_cells.is_some() || left_join {
                                        sel_rids.push((start + off_i) as u32);
                                        sel_right.push(right_cells);
                                    }
                                }
                            } else {
                                for idx in start..end {
                                    let rid = idx as u32;
                                    if has_dead && self.tombstones.is_dead(sid, rid) {
                                        continue;
                                    }
                                    if !all_pred_match && !compiled.eval(rid, &mut slow) {
                                        if let Some(e) = slow.err.take() {
                                            return Err(e);
                                        }
                                        continue;
                                    }
                                    if let Some(e) = slow.err.take() {
                                        return Err(e);
                                    }
                                    let code = dc.code_at(rid);
                                    let right_cells = if code == DICT_NULL_CODE {
                                        None
                                    } else {
                                        table.get(code as usize).copied().flatten()
                                    };
                                    if right_cells.is_some() || left_join {
                                        sel_rids.push(rid);
                                        sel_right.push(right_cells);
                                    }
                                }
                            }
                        } else {
                            for idx in start..end {
                                let rid = idx as u32;
                                if has_dead && self.tombstones.is_dead(sid, rid) {
                                    continue;
                                }
                                if !all_pred_match && !compiled.eval(rid, &mut slow) {
                                    if let Some(e) = slow.err.take() {
                                        return Err(e);
                                    }
                                    continue;
                                }
                                if let Some(e) = slow.err.take() {
                                    return Err(e);
                                }
                                let right_cells = seg
                                    .borrow_col_str_cached(on_pos, rid, &mut on_block)?
                                    .and_then(|k| preloaded.get(k).map(SmallVec::as_slice));
                                if right_cells.is_some() || left_join {
                                    sel_rids.push(rid);
                                    sel_right.push(right_cells);
                                }
                            }
                        }

                        if !sel_rids.is_empty() {
                            let hit_cnt = sel_rids.len();
                            let contiguous_block = hit_cnt == blk_len;
                            for (col_i, src) in col_sources.iter().enumerate() {
                                match *src {
                                    Ok(_) => match seg_lefts[col_i].as_mut().unwrap() {
                                        SegLeftSrc::FixedF64(fc) => {
                                            let no_nulls = fc_block_no_nulls(fc, bi, blk_len);
                                            if no_nulls
                                                && let crate::batch::Column::Float { vals, valid } =
                                                    &mut batch.cols[col_i]
                                                && valid.null_count() == 0
                                            {
                                                let (_, prev_len, _) = valid.raw_parts();
                                                #[cfg(target_endian = "little")]
                                                if contiguous_block {
                                                    vals.reserve(blk_len);
                                                    unsafe {
                                                        std::ptr::copy_nonoverlapping(
                                                            fc.values_bytes()
                                                                .as_ptr()
                                                                .add(start * 8)
                                                                as *const f64,
                                                            vals.as_mut_ptr().add(vals.len()),
                                                            blk_len,
                                                        );
                                                        vals.set_len(vals.len() + blk_len);
                                                    }
                                                    *valid =
                                                        crate::batch::Validity::from_raw_parts(
                                                            Vec::new(),
                                                            prev_len + blk_len,
                                                            0,
                                                        )?;
                                                    continue;
                                                }
                                                vals.extend(
                                                    sel_rids.iter().map(|&rid| fc.read_f64(rid)),
                                                );
                                                *valid = crate::batch::Validity::from_raw_parts(
                                                    Vec::new(),
                                                    prev_len + hit_cnt,
                                                    0,
                                                )?;
                                            } else {
                                                for &rid in &sel_rids {
                                                    let v = (!fc.is_null(rid))
                                                        .then(|| fc.read_f64(rid));
                                                    batch.cols[col_i].push_float_opt(v);
                                                }
                                            }
                                        }
                                        SegLeftSrc::FixedI64(fc) => {
                                            let no_nulls = fc_block_no_nulls(fc, bi, blk_len);
                                            if no_nulls
                                                && let crate::batch::Column::Int { vals, valid } =
                                                    &mut batch.cols[col_i]
                                                && valid.null_count() == 0
                                            {
                                                let (_, prev_len, _) = valid.raw_parts();
                                                #[cfg(target_endian = "little")]
                                                if contiguous_block {
                                                    vals.reserve(blk_len);
                                                    unsafe {
                                                        std::ptr::copy_nonoverlapping(
                                                            fc.values_bytes()
                                                                .as_ptr()
                                                                .add(start * 8)
                                                                as *const i64,
                                                            vals.as_mut_ptr().add(vals.len()),
                                                            blk_len,
                                                        );
                                                        vals.set_len(vals.len() + blk_len);
                                                    }
                                                    *valid =
                                                        crate::batch::Validity::from_raw_parts(
                                                            Vec::new(),
                                                            prev_len + blk_len,
                                                            0,
                                                        )?;
                                                    continue;
                                                }
                                                vals.extend(
                                                    sel_rids.iter().map(|&rid| fc.read_i64(rid)),
                                                );
                                                *valid = crate::batch::Validity::from_raw_parts(
                                                    Vec::new(),
                                                    prev_len + hit_cnt,
                                                    0,
                                                )?;
                                            } else {
                                                for &rid in &sel_rids {
                                                    let v = (!fc.is_null(rid))
                                                        .then(|| fc.read_i64(rid));
                                                    batch.cols[col_i].push_int_opt(v);
                                                }
                                            }
                                        }
                                        SegLeftSrc::Cell { pos, block, .. } => match *pos {
                                            Some(p) => match &seg.cols[p].1 {
                                                MmapCol::Dict(dc) => {
                                                    if let crate::batch::Column::Cells(cvec) =
                                                        &mut batch.cols[col_i]
                                                    {
                                                        cvec.extend(
                                                            sel_rids
                                                                .iter()
                                                                .map(|&rid| dc.get_cell(rid)),
                                                        );
                                                    } else {
                                                        for &rid in &sel_rids {
                                                            batch.cols[col_i]
                                                                .push(dc.get_cell(rid));
                                                        }
                                                    }
                                                }
                                                _ => {
                                                    if let crate::batch::Column::Cells(cvec) =
                                                        &mut batch.cols[col_i]
                                                    {
                                                        cvec.reserve(hit_cnt);
                                                        for &rid in &sel_rids {
                                                            cvec.push(read_seg_cell(
                                                                seg, p, rid, block,
                                                            )?);
                                                        }
                                                    } else {
                                                        for &rid in &sel_rids {
                                                            batch.cols[col_i].push(read_seg_cell(
                                                                seg, p, rid, block,
                                                            )?);
                                                        }
                                                    }
                                                }
                                            },
                                            None => {
                                                for _ in 0..hit_cnt {
                                                    batch.cols[col_i].push(Cell::Null);
                                                }
                                            }
                                        },
                                    },
                                    Err(r_idx) => {
                                        if let crate::batch::Column::Cells(cvec) =
                                            &mut batch.cols[col_i]
                                        {
                                            cvec.extend(sel_right.iter().map(|rc| {
                                                rc.and_then(|r| {
                                                    r.get(r_idx).map(Cell::clone_for_borrow)
                                                })
                                                .unwrap_or(Cell::Null)
                                            }));
                                        } else {
                                            for &rc in &sel_right {
                                                let cell = rc
                                                    .and_then(|r| {
                                                        r.get(r_idx).map(Cell::clone_for_borrow)
                                                    })
                                                    .unwrap_or(Cell::Null);
                                                batch.cols[col_i].push(cell);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                start = end;
            }
        }

        if let Some(mt) = self.active_memtable_rows(left_name) {
            for (idx, src) in mt.rows.iter().enumerate() {
                if mt.is_dead_mem(idx) {
                    continue;
                }
                if filter.is_some_and(|p| !crate::eval::eval_pred(p, src, now_ms)) {
                    continue;
                }
                let right_cells = src
                    .get(on)
                    .and_then(Cell::text)
                    .and_then(|k| preloaded.get(k).map(SmallVec::as_slice));
                if right_cells.is_none() && !left_join {
                    continue;
                }
                for (col_i, s) in col_sources.iter().enumerate() {
                    let cell = match *s {
                        Ok(lf) => src
                            .get(lf)
                            .map(Cell::clone_for_borrow)
                            .unwrap_or(Cell::Null),
                        Err(r_idx) => right_cells
                            .and_then(|r| r.get(r_idx).map(Cell::clone_for_borrow))
                            .unwrap_or(Cell::Null),
                    };
                    batch.cols[col_i].push(cell);
                }
            }
        }

        Ok(Some(batch))
    }

    /// True when `pred` can be answered through a secondary or primary-key index; such
    /// predicates are better served by [`Self::query_filter`] than by a column scan.
    pub(crate) fn has_index_pushdown(
        &self,
        table: &str,
        pred: &crate::ast::Pred,
        now_ms: i64,
    ) -> bool {
        self.extract_index_pushdown(table, pred, now_ms).is_some()
    }

    /// Stream the `cols` of every live row matching `pred` as plain cells (one per column,
    /// `Cell::Null` when absent) without building a `Row` per hit. Returns `Ok(false)`
    /// without emitting anything when the predicate touches non-leaf fields, which this
    /// columnar path cannot evaluate; `emit` returns `false` to stop early.
    pub(crate) fn scan_cells(
        &self,
        table: &str,
        pred: Option<&crate::ast::Pred>,
        cols: &[&str],
        now_ms: i64,
        emit: impl FnMut(&[&str], &mut SmallVec<[Cell; 8]>) -> bool,
    ) -> Result<bool, Error> {
        let mut pred_cols: Vec<&str> = Vec::new();
        if let Some(p) = pred {
            let mut pfields = Vec::new();
            p.walk_fields(&mut pfields);
            for pf in &pfields {
                let Some(name) = pf.leaf() else {
                    return Ok(false);
                };
                if !pred_cols.contains(&name) {
                    pred_cols.push(name);
                }
            }
        }
        self.scan_filter_late(table, pred, &pred_cols, cols, now_ms, emit)?;
        Ok(true)
    }

    /// Filtered scan with late materialization: only the predicate's columns are decoded per
    /// row, zone-map blocks that cannot satisfy a top-level range conjunct are skipped whole,
    /// and the projected output columns are decoded for matching rows only.
    fn scan_filter_late(
        &self,
        table: &str,
        pred: Option<&crate::ast::Pred>,
        pred_cols: &[&str],
        out_cols: &[&str],
        now_ms: i64,
        mut emit: impl FnMut(&[&str], &mut SmallVec<[Cell; 8]>) -> bool,
    ) -> Result<(), Error> {
        self.scan_filter_core(
            table,
            pred,
            pred_cols,
            Some(out_cols),
            now_ms,
            |hit| match hit {
                ScanHit::Cells(cols, cells) => emit(cols, cells),
                ScanHit::Row(_) => true,
            },
        )
    }

    /// Core of the filtered scans: the predicate is decided from its own columns first
    /// (zone maps, dictionary codes, raw fixed-width values, or `eval_pred` over just those
    /// columns), and only matching rows are decoded — as positional cells for `out_cols`,
    /// or as whole rows when `out_cols` is `None`.
    fn scan_filter_core(
        &self,
        table: &str,
        pred: Option<&crate::ast::Pred>,
        pred_cols: &[&str],
        out_cols: Option<&[&str]>,
        now_ms: i64,
        mut emit: impl FnMut(ScanHit<'_>) -> bool,
    ) -> Result<(), Error> {
        let full_rows = out_cols.is_none();
        let out_cols: &[&str] = out_cols.unwrap_or(&[]);
        // No predicate is the degenerate "exact, no terms" case: every live row matches.
        let terms = match pred {
            Some(p) => zone_prunable_terms(p, now_ms),
            None => PredTerms {
                ranges: Vec::new(),
                text_eqs: Vec::new(),
                text_sets: Vec::new(),
                exact: true,
            },
        };
        // One cell per output column, `Cell::Null` for an absent value.
        let mut out_cells: SmallVec<[Cell; 8]> = SmallVec::new();
        if let Some(segs) = self.segments.get(table) {
            'segments: for seg in segs {
                let sid = seg.meta.seg_id;
                let n = seg.meta.row_count as usize;
                let has_dead = self.tombstones.dead_count(sid) > 0;
                // Segment pruning from top-level conjuncts: a text equality / `in` / `~` whose
                // column is missing here, or whose value no dictionary entry satisfies, rules
                // the whole segment out.
                for &(f, want) in &terms.text_eqs {
                    match seg.col(f) {
                        None => continue 'segments,
                        Some(MmapCol::Dict(dc)) if dc.find_code(want).is_none() => {
                            continue 'segments;
                        }
                        Some(_) => {}
                    }
                }
                for (f, set) in &terms.text_sets {
                    match seg.col(f) {
                        None => continue 'segments,
                        Some(MmapCol::Dict(dc)) if !set.allowed_codes(dc).iter().any(|&a| a) => {
                            continue 'segments;
                        }
                        Some(_) => {}
                    }
                }
                // Compile the predicate against this segment's columns: leaves decided from
                // raw column data (fixed-width values, dictionary codes, null flags) are
                // typed, the rest fall back to `eval_pred` over just the predicate's columns,
                // subtree by subtree.
                let compiled: SegPred<'_> = match pred {
                    None => SegPred::Const(true),
                    Some(p) => compile_seg_pred(seg, p, now_ms),
                };
                let mut slow = SlowRow::new(
                    seg,
                    if compiled.has_slow() { pred_cols } else { &[] },
                    now_ms,
                );
                // (name, column position, may already be decoded for the predicate)
                let out_pos: Vec<(&str, Option<usize>, bool)> = out_cols
                    .iter()
                    .map(|&f| {
                        let pos = seg.col_pos.get(f).copied();
                        (f, pos, slow.pos.iter().any(|&(pf, _)| pf == f))
                    })
                    .collect();
                let zone_prune = match pred {
                    Some(p) => ZonePrune::compile(seg, p, now_ms),
                    None => ZonePrune::Never,
                };
                let mut out_blocks: Vec<SegBlockCache<'_>> =
                    vec![SegBlockCache::default(); out_pos.len()];
                let has_slow = compiled.has_slow();
                let mut start = 0usize;
                while start < n {
                    let end = (start + columns::ZONE_BLOCK_ROWS).min(n);
                    let bi = start / columns::ZONE_BLOCK_ROWS;
                    let skip = zone_prune.skips(bi);
                    if !skip {
                        let all_match = !has_slow
                            && (matches!(compiled, SegPred::Const(true)) || zone_prune.all(bi));
                        for idx in start..end {
                            let rid = idx as u32;
                            if has_dead && self.tombstones.is_dead(sid, rid) {
                                continue;
                            }
                            if !all_match {
                                let hit = compiled.eval(rid, &mut slow);
                                if let Some(e) = slow.err.take() {
                                    return Err(e);
                                }
                                if !hit {
                                    continue;
                                }
                            }
                            if full_rows {
                                if !emit(ScanHit::Row(seg.materialize_row(rid)?)) {
                                    return Ok(());
                                }
                                continue;
                            }
                            out_cells.clear();
                            for (ci, &(f, pos, in_scratch)) in out_pos.iter().enumerate() {
                                let decoded = if in_scratch { slow.cell(f, rid) } else { None };
                                let cell = if let Some(cell) = decoded {
                                    cell
                                } else if let Some(p) = pos {
                                    read_seg_cell(seg, p, rid, &mut out_blocks[ci])?
                                } else {
                                    Cell::Null
                                };
                                out_cells.push(cell);
                            }
                            if !emit(ScanHit::Cells(out_cols, &mut out_cells)) {
                                return Ok(());
                            }
                        }
                    }
                    start = end;
                }
            }
        }
        if let Some(mt) = self.active_memtable_rows(table) {
            for (idx, src) in mt.rows.iter().enumerate() {
                if mt.is_dead_mem(idx) {
                    continue;
                }
                if pred.is_some_and(|p| !crate::eval::eval_pred(p, src, now_ms)) {
                    continue;
                }
                if full_rows {
                    if !emit(ScanHit::Row(src.clone())) {
                        return Ok(());
                    }
                    continue;
                }
                out_cells.clear();
                for &f in out_cols {
                    out_cells.push(src.get(f).cloned().unwrap_or(Cell::Null));
                }
                if !emit(ScanHit::Cells(out_cols, &mut out_cells)) {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    /// Resumable filtered scan: appends up to `max` matching rows starting at `pos` and
    /// advances `pos`, so a cursor can pull a cold collection chunk by chunk without
    /// materializing it. Same visibility and order as the one-shot scans: segments in
    /// order (tombstoned rows skipped, zone-map blocks pruned), then the memtable.
    pub(crate) fn scan_chunk(
        &self,
        table: &str,
        pred: Option<&crate::ast::Pred>,
        fields: Option<&[&str]>,
        now_ms: i64,
        pos: &mut DiskScanPos,
        max: usize,
    ) -> Result<Vec<Row>, Error> {
        let mut out: Vec<Row> = Vec::new();
        if pos.done || max == 0 {
            return Ok(out);
        }
        let project = |row: &Row| -> Row {
            match fields {
                Some(fs) => Self::project_cached_row(row, fs),
                None => row.clone(),
            }
        };
        let segs: &[Arc<DiskSegment>] = self.segments.get(table).map(Vec::as_slice).unwrap_or(&[]);
        // Leaf column names of the predicate; `None` when it touches a nested field.
        let pred_cols: Option<Vec<&str>> = pred.and_then(|p| {
            let mut pfields = Vec::new();
            p.walk_fields(&mut pfields);
            let mut cols: Vec<&str> = Vec::with_capacity(pfields.len());
            for pf in &pfields {
                let name = pf.leaf()?;
                if !cols.contains(&name) {
                    cols.push(name);
                }
            }
            Some(cols)
        });
        while pos.seg < segs.len() {
            let seg = &segs[pos.seg];
            let sid = seg.meta.seg_id;
            let n = seg.meta.row_count as usize;
            let has_dead = self.tombstones.dead_count(sid) > 0;
            let compiled: SegPred<'_> = match pred {
                None => SegPred::Const(true),
                Some(p) => compile_seg_pred(seg, p, now_ms),
            };
            let has_slow = compiled.has_slow();
            // Slow leaves decode only the predicate's columns; with a nested field in the
            // predicate the whole row is decoded and checked instead.
            let typed: Option<&SegPred<'_>> = match (&pred_cols, has_slow) {
                (_, false) | (Some(_), true) => Some(&compiled),
                (None, true) => None,
            };
            let mut slow = SlowRow::new(
                seg,
                match &pred_cols {
                    Some(cols) if has_slow => cols,
                    _ => &[],
                },
                now_ms,
            );
            let zone = match pred {
                Some(p) => ZonePrune::compile(seg, p, now_ms),
                None => ZonePrune::Never,
            };
            let mut proj_plan = fields.map(|fs| seg.prepare_projection(fs));
            let mut cur_bi = usize::MAX;
            let mut cur_all_match = false;
            while (pos.rid as usize) < n {
                let idx = pos.rid as usize;
                let bi = idx / columns::ZONE_BLOCK_ROWS;
                if bi != cur_bi {
                    cur_bi = bi;
                    if zone.skips(bi) {
                        pos.rid = ((bi + 1) * columns::ZONE_BLOCK_ROWS).min(n) as u32;
                        continue;
                    }
                    cur_all_match =
                        !has_slow && (matches!(compiled, SegPred::Const(true)) || zone.all(bi));
                }
                pos.rid += 1;
                let rid = idx as u32;
                if has_dead && self.tombstones.is_dead(sid, rid) {
                    continue;
                }
                let row = match (&typed, pred) {
                    (Some(compiled), _) => {
                        if !cur_all_match {
                            let hit = compiled.eval(rid, &mut slow);
                            if let Some(e) = slow.err.take() {
                                return Err(e);
                            }
                            if !hit {
                                continue;
                            }
                        }
                        match proj_plan.as_mut() {
                            Some(p) => p.materialize(rid)?,
                            None => seg.materialize_row(rid)?,
                        }
                    }
                    (None, Some(p)) => {
                        let full = seg.materialize_row(rid)?;
                        if !crate::eval::eval_pred(p, &full, now_ms) {
                            continue;
                        }
                        if fields.is_some() {
                            project(&full)
                        } else {
                            full
                        }
                    }
                    (None, None) => continue,
                };
                out.push(row);
                if out.len() >= max {
                    return Ok(out);
                }
            }
            pos.seg += 1;
            pos.rid = 0;
        }
        if let Some(mt) = self.active_memtable_rows(table) {
            while pos.mem < mt.rows.len() {
                let idx = pos.mem;
                pos.mem += 1;
                if mt.is_dead_mem(idx) {
                    continue;
                }
                let src = &mt.rows[idx];
                if pred.is_some_and(|p| !crate::eval::eval_pred(p, src, now_ms)) {
                    continue;
                }
                out.push(project(src));
                if out.len() >= max {
                    return Ok(out);
                }
            }
        }
        pos.done = true;
        Ok(out)
    }

    /// Whole rows whose `field` value is one of `keys`, compared the way a join compares
    /// keys: text as is, an integer by its decimal form, anything else never matches.
    /// Only the key column is decoded per row (dictionary codes are decided once per
    /// segment); a row is materialized when it matches. Same order as
    /// [`Self::scan_projected`]: segments, then the memtable.
    pub(crate) fn scan_by_key_set(
        &self,
        table: &str,
        field: &str,
        keys: &FxHashSet<String>,
        mut emit: impl FnMut(Row) -> Result<bool, Error>,
    ) -> Result<(), Error> {
        // Integer keys in their canonical decimal form, so an integer column is matched
        // without formatting every value.
        let int_keys: FxHashSet<i64> = keys
            .iter()
            .filter_map(|k| k.parse::<i64>().ok().filter(|n| n.to_string() == *k))
            .collect();
        let is_wanted = |cell: &Cell| -> bool {
            match cell {
                Cell::Int(n) => int_keys.contains(n),
                other => other.text().is_some_and(|t| keys.contains(t)),
            }
        };
        if let Some(segs) = self.segments.get(table) {
            for seg in segs {
                let Some(&pos) = seg.col_pos.get(field) else {
                    continue;
                };
                let sid = seg.meta.seg_id;
                let has_dead = self.tombstones.dead_count(sid) > 0;
                let dict: Option<(&columns::MmapDictCol, Vec<bool>)> = match &seg.cols[pos].1 {
                    MmapCol::Dict(dc) => Some((
                        dc,
                        dc.strings
                            .iter()
                            .map(|s| keys.contains(s.as_ref()))
                            .collect(),
                    )),
                    _ => None,
                };
                if dict
                    .as_ref()
                    .is_some_and(|(_, allowed)| !allowed.iter().any(|&a| a))
                {
                    continue;
                }
                let mut block = SegBlockCache::default();
                for rid in 0..seg.meta.row_count {
                    if has_dead && self.tombstones.is_dead(sid, rid) {
                        continue;
                    }
                    let hit = match &dict {
                        Some((dc, allowed)) => allowed
                            .get(dc.code_at(rid) as usize)
                            .copied()
                            .unwrap_or(false),
                        None => match &seg.cols[pos].1 {
                            MmapCol::Text(_) => borrow_seg_str_cached(seg, pos, rid, &mut block)?
                                .is_some_and(|s| keys.contains(s)),
                            _ => is_wanted(&read_seg_cell(seg, pos, rid, &mut block)?),
                        },
                    };
                    if hit && !emit(seg.materialize_row(rid)?)? {
                        return Ok(());
                    }
                }
            }
        }
        if let Some(mt) = self.active_memtable_rows(table) {
            for (idx, row) in mt.rows.iter().enumerate() {
                if mt.is_dead_mem(idx) {
                    continue;
                }
                if row.get(field).is_some_and(&is_wanted) && !emit(row.clone())? {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    pub fn scan_projected(
        &self,
        table: &str,
        project_fields: Option<&[&str]>,
        mut visit: impl FnMut(&Row) -> Result<bool, Error>,
    ) -> Result<(), Error> {
        if let Some(segs) = self.segments.get(table) {
            for seg in segs {
                let sid = seg.meta.seg_id;
                let tomb_words = self.tombstones.live_words(sid);
                match project_fields {
                    Some(fs) => {
                        let mut proj = seg.prepare_projection(fs);
                        let mut scratch = Row::new();
                        for rid in 0..seg.meta.row_count {
                            if let Some(words) = tomb_words
                                && SegmentTombstones::word_is_dead(words, rid)
                            {
                                continue;
                            }
                            proj.materialize_into(rid, &mut scratch)?;
                            if !visit(&scratch)? {
                                return Ok(());
                            }
                        }
                    }
                    None => {
                        for rid in 0..seg.meta.row_count {
                            if let Some(words) = tomb_words
                                && SegmentTombstones::word_is_dead(words, rid)
                            {
                                continue;
                            }
                            let row = seg.materialize_row(rid)?;
                            if !visit(&row)? {
                                return Ok(());
                            }
                        }
                    }
                }
            }
        }
        if let Some(mt) = self.active_memtable_rows(table) {
            for (idx, row) in mt.rows.iter().enumerate() {
                if mt.is_dead_mem(idx) {
                    continue;
                }
                match project_fields {
                    None => {
                        if !visit(row)? {
                            return Ok(());
                        }
                    }
                    Some(fs) => {
                        let projected = Self::project_cached_row(row, fs);
                        if !visit(&projected)? {
                            return Ok(());
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn table_columns_excluding(&self, table: &str, excluded: &[&str]) -> Vec<String> {
        let mut seen: FxHashSet<String> = FxHashSet::default();
        if let Some(tmeta) = self.manifest.tables.get(table) {
            for col in &tmeta.columns {
                if !excluded.contains(&col.name.as_str()) {
                    seen.insert(col.name.clone());
                }
            }
        }
        if let Some(segs) = self.segments.get(table) {
            for seg in segs {
                for (name, _) in &seg.cols {
                    if !excluded.contains(&name.as_str()) {
                        seen.insert(name.clone());
                    }
                }
            }
        }
        if let Some(mt) = self.active_memtable_rows(table) {
            for (idx, row) in mt.rows.iter().enumerate() {
                if mt.is_dead_mem(idx) {
                    continue;
                }
                for (name, _) in row {
                    if !excluded.contains(&name.as_str()) {
                        seen.insert(name.clone());
                    }
                }
            }
        }
        let mut out: Vec<String> = seen.into_iter().collect();
        out.sort_unstable();
        out
    }

    // ========================================================================
    // Zero-Row Columnar Aggregation, Index Visitors & Direct Segment Access
    // ========================================================================

    pub fn group_count_str1(
        &self,
        table: &str,
        col: &str,
    ) -> Result<(u64, Vec<(Option<String>, u64)>), Error> {
        let (total_live, global_null, dict_cells, mut global_map) =
            self.group_count1_parts(table, col)?;
        for (cell, c) in dict_cells {
            if let Some(s) = cell.text() {
                *global_map.entry(s.to_string()).or_insert(0) += c as u64;
            }
        }
        let mut out: Vec<(Option<String>, u64)> = Vec::with_capacity(global_map.len() + 1);
        if global_null > 0 {
            out.push((None, global_null));
        }
        for (k, v) in global_map {
            out.push((Some(k), v));
        }
        Ok((total_live, out))
    }

    /// `COUNT(*) GROUP BY col` straight into executor-ready `Cell` keys: dictionary segments
    /// reuse their pre-built cells, so no per-group `String` is allocated and re-hashed.
    pub(crate) fn group_count_cells1(
        &self,
        table: &str,
        col: &str,
    ) -> Result<FxHashMap<Cell, i64>, Error> {
        let (_, nulls, mut dict_cells, strings) = self.group_count1_parts(table, col)?;
        if strings.is_empty() && nulls == 0 {
            return Ok(dict_cells);
        }
        dict_cells.reserve(strings.len() + usize::from(nulls > 0));
        for (s, c) in strings {
            *dict_cells.entry(Cell::from_text(&s)).or_insert(0) += c as i64;
        }
        if nulls > 0 {
            *dict_cells.entry(Cell::Null).or_insert(0) += nulls as i64;
        }
        Ok(dict_cells)
    }

    /// Shared scan for single-column group counts: `(live rows, null rows, counts keyed by
    /// dictionary cell, counts keyed by string for non-dictionary segments and the memtable)`.
    #[allow(clippy::type_complexity)]
    fn group_count1_parts(
        &self,
        table: &str,
        col: &str,
    ) -> Result<(u64, u64, FxHashMap<Cell, i64>, FxHashMap<String, u64>), Error> {
        #[allow(clippy::type_complexity)]
        let partials = self.map_segments(
            table,
            |seg| -> Result<(u64, u64, FxHashMap<Cell, i64>, FxHashMap<String, u64>), Error> {
                let mut total_live = 0u64;
                let mut nulls = 0u64;
                let mut dict_cells: FxHashMap<Cell, i64> = FxHashMap::default();
                let mut strings: FxHashMap<String, u64> = FxHashMap::default();
                let sid = seg.meta.seg_id;
                let has_dead = self.tombstones.dead_count(sid) > 0;
                let pos = seg.col_pos.get(col).copied();
                match pos.map(|p| &seg.cols[p].1) {
                    Some(MmapCol::Dict(dc)) => {
                        let nd = dc.strings.len();
                        let rc = seg.meta.row_count as usize;
                        dict_cells.reserve(nd);
                        if !has_dead && nd <= 256 {
                            total_live += seg.meta.row_count as u64;
                            let mut lanes = [[0u32; 257]; 4];
                            let ords = &dc.ordinals_bytes()[..rc * 2];
                            let mut chunks = ords.chunks_exact(8);
                            for c8 in &mut chunks {
                                let k0 = u16::from_le_bytes([c8[0], c8[1]]) as usize;
                                let k1 = u16::from_le_bytes([c8[2], c8[3]]) as usize;
                                let k2 = u16::from_le_bytes([c8[4], c8[5]]) as usize;
                                let k3 = u16::from_le_bytes([c8[6], c8[7]]) as usize;
                                lanes[0][if k0 < nd { k0 } else { 256 }] += 1;
                                lanes[1][if k1 < nd { k1 } else { 256 }] += 1;
                                lanes[2][if k2 < nd { k2 } else { 256 }] += 1;
                                lanes[3][if k3 < nd { k3 } else { 256 }] += 1;
                            }
                            for c2 in chunks.remainder().chunks_exact(2) {
                                let k = u16::from_le_bytes([c2[0], c2[1]]) as usize;
                                lanes[0][if k < nd { k } else { 256 }] += 1;
                            }
                            let null_c = u64::from(lanes[0][256])
                                + u64::from(lanes[1][256])
                                + u64::from(lanes[2][256])
                                + u64::from(lanes[3][256]);
                            nulls += null_c;
                            for ci in 0..nd {
                                let c = (u64::from(lanes[0][ci])
                                    + u64::from(lanes[1][ci])
                                    + u64::from(lanes[2][ci])
                                    + u64::from(lanes[3][ci]))
                                    as i64;
                                if c > 0 {
                                    *dict_cells
                                        .entry(dc.get_cell_by_code(ci as u16))
                                        .or_insert(0) += c;
                                }
                            }
                        } else {
                            let mut counts = vec![0u64; nd];
                            let mut null_c = 0u64;
                            if !has_dead {
                                total_live += u64::from(seg.meta.row_count);
                                let ords = &dc.ordinals_bytes()[..rc * 2];
                                for c2 in ords.chunks_exact(2) {
                                    let code = u16::from_le_bytes([c2[0], c2[1]]);
                                    if code == DICT_NULL_CODE {
                                        null_c += 1;
                                    } else if let Some(slot) = counts.get_mut(code as usize) {
                                        *slot += 1;
                                    }
                                }
                            } else {
                                for rid in 0..seg.meta.row_count {
                                    if self.tombstones.is_dead(sid, rid) {
                                        continue;
                                    }
                                    total_live += 1;
                                    let code = dc.code_at(rid);
                                    if code == DICT_NULL_CODE {
                                        null_c += 1;
                                    } else if let Some(slot) = counts.get_mut(code as usize) {
                                        *slot += 1;
                                    }
                                }
                            }
                            nulls += null_c;
                            for (ci, c) in counts.into_iter().enumerate() {
                                if c > 0 {
                                    *dict_cells
                                        .entry(dc.get_cell_by_code(ci as u16))
                                        .or_insert(0) += c as i64;
                                }
                            }
                        }
                    }
                    _ => {
                        let mut lb = SegBlockCache::default();
                        for rid in 0..seg.meta.row_count {
                            if has_dead && self.tombstones.is_dead(sid, rid) {
                                continue;
                            }
                            total_live += 1;
                            match seg.borrow_col_str_cached(pos, rid, &mut lb)? {
                                None => nulls += 1,
                                Some(s) => {
                                    if let Some(slot) = strings.get_mut(s) {
                                        *slot += 1;
                                    } else {
                                        strings.insert(s.to_string(), 1);
                                    }
                                }
                            }
                        }
                    }
                }
                Ok((total_live, nulls, dict_cells, strings))
            },
        )?;
        let mut total_live = 0u64;
        let mut global_null = 0u64;
        let mut dict_cells: FxHashMap<Cell, i64> = FxHashMap::default();
        let mut global_map: FxHashMap<String, u64> = FxHashMap::default();
        for (live, nulls, cells, strings) in partials {
            total_live += live;
            global_null += nulls;
            if dict_cells.is_empty() {
                dict_cells = cells;
            } else {
                for (cell, c) in cells {
                    *dict_cells.entry(cell).or_insert(0) += c;
                }
            }
            if global_map.is_empty() {
                global_map = strings;
            } else {
                for (k, c) in strings {
                    *global_map.entry(k).or_insert(0) += c;
                }
            }
        }

        if let Some(mt) = self.active_memtable_rows(table) {
            for (idx, row) in mt.rows.iter().enumerate() {
                if mt.is_dead_mem(idx) {
                    continue;
                }
                total_live += 1;
                match row.get(col).and_then(Cell::text) {
                    None => global_null += 1,
                    Some(s) => {
                        if let Some(slot) = global_map.get_mut(s) {
                            *slot += 1;
                        } else {
                            global_map.insert(s.to_string(), 1);
                        }
                    }
                }
            }
        }

        Ok((total_live, global_null, dict_cells, global_map))
    }

    pub fn group_count_str2(
        &self,
        table: &str,
        col1: &str,
        col2: &str,
    ) -> Result<(u64, Vec<((Option<String>, Option<String>), u64)>), Error> {
        #[allow(clippy::type_complexity)]
        let partials = self.map_segments(
            table,
            |seg| -> Result<(u64, FxHashMap<(Option<String>, Option<String>), u64>), Error> {
                let mut seg_live = 0u64;
                let mut seg_map: FxHashMap<(Option<String>, Option<String>), u64> =
                    FxHashMap::default();
                let sid = seg.meta.seg_id;
                let has_dead = self.tombstones.dead_count(sid) > 0;
                let p1 = seg.col_pos.get(col1).copied();
                let p2 = seg.col_pos.get(col2).copied();
                match (p1.map(|p| &seg.cols[p].1), p2.map(|p| &seg.cols[p].1)) {
                    (Some(MmapCol::Dict(d1)), Some(MmapCol::Dict(d2))) => {
                        let n1 = d1.strings.len();
                        let n2 = d2.strings.len();
                        let stride2 = n2 + 1;
                        let dense_slots = (n1 + 1).saturating_mul(stride2);
                        if dense_slots <= 65_536 {
                            let mut dense = vec![0u32; dense_slots];
                            let rc = seg.meta.row_count as usize;
                            if !has_dead {
                                seg_live += seg.meta.row_count as u64;
                                let o1 = &d1.ordinals_bytes()[..rc * 2];
                                let o2 = &d2.ordinals_bytes()[..rc * 2];
                                for (b1, b2) in o1.chunks_exact(2).zip(o2.chunks_exact(2)) {
                                    let c1 = u16::from_le_bytes([b1[0], b1[1]]);
                                    let c2 = u16::from_le_bytes([b2[0], b2[1]]);
                                    let i1 = if (c1 as usize) < n1 { c1 as usize } else { n1 };
                                    let i2 = if (c2 as usize) < n2 { c2 as usize } else { n2 };
                                    dense[i1 * stride2 + i2] += 1;
                                }
                            } else {
                                for rid in 0..seg.meta.row_count {
                                    if self.tombstones.is_dead(sid, rid) {
                                        continue;
                                    }
                                    seg_live += 1;
                                    let c1 = d1.code_at(rid);
                                    let c2 = d2.code_at(rid);
                                    let i1 = if (c1 as usize) < n1 { c1 as usize } else { n1 };
                                    let i2 = if (c2 as usize) < n2 { c2 as usize } else { n2 };
                                    dense[i1 * stride2 + i2] += 1;
                                }
                            }
                            for i1 in 0..=n1 {
                                let row_slice = &dense[i1 * stride2..(i1 + 1) * stride2];
                                for (i2, &cnt) in row_slice.iter().enumerate() {
                                    if cnt == 0 {
                                        continue;
                                    }
                                    let s1 = (i1 < n1).then(|| d1.strings[i1].to_string());
                                    let s2 = (i2 < n2).then(|| d2.strings[i2].to_string());
                                    *seg_map.entry((s1, s2)).or_insert(0) += u64::from(cnt);
                                }
                            }
                        } else {
                            let mut pair_counts: FxHashMap<u32, u64> = FxHashMap::default();
                            if !has_dead {
                                seg_live += u64::from(seg.meta.row_count);
                                for rid in 0..seg.meta.row_count {
                                    let k = (u32::from(d1.code_at(rid)) << 16)
                                        | u32::from(d2.code_at(rid));
                                    *pair_counts.entry(k).or_insert(0) += 1;
                                }
                            } else {
                                for rid in 0..seg.meta.row_count {
                                    if self.tombstones.is_dead(sid, rid) {
                                        continue;
                                    }
                                    seg_live += 1;
                                    let k = (u32::from(d1.code_at(rid)) << 16)
                                        | u32::from(d2.code_at(rid));
                                    *pair_counts.entry(k).or_insert(0) += 1;
                                }
                            }
                            for (pair_code, cnt) in pair_counts {
                                let c1 = (pair_code >> 16) as u16;
                                let c2 = (pair_code & 0xFFFF) as u16;
                                let s1 = if c1 == DICT_NULL_CODE {
                                    None
                                } else {
                                    d1.strings.get(c1 as usize).map(|b| b.to_string())
                                };
                                let s2 = if c2 == DICT_NULL_CODE {
                                    None
                                } else {
                                    d2.strings.get(c2 as usize).map(|b| b.to_string())
                                };
                                *seg_map.entry((s1, s2)).or_insert(0) += cnt;
                            }
                        }
                    }
                    _ => {
                        let mut lb1 = SegBlockCache::default();
                        let mut lb2 = SegBlockCache::default();
                        for rid in 0..seg.meta.row_count {
                            if has_dead && self.tombstones.is_dead(sid, rid) {
                                continue;
                            }
                            seg_live += 1;
                            let s1 = seg
                                .borrow_col_str_cached(p1, rid, &mut lb1)?
                                .map(str::to_string);
                            let s2 = seg
                                .borrow_col_str_cached(p2, rid, &mut lb2)?
                                .map(str::to_string);
                            *seg_map.entry((s1, s2)).or_insert(0) += 1;
                        }
                    }
                }
                Ok((seg_live, seg_map))
            },
        )?;

        let mut total_live = 0u64;
        let mut global_map: FxHashMap<(Option<String>, Option<String>), u64> = FxHashMap::default();
        for (live, map) in partials {
            total_live += live;
            if global_map.is_empty() {
                global_map = map;
            } else {
                for (k, c) in map {
                    *global_map.entry(k).or_insert(0) += c;
                }
            }
        }

        if let Some(mt) = self.active_memtable_rows(table) {
            for (idx, r) in mt.rows.iter().enumerate() {
                if mt.is_dead_mem(idx) {
                    continue;
                }
                total_live += 1;
                let s1 = r.get(col1).and_then(Cell::text).map(str::to_string);
                let s2 = r.get(col2).and_then(Cell::text).map(str::to_string);
                *global_map.entry((s1, s2)).or_insert(0) += 1;
            }
        }

        Ok((total_live, global_map.into_iter().collect()))
    }

    pub fn group_count_str3(
        &self,
        table: &str,
        col1: &str,
        col2: &str,
        col3: &str,
    ) -> Result<
        (
            u64,
            Vec<((Option<String>, Option<String>, Option<String>), u64)>,
        ),
        Error,
    > {
        let mut total_live = 0u64;
        let mut global_map: FxHashMap<(Option<String>, Option<String>, Option<String>), u64> =
            FxHashMap::default();

        if let Some(segs) = self.segments.get(table) {
            for seg in segs {
                let sid = seg.meta.seg_id;
                let has_dead = self.tombstones.dead_count(sid) > 0;
                let p1 = seg.col_pos.get(col1).copied();
                let p2 = seg.col_pos.get(col2).copied();
                let p3 = seg.col_pos.get(col3).copied();
                match (
                    p1.map(|p| &seg.cols[p].1),
                    p2.map(|p| &seg.cols[p].1),
                    p3.map(|p| &seg.cols[p].1),
                ) {
                    (Some(MmapCol::Dict(d1)), Some(MmapCol::Dict(d2)), Some(MmapCol::Dict(d3))) => {
                        let mut tri_counts: FxHashMap<u64, u64> = FxHashMap::default();
                        if !has_dead {
                            total_live += u64::from(seg.meta.row_count);
                            for rid in 0..seg.meta.row_count {
                                let k = (u64::from(d1.code_at(rid)) << 32)
                                    | (u64::from(d2.code_at(rid)) << 16)
                                    | u64::from(d3.code_at(rid));
                                *tri_counts.entry(k).or_insert(0) += 1;
                            }
                        } else {
                            for rid in 0..seg.meta.row_count {
                                if self.tombstones.is_dead(sid, rid) {
                                    continue;
                                }
                                total_live += 1;
                                let k = (u64::from(d1.code_at(rid)) << 32)
                                    | (u64::from(d2.code_at(rid)) << 16)
                                    | u64::from(d3.code_at(rid));
                                *tri_counts.entry(k).or_insert(0) += 1;
                            }
                        }
                        for (tc, cnt) in tri_counts {
                            let c1 = ((tc >> 32) & 0xFFFF) as u16;
                            let c2 = ((tc >> 16) & 0xFFFF) as u16;
                            let c3 = (tc & 0xFFFF) as u16;
                            let s1 = (c1 != DICT_NULL_CODE)
                                .then(|| d1.strings.get(c1 as usize).map(|b| b.to_string()))
                                .flatten();
                            let s2 = (c2 != DICT_NULL_CODE)
                                .then(|| d2.strings.get(c2 as usize).map(|b| b.to_string()))
                                .flatten();
                            let s3 = (c3 != DICT_NULL_CODE)
                                .then(|| d3.strings.get(c3 as usize).map(|b| b.to_string()))
                                .flatten();
                            *global_map.entry((s1, s2, s3)).or_insert(0) += cnt;
                        }
                    }
                    _ => {
                        let mut lb1 = SegBlockCache::default();
                        let mut lb2 = SegBlockCache::default();
                        let mut lb3 = SegBlockCache::default();
                        for rid in 0..seg.meta.row_count {
                            if has_dead && self.tombstones.is_dead(sid, rid) {
                                continue;
                            }
                            total_live += 1;
                            let s1 = seg
                                .borrow_col_str_cached(p1, rid, &mut lb1)?
                                .map(str::to_string);
                            let s2 = seg
                                .borrow_col_str_cached(p2, rid, &mut lb2)?
                                .map(str::to_string);
                            let s3 = seg
                                .borrow_col_str_cached(p3, rid, &mut lb3)?
                                .map(str::to_string);
                            *global_map.entry((s1, s2, s3)).or_insert(0) += 1;
                        }
                    }
                }
            }
        }

        if let Some(mt) = self.active_memtable_rows(table) {
            for (idx, r) in mt.rows.iter().enumerate() {
                if mt.is_dead_mem(idx) {
                    continue;
                }
                total_live += 1;
                let s1 = r.get(col1).and_then(Cell::text).map(str::to_string);
                let s2 = r.get(col2).and_then(Cell::text).map(str::to_string);
                let s3 = r.get(col3).and_then(Cell::text).map(str::to_string);
                *global_map.entry((s1, s2, s3)).or_insert(0) += 1;
            }
        }

        Ok((total_live, global_map.into_iter().collect()))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn for_each_by_eq_str3(
        &self,
        table: &str,
        index_field: &str,
        key_str: &str,
        col1: &str,
        col2: &str,
        col3: Option<&str>,
        mut visit: impl FnMut(Option<&str>, Option<&str>, Option<&str>) -> Result<bool, Error>,
    ) -> Result<(), Error> {
        with_text_index_key(key_str, |kbuf| {
            if let Some(mt) = self.active_memtable_rows(table) {
                if let Some(fmap) = mt.sec.get(index_field) {
                    if let Some(idxs) = fmap.get(kbuf) {
                        for &idx in idxs {
                            if mt.is_dead_mem(idx) {
                                continue;
                            }
                            let r = &mt.rows[idx];
                            let s1 = r.get(col1).and_then(Cell::text);
                            let s2 = r.get(col2).and_then(Cell::text);
                            let s3 = col3.and_then(|c| r.get(c).and_then(Cell::text));
                            if !visit(s1, s2, s3)? {
                                return Ok(());
                            }
                        }
                    }
                } else {
                    for (idx, r) in mt.rows.iter().enumerate() {
                        if mt.is_dead_mem(idx) {
                            continue;
                        }
                        if r.get(index_field).and_then(Cell::text) == Some(key_str) {
                            let s1 = r.get(col1).and_then(Cell::text);
                            let s2 = r.get(col2).and_then(Cell::text);
                            let s3 = col3.and_then(|c| r.get(c).and_then(Cell::text));
                            if !visit(s1, s2, s3)? {
                                return Ok(());
                            }
                        }
                    }
                }
            }

            if let Some(segs) = self.segments.get(table) {
                for seg in segs {
                    let sid = seg.meta.seg_id;
                    let p1 = seg.col_pos.get(col1).copied();
                    let p2 = seg.col_pos.get(col2).copied();
                    let p3 = col3.and_then(|c| seg.col_pos.get(c).copied());
                    let mut lb1 = SegBlockCache::default();
                    let mut lb2 = SegBlockCache::default();
                    let mut lb3 = SegBlockCache::default();

                    if let Some(sec_idx) = seg.sec_indexes.get(index_field) {
                        let mut matches = SmallVec::<[u32; 32]>::new();
                        sec_idx.for_each_key(kbuf, |rid| {
                            if !self.tombstones.is_dead(sid, rid) {
                                matches.push(rid);
                            }
                            true
                        });
                        if matches.len() > 1 {
                            matches.sort_unstable();
                        }
                        for rid in matches {
                            let s1 = seg.borrow_col_str_cached(p1, rid, &mut lb1)?;
                            let s2 = seg.borrow_col_str_cached(p2, rid, &mut lb2)?;
                            let s3 = seg.borrow_col_str_cached(p3, rid, &mut lb3)?;
                            if !visit(s1, s2, s3)? {
                                return Ok(());
                            }
                        }
                    } else {
                        let pf = seg.col_pos.get(index_field).copied();
                        let mut lbf = SegBlockCache::default();
                        for rid in 0..seg.meta.row_count {
                            if self.tombstones.is_dead(sid, rid) {
                                continue;
                            }
                            if seg.borrow_col_str_cached(pf, rid, &mut lbf)? == Some(key_str) {
                                let s1 = seg.borrow_col_str_cached(p1, rid, &mut lb1)?;
                                let s2 = seg.borrow_col_str_cached(p2, rid, &mut lb2)?;
                                let s3 = seg.borrow_col_str_cached(p3, rid, &mut lb3)?;
                                if !visit(s1, s2, s3)? {
                                    return Ok(());
                                }
                            }
                        }
                    }
                }
            }
            Ok(())
        })
    }

    pub fn table_segments(&self, table: &str) -> &[Arc<DiskSegment>] {
        self.segments
            .get(table)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    pub fn build_bm25_allow_bitset(
        &self,
        table: &str,
        fk_col: &str,
        bm25: &MmapBm25Index,
        allow_fk: impl Fn(&str) -> bool,
    ) -> Result<Option<Vec<u64>>, Error> {
        let segs = self.table_segments(table);
        let mt_live = self
            .active_memtable_rows(table)
            .map_or(0, MemTable::live_count);
        let seg_live: usize = segs
            .iter()
            .map(|s| {
                (s.meta.row_count as usize)
                    .saturating_sub(self.tombstones.dead_count(s.meta.seg_id) as usize)
            })
            .sum();
        let total_live = seg_live + mt_live;
        if total_live != bm25.doc_count as usize {
            return Ok(None);
        }
        if total_live == 0 {
            return Ok(Some(Vec::new()));
        }

        let mut cursor = 0u32;
        for seg in segs {
            let sid = seg.meta.seg_id;
            let nrows = seg.meta.row_count;
            let dead = self.tombstones.dead_count(sid);
            let live_in_seg = nrows.saturating_sub(dead);
            if live_in_seg == 0 {
                continue;
            }
            let p_id = seg.col_pos.get("id").copied();
            let mut lb = SegBlockCache::default();
            let first_rid = if dead == 0 {
                Some(0)
            } else {
                (0..nrows).find(|&r| !self.tombstones.is_dead(sid, r))
            };
            let last_rid = if dead == 0 {
                Some(nrows - 1)
            } else {
                (0..nrows).rev().find(|&r| !self.tombstones.is_dead(sid, r))
            };
            if let Some(frid) = first_rid {
                let seg_id_str = seg.borrow_col_str_cached(p_id, frid, &mut lb)?;
                if seg_id_str.is_none() || seg_id_str != bm25.doc_id(cursor) {
                    return Ok(None);
                }
            }
            if let Some(lrid) = last_rid {
                let seg_id_str = seg.borrow_col_str_cached(p_id, lrid, &mut lb)?;
                if seg_id_str.is_none() || seg_id_str != bm25.doc_id(cursor + live_in_seg - 1) {
                    return Ok(None);
                }
            }
            cursor += live_in_seg;
        }

        let mut bits = vec![0u64; total_live.div_ceil(64)];
        let mut doc_idx = 0usize;
        for seg in segs {
            let sid = seg.meta.seg_id;
            let nrows = seg.meta.row_count;
            let has_dead = self.tombstones.dead_count(sid) > 0;
            if let Some((pos, seg_dict_bits, sel)) = seg.build_dict_allow_bitset(fk_col, &allow_fk)
            {
                if sel == 0.0 {
                    if !has_dead {
                        doc_idx += nrows as usize;
                    } else {
                        for rid in 0..nrows {
                            if !self.tombstones.is_dead(sid, rid) {
                                doc_idx += 1;
                            }
                        }
                    }
                    continue;
                }
                for rid in 0..nrows {
                    if has_dead && self.tombstones.is_dead(sid, rid) {
                        continue;
                    }
                    if seg.check_dict_bitset(pos, rid, &seg_dict_bits) {
                        bits[doc_idx >> 6] |= 1u64 << (doc_idx & 63);
                    }
                    doc_idx += 1;
                }
            } else {
                let p_fk = seg.col_pos.get(fk_col).copied();
                let mut lb = SegBlockCache::default();
                for rid in 0..nrows {
                    if has_dead && self.tombstones.is_dead(sid, rid) {
                        continue;
                    }
                    if let Some(fk_val) = seg.borrow_col_str_cached(p_fk, rid, &mut lb)?
                        && allow_fk(fk_val)
                    {
                        bits[doc_idx >> 6] |= 1u64 << (doc_idx & 63);
                    }
                    doc_idx += 1;
                }
            }
        }

        if mt_live > 0 {
            let mut ok_align = true;
            self.for_each_memtable_row(table, |_, row| {
                let Some(cid) = row.get("id").and_then(Cell::text) else {
                    return Ok(true);
                };
                if bm25.doc_id(doc_idx as u32) != Some(cid) {
                    ok_align = false;
                    return Ok(false);
                }
                if let Some(fk_val) = row.get(fk_col).and_then(Cell::text)
                    && allow_fk(fk_val)
                {
                    bits[doc_idx >> 6] |= 1u64 << (doc_idx & 63);
                }
                doc_idx += 1;
                Ok(true)
            })?;
            if !ok_align || doc_idx != total_live {
                return Ok(None);
            }
        }

        Ok(Some(bits))
    }

    #[inline]
    pub fn is_segment_row_dead(&self, seg_id: u64, row_id: u32) -> bool {
        self.tombstones.is_dead(seg_id, row_id)
    }

    pub fn for_each_memtable_row(
        &self,
        table: &str,
        mut visit: impl FnMut(usize, &Row) -> Result<bool, Error>,
    ) -> Result<(), Error> {
        if let Some(mt) = self.active_memtable_rows(table) {
            for (idx, row) in mt.rows.iter().enumerate() {
                if !mt.is_dead_mem(idx) && !visit(idx, row)? {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    pub fn get_memtable_row(&self, table: &str, idx: usize) -> Option<&Row> {
        self.memtables.get(table).and_then(|mt| mt.rows.get(idx))
    }

    pub fn segment_matching_rids(&self, seg: &DiskSegment, field: &str, val: &str) -> Vec<u32> {
        let sid = seg.meta.seg_id;
        if let Some(sec) = seg.sec_indexes.get(field) {
            return with_text_index_key(val, |kbuf| {
                let mut out = Vec::new();
                sec.for_each_key(kbuf, |rid| {
                    if !self.tombstones.is_dead(sid, rid) {
                        out.push(rid);
                    }
                    true
                });
                if out.len() > 1 {
                    out.sort_unstable();
                }
                out
            });
        }
        let mut out = Vec::new();
        let pos = seg.col_pos.get(field).copied();
        let mut lb = SegBlockCache::default();
        for rid in 0..seg.meta.row_count {
            if !self.tombstones.is_dead(sid, rid)
                && seg.borrow_col_str_cached(pos, rid, &mut lb).ok().flatten() == Some(val)
            {
                out.push(rid);
            }
        }
        out
    }

    // ========================================================================
    // Out-of-Core Two-Stage Vector Search (SQ8 Mmap Scan -> Exact f32 Rerank)
    // ========================================================================

    #[allow(clippy::too_many_arguments)]
    pub fn search_vectors_out_of_core<F>(
        &self,
        table: &str,
        vec_field: &str,
        doc_id_field: &str,
        query_vec: &[f32],
        top_k: usize,
        unfiltered: bool,
        only_doc_ids: Option<&[&str]>,
        scope_cache_tag: Option<u64>,
        allow_doc: F,
    ) -> Result<Vec<(f32, Row)>, Error>
    where
        F: Fn(&str) -> bool + Sync,
    {
        if top_k == 0 || query_vec.is_empty() {
            return Ok(Vec::new());
        }
        let q_norm = l2_norm_f64(query_vec);
        if q_norm <= 1e-18 || !q_norm.is_finite() {
            return Ok(Vec::new());
        }

        let cache_key = if !self.has_active_savepoint() {
            let tag = if unfiltered {
                Some(0x554e_4649_4c54_4552u64)
            } else {
                scope_cache_tag
            };
            tag.map(|stag| compute_vec_query_hash(table, vec_field, top_k, stag, query_vec))
        } else {
            None
        };
        if let Some(qhash) = cache_key
            && let Some(cached) = self.hot_cache.get_vec_query(self.query_cache_gen(), qhash)
        {
            return Ok(cached.to_vec());
        }

        #[derive(Clone, Copy)]
        struct ExactHit {
            score: f32,
            seg_idx: usize,
            row_id: u32,
        }
        impl PartialEq for ExactHit {
            fn eq(&self, other: &Self) -> bool {
                self.score.total_cmp(&other.score) == Ordering::Equal
                    && self.seg_idx == other.seg_idx
                    && self.row_id == other.row_id
            }
        }
        impl Eq for ExactHit {}
        impl PartialOrd for ExactHit {
            fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
                Some(self.cmp(other))
            }
        }
        impl Ord for ExactHit {
            fn cmp(&self, other: &Self) -> Ordering {
                self.score
                    .total_cmp(&other.score)
                    .then_with(|| other.seg_idx.cmp(&self.seg_idx))
                    .then_with(|| other.row_id.cmp(&self.row_id))
            }
        }

        let empty_segs = Vec::new();
        let segs = self.segments.get(table).unwrap_or(&empty_segs);

        if let Some(doc_ids) = only_doc_ids
            && doc_ids.len() <= 4096
        {
            if doc_ids.is_empty() {
                return Ok(Vec::new());
            }
            let all_segs_have_sec = segs.iter().all(|s| {
                s.vec_col(vec_field).is_none() || s.sec_indexes.contains_key(doc_id_field)
            });
            if all_segs_have_sec {
                let mut exact_heap: BinaryHeap<Reverse<ExactHit>> =
                    BinaryHeap::with_capacity(top_k + 1);
                let mut kbuf = Vec::with_capacity(64);
                for &did in doc_ids {
                    kbuf.clear();
                    kbuf.push(1);
                    kbuf.extend_from_slice(did.as_bytes());
                    for (s_idx, seg) in segs.iter().enumerate() {
                        let Some(vcol) = seg.vec_col(vec_field) else {
                            continue;
                        };
                        if vcol.dim != query_vec.len() {
                            continue;
                        }
                        let Some(sec_idx) = seg.sec_indexes.get(doc_id_field) else {
                            continue;
                        };
                        let sid = seg.meta.seg_id;
                        sec_idx.for_each_key(&kbuf, |rid| {
                            if self.tombstones.is_dead(sid, rid) {
                                return true;
                            }
                            let sim = if let Some(f32_slice) = vcol.f32_slice(rid) {
                                cosine_with_q_norm(query_vec, q_norm, f32_slice) as f32
                            } else if let Cell::Vec(v) = vcol.get_cell(rid) {
                                cosine_with_q_norm(query_vec, q_norm, &v) as f32
                            } else {
                                return true;
                            };
                            let hit = ExactHit {
                                score: sim,
                                seg_idx: s_idx,
                                row_id: rid,
                            };
                            if exact_heap.len() < top_k {
                                exact_heap.push(Reverse(hit));
                            } else if exact_heap.peek().is_some_and(|m| hit > m.0) {
                                exact_heap.pop();
                                exact_heap.push(Reverse(hit));
                            }
                            true
                        });
                    }
                    if let Some(mt) = self.active_memtable_rows(table)
                        && let Some(fmap) = mt.sec.get(doc_id_field)
                        && let Some(idxs) = fmap.get(&kbuf)
                    {
                        for &idx in idxs {
                            if mt.is_dead_mem(idx) {
                                continue;
                            }
                            let Some(Cell::Vec(v)) = mt.rows[idx].get(vec_field) else {
                                continue;
                            };
                            if v.len() != query_vec.len() {
                                continue;
                            }
                            let sim = cosine_with_q_norm(query_vec, q_norm, v) as f32;
                            let hit = ExactHit {
                                score: sim,
                                seg_idx: usize::MAX,
                                row_id: idx as u32,
                            };
                            if exact_heap.len() < top_k {
                                exact_heap.push(Reverse(hit));
                            } else if exact_heap.peek().is_some_and(|m| hit > m.0) {
                                exact_heap.pop();
                                exact_heap.push(Reverse(hit));
                            }
                        }
                    }
                }
                let mut winners: Vec<ExactHit> = exact_heap.into_iter().map(|r| r.0).collect();
                winners.sort_by(|a, b| b.cmp(a));
                let mut out = Vec::with_capacity(winners.len());
                for w in winners {
                    let row = if w.seg_idx == usize::MAX {
                        self.memtables[table].rows[w.row_id as usize].clone()
                    } else {
                        self.materialize_segment_winner(table, &segs[w.seg_idx], w.row_id)?
                    };
                    out.push((w.score, row));
                }
                if let Some(qhash) = cache_key {
                    self.hot_cache.put_vec_query(
                        self.query_cache_gen(),
                        qhash,
                        Arc::from(out.as_slice()),
                    );
                }
                return Ok(out);
            }
        }

        let q_sq8 = quantize_sq8(query_vec);
        let oversample = (top_k.saturating_mul(8)).max(256);

        #[derive(Clone, Copy)]
        struct Cand {
            approx: i64,
            seg_idx: usize,
            row_id: u32,
        }
        impl PartialEq for Cand {
            fn eq(&self, other: &Self) -> bool {
                self.approx == other.approx
                    && self.seg_idx == other.seg_idx
                    && self.row_id == other.row_id
            }
        }
        impl Eq for Cand {}
        impl PartialOrd for Cand {
            fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
                Some(self.cmp(other))
            }
        }
        impl Ord for Cand {
            fn cmp(&self, other: &Self) -> Ordering {
                self.approx
                    .cmp(&other.approx)
                    .then_with(|| other.seg_idx.cmp(&self.seg_idx))
                    .then_with(|| other.row_id.cmp(&self.row_id))
            }
        }

        #[derive(Clone, Copy)]
        enum VecWorkUnit {
            IvfCluster { s_idx: usize, cluster_idx: usize },
            FlatStripe { s_idx: usize, start: u32, end: u32 },
        }

        const STRIPE_ROWS: u32 = 4096;
        let total_seg_rows: usize = segs.iter().map(|s| s.meta.row_count as usize).sum();
        let use_ivf = total_seg_rows >= 32_768;

        let seg_dict_filters: Vec<Option<(usize, Vec<u64>, f32)>> = if !unfiltered {
            segs.iter()
                .map(|seg| seg.build_dict_allow_bitset(doc_id_field, &allow_doc))
                .collect()
        } else {
            Vec::new()
        };

        let mut work_units: Vec<VecWorkUnit> = Vec::new();
        for (s_idx, seg) in segs.iter().enumerate() {
            let Some(vcol) = seg.vec_col(vec_field) else {
                continue;
            };
            if vcol.dim != query_vec.len() {
                continue;
            }
            if !unfiltered
                && let Some(Some((_, _, sel))) = seg_dict_filters.get(s_idx)
                && *sel <= 0.0
            {
                continue;
            }
            if use_ivf && let Some(ref ivf) = vcol.ivf {
                let nprobe = if unfiltered {
                    (ivf.k / 3).clamp(16, 64).min(ivf.k)
                } else if let Some(Some((_, _, sel))) = seg_dict_filters.get(s_idx) {
                    if *sel < 0.15 {
                        (ivf.k * 2 / 3).clamp(32, 160).min(ivf.k)
                    } else {
                        (ivf.k / 2).clamp(24, 96).min(ivf.k)
                    }
                } else {
                    (ivf.k / 2).clamp(24, 96).min(ivf.k)
                };
                for c in ivf.top_centroids(query_vec, q_norm, nprobe) {
                    work_units.push(VecWorkUnit::IvfCluster {
                        s_idx,
                        cluster_idx: c,
                    });
                }
            } else {
                let mut start = 0u32;
                while start < seg.meta.row_count {
                    let end = (start + STRIPE_ROWS).min(seg.meta.row_count);
                    work_units.push(VecWorkUnit::FlatStripe { s_idx, start, end });
                    start = end;
                }
            }
        }

        let eval_unit = |unit: &VecWorkUnit| -> BinaryHeap<Reverse<Cand>> {
            match *unit {
                VecWorkUnit::IvfCluster { s_idx, cluster_idx } => {
                    let seg = &segs[s_idx];
                    let sid = seg.meta.seg_id;
                    let Some(vcol) = seg.vec_col(vec_field) else {
                        return BinaryHeap::new();
                    };
                    let Some(ref ivf) = vcol.ivf else {
                        return BinaryHeap::new();
                    };
                    let dict_flt = if !unfiltered {
                        seg_dict_filters[s_idx].as_ref()
                    } else {
                        None
                    };
                    let (item_start, item_end) = ivf.cluster_bounds(cluster_idx);
                    let mut local_heap: BinaryHeap<Reverse<Cand>> =
                        BinaryHeap::with_capacity(oversample + 1);
                    let mut min_approx = i64::MIN;
                    for item_idx in item_start..item_end {
                        let (rid, sq8) = ivf.item_rid_and_sq8(item_idx);
                        if self.tombstones.is_dead(sid, rid) {
                            continue;
                        }
                        if let Some((pos, bits, _)) = dict_flt
                            && !seg.check_dict_bitset(*pos, rid, bits)
                        {
                            continue;
                        }
                        let dot = (dot_sq8(&q_sq8, sq8) * 1_000_000.0) as i64;
                        if local_heap.len() >= oversample && dot <= min_approx {
                            continue;
                        }
                        if !unfiltered && dict_flt.is_none() {
                            let ok_doc = seg
                                .with_text_field(rid, doc_id_field, |opt| {
                                    opt.is_none_or(&allow_doc)
                                })
                                .unwrap_or(false);
                            if !ok_doc {
                                continue;
                            }
                        }
                        let cand = Cand {
                            approx: dot,
                            seg_idx: s_idx,
                            row_id: rid,
                        };
                        if local_heap.len() < oversample {
                            local_heap.push(Reverse(cand));
                            if local_heap.len() == oversample
                                && let Some(m) = local_heap.peek()
                            {
                                min_approx = m.0.approx;
                            }
                        } else if local_heap.peek().is_some_and(|min_c| cand > min_c.0) {
                            local_heap.pop();
                            local_heap.push(Reverse(cand));
                            if let Some(m) = local_heap.peek() {
                                min_approx = m.0.approx;
                            }
                        }
                    }
                    local_heap
                }
                VecWorkUnit::FlatStripe { s_idx, start, end } => {
                    let seg = &segs[s_idx];
                    let sid = seg.meta.seg_id;
                    let Some(vcol) = seg.vec_col(vec_field) else {
                        return BinaryHeap::new();
                    };
                    if vcol.dim != query_vec.len() {
                        return BinaryHeap::new();
                    }
                    let dict_flt = if !unfiltered {
                        seg_dict_filters[s_idx].as_ref()
                    } else {
                        None
                    };
                    let mut local_heap: BinaryHeap<Reverse<Cand>> =
                        BinaryHeap::with_capacity(oversample + 1);
                    let mut min_approx = i64::MIN;
                    for rid in start..end {
                        if self.tombstones.is_dead(sid, rid) {
                            continue;
                        }
                        if let Some((pos, bits, _)) = dict_flt
                            && !seg.check_dict_bitset(*pos, rid, bits)
                        {
                            continue;
                        }
                        let Some(sq8) = vcol.sq8_slice(rid) else {
                            continue;
                        };
                        let dot = (dot_sq8(&q_sq8, sq8) * 1_000_000.0) as i64;
                        if local_heap.len() >= oversample && dot <= min_approx {
                            continue;
                        }
                        if !unfiltered && dict_flt.is_none() {
                            let ok_doc = seg
                                .with_text_field(rid, doc_id_field, |opt| {
                                    opt.is_none_or(&allow_doc)
                                })
                                .unwrap_or(false);
                            if !ok_doc {
                                continue;
                            }
                        }
                        let cand = Cand {
                            approx: dot,
                            seg_idx: s_idx,
                            row_id: rid,
                        };
                        if local_heap.len() < oversample {
                            local_heap.push(Reverse(cand));
                            if local_heap.len() == oversample
                                && let Some(m) = local_heap.peek()
                            {
                                min_approx = m.0.approx;
                            }
                        } else if local_heap.peek().is_some_and(|min_c| cand > min_c.0) {
                            local_heap.pop();
                            local_heap.push(Reverse(cand));
                            if let Some(m) = local_heap.peek() {
                                min_approx = m.0.approx;
                            }
                        }
                    }
                    local_heap
                }
            }
        };

        #[cfg(feature = "parallel")]
        let stripe_heaps: Vec<BinaryHeap<Reverse<Cand>>> = {
            use rayon::prelude::*;
            work_units.par_iter().map(eval_unit).collect()
        };
        #[cfg(not(feature = "parallel"))]
        let stripe_heaps: Vec<BinaryHeap<Reverse<Cand>>> =
            work_units.iter().map(eval_unit).collect();

        let mut merged_sq8: BinaryHeap<Reverse<Cand>> = BinaryHeap::with_capacity(oversample + 1);
        for h in stripe_heaps {
            for Reverse(c) in h {
                if merged_sq8.len() < oversample {
                    merged_sq8.push(Reverse(c));
                } else if merged_sq8.peek().is_some_and(|min_c| c > min_c.0) {
                    merged_sq8.pop();
                    merged_sq8.push(Reverse(c));
                }
            }
        }

        let mut exact_heap: BinaryHeap<Reverse<ExactHit>> = BinaryHeap::with_capacity(top_k + 1);
        for Reverse(cand) in merged_sq8 {
            let seg = &segs[cand.seg_idx];
            let Some(vcol) = seg.vec_col(vec_field) else {
                continue;
            };
            let sim = if let Some(f32_slice) = vcol.f32_slice(cand.row_id) {
                cosine_with_q_norm(query_vec, q_norm, f32_slice) as f32
            } else if let Cell::Vec(v) = vcol.get_cell(cand.row_id) {
                cosine_with_q_norm(query_vec, q_norm, &v) as f32
            } else {
                continue;
            };
            let hit = ExactHit {
                score: sim,
                seg_idx: cand.seg_idx,
                row_id: cand.row_id,
            };
            if exact_heap.len() < top_k {
                exact_heap.push(Reverse(hit));
            } else if exact_heap.peek().is_some_and(|m| hit > m.0) {
                exact_heap.pop();
                exact_heap.push(Reverse(hit));
            }
        }

        if let Some(mt) = self.active_memtable_rows(table) {
            for (idx, row) in mt.rows.iter().enumerate() {
                if mt.is_dead_mem(idx) {
                    continue;
                }
                if !unfiltered
                    && let Some(doc_id) = row.get(doc_id_field).and_then(Cell::text)
                    && !allow_doc(doc_id)
                {
                    continue;
                }
                let Some(Cell::Vec(v)) = row.get(vec_field) else {
                    continue;
                };
                if v.len() != query_vec.len() {
                    continue;
                }
                let sim = cosine_with_q_norm(query_vec, q_norm, v) as f32;
                let hit = ExactHit {
                    score: sim,
                    seg_idx: usize::MAX,
                    row_id: idx as u32,
                };
                if exact_heap.len() < top_k {
                    exact_heap.push(Reverse(hit));
                } else if exact_heap.peek().is_some_and(|m| hit > m.0) {
                    exact_heap.pop();
                    exact_heap.push(Reverse(hit));
                }
            }
        }

        let mut winners: Vec<ExactHit> = exact_heap.into_iter().map(|r| r.0).collect();
        winners.sort_by(|a, b| b.cmp(a));
        let mut out = Vec::with_capacity(winners.len());
        for w in winners {
            let row = if w.seg_idx == usize::MAX {
                self.memtables[table].rows[w.row_id as usize].clone()
            } else {
                self.materialize_segment_winner(table, &segs[w.seg_idx], w.row_id)?
            };
            out.push((w.score, row));
        }
        if let Some(qhash) = cache_key {
            self.hot_cache
                .put_vec_query(self.query_cache_gen(), qhash, Arc::from(out.as_slice()));
        }
        Ok(out)
    }

    fn materialize_segment_winner(
        &self,
        table: &str,
        seg: &DiskSegment,
        rid: u32,
    ) -> Result<Row, Error> {
        let maybe_id = seg.with_text_field(rid, "id", |opt| opt.map(str::to_string))?;
        if let Some(ref id_str) = maybe_id
            && let Some(cached) = self.hot_cache.get_row(table, id_str)
        {
            return Ok((*cached).clone());
        }
        let row = seg.materialize_row(rid)?;
        if seg.can_cache_full_row
            && let Some(id_str) = maybe_id
        {
            self.hot_cache
                .put_row(table, &id_str, Arc::new(row.clone()));
        }
        Ok(row)
    }

    // ========================================================================
    // Predicate Pushdown, Filtered Queries & Mutations, and Backup / Migration
    // ========================================================================

    pub fn drop_table(&mut self, table: &str) -> Result<(), Error> {
        if self.read_only {
            return Err(Error::runtime("cannot drop table on read-only DiskEngine"));
        }
        self.manifest.tables.remove(table);
        self.memtables.remove(table);
        self.refresh_has_any_overlay();
        self.dirty_overlay.remove(table);
        if let Some(segs) = self.segments.remove(table) {
            for seg in segs {
                self.tombstones.words_by_seg.remove(&seg.meta.seg_id);
                self.tombstones.dead_counts.remove(&seg.meta.seg_id);
                safe_remove_seg_dir(
                    &self.dir,
                    seg.meta.seg_id,
                    self.fence_exclusive_held
                        .load(std::sync::atomic::Ordering::Acquire),
                );
            }
        }
        self.manifest.segments.retain(|m| m.table != table);
        self.manifest.generation += 1;
        self.hot_cache.clear_all();
        if let Ok(mut guard) = self.join_dim_cache.lock() {
            *guard = None;
        }
        self.save_tombstones_and_manifest()?;
        Ok(())
    }

    pub fn query_filter(
        &self,
        table: &str,
        pred: Option<&crate::ast::Pred>,
        limit: Option<usize>,
        project_fields: Option<&[&str]>,
        now_ms: i64,
    ) -> Result<Vec<Row>, Error> {
        if limit == Some(0) {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        let Some(p) = pred else {
            self.scan_projected(table, project_fields, |row| {
                out.push(row.clone());
                if let Some(lim) = limit
                    && out.len() >= lim
                {
                    return Ok(false);
                }
                Ok(true)
            })?;
            return Ok(out);
        };

        // Direct primary-key equality fast path (`id == "<lit>"`): skips `needed_cols` Vec
        // allocations, `extract_index_pushdown`, `seen_ids` HashSet, and extra `Row::clone()`.
        if let crate::ast::Pred::Cmp {
            field,
            op: crate::ast::CmpOp::Eq,
            value: crate::ast::Value::String(id_str),
        } = p
            && field.leaf() == Some("id")
        {
            let maybe_row = match project_fields {
                Some(fs) => self.get_projected_by_id(table, id_str, fs)?,
                None => self.get_by_id(table, id_str)?,
            };
            if let Some(r) = maybe_row {
                out.push(r);
            }
            return Ok(out);
        }

        let needed_cols: Option<Vec<&str>> = project_fields.and_then(|fs| {
            let mut pfields = Vec::new();
            p.walk_fields(&mut pfields);
            if pfields.iter().all(|f| f.leaf().is_some()) {
                let mut cols = Vec::with_capacity(1 + pfields.len() + fs.len());
                cols.push("id");
                for pf in &pfields {
                    if let Some(name) = pf.leaf()
                        && !cols.contains(&name)
                    {
                        cols.push(name);
                    }
                }
                for &f in fs {
                    if !cols.contains(&f) {
                        cols.push(f);
                    }
                }
                Some(cols)
            } else {
                None
            }
        });

        if let Some((idx_field, keys)) = self.extract_index_pushdown(table, p, now_ms) {
            if keys.len() == 1
                && matches!(
                    p,
                    crate::ast::Pred::Cmp {
                        field,
                        op: crate::ast::CmpOp::Eq,
                        ..
                    } if field.leaf() == Some(idx_field.as_str())
                )
                && self.active_memtable(table).is_none()
                && self.segments.get(table).is_none_or(|s| s.len() <= 1)
            {
                if project_fields == Some(&["id", "title"]) {
                    let shape = crate::store::shape_id_title();
                    let mut out = crate::store::take_recycled_id_title_vec()
                        .or_else(crate::store::take_general_rows)
                        .unwrap_or_else(|| {
                            Vec::with_capacity((self.count_table(table) / 2).clamp(64, 65_536))
                        });
                    let mut written = 0usize;
                    self.for_each_by_eq_projected(
                        table,
                        &idx_field,
                        &keys[0],
                        project_fields,
                        |row| {
                            let pair = if row.shape_arc().is_some_and(|s| {
                                Arc::ptr_eq(s, shape) || s.names() == ["id", "title"]
                            }) && let [c0, c1] = row.cells_slice()
                            {
                                Some((c0, c1))
                            } else if row.len() == 2
                                && let Some(c0) = row.get("id")
                                && let Some(c1) = row.get("title")
                            {
                                Some((c0, c1))
                            } else {
                                None
                            };
                            if let Some((id_val, title_val)) = pair {
                                if written < out.len() {
                                    let same = out[written]
                                        .shape_arc()
                                        .is_some_and(|s| Arc::ptr_eq(s, shape))
                                        && match (out[written].cells_slice(), id_val, title_val) {
                                            (
                                                [Cell::SmallText(a0), Cell::SmallText(a1)],
                                                Cell::SmallText(b0),
                                                Cell::SmallText(b1),
                                            ) => a0 == b0 && a1 == b1,
                                            (
                                                [Cell::SmallText(a0), Cell::Text(a1)],
                                                Cell::SmallText(b0),
                                                Cell::Text(b1),
                                            ) => a0 == b0 && Arc::ptr_eq(a1, b1),
                                            (
                                                [Cell::Text(a0), Cell::Text(a1)],
                                                Cell::Text(b0),
                                                Cell::Text(b1),
                                            ) => Arc::ptr_eq(a0, b0) && Arc::ptr_eq(a1, b1),
                                            _ => false,
                                        };
                                    if !same {
                                        out[written].set_pair_with_shape(
                                            shape,
                                            id_val.clone_for_borrow(),
                                            title_val.clone_for_borrow(),
                                        );
                                    }
                                } else {
                                    out.push(Row::from_parts(
                                        Arc::clone(shape),
                                        [id_val.clone_for_borrow(), title_val.clone_for_borrow()],
                                    ));
                                }
                            } else if written < out.len() {
                                out[written] = row.clone();
                            } else {
                                out.push(row.clone());
                            }
                            written += 1;
                            if let Some(lim) = limit
                                && written >= lim
                            {
                                return Ok(false);
                            }
                            Ok(true)
                        },
                    )?;
                    out.truncate(written);
                    return Ok(out);
                } else {
                    self.for_each_by_eq_projected(
                        table,
                        &idx_field,
                        &keys[0],
                        project_fields,
                        |row| {
                            out.push(row.clone());
                            if let Some(lim) = limit
                                && out.len() >= lim
                            {
                                return Ok(false);
                            }
                            Ok(true)
                        },
                    )?;
                }
                return Ok(out);
            }

            // A residual predicate over a secondary index: decide each candidate from the
            // predicate's own columns and decode the output only for rows that pass. Worth
            // it when the output is wider than the predicate (whole rows included);
            // otherwise the cached lookup below already decodes no more than it must.
            let has_residual = !matches!(
                p,
                crate::ast::Pred::Cmp { .. } | crate::ast::Pred::In { .. }
            );
            if has_residual && idx_field != "id" {
                let mut pfields = Vec::new();
                p.walk_fields(&mut pfields);
                let mut pred_cols: Vec<&str> = Vec::with_capacity(pfields.len());
                let mut all_leaf = true;
                for pf in &pfields {
                    match pf.leaf() {
                        Some(name) if !pred_cols.contains(&name) => pred_cols.push(name),
                        Some(_) => {}
                        None => all_leaf = false,
                    }
                }
                let output_is_wider =
                    project_fields.is_none_or(|fs| fs.iter().any(|f| !pred_cols.contains(f)));
                if all_leaf && output_is_wider {
                    let mut seen_seg: FxHashSet<(u64, u32)> = FxHashSet::default();
                    let mut seen_mem: FxHashSet<usize> = FxHashSet::default();
                    for key_cell in &keys {
                        let more = self.index_eq_late(
                            table,
                            &idx_field,
                            key_cell,
                            p,
                            &pred_cols,
                            project_fields,
                            now_ms,
                            &mut seen_seg,
                            &mut seen_mem,
                            |row| {
                                out.push(row);
                                limit.is_none_or(|lim| out.len() < lim)
                            },
                        )?;
                        if !more {
                            break;
                        }
                    }
                    return Ok(out);
                }
            }

            let mut seen_ids: FxHashSet<String> = FxHashSet::default();
            'key_loop: for key_cell in keys {
                let mut stop = false;
                self.for_each_by_eq_projected(
                    table,
                    &idx_field,
                    &key_cell,
                    needed_cols.as_deref(),
                    |row| {
                        if let Some(id) = row.get("id").and_then(Cell::text)
                            && !seen_ids.insert(id.to_string())
                        {
                            return Ok(true);
                        }
                        if crate::eval::eval_pred(p, row, now_ms) {
                            let emitted = match project_fields {
                                None => row.clone(),
                                Some(fs) => {
                                    let mut pr = Row::new();
                                    for &f in fs {
                                        if let Some(c) = row.get(f) {
                                            pr.insert(f.to_string(), c.clone());
                                        }
                                    }
                                    pr
                                }
                            };
                            out.push(emitted);
                            if let Some(lim) = limit
                                && out.len() >= lim
                            {
                                stop = true;
                                return Ok(false);
                            }
                        }
                        Ok(true)
                    },
                )?;
                if stop {
                    break 'key_loop;
                }
            }
            return Ok(out);
        }

        if let (Some(fs), Some(_)) = (project_fields, needed_cols.as_deref()) {
            let mut pfields = Vec::new();
            p.walk_fields(&mut pfields);
            let mut pred_cols: Vec<&str> = Vec::with_capacity(pfields.len());
            for pf in &pfields {
                if let Some(name) = pf.leaf()
                    && !pred_cols.contains(&name)
                {
                    pred_cols.push(name);
                }
            }
            // Rows handed back by a previous result reuse their backing Vec, Shape, and Text Arcs!
            let mut out = if fs == ["id", "title"] {
                crate::store::take_recycled_id_title_vec()
                    .or_else(crate::store::take_general_rows)
                    .unwrap_or_else(|| {
                        Vec::with_capacity((self.count_table(table) / 2).clamp(64, 65_536))
                    })
            } else {
                crate::store::take_general_rows().unwrap_or_else(|| {
                    Vec::with_capacity((self.count_table(table) / 4).clamp(64, 65_536))
                })
            };
            let terms = zone_prunable_terms(p, now_ms);
            let mut written = 0usize;
            if let Some(segs) = self.segments.get(table) {
                'segments_proj: for seg in segs {
                    let sid = seg.meta.seg_id;
                    let n = seg.meta.row_count as usize;
                    let tomb_words = self.tombstones.live_words(sid);
                    for &(f, want) in &terms.text_eqs {
                        match seg.col(f) {
                            None => continue 'segments_proj,
                            Some(MmapCol::Dict(dc)) if dc.find_code(want).is_none() => {
                                continue 'segments_proj;
                            }
                            Some(_) => {}
                        }
                    }
                    for (f, set) in &terms.text_sets {
                        match seg.col(f) {
                            None => continue 'segments_proj,
                            Some(MmapCol::Dict(dc))
                                if !set.allowed_codes(dc).iter().any(|&a| a) =>
                            {
                                continue 'segments_proj;
                            }
                            Some(_) => {}
                        }
                    }
                    let compiled = compile_seg_pred(seg, p, now_ms);
                    let has_slow = compiled.has_slow();
                    let mut slow =
                        SlowRow::new(seg, if has_slow { &pred_cols } else { &[] }, now_ms);
                    let zone_prune = ZonePrune::compile(seg, p, now_ms);
                    let mut proj = seg.prepare_projection(fs);
                    let mut start = 0usize;
                    while start < n {
                        let end = (start + columns::ZONE_BLOCK_ROWS).min(n);
                        let bi = start / columns::ZONE_BLOCK_ROWS;
                        if !zone_prune.skips(bi) {
                            let all_match = !has_slow
                                && (matches!(compiled, SegPred::Const(true)) || zone_prune.all(bi));
                            for idx in start..end {
                                let rid = idx as u32;
                                if let Some(words) = tomb_words
                                    && SegmentTombstones::word_is_dead(words, rid)
                                {
                                    continue;
                                }
                                if !all_match {
                                    let hit = compiled.eval(rid, &mut slow);
                                    if let Some(e) = slow.err.take() {
                                        return Err(e);
                                    }
                                    if !hit {
                                        continue;
                                    }
                                }
                                if written < out.len() {
                                    proj.materialize_into(rid, &mut out[written])?;
                                } else {
                                    out.push(proj.materialize(rid)?);
                                }
                                written += 1;
                                if limit.is_some_and(|lim| written >= lim) {
                                    out.truncate(written);
                                    return Ok(out);
                                }
                            }
                        }
                        start = end;
                    }
                }
            }
            if let Some(mt) = self.memtables.get(table) {
                for (idx, src) in mt.rows.iter().enumerate() {
                    if mt.is_dead_mem(idx) || !crate::eval::eval_pred(p, src, now_ms) {
                        continue;
                    }
                    let pr = Self::project_cached_row(src, fs);
                    if written < out.len() {
                        out[written] = pr;
                    } else {
                        out.push(pr);
                    }
                    written += 1;
                    if limit.is_some_and(|lim| written >= lim) {
                        break;
                    }
                }
            }
            out.truncate(written);
            return Ok(out);
        }

        if project_fields.is_none() {
            // Whole rows wanted: still decide the predicate from its own columns and
            // materialize only the rows that pass.
            let mut pfields = Vec::new();
            p.walk_fields(&mut pfields);
            if pfields.iter().all(|f| f.leaf().is_some()) {
                let mut pred_cols: Vec<&str> = Vec::with_capacity(pfields.len());
                for pf in &pfields {
                    if let Some(name) = pf.leaf()
                        && !pred_cols.contains(&name)
                    {
                        pred_cols.push(name);
                    }
                }
                self.scan_filter_core(table, Some(p), &pred_cols, None, now_ms, |hit| {
                    if let ScanHit::Row(row) = hit {
                        out.push(row);
                    }
                    limit.is_none_or(|lim| out.len() < lim)
                })?;
                return Ok(out);
            }
        }

        self.scan_projected(table, needed_cols.as_deref(), |row| {
            if crate::eval::eval_pred(p, row, now_ms) {
                let emitted = match project_fields {
                    None => row.clone(),
                    Some(fs) => {
                        let mut pr = Row::new();
                        for &f in fs {
                            if let Some(c) = row.get(f) {
                                pr.insert(f.to_string(), c.clone());
                            }
                        }
                        pr
                    }
                };
                out.push(emitted);
                if let Some(lim) = limit
                    && out.len() >= lim
                {
                    return Ok(false);
                }
            }
            Ok(true)
        })?;
        Ok(out)
    }

    pub fn update_where(
        &mut self,
        table: &str,
        pred: Option<&crate::ast::Pred>,
        patch: &[(String, Cell)],
        now_ms: i64,
    ) -> Result<usize, Error> {
        let mut matched = self.query_filter(table, pred, None, None, now_ms)?;
        if matched.is_empty() {
            return Ok(0);
        }
        for row in &mut matched {
            for (k, v) in patch {
                if matches!(v, Cell::Null) {
                    row.remove(k);
                } else {
                    row.insert(k.clone(), v.clone());
                }
            }
        }
        let n = matched.len();
        self.commit_ops(vec![DiskWalOp::UpsertBatch {
            table: table.to_string(),
            rows: matched,
        }])?;
        Ok(n)
    }

    pub fn delete_where(
        &mut self,
        table: &str,
        pred: &crate::ast::Pred,
        now_ms: i64,
    ) -> Result<usize, Error> {
        let matched = self.query_filter(table, Some(pred), None, Some(&["id"]), now_ms)?;
        if matched.is_empty() {
            return Ok(0);
        }
        let ids: Vec<String> = matched
            .into_iter()
            .filter_map(|r| r.get("id").and_then(Cell::text).map(str::to_string))
            .collect();
        let n = ids.len();
        if n > 0 {
            self.commit_ops(vec![DiskWalOp::DeleteIds {
                table: table.to_string(),
                ids,
            }])?;
        }
        Ok(n)
    }

    fn extract_index_pushdown(
        &self,
        table: &str,
        pred: &crate::ast::Pred,
        now_ms: i64,
    ) -> Option<(String, Vec<Cell>)> {
        use crate::ast::{CmpOp, Pred};
        let is_indexed = |fname: &str| -> bool {
            fname == "id"
                || self
                    .manifest
                    .tables
                    .get(table)
                    .is_some_and(|t| t.indexed_fields.iter().any(|f| f == fname))
        };
        match pred {
            Pred::Cmp {
                field,
                op: CmpOp::Eq,
                value,
            } => {
                let fname = field.leaf()?;
                if is_indexed(fname) {
                    let c = crate::eval::value_cell(value, now_ms);
                    if !matches!(c, Cell::Null) {
                        return Some((fname.to_string(), vec![c]));
                    }
                }
                None
            }
            Pred::In { field, values } => {
                let fname = field.leaf()?;
                if is_indexed(fname) {
                    let mut cells = Vec::with_capacity(values.len());
                    for v in values {
                        let c = crate::eval::value_cell(v, now_ms);
                        if !matches!(c, Cell::Null) {
                            cells.push(c);
                        }
                    }
                    return Some((fname.to_string(), cells));
                }
                None
            }
            Pred::And(a, b) => {
                let left = self.extract_index_pushdown(table, a, now_ms);
                let right = self.extract_index_pushdown(table, b, now_ms);
                match (left, right) {
                    (Some((fa, ka)), Some((fb, kb))) => {
                        if fa == "id" {
                            Some((fa, ka))
                        } else if fb == "id" {
                            Some((fb, kb))
                        } else if ka.len() <= kb.len() {
                            Some((fa, ka))
                        } else {
                            Some((fb, kb))
                        }
                    }
                    (Some(x), None) | (None, Some(x)) => Some(x),
                    (None, None) => None,
                }
            }
            _ => None,
        }
    }

    pub fn export_portable_backup_file(&self, dst_file: &Path) -> Result<(), Error> {
        use crate::persist::{ColSnap, IndexSnap, SNAPSHOT_MAGIC};
        if dst_file
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(Error::runtime(
                "path traversal rejected: backup path cannot contain '..'",
            ));
        }
        if dst_file.is_symlink() {
            return Err(Error::runtime("backup symlink policy: symlinks rejected"));
        }
        if let Some(parent) = dst_file.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(io_err)?;
        }

        let mut extra_collections: BTreeMap<String, ColSnap> = BTreeMap::new();
        let mut extra_indexes: BTreeMap<String, IndexSnap> = BTreeMap::new();
        for (tname, schema) in &self.manifest.tables {
            let fields = schema
                .columns
                .iter()
                .map(|c| {
                    let ty = if c.name == "id" {
                        "id"
                    } else {
                        match c.kind {
                            DiskColKind::Int64 => "i64",
                            DiskColKind::Float64 => "f64",
                            DiskColKind::Bool => "bool",
                            DiskColKind::Time64 => "time",
                            DiskColKind::TextZstd | DiskColKind::TextDict => "var",
                            DiskColKind::VecF32Sq8 { .. } => "vec",
                        }
                    };
                    (c.name.clone(), ty.to_string())
                })
                .collect();
            extra_collections.insert(
                tname.clone(),
                ColSnap {
                    name: tname.clone(),
                    append_only: false,
                    fields,
                },
            );
            for idx_field in &schema.indexed_fields {
                extra_indexes.insert(
                    format!("{tname}[{idx_field}]"),
                    IndexSnap {
                        collection: tname.clone(),
                        unique: false,
                        fields: vec![idx_field.clone()],
                        pred_src: None,
                    },
                );
            }
        }

        for (cname, csnap) in &self.manifest.catalog_collections {
            extra_collections.insert(cname.clone(), csnap.clone());
        }

        #[derive(Serialize)]
        struct PortableHeader<'a> {
            r#gen: u64,
            embed_id: &'a str,
            next_id: u64,
            catalog_hash: &'a str,
            log_offset: u64,
            edges: &'a [crate::store::Edge],
            extra_collections: &'a BTreeMap<String, ColSnap>,
            extra_rels: BTreeMap<String, crate::persist::RelSnap>,
            extra_indexes: &'a BTreeMap<String, IndexSnap>,
            extra_filters: BTreeMap<String, String>,
            extra_owned: BTreeMap<String, Vec<(String, String)>>,
            cold_collections: &'a [String],
            #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
            extra_constraints: &'a BTreeMap<String, crate::constraints::NamedConstraint>,
        }

        let tmp = dst_file.with_extension("lin.tmp");
        let res = (|| -> Result<(), Error> {
            let file = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(true)
                .open(&tmp)
                .map_err(io_err)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
            }
            let mut writer = BufWriter::with_capacity(256 * 1024, file);
            writer.write_all(&[0x03]).map_err(io_err)?;
            writer.write_all(&SNAPSHOT_MAGIC).map_err(io_err)?;

            let header = PortableHeader {
                r#gen: self.manifest.generation,
                embed_id: &self.manifest.embed_id,
                next_id: 1,
                catalog_hash: "",
                log_offset: 0,
                edges: &[],
                extra_collections: &extra_collections,
                extra_rels: self.manifest.catalog_rels.clone(),
                extra_indexes: &extra_indexes,
                extra_filters: BTreeMap::new(),
                extra_owned: BTreeMap::new(),
                cold_collections: &[],
                extra_constraints: &self.manifest.constraints,
            };
            let header_bytes = rmp_serde::encode::to_vec_named(&header).map_err(io_err)?;
            writer
                .write_all(&(header_bytes.len() as u32).to_le_bytes())
                .map_err(io_err)?;
            writer.write_all(&header_bytes).map_err(io_err)?;

            let count_pos = 1 + 4 + 4 + (header_bytes.len() as u64);
            writer.write_all(&0u32.to_le_bytes()).map_err(io_err)?;

            let mut chunk_count = 0u32;
            const CHUNK_ROWS: usize = 512;

            let write_chunk =
                |w: &mut BufWriter<File>, tname: &str, batch: &[Row]| -> Result<(), Error> {
                    let data = if batch.is_empty() {
                        Vec::new()
                    } else {
                        let mut col_buf = Vec::new();
                        let raw = if crate::persist::encode_insert_rows_lcol(batch, &mut col_buf) {
                            col_buf
                        } else {
                            rmp_serde::encode::to_vec_named(batch).map_err(io_err)?
                        };
                        #[cfg(feature = "compress-zstd")]
                        {
                            zstd::encode_all(&raw[..], 1).map_err(io_err)?
                        }
                        #[cfg(not(feature = "compress-zstd"))]
                        {
                            raw
                        }
                    };
                    let nb = tname.as_bytes();
                    w.write_all(&(nb.len() as u16).to_le_bytes())
                        .map_err(io_err)?;
                    w.write_all(nb).map_err(io_err)?;
                    w.write_all(&(data.len() as u32).to_le_bytes())
                        .map_err(io_err)?;
                    if !data.is_empty() {
                        w.write_all(&data).map_err(io_err)?;
                    }
                    Ok(())
                };

            for tname in self.manifest.tables.keys() {
                let mut batch = Vec::with_capacity(CHUNK_ROWS);
                let mut emitted_any = false;
                self.scan_projected(tname, None, |row| {
                    batch.push(row.clone());
                    if batch.len() >= CHUNK_ROWS {
                        write_chunk(&mut writer, tname, &batch)?;
                        chunk_count += 1;
                        emitted_any = true;
                        batch.clear();
                    }
                    Ok(true)
                })?;
                if !batch.is_empty() || !emitted_any {
                    write_chunk(&mut writer, tname, &batch)?;
                    chunk_count += 1;
                }
            }

            writer.flush().map_err(io_err)?;
            let mut file = writer.into_inner().map_err(io_err)?;
            file.seek(SeekFrom::Start(count_pos)).map_err(io_err)?;
            file.write_all(&chunk_count.to_le_bytes()).map_err(io_err)?;
            file.flush().map_err(io_err)?;
            let mut full_bytes = Vec::new();
            file.seek(SeekFrom::Start(0)).map_err(io_err)?;
            file.read_to_end(&mut full_bytes).map_err(io_err)?;
            full_bytes.extend_from_slice(b"LCRC");
            let crc = crate::crc::hardware_crc32c(&full_bytes);
            file.write_all(b"LCRC").map_err(io_err)?;
            file.write_all(&crc.to_le_bytes()).map_err(io_err)?;
            file.sync_all().map_err(io_err)?;
            drop(file);
            fs::rename(&tmp, dst_file).map_err(io_err)?;
            if let Some(parent) = dst_file.parent() {
                crate::persist::sync_dir_checked(parent)?;
            }
            Ok(())
        })();
        if res.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        res
    }

    pub fn migrate_from_legacy(
        src_path: &Path,
        dst_dir: &Path,
        rows_per_segment: usize,
        extra_indexed_fields: &BTreeMap<String, Vec<String>>,
    ) -> Result<Self, Error> {
        let snap = if src_path.is_dir() {
            let mut db = crate::exec::Db::open_follower(src_path)?;
            db.store.try_capture_snapshot_at(String::new(), 0)?
        } else {
            crate::persist::read_backup(src_path)?
        };
        Self::from_legacy_snapshot(snap, dst_dir, rows_per_segment, extra_indexed_fields)
    }

    pub fn from_legacy_snapshot(
        snap: crate::persist::Snapshot,
        dst_dir: &Path,
        rows_per_segment: usize,
        extra_indexed_fields: &BTreeMap<String, Vec<String>>,
    ) -> Result<Self, Error> {
        if dst_dir.exists() {
            fs::remove_dir_all(dst_dir).map_err(io_err)?;
        }
        let mut eng = Self::open(dst_dir, false)?;
        eng.manifest.embed_id = snap.embed_id.clone();
        let seg_cap = rows_per_segment.max(1024);

        for (tname, col_snap) in &snap.extra_collections {
            let mut columns = Vec::new();
            for (fname, fty) in &col_snap.fields {
                let kind = match fty.as_str() {
                    "int" | "i64" | "dur" => DiskColKind::Int64,
                    "float" | "f64" => DiskColKind::Float64,
                    "bool" => DiskColKind::Bool,
                    "time" => DiskColKind::Time64,
                    "vec" => DiskColKind::VecF32Sq8 { dim: 0 },
                    _ if tname == "chunks" && fname == "embedding" => {
                        DiskColKind::VecF32Sq8 { dim: 0 }
                    }
                    _ => DiskColKind::TextZstd,
                };
                columns.push(DiskColSchema {
                    name: fname.clone(),
                    kind,
                });
            }
            let mut indexed_fields = extra_indexed_fields.get(tname).cloned().unwrap_or_default();
            for idx in snap.extra_indexes.values() {
                if idx.collection == *tname {
                    for f in &idx.fields {
                        if !indexed_fields.contains(f) {
                            indexed_fields.push(f.clone());
                        }
                    }
                }
            }
            eng.manifest.tables.insert(
                tname.clone(),
                DiskTableSchema {
                    name: tname.clone(),
                    columns,
                    indexed_fields,
                    cluster_by: None,
                },
            );
        }

        for (tname, rows) in snap.collections {
            let inferred = infer_schema_from_rows(&tname, &rows);
            let entry = eng.manifest.tables.entry(tname.clone()).or_insert_with(|| {
                let mut s = inferred.clone();
                if let Some(ixs) = extra_indexed_fields.get(&tname) {
                    s.indexed_fields = ixs.clone();
                }
                s
            });
            for col in inferred.columns {
                if let Some(existing) = entry.columns.iter_mut().find(|c| c.name == col.name) {
                    if matches!(col.kind, DiskColKind::VecF32Sq8 { .. }) {
                        existing.kind = col.kind;
                    }
                } else {
                    entry.columns.push(col);
                }
            }
            if let Some(ixs) = extra_indexed_fields.get(&tname) {
                for ix in ixs {
                    if !entry.indexed_fields.contains(ix) {
                        entry.indexed_fields.push(ix.clone());
                    }
                }
            }
            for chunk in rows.chunks(seg_cap) {
                eng.write_bulk_segment(&tname, chunk)?;
            }
        }
        eng.manifest.generation = snap.r#gen.max(eng.manifest.generation).max(1);
        eng.save_tombstones_and_manifest()?;
        Ok(eng)
    }

    pub fn to_legacy_snapshot(&self) -> Result<crate::persist::Snapshot, Error> {
        let tmp = std::env::temp_dir().join(format!(
            "lin_disk_snap_{}_{}.lin",
            std::process::id(),
            self.manifest.generation
        ));
        self.export_portable_backup_file(&tmp)?;
        let res = crate::persist::read_backup(&tmp);
        let _ = fs::remove_file(&tmp);
        res
    }
}

fn compute_vec_query_hash(
    table: &str,
    vec_field: &str,
    top_k: usize,
    scope_tag: u64,
    query_vec: &[f32],
) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    for &b in table.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    for &b in vec_field.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h ^= top_k as u64;
    h = h.wrapping_mul(0x100000001b3);
    h ^= scope_tag;
    h = h.wrapping_mul(0x100000001b3);
    for &x in query_vec {
        h ^= x.to_bits() as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Thread-safe handle wrapping `DiskEngine` under an `RwLock` for multi-reader concurrency.
#[derive(Clone)]
pub struct SharedDiskEngine {
    inner: Arc<RwLock<DiskEngine>>,
}

impl SharedDiskEngine {
    pub fn new(engine: DiskEngine) -> Self {
        Self {
            inner: Arc::new(RwLock::new(engine)),
        }
    }

    pub fn read(&self) -> Result<std::sync::RwLockReadGuard<'_, DiskEngine>, Error> {
        self.inner
            .read()
            .map_err(|_| Error::runtime("DiskEngine RwLock poisoned"))
    }

    pub fn write(&self) -> Result<std::sync::RwLockWriteGuard<'_, DiskEngine>, Error> {
        self.inner
            .write()
            .map_err(|_| Error::runtime("DiskEngine RwLock poisoned"))
    }
}

/// Stable sort by the cluster key, rows without a value last (same order as
/// [`DiskEngine::compact_table_clustered`]).
pub(crate) fn sort_rows_by_cluster_key(rows: &mut [Row], key: &str) {
    rows.sort_by(|a, b| cmp_cluster_key(a, b, key));
}

fn cmp_cluster_key(a: &Row, b: &Row, key: &str) -> std::cmp::Ordering {
    let present = |r: &Row| r.get(key).filter(|c| !matches!(c, Cell::Null)).is_some();
    match (a.get(key), b.get(key)) {
        (Some(ka), Some(kb)) if present(a) && present(b) => crate::eval::cmp_sort(ka, kb),
        _ => present(b).cmp(&present(a)),
    }
}

/// Positions of `rows` in cluster-key order (same order as [`sort_rows_by_cluster_key`]),
/// leaving the rows themselves untouched.
pub(crate) fn cluster_key_order(rows: &[Row], key: &str) -> Vec<u32> {
    let mut order: Vec<u32> = (0..rows.len() as u32).collect();
    order.sort_by(|&a, &b| cmp_cluster_key(&rows[a as usize], &rows[b as usize], key));
    order
}

/// Column kinds of a batch: the first non-null cell of each column decides.
pub(crate) fn infer_schema_from_batch(
    table: &str,
    batch: &crate::batch::RecordBatch,
) -> DiskTableSchema {
    let mut cols: BTreeMap<String, DiskColKind> = BTreeMap::new();
    for (name, col) in batch.names.iter().zip(&batch.cols) {
        let kind = col.iter().find_map(|v| match &v {
            Cell::Null => None,
            Cell::Int(_) => Some(DiskColKind::Int64),
            Cell::Float(_) => Some(DiskColKind::Float64),
            Cell::Bool(_) => Some(DiskColKind::Bool),
            Cell::Time(_) => Some(DiskColKind::Time64),
            Cell::Text(_) | Cell::SmallText(_) => Some(DiskColKind::TextZstd),
            Cell::Vec(vec) => Some(DiskColKind::VecF32Sq8 {
                dim: vec.len() as u32,
            }),
        });
        let kind = match kind {
            Some(DiskColKind::Int64) if col.iter().any(|v| matches!(v, Cell::Float(_))) => {
                Some(DiskColKind::Float64)
            }
            other => other,
        };
        if let Some(kind) = kind {
            cols.entry(name.clone()).or_insert(kind);
        }
    }
    DiskTableSchema {
        name: table.to_string(),
        columns: cols
            .into_iter()
            .map(|(name, kind)| DiskColSchema { name, kind })
            .collect(),
        indexed_fields: Vec::new(),
        cluster_by: None,
    }
}

pub(crate) fn infer_schema_from_rows(table: &str, rows: &[Row]) -> DiskTableSchema {
    let mut cols: BTreeMap<String, DiskColKind> = BTreeMap::new();
    for r in rows {
        for (k, v) in r {
            if let Some(kind) = cols.get_mut(k) {
                // Integers first, fractions later: the column is a float column.
                if *kind == DiskColKind::Int64 && matches!(v, Cell::Float(_)) {
                    *kind = DiskColKind::Float64;
                }
                continue;
            }
            let kind = match v {
                Cell::Null => continue,
                Cell::Int(_) => DiskColKind::Int64,
                Cell::Float(_) => DiskColKind::Float64,
                Cell::Bool(_) => DiskColKind::Bool,
                Cell::Time(_) => DiskColKind::Time64,
                Cell::Text(_) | Cell::SmallText(_) => DiskColKind::TextZstd,
                Cell::Vec(vec) => DiskColKind::VecF32Sq8 {
                    dim: vec.len() as u32,
                },
            };
            cols.insert(k.clone(), kind);
        }
    }
    DiskTableSchema {
        name: table.to_string(),
        columns: cols
            .into_iter()
            .map(|(name, kind)| DiskColSchema { name, kind })
            .collect(),
        indexed_fields: Vec::new(),
        cluster_by: None,
    }
}
