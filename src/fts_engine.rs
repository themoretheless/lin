//! FTS Engine v3 (`LFTS`):
//! - Field-weighted **BM25F** + **Block-Max WAND** (`128`-doc blocks, skip-pointers, zero row re-reads);
//! - Delta-compressed **positional postings** for exact phrase (`"..."`) & proximity (`NEAR/k`) queries;
//! - `O(log V)` sorted lexicon prefix expansion + 24-bit character **Trigram Index** for substring/fuzzy pruning;
//! - Contextual UTF-8 **snippet highlighter**;
//! - Zero-copy **Cold `mmap` FTS v3 Segments** (`fts/<col>.seg` + redundant `fts/<col>.seg.bak`) with
//!   **per-block `CRC32C` + `XXH32` verification, live query-time block failover, and `scrub_and_heal`**.

use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use memmap2::Mmap;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

use crate::error::Error;
use crate::fts::{FTS_DIR, TokenizerConfig, for_each_word, inspect_tokens, lowercased};
use crate::persist::{WAL_XXH_SEED, io_err, write_through_tmp, xxh32_avalanche};
use crate::store::row::OwnedFieldSlot;
use crate::store::{Cell, Row};

/// Magic bytes for Cold `mmap` FTS v3 segments (`fts/<col>.seg` & `fts/<col>.seg.bak`).
pub const FTS_SEG_MAGIC: [u8; 4] = *b"LFTS";
pub const FTS_SEG_VERSION: u8 = 3;
/// Posting block granularity for Block-Max WAND upper bounds and per-block `CRC32C` checksums.
pub const WAND_BLOCK_SIZE: usize = 128;

// ============================================================================
// BM25F Configuration & Result Types
// ============================================================================

/// Parameters for multi-field `BM25F` ranking (`search_bm25f_wand`, `search_phrase`, `search_proximity`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Bm25fConfig {
    /// Term saturation parameter (`k1`, typically `1.2`).
    pub k1: f32,
    /// Document length normalization (`b`, typically `0.75`).
    pub b: f32,
    /// Optional explicit per-field boost weights `(field_name, boost)`.
    /// Defaults: `"title" => 3.0`, `"snippet" => 1.5`, `"body" => 1.0`, others `1.0`.
    pub field_boosts: Vec<(String, f32)>,
}

impl Default for Bm25fConfig {
    fn default() -> Self {
        Self {
            k1: 1.2,
            b: 0.75,
            field_boosts: vec![
                ("title".to_string(), 3.0),
                ("snippet".to_string(), 1.5),
                ("body".to_string(), 1.0),
            ],
        }
    }
}

impl Bm25fConfig {
    #[inline]
    pub fn boost_for(&self, field: &str) -> f32 {
        for (name, w) in &self.field_boosts {
            if name == field {
                return (*w).max(0.0);
            }
        }
        match field {
            "title" => 3.0,
            "snippet" => 1.5,
            _ => 1.0,
        }
    }
}

/// Ranked FTS v3 hit `(doc_id, score)`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct FtsScoredHit {
    pub doc_id: u32,
    pub score: f32,
}

#[derive(Clone, Copy, PartialEq)]
struct MinHeapHit {
    score: f32,
    doc_id: u32,
}

impl Eq for MinHeapHit {}

impl PartialOrd for MinHeapHit {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for MinHeapHit {
    /// BinaryHeap is a max-heap; invert comparison so `.peek()` yields the *worst* retained top-`k` hit
    /// (lowest `score`, tie-broken by largest `doc_id`).
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .score
            .total_cmp(&self.score)
            .then_with(|| self.doc_id.cmp(&other.doc_id))
    }
}

#[inline]
fn push_top_k(heap: &mut BinaryHeap<MinHeapHit>, k: usize, doc_id: u32, score: f32) -> f32 {
    if score <= 0.0 || k == 0 {
        return heap.peek().map_or(0.0, |h| h.score);
    }
    let cand = MinHeapHit { score, doc_id };
    if heap.len() < k {
        heap.push(cand);
    } else if let Some(mut worst) = heap.peek_mut() {
        // Better if strictly higher score, or equal score with smaller doc_id
        if score > worst.score || (score == worst.score && doc_id < worst.doc_id) {
            *worst = cand;
        }
    }
    if heap.len() == k {
        heap.peek().map_or(0.0, |h| h.score)
    } else {
        0.0
    }
}

fn drain_sorted_hits(heap: BinaryHeap<MinHeapHit>) -> Vec<FtsScoredHit> {
    let mut out: Vec<FtsScoredHit> = heap
        .into_iter()
        .map(|h| FtsScoredHit {
            doc_id: h.doc_id,
            score: h.score,
        })
        .collect();
    out.sort_unstable_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.doc_id.cmp(&b.doc_id))
    });
    out
}

// ============================================================================
// Varint Helpers for Compact Positional & Cold `mmap` Block Encoding
// ============================================================================

#[inline]
fn put_uvarint(buf: &mut Vec<u8>, mut v: u32) {
    while v >= 0x80 {
        buf.push(((v as u8) & 0x7F) | 0x80);
        v >>= 7;
    }
    buf.push(v as u8);
}

#[inline]
fn get_uvarint(bytes: &[u8], pos: &mut usize) -> Result<u32, Error> {
    let mut out = 0u32;
    let mut shift = 0u32;
    for _ in 0..5 {
        if *pos >= bytes.len() {
            return Err(io_err("unexpected eof in fts varint"));
        }
        let b = bytes[*pos];
        *pos += 1;
        out |= ((b & 0x7F) as u32) << shift;
        if (b & 0x80) == 0 {
            return Ok(out);
        }
        shift += 7;
    }
    Err(io_err("overflow in fts varint"))
}

// ============================================================================
// In-Memory Positional + Block-Max WAND + Trigram FTS Engine (`FtsEngineV3`)
// ============================================================================

/// One occurrence of a term inside a document: `(field_ord, token_position_in_field)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct TermPos {
    pub field_ord: u8,
    pub pos: u32,
}

#[derive(Debug, Clone)]
pub struct DocPostingV3 {
    pub doc_id: u32,
    /// Bitmask of matched fields (`1 << field_ord` for `field_ord < 8`).
    pub field_mask: u8,
    /// Per-field term frequencies `[(field_ord, tf)]`.
    pub field_tfs: SmallVec<[(u8, u16); 2]>,
    /// Precomputed normalized BM25F impact factor under the default `Bm25fConfig` (`(0.0..1.0]`).
    pub default_norm_impact: f32,
    /// Sorted `(field_ord, pos)` occurrences inside `doc_id`.
    pub positions: SmallVec<[TermPos; 2]>,
}

#[derive(Debug, Clone)]
pub struct WandBlockV3 {
    pub last_doc: u32,
    /// Maximum `default_norm_impact` across all docs in this 128-doc block.
    pub max_default_impact: f32,
    /// Maximum raw total `tf` across all docs in this block (used when custom boosts override defaults).
    pub max_raw_tf: u32,
    /// Minimum weighted document length inside this block.
    pub min_doc_len: f32,
    pub entries: Vec<DocPostingV3>,
}

#[derive(Debug, Clone)]
pub struct TermPostingsV3 {
    pub doc_freq: u32,
    pub global_max_default_impact: f32,
    pub blocks: Vec<WandBlockV3>,
}

/// 24-bit character/byte 3-gram inverted map over the sorted vocabulary (`sorted_terms`).
#[derive(Debug, Clone, Default)]
pub struct TrigramIndex {
    map: FxHashMap<u32, Vec<u32>>,
}

impl TrigramIndex {
    pub fn build(sorted_terms: &[Arc<str>]) -> Self {
        let mut map: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
        for (term_id, term) in sorted_terms.iter().enumerate() {
            let tid = term_id as u32;
            for_each_trigram(term, |tri| {
                let list = map.entry(tri).or_default();
                if list.last() != Some(&tid) {
                    list.push(tid);
                }
            });
        }
        Self { map }
    }

    /// Return sorted vocabulary `term_id`s whose terms contain all 3-grams of `needle`
    /// AND pass exact `.contains(needle)` verification.
    pub fn matching_term_ids(&self, sorted_terms: &[Arc<str>], needle: &str) -> Vec<u32> {
        let mut scratch = String::new();
        let low = lowercased(needle, &mut scratch);
        if low.is_empty() {
            return Vec::new();
        }
        let mut tris: SmallVec<[u32; 16]> = SmallVec::new();
        for_each_trigram(low, |t| tris.push(t));
        tris.sort_unstable();
        tris.dedup();

        if tris.is_empty() {
            // Short `< 3` byte substring: scan sorted vocabulary directly
            return sorted_terms
                .iter()
                .enumerate()
                .filter_map(|(i, t)| t.contains(low).then_some(i as u32))
                .collect();
        }

        let mut lists: SmallVec<[&[u32]; 16]> = SmallVec::with_capacity(tris.len());
        for tri in tris {
            let Some(list) = self.map.get(&tri) else {
                return Vec::new();
            };
            lists.push(list.as_slice());
        }
        lists.sort_unstable_by_key(|s| s.len());
        let mut cand = lists[0].to_vec();
        for other in &lists[1..] {
            cand.retain(|id| other.binary_search(id).is_ok());
            if cand.is_empty() {
                return Vec::new();
            }
        }
        cand.retain(|&id| sorted_terms[id as usize].contains(low));
        cand
    }
}

#[inline]
fn for_each_trigram(s: &str, mut f: impl FnMut(u32)) {
    let bytes = s.as_bytes();
    if bytes.len() < 3 {
        return;
    }
    for w in bytes.windows(3) {
        let tri = ((w[0] as u32) << 16) | ((w[1] as u32) << 8) | (w[2] as u32);
        f(tri);
    }
}

/// High-performance immutable/cow FTS v3 engine built over a collection's indexed text fields.
#[derive(Debug, Clone)]
pub struct FtsEngineV3 {
    pub fields: Vec<String>,
    pub num_docs: u32,
    pub live_docs: u32,
    /// Per-document per-field token counts (`doc_field_lens[doc_id][field_ord]`).
    pub doc_field_lens: Vec<SmallVec<[u16; 4]>>,
    /// Average token length per field across `live_docs`.
    pub avg_field_lens: SmallVec<[f32; 4]>,
    /// Weighted document length under `Bm25fConfig::default()` (`avg_weighted_dl` normalized).
    pub avg_default_weighted_dl: f32,
    /// Lexicographically sorted unique vocabulary terms (`O(log V)` prefix range lookups!).
    pub sorted_terms: Vec<Arc<str>>,
    /// Parallel postings aligned 1:1 with `sorted_terms` (`term_postings[term_id]`).
    pub term_postings: Vec<TermPostingsV3>,
    /// Fast exact lookup `term -> term_id`.
    pub term_lookup: FxHashMap<Arc<str>, u32>,
    /// 3-gram index over `sorted_terms` for instant substring & fuzzy candidate pruning.
    pub trigrams: TrigramIndex,
}

impl FtsEngineV3 {
    /// Build a complete positional + Block-Max WAND + Trigram `FtsEngineV3` over `rows`.
    pub fn build(rows: &[Row], fields: &[String]) -> Self {
        let mut actual_fields = fields.to_vec();
        if !actual_fields.iter().any(|f| f == "snippet") {
            actual_fields.push("snippet".to_string());
        }
        Self::build_clean(rows, actual_fields)
    }

    fn build_clean(rows: &[Row], actual_fields: Vec<String>) -> Self {
        let nfields = actual_fields.len();
        let mut slots: SmallVec<[OwnedFieldSlot; 4]> = actual_fields
            .iter()
            .map(|f| OwnedFieldSlot::new(f.as_str()))
            .collect();

        let default_cfg = Bm25fConfig::default();
        let default_boosts: SmallVec<[f32; 4]> = actual_fields
            .iter()
            .map(|f| default_cfg.boost_for(f))
            .collect();

        let num_docs = rows.len() as u32;
        let mut doc_field_lens: Vec<SmallVec<[u16; 4]>> = Vec::with_capacity(rows.len());
        let mut doc_weighted_dl: Vec<f32> = Vec::with_capacity(rows.len());
        let mut field_totals = vec![0u64; nfields];
        let mut total_weighted_dl = 0.0f64;
        let mut live_docs = 0u32;

        let mut raw_map: FxHashMap<Arc<str>, Vec<DocPostingV3>> = FxHashMap::default();
        let mut scratch = String::new();

        for (row_idx, row) in rows.iter().enumerate() {
            let doc_id = row_idx as u32;
            let mut lens: SmallVec<[u16; 4]> = smallvec::smallvec![0u16; nfields];
            let mut w_dl = 0.0f32;
            let mut any_text = false;

            for (f_ord, slot) in slots.iter_mut().enumerate() {
                if let Some(text) = slot.get(row).and_then(Cell::text)
                    && !text.is_empty()
                {
                    any_text = true;
                    let lowered = lowercased(text, &mut scratch);
                    let mut tok_pos = 0u32;
                    let f_ord_u8 = f_ord.min(255) as u8;
                    for_each_word(lowered, |tok| {
                        let list = match raw_map.get_mut(tok) {
                            Some(l) => l,
                            None => raw_map.entry(Arc::from(tok)).or_default(),
                        };
                        if let Some(last) = list.last_mut().filter(|e| e.doc_id == doc_id) {
                            if f_ord < 8 {
                                last.field_mask |= 1u8 << f_ord;
                            }
                            if let Some(pair) =
                                last.field_tfs.iter_mut().find(|(fo, _)| *fo == f_ord_u8)
                            {
                                pair.1 = pair.1.saturating_add(1);
                            } else {
                                last.field_tfs.push((f_ord_u8, 1));
                            }
                            last.positions.push(TermPos {
                                field_ord: f_ord_u8,
                                pos: tok_pos,
                            });
                        } else {
                            let mask = if f_ord < 8 { 1u8 << f_ord } else { 0 };
                            list.push(DocPostingV3 {
                                doc_id,
                                field_mask: mask,
                                field_tfs: smallvec::smallvec![(f_ord_u8, 1)],
                                default_norm_impact: 0.0,
                                positions: smallvec::smallvec![TermPos {
                                    field_ord: f_ord_u8,
                                    pos: tok_pos,
                                }],
                            });
                        }
                        tok_pos = tok_pos.saturating_add(1);
                    });
                    lens[f_ord] = tok_pos.min(u16::MAX as u32) as u16;
                    field_totals[f_ord] += tok_pos as u64;
                    w_dl += (tok_pos as f32) * default_boosts[f_ord];
                }
            }
            if any_text {
                live_docs += 1;
                total_weighted_dl += w_dl as f64;
            }
            doc_field_lens.push(lens);
            doc_weighted_dl.push(w_dl);
        }

        let denom_docs = live_docs.max(1) as f32;
        let avg_field_lens: SmallVec<[f32; 4]> = field_totals
            .iter()
            .map(|&tot| (tot as f32 / denom_docs).max(1.0))
            .collect();
        let avg_default_weighted_dl = ((total_weighted_dl / (denom_docs as f64)) as f32).max(1.0);

        let mut pairs: Vec<(Arc<str>, Vec<DocPostingV3>)> = raw_map.into_iter().collect();
        pairs.sort_unstable_by(|a, b| a.0.cmp(&b.0));

        let mut sorted_terms = Vec::with_capacity(pairs.len());
        let mut term_postings = Vec::with_capacity(pairs.len());
        let mut term_lookup = FxHashMap::with_capacity_and_hasher(pairs.len(), Default::default());

        let k1 = default_cfg.k1;
        let b = default_cfg.b;

        for (tid, (term, mut docs)) in pairs.into_iter().enumerate() {
            let doc_freq = docs.len() as u32;
            let mut global_max_impact = 0.0f32;

            for d in &mut docs {
                let mut weighted_tf = 0.0f32;
                for &(fo, tf) in &d.field_tfs {
                    let boost = default_boosts.get(fo as usize).copied().unwrap_or(1.0);
                    weighted_tf += (tf as f32) * boost;
                }
                let w_dl = doc_weighted_dl[d.doc_id as usize];
                let norm = k1 * (1.0 - b + b * (w_dl / avg_default_weighted_dl));
                let impact = if weighted_tf > 0.0 {
                    (weighted_tf * (k1 + 1.0)) / (weighted_tf + norm)
                } else {
                    0.0
                };
                d.default_norm_impact = impact;
                if impact > global_max_impact {
                    global_max_impact = impact;
                }
            }

            let mut blocks = Vec::with_capacity(docs.len().div_ceil(WAND_BLOCK_SIZE));
            for chunk in docs.chunks(WAND_BLOCK_SIZE) {
                let last_doc = chunk.last().unwrap().doc_id;
                let mut max_imp = 0.0f32;
                let mut max_raw_tf = 0u32;
                let mut min_dl = f32::MAX;
                for d in chunk {
                    if d.default_norm_impact > max_imp {
                        max_imp = d.default_norm_impact;
                    }
                    let raw_tf: u32 = d.field_tfs.iter().map(|&(_, c)| c as u32).sum();
                    if raw_tf > max_raw_tf {
                        max_raw_tf = raw_tf;
                    }
                    let dl: f32 = doc_field_lens[d.doc_id as usize]
                        .iter()
                        .map(|&x| x as f32)
                        .sum();
                    if dl < min_dl {
                        min_dl = dl;
                    }
                }
                blocks.push(WandBlockV3 {
                    last_doc,
                    max_default_impact: max_imp,
                    max_raw_tf,
                    min_doc_len: if min_dl == f32::MAX { 0.0 } else { min_dl },
                    entries: chunk.to_vec(),
                });
            }

            term_lookup.insert(Arc::clone(&term), tid as u32);
            sorted_terms.push(term);
            term_postings.push(TermPostingsV3 {
                doc_freq,
                global_max_default_impact: global_max_impact,
                blocks,
            });
        }

        let trigrams = TrigramIndex::build(&sorted_terms);

        Self {
            fields: actual_fields,
            num_docs,
            live_docs,
            doc_field_lens,
            avg_field_lens,
            avg_default_weighted_dl,
            sorted_terms,
            term_postings,
            term_lookup,
            trigrams,
        }
    }

    /// Standard Robertson-Walker non-negative BM25 IDF: `ln(1 + (N - df + 0.5) / (df + 0.5))`.
    #[inline]
    pub fn idf(&self, doc_freq: u32) -> f32 {
        let n = self.live_docs.max(1) as f32;
        let df = (doc_freq as f32).min(n);
        (1.0 + (n - df + 0.5) / (df + 0.5)).ln()
    }

    /// `O(log V + M)` prefix expansion over the sorted lexicon!
    pub fn expand_prefix_term_ids(&self, prefix: &str, max_terms: usize) -> Vec<u32> {
        if prefix.is_empty() || max_terms == 0 {
            return Vec::new();
        }
        let start = self.sorted_terms.partition_point(|t| t.as_ref() < prefix);
        let mut out = Vec::new();
        for (idx, term) in self.sorted_terms[start..].iter().enumerate() {
            if !term.starts_with(prefix) {
                break;
            }
            out.push((start + idx) as u32);
            if out.len() >= max_terms {
                break;
            }
        }
        out
    }

    /// Expand substring query (`~ "substr"`) into matching `term_id`s via the 24-bit 3-gram index.
    pub fn expand_substring_term_ids(&self, needle: &str) -> Vec<u32> {
        self.trigrams.matching_term_ids(&self.sorted_terms, needle)
    }

    #[inline]
    fn is_default_cfg(&self, cfg: &Bm25fConfig) -> bool {
        (cfg.k1 - 1.2).abs() < 1e-6
            && (cfg.b - 0.75).abs() < 1e-6
            && self.fields.iter().all(|fname| {
                let default_w = match fname.as_str() {
                    "title" => 3.0,
                    "snippet" => 1.5,
                    _ => 1.0,
                };
                (cfg.boost_for(fname) - default_w).abs() < 1e-6
            })
    }

    #[inline]
    fn score_posting_custom(&self, p: &DocPostingV3, cfg: &Bm25fConfig, boosts: &[f32]) -> f32 {
        let mut weighted_tf = 0.0f32;
        for &(fo, tf) in &p.field_tfs {
            let w = boosts.get(fo as usize).copied().unwrap_or(1.0);
            weighted_tf += (tf as f32) * w;
        }
        if weighted_tf <= 0.0 {
            return 0.0;
        }
        let lens = &self.doc_field_lens[p.doc_id as usize];
        let mut w_dl = 0.0f32;
        let mut avg_w_dl = 0.0f32;
        for (i, &len) in lens.iter().enumerate() {
            let w = boosts.get(i).copied().unwrap_or(1.0);
            w_dl += (len as f32) * w;
            avg_w_dl += self.avg_field_lens.get(i).copied().unwrap_or(1.0) * w;
        }
        let avg_w_dl = avg_w_dl.max(1.0);
        let norm = cfg.k1 * (1.0 - cfg.b + cfg.b * (w_dl / avg_w_dl));
        (weighted_tf * (cfg.k1 + 1.0)) / (weighted_tf + norm)
    }

    /// Execute **Block-Max WAND** `BM25F` top-`k` ranking directly over compressed 128-doc blocks
    /// without reading or scanning any `Row` payloads!
    /// Supports exact tokens and `prefix*` wildcards.
    pub fn search_bm25f_wand(&self, query: &str, cfg: &Bm25fConfig, k: usize) -> Vec<FtsScoredHit> {
        if k == 0 || self.sorted_terms.is_empty() {
            return Vec::new();
        }
        let mut scratch = String::new();
        let lowered = lowercased(query, &mut scratch);
        let mut term_weights: FxHashMap<u32, f32> = FxHashMap::default();

        for_each_word(lowered, |tok| {
            if let Some(prefix) = tok.strip_suffix('*') {
                for tid in self.expand_prefix_term_ids(prefix, 64) {
                    // Slight discount for wildcard-expanded terms relative to exact head token
                    let entry = term_weights.entry(tid).or_insert(0.0);
                    *entry = (*entry).max(if self.sorted_terms[tid as usize].as_ref() == prefix {
                        1.0
                    } else {
                        0.85
                    });
                }
            } else if let Some(&tid) = self.term_lookup.get(tok) {
                *term_weights.entry(tid).or_insert(0.0) += 1.0;
            }
        });

        if term_weights.is_empty() {
            return Vec::new();
        }

        let use_default_fast = self.is_default_cfg(cfg);
        let custom_boosts: SmallVec<[f32; 4]> =
            self.fields.iter().map(|f| cfg.boost_for(f)).collect();
        let max_boost = custom_boosts.iter().copied().fold(1.0f32, f32::max);

        struct WandCursor<'a> {
            postings: &'a TermPostingsV3,
            idf_weight: f32,
            global_upper: f32,
            block_idx: usize,
            entry_idx: usize,
            cur_doc: u32,
        }

        impl<'a> WandCursor<'a> {
            #[inline]
            fn advance_to(&mut self, target_doc: u32) {
                while self.block_idx < self.postings.blocks.len()
                    && self.postings.blocks[self.block_idx].last_doc < target_doc
                {
                    self.block_idx += 1;
                    self.entry_idx = 0;
                }
                if self.block_idx >= self.postings.blocks.len() {
                    self.cur_doc = u32::MAX;
                    return;
                }
                let entries = &self.postings.blocks[self.block_idx].entries;
                let sub = &entries[self.entry_idx..];
                let rel = sub.partition_point(|e| e.doc_id < target_doc);
                self.entry_idx += rel;
                if self.entry_idx >= entries.len() {
                    self.block_idx += 1;
                    self.entry_idx = 0;
                    self.cur_doc = self
                        .postings
                        .blocks
                        .get(self.block_idx)
                        .map_or(u32::MAX, |b| b.entries[0].doc_id);
                } else {
                    self.cur_doc = entries[self.entry_idx].doc_id;
                }
            }

            #[inline]
            fn step_next(&mut self) {
                if self.block_idx >= self.postings.blocks.len() {
                    self.cur_doc = u32::MAX;
                    return;
                }
                self.entry_idx += 1;
                let entries = &self.postings.blocks[self.block_idx].entries;
                if self.entry_idx >= entries.len() {
                    self.block_idx += 1;
                    self.entry_idx = 0;
                    self.cur_doc = self
                        .postings
                        .blocks
                        .get(self.block_idx)
                        .map_or(u32::MAX, |b| b.entries[0].doc_id);
                } else {
                    self.cur_doc = entries[self.entry_idx].doc_id;
                }
            }

            #[inline]
            fn block_upper(&self, use_default: bool, k1: f32, max_boost: f32) -> f32 {
                let b = &self.postings.blocks[self.block_idx];
                if use_default {
                    self.idf_weight * b.max_default_impact
                } else {
                    let max_wtf = (b.max_raw_tf as f32) * max_boost;
                    let imp = (max_wtf * (k1 + 1.0)) / (max_wtf + 1e-6);
                    self.idf_weight * imp
                }
            }
        }

        let mut cursors: Vec<WandCursor<'_>> = Vec::with_capacity(term_weights.len());
        for (tid, q_weight) in term_weights {
            let tp = &self.term_postings[tid as usize];
            if tp.blocks.is_empty() {
                continue;
            }
            let idf_w = self.idf(tp.doc_freq) * q_weight;
            let global_upper = if use_default_fast {
                idf_w * tp.global_max_default_impact
            } else {
                idf_w * (cfg.k1 + 1.0)
            };
            cursors.push(WandCursor {
                postings: tp,
                idf_weight: idf_w,
                global_upper,
                block_idx: 0,
                entry_idx: 0,
                cur_doc: tp.blocks[0].entries[0].doc_id,
            });
        }

        if cursors.is_empty() {
            return Vec::new();
        }

        let mut heap: BinaryHeap<MinHeapHit> = BinaryHeap::with_capacity(k + 1);
        let mut threshold = 0.0f32;

        // Fast single-cursor specialization: skip entire 128-doc blocks whose `block_upper < threshold`!
        if cursors.len() == 1 {
            let c = &mut cursors[0];
            for block in &c.postings.blocks {
                let b_up = if use_default_fast {
                    c.idf_weight * block.max_default_impact
                } else {
                    c.global_upper
                };
                if heap.len() == k && b_up < threshold {
                    continue;
                }
                for entry in &block.entries {
                    let s = if use_default_fast {
                        c.idf_weight * entry.default_norm_impact
                    } else {
                        c.idf_weight * self.score_posting_custom(entry, cfg, &custom_boosts)
                    };
                    threshold = push_top_k(&mut heap, k, entry.doc_id, s);
                }
            }
            return drain_sorted_hits(heap);
        }

        // General multi-term Block-Max WAND loop:
        loop {
            cursors.sort_unstable_by_key(|c| c.cur_doc);
            if cursors[0].cur_doc == u32::MAX {
                break;
            }

            // Find pivot index where cumulative global upper bounds >= threshold
            let mut cum_upper = 0.0f32;
            let mut pivot_idx: Option<usize> = None;
            for (i, c) in cursors.iter().enumerate() {
                if c.cur_doc == u32::MAX {
                    break;
                }
                cum_upper += c.global_upper;
                if cum_upper > threshold || heap.len() < k {
                    pivot_idx = Some(i);
                    break;
                }
            }

            let Some(p_idx) = pivot_idx else {
                // Remaining global upper bounds across all non-exhausted cursors cannot beat `threshold`!
                break;
            };

            let pivot_doc = cursors[p_idx].cur_doc;
            if pivot_doc == u32::MAX {
                break;
            }

            if cursors[0].cur_doc == pivot_doc {
                // Check tighter *Block-Max* upper bound at `pivot_doc` before scoring!
                let mut end_same = p_idx + 1;
                while end_same < cursors.len() && cursors[end_same].cur_doc == pivot_doc {
                    end_same += 1;
                }
                let mut block_sum = 0.0f32;
                for c in &cursors[..end_same] {
                    block_sum += c.block_upper(use_default_fast, cfg.k1, max_boost);
                }
                if heap.len() == k && block_sum < threshold {
                    // Block-Max WAND prune! Advance lead cursor past current block or to `pivot_doc + 1`!
                    let next_after_block = cursors[0].postings.blocks[cursors[0].block_idx]
                        .last_doc
                        .saturating_add(1);
                    let jump_to = next_after_block.min(
                        cursors
                            .get(end_same)
                            .map_or(next_after_block, |nc| nc.cur_doc.max(pivot_doc + 1)),
                    );
                    cursors[0].advance_to(jump_to.max(pivot_doc + 1));
                    continue;
                }

                // Evaluate exact BM25F score for `pivot_doc` across all matching cursors `[0..end_same)`
                let mut doc_score = 0.0f32;
                for c in &mut cursors[..end_same] {
                    let entry = &c.postings.blocks[c.block_idx].entries[c.entry_idx];
                    let contrib = if use_default_fast {
                        c.idf_weight * entry.default_norm_impact
                    } else {
                        c.idf_weight * self.score_posting_custom(entry, cfg, &custom_boosts)
                    };
                    doc_score += contrib;
                    c.step_next();
                }
                threshold = push_top_k(&mut heap, k, pivot_doc, doc_score);
            } else {
                // Advance preceding cursors `[0..p_idx)` up to `pivot_doc`!
                for c in &mut cursors[..p_idx] {
                    c.advance_to(pivot_doc);
                }
            }
        }

        drain_sorted_hits(heap)
    }

    /// Exact contiguous positional phrase search (`"write ahead log"`), optionally scoped to `field_filter`.
    pub fn search_phrase(
        &self,
        phrase: &str,
        field_filter: Option<&str>,
        cfg: &Bm25fConfig,
        k: usize,
    ) -> Vec<FtsScoredHit> {
        self.search_proximity_inner(phrase, 0, true, field_filter, cfg, k)
    }

    /// Positional proximity search (`NEAR/slop`): all query terms must appear in the same field
    /// within a span `<= (num_terms - 1) + max_slop` tokens! When `ordered == true`, token order
    /// must also match the query order (`slop == 0 && ordered == true` is exact phrase match).
    pub fn search_proximity(
        &self,
        query: &str,
        max_slop: u32,
        ordered: bool,
        field_filter: Option<&str>,
        cfg: &Bm25fConfig,
        k: usize,
    ) -> Vec<FtsScoredHit> {
        self.search_proximity_inner(query, max_slop, ordered, field_filter, cfg, k)
    }

    fn search_proximity_inner(
        &self,
        query: &str,
        max_slop: u32,
        ordered: bool,
        field_filter: Option<&str>,
        cfg: &Bm25fConfig,
        k: usize,
    ) -> Vec<FtsScoredHit> {
        if k == 0 {
            return Vec::new();
        }
        let allowed_field: Option<u8> = match field_filter {
            Some(fname) => match self.fields.iter().position(|f| f == fname) {
                Some(idx) => Some(idx as u8),
                None => return Vec::new(),
            },
            None => None,
        };

        let mut scratch = String::new();
        let lowered = lowercased(query, &mut scratch);
        let mut q_tids: SmallVec<[u32; 8]> = SmallVec::new();
        for_each_word(lowered, |tok| {
            let clean = tok.trim_matches('"');
            if !clean.is_empty() {
                if let Some(&tid) = self.term_lookup.get(clean) {
                    q_tids.push(tid);
                } else {
                    q_tids.push(u32::MAX);
                }
            }
        });
        if q_tids.is_empty() || q_tids.contains(&u32::MAX) {
            return Vec::new();
        }

        let boosts: SmallVec<[f32; 4]> = self
            .fields
            .iter()
            .enumerate()
            .map(|(i, f)| match allowed_field {
                Some(fo) if i != fo as usize => 0.0,
                _ => cfg.boost_for(f),
            })
            .collect();
        let use_default = self.is_default_cfg(cfg) && allowed_field.is_none();

        // Single-term phrase: just filter by `allowed_field` and rank via BM25F
        if q_tids.len() == 1 {
            let tid = q_tids[0];
            let tp = &self.term_postings[tid as usize];
            let idf = self.idf(tp.doc_freq);
            let mut heap = BinaryHeap::with_capacity(k + 1);
            for block in &tp.blocks {
                for e in &block.entries {
                    if let Some(fo) = allowed_field
                        && !e.field_tfs.iter().any(|&(f, _)| f == fo)
                    {
                        continue;
                    }
                    let s = idf
                        * if use_default && allowed_field.is_none() {
                            e.default_norm_impact
                        } else {
                            self.score_posting_custom(e, cfg, &boosts)
                        };
                    push_top_k(&mut heap, k, e.doc_id, s);
                }
            }
            return drain_sorted_hits(heap);
        }

        // Flatten posting references per query term starting from rarest term first for intersection
        let mut term_order: Vec<(usize, u32, Vec<&DocPostingV3>)> = q_tids
            .iter()
            .enumerate()
            .map(|(q_pos, &tid)| {
                let tp = &self.term_postings[tid as usize];
                let flat: Vec<&DocPostingV3> =
                    tp.blocks.iter().flat_map(|b| b.entries.iter()).collect();
                (q_pos, tid, flat)
            })
            .collect();
        term_order.sort_unstable_by_key(|(_, _, list)| list.len());

        let rarest = &term_order[0].2;
        if rarest.is_empty() {
            return Vec::new();
        }

        let m = q_tids.len();
        let mut matched_postings: SmallVec<[Option<&DocPostingV3>; 8]> =
            smallvec::smallvec![None; m];
        let mut heap = BinaryHeap::with_capacity(k + 1);

        let idfs: SmallVec<[f32; 8]> = q_tids
            .iter()
            .map(|&tid| self.idf(self.term_postings[tid as usize].doc_freq))
            .collect();

        'doc_loop: for &seed_entry in rarest {
            let doc_id = seed_entry.doc_id;
            matched_postings[term_order[0].0] = Some(seed_entry);

            for &(q_pos, _, ref list) in &term_order[1..] {
                match list.binary_search_by_key(&doc_id, |e| e.doc_id) {
                    Ok(idx) => matched_postings[q_pos] = Some(list[idx]),
                    Err(_) => continue 'doc_loop,
                }
            }

            // Check field overlap quickly via `field_mask`:
            let mut common_mask = 0xFFu8;
            for p in &matched_postings {
                common_mask &= p.unwrap().field_mask;
            }
            if let Some(fo) = allowed_field
                && fo < 8
                && (common_mask & (1u8 << fo)) == 0
            {
                continue;
            }

            // Count phrase/proximity matches & minimum slop in `doc_id`:
            let (match_count, best_slop) =
                verify_positions_in_doc(&matched_postings, allowed_field, max_slop, ordered);
            if match_count == 0 {
                continue;
            }

            // Score = base BM25F sum + proximity/phrase density boost!
            let mut base_score = 0.0f32;
            for (q_pos, p_opt) in matched_postings.iter().enumerate() {
                let p = p_opt.unwrap();
                let contrib = if use_default {
                    idfs[q_pos] * p.default_norm_impact
                } else {
                    idfs[q_pos] * self.score_posting_custom(p, cfg, &boosts)
                };
                base_score += contrib;
            }
            let proximity_bonus =
                (match_count as f32).ln_1p().max(0.5) * (2.0 / (1.0 + best_slop as f32));
            push_top_k(&mut heap, k, doc_id, base_score * (1.0 + proximity_bonus));
        }

        drain_sorted_hits(heap)
    }
}

/// Verify exact phrase (`max_slop == 0 && ordered`) or bounded proximity (`NEAR/max_slop`)
/// across `matched_postings` for a single document. Returns `(match_count, min_observed_slop)`.
fn verify_positions_in_doc(
    postings: &[Option<&DocPostingV3>],
    allowed_field: Option<u8>,
    max_slop: u32,
    ordered: bool,
) -> (u32, u32) {
    let m = postings.len();
    let first = postings[0].unwrap();
    let mut matches = 0u32;

    if ordered && max_slop == 0 {
        // Fast exact phrase check: `(field_ord, p0 + step)` binary search in each subsequent term
        for &tp0 in &first.positions {
            if let Some(af) = allowed_field
                && tp0.field_ord != af
            {
                continue;
            }
            let mut all_ok = true;
            for (step, p_next) in postings[1..].iter().enumerate() {
                let target = TermPos {
                    field_ord: tp0.field_ord,
                    pos: tp0.pos + (step as u32) + 1,
                };
                if p_next.unwrap().positions.binary_search(&target).is_err() {
                    all_ok = false;
                    break;
                }
            }
            if all_ok {
                matches += 1;
            }
        }
        return (matches, if matches > 0 { 0 } else { u32::MAX });
    }

    let mut best_slop = u32::MAX;

    // General ordered or unordered `NEAR/max_slop` check per field:
    let mut candidate_fields: SmallVec<[u8; 4]> = SmallVec::new();
    for tp in &first.positions {
        if let Some(af) = allowed_field
            && tp.field_ord != af
        {
            continue;
        }
        if !candidate_fields.contains(&tp.field_ord) {
            candidate_fields.push(tp.field_ord);
        }
    }

    let max_span = (m as u32 - 1).saturating_add(max_slop);
    for f_ord in candidate_fields {
        // Collect per-term position slices inside `f_ord`:
        let mut slices: SmallVec<[&[TermPos]; 8]> = SmallVec::with_capacity(m);
        let mut all_present = true;
        for p_opt in postings {
            let pos_all = &p_opt.unwrap().positions;
            let start = pos_all.partition_point(|x| x.field_ord < f_ord);
            let end = pos_all.partition_point(|x| x.field_ord <= f_ord);
            if start >= end {
                all_present = false;
                break;
            }
            slices.push(&pos_all[start..end]);
        }
        if !all_present {
            continue;
        }

        if ordered {
            // Ordered proximity: find `p_0 < p_1 < ... < p_{m-1}` with `p_{m-1} - p_0 <= max_span`
            for &tp0 in slices[0] {
                let mut prev_pos = tp0.pos;
                let mut ok = true;
                for sl in &slices[1..] {
                    let idx = sl.partition_point(|x| x.pos <= prev_pos);
                    if idx >= sl.len() {
                        ok = false;
                        break;
                    }
                    prev_pos = sl[idx].pos;
                }
                if ok {
                    let span = prev_pos - tp0.pos;
                    if span <= max_span {
                        let slop = span.saturating_sub(m as u32 - 1);
                        matches += 1;
                        best_slop = best_slop.min(slop);
                    }
                }
            }
        } else {
            // Unordered window cover over `m` sorted lists via cursor pointers.
            // When the query repeats the same term (`slices[i]` aliases `slices[j]`), require
            // distinct occurrence positions so one token never satisfies two query slots (`G-12`).
            let has_dup_slices =
                (0..m).any(|i| ((i + 1)..m).any(|j| std::ptr::eq(slices[i].as_ptr(), slices[j].as_ptr())));
            let mut cursors: SmallVec<[usize; 8]> = smallvec::smallvec![0usize; m];
            if has_dup_slices {
                for i in 0..m {
                    let rank = (0..i)
                        .filter(|&prev| std::ptr::eq(slices[prev].as_ptr(), slices[i].as_ptr()))
                        .count();
                    cursors[i] = rank;
                }
                if (0..m).any(|i| cursors[i] >= slices[i].len()) {
                    continue;
                }
            }
            loop {
                let mut min_p = u32::MAX;
                let mut max_p = 0u32;
                let mut min_list = 0usize;
                let mut distinct_ok = true;
                for i in 0..m {
                    let p = slices[i][cursors[i]].pos;
                    if has_dup_slices {
                        for j in 0..i {
                            if p == slices[j][cursors[j]].pos {
                                distinct_ok = false;
                                break;
                            }
                        }
                    }
                    if p < min_p {
                        min_p = p;
                        min_list = i;
                    }
                    if p > max_p {
                        max_p = p;
                    }
                }
                if distinct_ok {
                    let span = max_p - min_p;
                    if span <= max_span {
                        let slop = span.saturating_sub(m as u32 - 1);
                        matches += 1;
                        best_slop = best_slop.min(slop);
                    }
                }
                cursors[min_list] += 1;
                if has_dup_slices {
                    // Keep identical-slice cursors strictly ordered (`cursors[a] < cursors[b]`).
                    for i in 0..m {
                        for j in (i + 1)..m {
                            if std::ptr::eq(slices[i].as_ptr(), slices[j].as_ptr())
                                && cursors[j] <= cursors[i]
                            {
                                cursors[j] = cursors[i] + 1;
                            }
                        }
                    }
                }
                if (0..m).any(|i| cursors[i] >= slices[i].len()) {
                    break;
                }
            }
        }
    }

    (matches, best_slop)
}

// ============================================================================
// Contextual UTF-8 Snippet Highlighter (`highlight_snippet`)
// ============================================================================

/// Build a UTF-8-safe contextual snippet around the densest cluster of matched `query` tokens/prefixes,
/// wrapping matched spans with `open_tag` and `close_tag` (e.g. `"<mark>"`, `"</mark>"`).
pub fn highlight_snippet(
    text: &str,
    query: &str,
    max_bytes: usize,
    open_tag: &str,
    close_tag: &str,
) -> String {
    if text.is_empty() || max_bytes == 0 {
        return String::new();
    }
    let mut scratch = String::new();
    let q_low = lowercased(query, &mut scratch);
    let mut exact_q: FxHashSet<String> = FxHashSet::default();
    let mut prefix_q: Vec<String> = Vec::new();
    for_each_word(q_low, |tok| {
        let clean = tok.trim_matches('"');
        if let Some(p) = clean.strip_suffix('*') {
            if !p.is_empty() {
                prefix_q.push(p.to_string());
            }
        } else if !clean.is_empty() {
            exact_q.insert(clean.to_string());
        }
    });

    let spans = inspect_tokens(text, &TokenizerConfig::default());
    let mut hit_ranges: Vec<(usize, usize)> = Vec::new();
    for sp in &spans {
        let matched = exact_q.contains(&sp.token)
            || prefix_q.iter().any(|p| sp.token.starts_with(p.as_str()));
        if matched && sp.byte_start < sp.byte_end && sp.byte_end <= text.len() {
            hit_ranges.push((sp.byte_start, sp.byte_end));
        }
    }

    if hit_ranges.is_empty() {
        let end = floor_char_boundary_compat(text, max_bytes.min(text.len()));
        let mut s = text[..end].to_string();
        if end < text.len() {
            s.push('…');
        }
        return s;
    }

    // Choose window `[win_start..win_end]` of length `<= max_bytes` maximizing hit count
    let mut best_i = 0usize;
    let mut best_count = 0usize;
    let mut right = 0usize;
    for left in 0..hit_ranges.len() {
        while right < hit_ranges.len()
            && hit_ranges[right].1.saturating_sub(hit_ranges[left].0) <= max_bytes
        {
            right += 1;
        }
        let count = right - left;
        if count > best_count {
            best_count = count;
            best_i = left;
        }
    }

    let anchor_start = hit_ranges[best_i].0;
    let anchor_end = hit_ranges[(best_i + best_count - 1).min(hit_ranges.len() - 1)].1;
    let span_len = anchor_end.saturating_sub(anchor_start);
    let pad = max_bytes.saturating_sub(span_len) / 2;
    let raw_start = anchor_start.saturating_sub(pad);
    let win_start = ceil_char_boundary_compat(text, raw_start);
    let win_end = floor_char_boundary_compat(text, (win_start + max_bytes).min(text.len()))
        .max(anchor_end.min(text.len()));

    let mut out = String::with_capacity(
        (win_end - win_start) + best_count * (open_tag.len() + close_tag.len()) + 8,
    );
    if win_start > 0 {
        out.push('…');
    }
    let mut cursor = win_start;
    for &(hs, he) in &hit_ranges {
        if hs < win_start || he > win_end || hs < cursor {
            continue;
        }
        out.push_str(&text[cursor..hs]);
        out.push_str(open_tag);
        out.push_str(&text[hs..he]);
        out.push_str(close_tag);
        cursor = he;
    }
    if cursor < win_end {
        out.push_str(&text[cursor..win_end]);
    }
    if win_end < text.len() {
        out.push('…');
    }
    out
}

#[inline]
fn floor_char_boundary_compat(s: &str, mut idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

#[inline]
fn ceil_char_boundary_compat(s: &str, mut idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

// ============================================================================
// Zero-Copy Cold `mmap` FTS v3 Segment (`fts/<col>.seg` + `.seg.bak` Self-Heal)
// ============================================================================

fn validate_fts_collection_name(collection: &str) -> Result<(), Error> {
    if collection.is_empty()
        || collection == "."
        || collection == ".."
        || collection.contains('/')
        || collection.contains('\\')
        || collection.contains('\0')
    {
        return Err(Error::check(format!(
            "unsafe FTS collection segment name {collection:?}"
        )));
    }
    Ok(())
}

pub fn fts_seg_path(data_dir: &Path, collection: &str) -> PathBuf {
    let safe = collection.replace(['/', '\\', '\0'], "_");
    let safe = if safe.is_empty() || safe == "." || safe == ".." {
        "_invalid_collection".to_string()
    } else {
        safe
    };
    data_dir.join(FTS_DIR).join(format!("{safe}.seg"))
}

pub fn fts_seg_bak_path(data_dir: &Path, collection: &str) -> PathBuf {
    let safe = collection.replace(['/', '\\', '\0'], "_");
    let safe = if safe.is_empty() || safe == "." || safe == ".." {
        "_invalid_collection".to_string()
    } else {
        safe
    };
    data_dir.join(FTS_DIR).join(format!("{safe}.seg.bak"))
}

/// Diagnostic report returned by [`scrub_and_heal_fts_segment`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct FtsSegmentHealthReport {
    pub healthy: bool,
    pub total_terms: usize,
    pub total_blocks: usize,
    pub blocks_healed_from_bak: usize,
    pub primary_restored_from_bak: bool,
    pub bak_restored_from_primary: bool,
    pub rebuilt_from_rows: bool,
}

const SEG_HEADER_LEN: usize = 72;
const DICT_STRIDE: usize = 20;
const BLOCK_DESC_STRIDE: usize = 36;

/// Encode `FtsEngineV3` into a zero-copy `mmap`-ready `LFTS` v3 binary segment where **every**
/// 128-doc posting block carries its own independent `XXH32` + `CRC32C` checksum!
pub fn encode_fts_v3_segment(generation: u64, engine: &FtsEngineV3) -> Vec<u8> {
    let mut fields_blob = Vec::new();
    fields_blob.extend_from_slice(&(engine.fields.len() as u16).to_le_bytes());
    fields_blob.extend_from_slice(&engine.live_docs.to_le_bytes());
    fields_blob.extend_from_slice(&engine.avg_default_weighted_dl.to_bits().to_le_bytes());
    for (i, f) in engine.fields.iter().enumerate() {
        let fb = f.as_bytes();
        fields_blob.extend_from_slice(&(fb.len() as u16).to_le_bytes());
        fields_blob.extend_from_slice(fb);
        let avg = engine.avg_field_lens.get(i).copied().unwrap_or(1.0);
        fields_blob.extend_from_slice(&avg.to_bits().to_le_bytes());
    }
    let fields_crc = crate::crc::hardware_crc32c(&fields_blob);
    fields_blob.extend_from_slice(&fields_crc.to_le_bytes());

    let mut strings_blob = Vec::new();
    let mut dict_blob = Vec::with_capacity(engine.sorted_terms.len() * DICT_STRIDE + 4);
    let mut block_descs_blob = Vec::new();
    let mut payloads_blob = Vec::new();

    let mut total_blocks = 0u32;
    let mut block_payload_buf = Vec::with_capacity(1024);

    for (tid, term) in engine.sorted_terms.iter().enumerate() {
        let tp = &engine.term_postings[tid];
        let tb = term.as_bytes();
        let str_off = strings_blob.len() as u32;
        strings_blob.extend_from_slice(tb);

        let first_block_idx = total_blocks;
        let block_count = tp.blocks.len() as u32;
        total_blocks += block_count;

        // DictEntry (20 bytes): str_off: u32, str_len: u16, pad: u16, doc_freq: u32, first_block_idx: u32, block_count: u32
        dict_blob.extend_from_slice(&str_off.to_le_bytes());
        dict_blob.extend_from_slice(&(tb.len() as u16).to_le_bytes());
        dict_blob.extend_from_slice(&0u16.to_le_bytes());
        dict_blob.extend_from_slice(&tp.doc_freq.to_le_bytes());
        dict_blob.extend_from_slice(&first_block_idx.to_le_bytes());
        dict_blob.extend_from_slice(&block_count.to_le_bytes());

        for blk in &tp.blocks {
            block_payload_buf.clear();
            let mut prev_doc = 0u32;
            for (idx, entry) in blk.entries.iter().enumerate() {
                let delta_doc = if idx == 0 {
                    entry.doc_id
                } else {
                    entry.doc_id - prev_doc
                };
                prev_doc = entry.doc_id;
                put_uvarint(&mut block_payload_buf, delta_doc);
                block_payload_buf.push(entry.field_mask);
                block_payload_buf
                    .extend_from_slice(&entry.default_norm_impact.to_bits().to_le_bytes());
                put_uvarint(&mut block_payload_buf, entry.positions.len() as u32);
                let mut prev_f = 0u8;
                let mut prev_p = 0u32;
                for (pi, tp_pos) in entry.positions.iter().enumerate() {
                    if pi == 0 || tp_pos.field_ord != prev_f {
                        put_uvarint(&mut block_payload_buf, ((tp_pos.field_ord as u32) << 1) | 1);
                        put_uvarint(&mut block_payload_buf, tp_pos.pos);
                        prev_f = tp_pos.field_ord;
                        prev_p = tp_pos.pos;
                    } else {
                        put_uvarint(&mut block_payload_buf, (tp_pos.pos - prev_p) << 1);
                        prev_p = tp_pos.pos;
                    }
                }
            }

            let blk_xxh = xxh32_avalanche(WAL_XXH_SEED, &block_payload_buf);
            let blk_crc = crate::crc::hardware_crc32c(&block_payload_buf);
            let rel_off = payloads_blob.len() as u64;
            let pay_len = block_payload_buf.len() as u32;
            payloads_blob.extend_from_slice(&block_payload_buf);

            // BlockDesc (36 bytes):
            // [0..4]   last_doc: u32
            // [4..6]   doc_count: u16
            // [6..8]   reserved: u16
            // [8..12]  max_default_impact_bits: u32
            // [12..20] rel_payload_off: u64
            // [20..24] payload_len: u32
            // [24..28] block_xxh32: u32
            // [28..32] block_crc32c: u32
            // [32..36] desc_crc32c: u32
            let mut desc = [0u8; BLOCK_DESC_STRIDE];
            desc[0..4].copy_from_slice(&blk.last_doc.to_le_bytes());
            desc[4..6].copy_from_slice(&(blk.entries.len() as u16).to_le_bytes());
            desc[8..12].copy_from_slice(&blk.max_default_impact.to_bits().to_le_bytes());
            desc[12..20].copy_from_slice(&rel_off.to_le_bytes());
            desc[20..24].copy_from_slice(&pay_len.to_le_bytes());
            desc[24..28].copy_from_slice(&blk_xxh.to_le_bytes());
            desc[28..32].copy_from_slice(&blk_crc.to_le_bytes());
            let desc_crc = crate::crc::hardware_crc32c(&desc[..32]);
            desc[32..36].copy_from_slice(&desc_crc.to_le_bytes());
            block_descs_blob.extend_from_slice(&desc);
        }
    }

    let strings_crc = crate::crc::hardware_crc32c(&strings_blob);
    strings_blob.extend_from_slice(&strings_crc.to_le_bytes());

    let dict_crc = crate::crc::hardware_crc32c(&dict_blob);
    dict_blob.extend_from_slice(&dict_crc.to_le_bytes());

    let fields_off = SEG_HEADER_LEN as u64;
    let strings_off = fields_off + fields_blob.len() as u64;
    let dict_off = strings_off + strings_blob.len() as u64;
    let blocks_off = dict_off + dict_blob.len() as u64;
    let payloads_off = blocks_off + block_descs_blob.len() as u64;
    let total_len = payloads_off + payloads_blob.len() as u64;

    let mut out = Vec::with_capacity(total_len as usize);
    let mut hdr = [0u8; SEG_HEADER_LEN];
    hdr[0..4].copy_from_slice(&FTS_SEG_MAGIC);
    hdr[4] = FTS_SEG_VERSION;
    hdr[8..16].copy_from_slice(&generation.to_le_bytes());
    hdr[16..20].copy_from_slice(&engine.num_docs.to_le_bytes());
    hdr[20..24].copy_from_slice(&(engine.sorted_terms.len() as u32).to_le_bytes());
    hdr[24..28].copy_from_slice(&total_blocks.to_le_bytes());
    hdr[28..36].copy_from_slice(&fields_off.to_le_bytes());
    hdr[36..44].copy_from_slice(&strings_off.to_le_bytes());
    hdr[44..52].copy_from_slice(&dict_off.to_le_bytes());
    hdr[52..60].copy_from_slice(&blocks_off.to_le_bytes());
    hdr[60..64].copy_from_slice(&((payloads_off - blocks_off) as u32).to_le_bytes());
    let hdr_xxh = xxh32_avalanche(WAL_XXH_SEED, &hdr[..64]);
    hdr[64..68].copy_from_slice(&hdr_xxh.to_le_bytes());
    let hdr_crc = crate::crc::hardware_crc32c(&hdr[..68]);
    hdr[68..72].copy_from_slice(&hdr_crc.to_le_bytes());

    out.extend_from_slice(&hdr);
    out.extend_from_slice(&fields_blob);
    out.extend_from_slice(&strings_blob);
    out.extend_from_slice(&dict_blob);
    out.extend_from_slice(&block_descs_blob);
    out.extend_from_slice(&payloads_blob);
    debug_assert_eq!(out.len() as u64, total_len);
    out
}

/// Write redundant `fts/<col>.seg` + `fts/<col>.seg.bak` cold `mmap` files atomically.
pub fn write_fts_v3_redundant(
    data_dir: &Path,
    collection: &str,
    generation: u64,
    engine: &FtsEngineV3,
) -> Result<(), Error> {
    validate_fts_collection_name(collection)?;
    let fdir = data_dir.join(FTS_DIR);
    fs::create_dir_all(&fdir).map_err(io_err)?;
    let bytes = encode_fts_v3_segment(generation, engine);
    let seg = fts_seg_path(data_dir, collection);
    let bak = fts_seg_bak_path(data_dir, collection);
    write_through_tmp(&bak, &bak.with_extension("bak.tmp"), &bytes)?;
    write_through_tmp(&seg, &seg.with_extension("seg.tmp"), &bytes)?;
    Ok(())
}

#[derive(Debug, Clone, Copy)]
struct ParsedSegLayout {
    generation: u64,
    num_docs: u32,
    live_docs: u32,
    nterms: u32,
    total_blocks: u32,
    strings_off: usize,
    dict_off: usize,
    blocks_off: usize,
    payloads_off: usize,
}

fn parse_and_verify_seg_metadata(bytes: &[u8]) -> Result<(ParsedSegLayout, Vec<String>), Error> {
    if bytes.len() < SEG_HEADER_LEN || bytes[..4] != FTS_SEG_MAGIC || bytes[4] != FTS_SEG_VERSION {
        return Err(io_err("bad LFTS v3 header magic or version"));
    }
    let stored_crc = u32::from_le_bytes(bytes[68..72].try_into().unwrap());
    if crate::crc::hardware_crc32c(&bytes[..68]) != stored_crc {
        return Err(io_err("corrupt LFTS v3 header crc32c"));
    }
    let stored_xxh = u32::from_le_bytes(bytes[64..68].try_into().unwrap());
    if xxh32_avalanche(WAL_XXH_SEED, &bytes[..64]) != stored_xxh {
        return Err(io_err("corrupt LFTS v3 header xxh32"));
    }
    let generation = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
    let num_docs = u32::from_le_bytes(bytes[16..20].try_into().unwrap());
    let nterms = u32::from_le_bytes(bytes[20..24].try_into().unwrap());
    let total_blocks = u32::from_le_bytes(bytes[24..28].try_into().unwrap());
    let fields_off = u64::from_le_bytes(bytes[28..36].try_into().unwrap()) as usize;
    let strings_off = u64::from_le_bytes(bytes[36..44].try_into().unwrap()) as usize;
    let dict_off = u64::from_le_bytes(bytes[44..52].try_into().unwrap()) as usize;
    let blocks_off = u64::from_le_bytes(bytes[52..60].try_into().unwrap()) as usize;
    let block_descs_len = u32::from_le_bytes(bytes[60..64].try_into().unwrap()) as usize;
    let payloads_off = blocks_off.saturating_add(block_descs_len);

    if !(fields_off <= strings_off
        && strings_off <= dict_off
        && dict_off <= blocks_off
        && payloads_off <= bytes.len())
    {
        return Err(io_err("corrupt LFTS v3 section offsets"));
    }
    if strings_off < fields_off + 14 || dict_off < strings_off + 4 || blocks_off < dict_off + 4 {
        return Err(io_err("truncated LFTS v3 metadata sections"));
    }
    if (nterms as usize)
        .checked_mul(DICT_STRIDE)
        .and_then(|n| n.checked_add(4))
        != Some(blocks_off - dict_off)
    {
        return Err(io_err("corrupt LFTS v3 dictionary table size"));
    }
    if (total_blocks as usize).checked_mul(BLOCK_DESC_STRIDE) != Some(block_descs_len) {
        return Err(io_err("corrupt LFTS v3 block descriptor table size"));
    }

    // Verify fields section CRC32C:
    let fields_sec = &bytes[fields_off..strings_off];
    let f_crc = u32::from_le_bytes(fields_sec[fields_sec.len() - 4..].try_into().unwrap());
    if crate::crc::hardware_crc32c(&fields_sec[..fields_sec.len() - 4]) != f_crc {
        return Err(io_err("corrupt LFTS v3 fields section crc32c"));
    }
    // Verify strings pool CRC32C:
    let strings_sec = &bytes[strings_off..dict_off];
    let s_crc = u32::from_le_bytes(strings_sec[strings_sec.len() - 4..].try_into().unwrap());
    if crate::crc::hardware_crc32c(&strings_sec[..strings_sec.len() - 4]) != s_crc {
        return Err(io_err("corrupt LFTS v3 strings section crc32c"));
    }
    // Verify dictionary table CRC32C:
    let dict_sec = &bytes[dict_off..blocks_off];
    let d_crc = u32::from_le_bytes(dict_sec[dict_sec.len() - 4..].try_into().unwrap());
    if crate::crc::hardware_crc32c(&dict_sec[..dict_sec.len() - 4]) != d_crc {
        return Err(io_err("corrupt LFTS v3 dictionary section crc32c"));
    }

    let strings_body = &strings_sec[..strings_sec.len() - 4];
    for tid in 0..(nterms as usize) {
        let doff = tid * DICT_STRIDE;
        let str_off = u32::from_le_bytes(dict_sec[doff..doff + 4].try_into().unwrap()) as usize;
        let str_len = u16::from_le_bytes(dict_sec[doff + 4..doff + 6].try_into().unwrap()) as usize;
        let first_blk = u32::from_le_bytes(dict_sec[doff + 12..doff + 16].try_into().unwrap());
        let blk_cnt = u32::from_le_bytes(dict_sec[doff + 16..doff + 20].try_into().unwrap());
        let Some(str_end) = str_off.checked_add(str_len) else {
            return Err(io_err("corrupt LFTS v3 dictionary string offset overflow"));
        };
        if str_end > strings_body.len() {
            return Err(io_err("corrupt LFTS v3 dictionary string out of bounds"));
        }
        if std::str::from_utf8(&strings_body[str_off..str_end]).is_err() {
            return Err(io_err("invalid utf8 in LFTS v3 dictionary term"));
        }
        if first_blk
            .checked_add(blk_cnt)
            .is_none_or(|end_blk| end_blk > total_blocks)
        {
            return Err(io_err("corrupt LFTS v3 dictionary block range"));
        }
    }

    let nfields = u16::from_le_bytes(fields_sec[0..2].try_into().unwrap()) as usize;
    let live_docs = u32::from_le_bytes(fields_sec[2..6].try_into().unwrap());
    let mut fp = 10usize;
    let fbody = &fields_sec[..fields_sec.len() - 4];
    let mut fields = Vec::with_capacity(nfields);
    for _ in 0..nfields {
        if fp + 2 > fbody.len() {
            return Err(io_err("corrupt LFTS v3 field entry"));
        }
        let flen = u16::from_le_bytes(fbody[fp..fp + 2].try_into().unwrap()) as usize;
        fp += 2;
        if fp + flen + 4 > fbody.len() {
            return Err(io_err("corrupt LFTS v3 field string bounds"));
        }
        let fname = std::str::from_utf8(&fbody[fp..fp + flen])
            .map_err(|_| io_err("invalid utf8 in LFTS v3 field"))?
            .to_string();
        fp += flen + 4;
        fields.push(fname);
    }

    Ok((
        ParsedSegLayout {
            generation,
            num_docs,
            live_docs,
            nterms,
            total_blocks,
            strings_off,
            dict_off,
            blocks_off,
            payloads_off,
        },
        fields,
    ))
}

#[derive(Debug, Clone, Copy)]
struct BlockDesc {
    last_doc: u32,
    doc_count: u16,
    max_default_impact: f32,
    rel_off: usize,
    payload_len: usize,
    xxh32: u32,
    crc32c: u32,
}

fn read_block_desc(
    bytes: &[u8],
    layout: &ParsedSegLayout,
    block_idx: u32,
) -> Result<BlockDesc, Error> {
    if block_idx >= layout.total_blocks {
        return Err(io_err("block_idx out of bounds"));
    }
    let off = layout.blocks_off + (block_idx as usize) * BLOCK_DESC_STRIDE;
    let d = &bytes[off..off + BLOCK_DESC_STRIDE];
    let stored_crc = u32::from_le_bytes(d[32..36].try_into().unwrap());
    if crate::crc::hardware_crc32c(&d[..32]) != stored_crc {
        return Err(io_err("corrupt LFTS v3 block descriptor crc32c"));
    }
    let last_doc = u32::from_le_bytes(d[0..4].try_into().unwrap());
    let doc_count = u16::from_le_bytes(d[4..6].try_into().unwrap());
    let max_default_impact = f32::from_bits(u32::from_le_bytes(d[8..12].try_into().unwrap()));
    let rel_off = u64::from_le_bytes(d[12..20].try_into().unwrap()) as usize;
    let payload_len = u32::from_le_bytes(d[20..24].try_into().unwrap()) as usize;
    let xxh32 = u32::from_le_bytes(d[24..28].try_into().unwrap());
    let crc32c = u32::from_le_bytes(d[28..32].try_into().unwrap());
    if layout
        .payloads_off
        .checked_add(rel_off)
        .and_then(|s| s.checked_add(payload_len))
        .is_none_or(|end| end > bytes.len())
    {
        return Err(io_err("LFTS v3 block payload out of bounds"));
    }
    Ok(BlockDesc {
        last_doc,
        doc_count,
        max_default_impact,
        rel_off,
        payload_len,
        xxh32,
        crc32c,
    })
}

fn verify_and_slice_block_payload<'a>(
    bytes: &'a [u8],
    layout: &ParsedSegLayout,
    desc: &BlockDesc,
) -> Result<&'a [u8], Error> {
    let start = layout.payloads_off + desc.rel_off;
    let slice = &bytes[start..start + desc.payload_len];
    if crate::crc::hardware_crc32c(slice) != desc.crc32c {
        return Err(io_err("corrupt LFTS v3 posting block crc32c"));
    }
    if xxh32_avalanche(WAL_XXH_SEED, slice) != desc.xxh32 {
        return Err(io_err("corrupt LFTS v3 posting block xxh32"));
    }
    Ok(slice)
}

fn decode_block_entries(payload: &[u8], doc_count: u16) -> Result<Vec<DocPostingV3>, Error> {
    let mut pos = 0usize;
    let mut prev_doc = 0u32;
    let mut out = Vec::with_capacity(doc_count as usize);
    for idx in 0..(doc_count as usize) {
        let delta = get_uvarint(payload, &mut pos)?;
        let doc_id = if idx == 0 {
            delta
        } else {
            prev_doc
                .checked_add(delta)
                .ok_or_else(|| io_err("corrupt LFTS v3 doc_id delta overflow"))?
        };
        prev_doc = doc_id;
        if pos + 5 > payload.len() {
            return Err(io_err("truncated LFTS v3 entry header"));
        }
        let field_mask = payload[pos];
        pos += 1;
        let impact = f32::from_bits(u32::from_le_bytes(
            payload[pos..pos + 4].try_into().unwrap(),
        ));
        pos += 4;
        let npos = get_uvarint(payload, &mut pos)? as usize;
        let mut positions: SmallVec<[TermPos; 2]> = SmallVec::with_capacity(npos.min(64));
        let mut field_tfs: SmallVec<[(u8, u16); 2]> = SmallVec::new();
        let mut cur_f = 0u8;
        let mut cur_p = 0u32;
        for _ in 0..npos {
            let tag = get_uvarint(payload, &mut pos)?;
            if (tag & 1) != 0 {
                cur_f = (tag >> 1) as u8;
                cur_p = get_uvarint(payload, &mut pos)?;
            } else {
                cur_p = cur_p.saturating_add(tag >> 1);
            }
            if let Some(pair) = field_tfs.iter_mut().find(|(fo, _)| *fo == cur_f) {
                pair.1 = pair.1.saturating_add(1);
            } else {
                field_tfs.push((cur_f, 1));
            }
            positions.push(TermPos {
                field_ord: cur_f,
                pos: cur_p,
            });
        }
        out.push(DocPostingV3 {
            doc_id,
            field_mask,
            field_tfs,
            default_norm_impact: impact,
            positions,
        });
    }
    Ok(out)
}

/// Zero-copy Cold `mmap` FTS v3 reader with optional redundant `.seg.bak` hot-block failover!
#[derive(Debug)]
pub struct MmapFtsSegment {
    primary: Mmap,
    primary_layout: ParsedSegLayout,
    backup: Option<(Mmap, ParsedSegLayout)>,
    pub fields: Vec<String>,
}

impl MmapFtsSegment {
    /// Open `fts/<col>.seg` (and optional redundant `fts/<col>.seg.bak`) via `mmap`.
    /// If `.seg` header/dictionary is damaged, transparently promotes `.seg.bak`!
    pub fn open_redundant(data_dir: &Path, collection: &str) -> Result<Self, Error> {
        validate_fts_collection_name(collection)?;
        let seg_p = fts_seg_path(data_dir, collection);
        let bak_p = fts_seg_bak_path(data_dir, collection);

        let open_one = |p: &Path| -> Result<(Mmap, ParsedSegLayout, Vec<String>), Error> {
            let f = File::open(p).map_err(io_err)?;
            let mmap = unsafe { Mmap::map(&f) }.map_err(io_err)?;
            let (layout, fields) = parse_and_verify_seg_metadata(&mmap)?;
            Ok((mmap, layout, fields))
        };

        match (open_one(&seg_p), open_one(&bak_p)) {
            (Ok((pm, pl, pf)), Ok((bm, bl, bf))) => {
                if pl.generation >= bl.generation {
                    let backup = (pl.generation == bl.generation
                        && pl.num_docs == bl.num_docs
                        && pl.total_blocks == bl.total_blocks)
                        .then_some((bm, bl));
                    Ok(Self {
                        primary: pm,
                        primary_layout: pl,
                        backup,
                        fields: pf,
                    })
                } else {
                    Ok(Self {
                        primary: bm,
                        primary_layout: bl,
                        backup: None,
                        fields: bf,
                    })
                }
            }
            (Ok((pm, pl, pf)), Err(_)) => Ok(Self {
                primary: pm,
                primary_layout: pl,
                backup: None,
                fields: pf,
            }),
            (Err(_), Ok((bm, bl, bf))) => Ok(Self {
                primary: bm,
                primary_layout: bl,
                backup: None,
                fields: bf,
            }),
            (Err(e), Err(_)) => Err(e),
        }
    }

    #[inline]
    pub fn generation(&self) -> u64 {
        self.primary_layout.generation
    }

    #[inline]
    pub fn num_docs(&self) -> u32 {
        self.primary_layout.num_docs
    }

    #[inline]
    pub fn unique_terms(&self) -> usize {
        self.primary_layout.nterms as usize
    }

    #[inline]
    fn term_str_at<'a>(bytes: &'a [u8], layout: &ParsedSegLayout, idx: u32) -> &'a str {
        let off = layout.dict_off + (idx as usize) * DICT_STRIDE;
        let str_off = u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap()) as usize;
        let str_len = u16::from_le_bytes(bytes[off + 4..off + 6].try_into().unwrap()) as usize;
        let start = layout.strings_off + str_off;
        std::str::from_utf8(&bytes[start..start + str_len]).unwrap_or("")
    }

    #[inline]
    fn dict_entry_meta(&self, idx: u32) -> (u32, u32, u32) {
        let off = self.primary_layout.dict_off + (idx as usize) * DICT_STRIDE;
        let b = &self.primary[off..off + DICT_STRIDE];
        let doc_freq = u32::from_le_bytes(b[8..12].try_into().unwrap());
        let first_blk = u32::from_le_bytes(b[12..16].try_into().unwrap());
        let blk_cnt = u32::from_le_bytes(b[16..20].try_into().unwrap());
        (doc_freq, first_blk, blk_cnt)
    }

    /// `O(log V)` zero-allocation binary search over the `mmap`'d dictionary!
    pub fn lookup_term(&self, term: &str) -> Option<(u32, u32, u32)> {
        let mut lo = 0u32;
        let mut hi = self.primary_layout.nterms;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let s = Self::term_str_at(&self.primary, &self.primary_layout, mid);
            match s.cmp(term) {
                Ordering::Less => lo = mid + 1,
                Ordering::Greater => hi = mid,
                Ordering::Equal => return Some(self.dict_entry_meta(mid)),
            }
        }
        None
    }

    /// Read and CRC-verify a 128-doc block from primary `.seg`, failing over transparently to
    /// redundant `.seg.bak` if primary suffered block-level bit-rot!
    fn read_verified_block(&self, block_idx: u32) -> Result<(BlockDesc, Vec<DocPostingV3>), Error> {
        let primary_try =
            read_block_desc(&self.primary, &self.primary_layout, block_idx).and_then(|desc| {
                let slice =
                    verify_and_slice_block_payload(&self.primary, &self.primary_layout, &desc)?;
                let entries = decode_block_entries(slice, desc.doc_count)?;
                if entries.last().map(|e| e.doc_id) != Some(desc.last_doc) {
                    return Err(io_err("corrupt LFTS v3 block last_doc invariant"));
                }
                Ok((desc, entries))
            });
        if let Ok(ok) = primary_try {
            return Ok(ok);
        }
        if let Some((ref bak_mmap, ref bak_layout)) = self.backup {
            let desc = read_block_desc(bak_mmap, bak_layout, block_idx)?;
            let slice = verify_and_slice_block_payload(bak_mmap, bak_layout, &desc)?;
            let entries = decode_block_entries(slice, desc.doc_count)?;
            if entries.last().map(|e| e.doc_id) != Some(desc.last_doc) {
                return Err(io_err("corrupt LFTS v3 backup block last_doc invariant"));
            }
            return Ok((desc, entries));
        }
        primary_try
    }

    fn read_verified_desc(&self, block_idx: u32) -> Result<BlockDesc, Error> {
        match read_block_desc(&self.primary, &self.primary_layout, block_idx) {
            Ok(d) => Ok(d),
            Err(e) => {
                if let Some((ref bm, ref bl)) = self.backup {
                    read_block_desc(bm, bl, block_idx)
                } else {
                    Err(e)
                }
            }
        }
    }

    #[inline]
    fn idf(&self, doc_freq: u32) -> f32 {
        let n = self.primary_layout.live_docs.max(1) as f32;
        let df = (doc_freq as f32).min(n);
        (1.0 + (n - df + 0.5) / (df + 0.5)).ln()
    }

    #[inline]
    pub fn live_docs(&self) -> u32 {
        self.primary_layout.live_docs
    }

    #[inline]
    fn idf_with_corpus(total_live_docs: u32, doc_freq: u32) -> f32 {
        let n = total_live_docs.max(1) as f32;
        let df = (doc_freq as f32).min(n);
        (1.0 + (n - df + 0.5) / (df + 0.5)).ln()
    }

    /// Execute Block-Max WAND `BM25F` top-`k` search directly over the cold `mmap` segment
    /// (with per-block `CRC32C` verification & automatic `.seg.bak` block failover)!
    pub fn search_bm25f_wand(&self, query: &str, k: usize) -> Result<Vec<FtsScoredHit>, Error> {
        self.search_bm25f_wand_global(query, k, None)
    }

    fn search_bm25f_wand_global(
        &self,
        query: &str,
        k: usize,
        global_stats: Option<(u32, &FxHashMap<String, u32>)>,
    ) -> Result<Vec<FtsScoredHit>, Error> {
        if k == 0 || self.primary_layout.nterms == 0 {
            return Ok(Vec::new());
        }
        let mut scratch = String::new();
        let lowered = lowercased(query, &mut scratch);
        let mut terms: Vec<(u32, u32, u32, f32)> = Vec::new(); // (eff_df, first_blk, blk_cnt, q_weight)

        for_each_word(lowered, |tok| {
            if let Some(prefix) = tok.strip_suffix('*') {
                if !prefix.is_empty() {
                    let mut lo = 0u32;
                    let mut hi = self.primary_layout.nterms;
                    while lo < hi {
                        let mid = lo + (hi - lo) / 2;
                        if Self::term_str_at(&self.primary, &self.primary_layout, mid) < prefix {
                            lo = mid + 1;
                        } else {
                            hi = mid;
                        }
                    }
                    let mut taken = 0usize;
                    while lo < self.primary_layout.nterms && taken < 64 {
                        let s = Self::term_str_at(&self.primary, &self.primary_layout, lo);
                        if !s.starts_with(prefix) {
                            break;
                        }
                        let (df, fb, bc) = self.dict_entry_meta(lo);
                        let eff_df = global_stats
                            .and_then(|(_, m)| m.get(s).copied())
                            .unwrap_or(df)
                            .max(df);
                        let w = if s == prefix { 1.0 } else { 0.85 };
                        terms.push((eff_df, fb, bc, w));
                        lo += 1;
                        taken += 1;
                    }
                }
            } else if let Some((df, fb, bc)) = self.lookup_term(tok) {
                let eff_df = global_stats
                    .and_then(|(_, m)| m.get(tok).copied())
                    .unwrap_or(df)
                    .max(df);
                terms.push((eff_df, fb, bc, 1.0));
            }
        });

        if terms.is_empty() {
            return Ok(Vec::new());
        }

        let total_live = global_stats
            .map(|(n, _)| n)
            .unwrap_or(self.primary_layout.live_docs);
        let mut heap: BinaryHeap<MinHeapHit> = BinaryHeap::with_capacity(k + 1);
        let mut threshold = 0.0f32;

        if terms.len() == 1 {
            let (df, first_blk, blk_cnt, qw) = terms[0];
            let idf_w = Self::idf_with_corpus(total_live, df) * qw;
            for bi in 0..blk_cnt {
                let desc = self.read_verified_desc(first_blk + bi)?;
                if heap.len() == k && idf_w * desc.max_default_impact < threshold {
                    continue;
                }
                let (_, entries) = self.read_verified_block(first_blk + bi)?;
                for e in entries {
                    threshold = push_top_k(&mut heap, k, e.doc_id, idf_w * e.default_norm_impact);
                }
            }
            return Ok(drain_sorted_hits(heap));
        }

        // Multi-term cold mmap evaluation:
        let mut doc_scores: FxHashMap<u32, f32> = FxHashMap::default();
        for (df, first_blk, blk_cnt, qw) in terms {
            let idf_w = Self::idf_with_corpus(total_live, df) * qw;
            for bi in 0..blk_cnt {
                let (_, entries) = self.read_verified_block(first_blk + bi)?;
                for e in entries {
                    *doc_scores.entry(e.doc_id).or_insert(0.0) += idf_w * e.default_norm_impact;
                }
            }
        }
        for (doc_id, score) in doc_scores {
            push_top_k(&mut heap, k, doc_id, score);
        }
        Ok(drain_sorted_hits(heap))
    }

    /// Exact positional phrase search directly over the cold `mmap` segment!
    pub fn search_phrase(&self, phrase: &str, k: usize) -> Result<Vec<FtsScoredHit>, Error> {
        if k == 0 {
            return Ok(Vec::new());
        }
        let mut scratch = String::new();
        let lowered = lowercased(phrase, &mut scratch);
        let mut term_metas = Vec::new();
        for_each_word(lowered, |tok| {
            let clean = tok.trim_matches('"');
            if !clean.is_empty() {
                term_metas.push(self.lookup_term(clean));
            }
        });
        if term_metas.is_empty() || term_metas.iter().any(Option::is_none) {
            return Ok(Vec::new());
        }
        // Sort query terms by ascending `df` so the rarest term drives intersection (`O-09.1`),
        // while preserving original query position `q_pos` for `verify_positions_in_doc`!
        let mut ordered_metas: Vec<(usize, u32, u32, u32)> = term_metas
            .into_iter()
            .enumerate()
            .map(|(q_pos, m)| {
                let (df, fb, bc) = m.unwrap();
                (q_pos, df, fb, bc)
            })
            .collect();
        ordered_metas.sort_unstable_by_key(|&(_, df, _, _)| df);

        let mut decoded_by_order: Vec<(usize, f32, Vec<DocPostingV3>)> =
            Vec::with_capacity(ordered_metas.len());
        for (q_pos, df, fb, bc) in ordered_metas {
            let mut all = Vec::with_capacity(df as usize);
            for bi in 0..bc {
                let (_, mut entries) = self.read_verified_block(fb + bi)?;
                all.append(&mut entries);
            }
            decoded_by_order.push((q_pos, self.idf(df), all));
        }

        let m = decoded_by_order.len();
        let mut matched: SmallVec<[Option<&DocPostingV3>; 8]> = smallvec::smallvec![None; m];
        let mut idfs_by_qpos: SmallVec<[f32; 8]> = smallvec::smallvec![0.0; m];
        for &(q_pos, idf, _) in &decoded_by_order {
            idfs_by_qpos[q_pos] = idf;
        }
        let mut heap = BinaryHeap::with_capacity(k + 1);

        let seed_q_pos = decoded_by_order[0].0;
        'doc: for seed in &decoded_by_order[0].2 {
            matched[seed_q_pos] = Some(seed);
            for &(q_pos, _, ref list) in &decoded_by_order[1..] {
                match list.binary_search_by_key(&seed.doc_id, |e| e.doc_id) {
                    Ok(pos) => matched[q_pos] = Some(&list[pos]),
                    Err(_) => continue 'doc,
                }
            }
            let (cnt, _) = verify_positions_in_doc(&matched, None, 0, true);
            if cnt > 0 {
                let mut base = 0.0f32;
                for (qi, p) in matched.iter().enumerate() {
                    base += idfs_by_qpos[qi] * p.unwrap().default_norm_impact;
                }
                let score = base * (1.0 + (cnt as f32).ln_1p().max(0.5) * 2.0);
                push_top_k(&mut heap, k, seed.doc_id, score);
            }
        }
        Ok(drain_sorted_hits(heap))
    }
}

/// Scrub every header, dictionary section, and 128-doc posting block of `fts/<col>.seg` and
/// `fts/<col>.seg.bak`. Automatically heals damaged individual blocks or whole files from the
/// surviving twin — or rebuilds both from `fallback_rows_and_fields` if both twins are damaged!
pub fn scrub_and_heal_fts_segment(
    data_dir: &Path,
    collection: &str,
    fallback_rows_and_fields: Option<(u64, &[Row], &[String])>,
) -> Result<FtsSegmentHealthReport, Error> {
    validate_fts_collection_name(collection)?;
    let seg_p = fts_seg_path(data_dir, collection);
    let bak_p = fts_seg_bak_path(data_dir, collection);

    let check_all_blocks = |bytes: &[u8], layout: &ParsedSegLayout| -> Vec<u32> {
        let mut bad = Vec::new();
        for bi in 0..layout.total_blocks {
            let ok = read_block_desc(bytes, layout, bi)
                .and_then(|d| verify_and_slice_block_payload(bytes, layout, &d).map(|_| ()))
                .is_ok();
            if !ok {
                bad.push(bi);
            }
        }
        bad
    };

    let pri_bytes = fs::read(&seg_p).ok();
    let bak_bytes = fs::read(&bak_p).ok();

    let pri_meta = pri_bytes
        .as_deref()
        .and_then(|b| parse_and_verify_seg_metadata(b).ok());
    let bak_meta = bak_bytes
        .as_deref()
        .and_then(|b| parse_and_verify_seg_metadata(b).ok());

    match (pri_bytes, pri_meta, bak_bytes, bak_meta) {
        (Some(mut pb), Some((pl, _)), Some(bb), Some((bl, _)))
            if pl.generation == bl.generation && pb.len() == bb.len() =>
        {
            let bad_pri = check_all_blocks(&pb, &pl);
            let bad_bak = check_all_blocks(&bb, &bl);
            if bad_pri.is_empty() && bad_bak.is_empty() {
                return Ok(FtsSegmentHealthReport {
                    healthy: true,
                    total_terms: pl.nterms as usize,
                    total_blocks: pl.total_blocks as usize,
                    ..Default::default()
                });
            }
            // Attempt granular block-by-block surgery from `.seg.bak` into `.seg`:
            let mut healed_blocks = 0usize;
            let mut unrecoverable = false;
            for &bi in &bad_pri {
                if bad_bak.contains(&bi) {
                    unrecoverable = true;
                    break;
                }
                if let Ok(b_desc) = read_block_desc(&bb, &bl, bi)
                    && verify_and_slice_block_payload(&bb, &bl, &b_desc).is_ok()
                {
                    let desc_off = pl.blocks_off + (bi as usize) * BLOCK_DESC_STRIDE;
                    let pay_start = bl.payloads_off + b_desc.rel_off;
                    let pay_end = pay_start + b_desc.payload_len;
                    if pay_end <= pb.len() && desc_off + BLOCK_DESC_STRIDE <= pb.len() {
                        pb[desc_off..desc_off + BLOCK_DESC_STRIDE]
                            .copy_from_slice(&bb[desc_off..desc_off + BLOCK_DESC_STRIDE]);
                        pb[pay_start..pay_end].copy_from_slice(&bb[pay_start..pay_end]);
                        healed_blocks += 1;
                    } else {
                        unrecoverable = true;
                        break;
                    }
                } else {
                    unrecoverable = true;
                    break;
                }
            }
            if !unrecoverable && check_all_blocks(&pb, &pl).is_empty() {
                if healed_blocks > 0 {
                    write_through_tmp(&seg_p, &seg_p.with_extension("seg.tmp"), &pb)?;
                }
                let mut bak_restored = false;
                if !bad_bak.is_empty() {
                    write_through_tmp(&bak_p, &bak_p.with_extension("bak.tmp"), &pb)?;
                    bak_restored = true;
                }
                return Ok(FtsSegmentHealthReport {
                    healthy: true,
                    total_terms: pl.nterms as usize,
                    total_blocks: pl.total_blocks as usize,
                    blocks_healed_from_bak: healed_blocks,
                    bak_restored_from_primary: bak_restored,
                    ..Default::default()
                });
            }
        }
        (Some(pb), Some((pl, _)), _, _) if check_all_blocks(&pb, &pl).is_empty() => {
            // Primary is 100% healthy; heal missing/corrupt `.seg.bak`!
            write_through_tmp(&bak_p, &bak_p.with_extension("bak.tmp"), &pb)?;
            return Ok(FtsSegmentHealthReport {
                healthy: true,
                total_terms: pl.nterms as usize,
                total_blocks: pl.total_blocks as usize,
                bak_restored_from_primary: true,
                ..Default::default()
            });
        }
        (_, _, Some(bb), Some((bl, _))) if check_all_blocks(&bb, &bl).is_empty() => {
            // Backup is 100% healthy while primary header/dict/blocks failed -> restore primary!
            write_through_tmp(&seg_p, &seg_p.with_extension("seg.tmp"), &bb)?;
            return Ok(FtsSegmentHealthReport {
                healthy: true,
                total_terms: bl.nterms as usize,
                total_blocks: bl.total_blocks as usize,
                primary_restored_from_bak: true,
                ..Default::default()
            });
        }
        _ => {}
    }

    // Both copies missing or suffered overlapping corruption on the exact same block:
    // rebuild cleanly from live `Store` rows if provided!
    if let Some((generation, rows, fields)) = fallback_rows_and_fields {
        let eng = FtsEngineV3::build(rows, fields);
        write_fts_v3_redundant(data_dir, collection, generation, &eng)?;
        let total_blocks = eng.term_postings.iter().map(|t| t.blocks.len()).sum();
        return Ok(FtsSegmentHealthReport {
            healthy: true,
            total_terms: eng.sorted_terms.len(),
            total_blocks,
            rebuilt_from_rows: true,
            ..Default::default()
        });
    }

    Ok(FtsSegmentHealthReport {
        healthy: false,
        ..Default::default()
    })
}

// ============================================================================
// FTS Query DSL 2.0 (`+must`, `-must_not`, `"phrase"`, `"phrase"~slop`, `field:term`)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FtsDslOccur {
    Should,
    Must,
    MustNot,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FtsDslAtom {
    Term(String),
    Phrase { text: String, slop: u32 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FtsDslClause {
    pub occur: FtsDslOccur,
    pub field: Option<String>,
    pub atom: FtsDslAtom,
}

/// Returns `true` when `query` uses structured FTS v3 DSL operators (`"..."`, `~N`, `+`, `-`, `field:`).
pub fn has_fts_v3_dsl(query: &str) -> bool {
    if query.contains('"') {
        return true;
    }
    for raw in query.split_whitespace() {
        if (raw.starts_with('+') || raw.starts_with('-')) && raw.len() > 1 {
            return true;
        }
        if let Some((lhs, rhs)) = raw.split_once(':')
            && !lhs.is_empty()
            && !rhs.is_empty()
            && lhs.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return true;
        }
    }
    false
}

/// Parse a structured FTS v3 DSL query string into [`FtsDslClause`] items.
pub fn parse_fts_dsl(query: &str) -> Vec<FtsDslClause> {
    let bytes = query.as_bytes();
    let mut i = 0usize;
    let mut out = Vec::new();

    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }

        let mut occur = FtsDslOccur::Should;
        if bytes[i] == b'+' && i + 1 < bytes.len() && !bytes[i + 1].is_ascii_whitespace() {
            occur = FtsDslOccur::Must;
            i += 1;
        } else if bytes[i] == b'-' && i + 1 < bytes.len() && !bytes[i + 1].is_ascii_whitespace() {
            occur = FtsDslOccur::MustNot;
            i += 1;
        }

        // Check optional `field:` prefix before `"..."` or bareword
        let mut field: Option<String> = None;
        let scan_start = i;
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
        }
        if i > scan_start && i < bytes.len() && bytes[i] == b':' {
            field = Some(query[scan_start..i].to_ascii_lowercase());
            i += 1;
        } else {
            i = scan_start;
        }

        if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            let phrase_start = i;
            while i < bytes.len() && bytes[i] != b'"' {
                i += 1;
            }
            let phrase_str = query[phrase_start..i].trim().to_string();
            if i < bytes.len() && bytes[i] == b'"' {
                i += 1;
            }
            let mut slop = 0u32;
            if i < bytes.len() && bytes[i] == b'~' {
                i += 1;
                let num_start = i;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                if i > num_start {
                    slop = query[num_start..i].parse::<u32>().unwrap_or(0);
                }
            }
            if !phrase_str.is_empty() {
                out.push(FtsDslClause {
                    occur,
                    field,
                    atom: FtsDslAtom::Phrase {
                        text: phrase_str,
                        slop,
                    },
                });
            }
        } else {
            let tok_start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            let tok = query[tok_start..i].trim();
            if !tok.is_empty() {
                out.push(FtsDslClause {
                    occur,
                    field,
                    atom: FtsDslAtom::Term(tok.to_string()),
                });
            }
        }
    }
    out
}

impl FtsEngineV3 {
    /// Execute a full FTS Query DSL 2.0 query (`+must`, `-must_not`, `"phrase"`, `"phrase"~slop`,
    /// `field:term`, `prefix*`, and `BM25F` Block-Max WAND scoring).
    pub fn search_dsl(&self, query: &str, cfg: &Bm25fConfig, k: usize) -> Vec<FtsScoredHit> {
        if k == 0 {
            return Vec::new();
        }
        if !has_fts_v3_dsl(query) {
            return self.search_bm25f_wand(query, cfg, k);
        }
        let clauses = parse_fts_dsl(query);
        if clauses.is_empty() {
            return Vec::new();
        }

        let cap = (self.num_docs as usize).max(1);
        let eval_clause = |clause: &FtsDslClause| -> FxHashMap<u32, f32> {
            let mut map = FxHashMap::default();
            match &clause.atom {
                FtsDslAtom::Phrase { text, slop } => {
                    let hits = self.search_proximity(
                        text,
                        *slop,
                        *slop == 0,
                        clause.field.as_deref(),
                        cfg,
                        cap,
                    );
                    for h in hits {
                        map.insert(h.doc_id, h.score);
                    }
                }
                FtsDslAtom::Term(raw_tok) => {
                    if let Some(fname) = clause.field.as_deref() {
                        // Field-scoped term or prefix
                        let Some(f_ord) = self.fields.iter().position(|f| f == fname) else {
                            return map;
                        };
                        let f_ord_u8 = f_ord as u8;
                        let mut scratch = String::new();
                        let low = lowercased(raw_tok, &mut scratch);
                        let tids: Vec<u32> = if let Some(pref) = low.strip_suffix('*') {
                            self.expand_prefix_term_ids(pref, 64)
                        } else {
                            self.term_lookup.get(low).copied().into_iter().collect()
                        };
                        // Zero out boosts on all non-target fields so `field:term` scores only `f_ord`!
                        let boosts: SmallVec<[f32; 4]> = self
                            .fields
                            .iter()
                            .enumerate()
                            .map(|(i, f)| if i == f_ord { cfg.boost_for(f) } else { 0.0 })
                            .collect();
                        for tid in tids {
                            let tp = &self.term_postings[tid as usize];
                            let idf = self.idf(tp.doc_freq);
                            for blk in &tp.blocks {
                                for e in &blk.entries {
                                    if e.field_tfs.iter().any(|&(fo, _)| fo == f_ord_u8) {
                                        let sc = idf * self.score_posting_custom(e, cfg, &boosts);
                                        *map.entry(e.doc_id).or_insert(0.0) += sc;
                                    }
                                }
                            }
                        }
                    } else {
                        for h in self.search_bm25f_wand(raw_tok, cfg, cap) {
                            map.insert(h.doc_id, h.score);
                        }
                    }
                }
            }
            map
        };

        let mut must_docs: Option<FxHashMap<u32, f32>> = None;
        let mut should_scores: FxHashMap<u32, f32> = FxHashMap::default();
        let mut banned_docs: FxHashSet<u32> = FxHashSet::default();
        let mut saw_positive = false;

        for clause in &clauses {
            match clause.occur {
                FtsDslOccur::Must => {
                    saw_positive = true;
                    let m = eval_clause(clause);
                    must_docs = Some(match must_docs.take() {
                        None => m,
                        Some(mut prev) => {
                            prev.retain(|doc, sc| {
                                if let Some(&add) = m.get(doc) {
                                    *sc += add;
                                    true
                                } else {
                                    false
                                }
                            });
                            prev
                        }
                    });
                }
                FtsDslOccur::Should => {
                    saw_positive = true;
                    let m = eval_clause(clause);
                    for (doc, sc) in m {
                        *should_scores.entry(doc).or_insert(0.0) += sc;
                    }
                }
                FtsDslOccur::MustNot => {
                    let m = eval_clause(clause);
                    banned_docs.extend(m.keys().copied());
                }
            }
        }

        if !saw_positive {
            return Vec::new();
        }

        let mut heap = BinaryHeap::with_capacity(k + 1);
        match must_docs {
            Some(must) => {
                for (doc, base_sc) in must {
                    if banned_docs.contains(&doc) {
                        continue;
                    }
                    let extra = should_scores.get(&doc).copied().unwrap_or(0.0);
                    push_top_k(&mut heap, k, doc, base_sc + extra);
                }
            }
            None => {
                for (doc, sc) in should_scores {
                    if banned_docs.contains(&doc) {
                        continue;
                    }
                    push_top_k(&mut heap, k, doc, sc);
                }
            }
        }

        drain_sorted_hits(heap)
    }
}

// ============================================================================
// Wave 5: SIMD-Accelerated StreamVByte Posting Codecs & Tiered LSM-FTS Engine
// ============================================================================

#[inline(always)]
const fn svb_byte_len(v: u32) -> u8 {
    if v < (1 << 8) {
        1
    } else if v < (1 << 16) {
        2
    } else if v < (1 << 24) {
        3
    } else {
        4
    }
}

/// Compile-time `256`-entry lookup table mapping every 8-bit StreamVByte control byte
/// `((len0 - 1) | ((len1 - 1) << 2) | ((len2 - 1) << 4) | ((len3 - 1) << 6))`
/// to `(total_data_bytes, [len0, len1, len2, len3], [off0, off1, off2, off3])`
/// and a `16`-byte shuffle mask for branchless `aarch64` NEON `vtbl1_u8` / `x86_64` SSSE3 `pshufb`.
const SVB_DECODE_TABLE: [(u8, [u8; 4], [u8; 4], [u8; 16]); 256] = {
    let mut tbl = [(0u8, [0u8; 4], [0u8; 4], [0xFFu8; 16]); 256];
    let mut ctrl = 0usize;
    while ctrl < 256 {
        let l0 = ((ctrl & 0x03) + 1) as u8;
        let l1 = (((ctrl >> 2) & 0x03) + 1) as u8;
        let l2 = (((ctrl >> 4) & 0x03) + 1) as u8;
        let l3 = (((ctrl >> 6) & 0x03) + 1) as u8;
        let o0 = 0u8;
        let o1 = l0;
        let o2 = l0 + l1;
        let o3 = l0 + l1 + l2;
        let total = o3 + l3;

        let mut shuf = [0xFFu8; 16];
        let lens = [l0, l1, l2, l3];
        let offs = [o0, o1, o2, o3];
        let mut lane = 0usize;
        while lane < 4 {
            let mut b = 0u8;
            while b < lens[lane] {
                shuf[lane * 4 + (b as usize)] = offs[lane] + b;
                b += 1;
            }
            lane += 1;
        }
        tbl[ctrl] = (total, lens, offs, shuf);
        ctrl += 1;
    }
    tbl
};

/// Encode a slice of `u32` integers using **StreamVByte** (`1`-byte control tag per `4` values
/// stored in a contiguous control stream followed by packed `1..=4` byte LE values).
pub fn streamvbyte_encode_u32(vals: &[u32], out: &mut Vec<u8>) {
    let n = vals.len();
    let ctrl_len = n.div_ceil(4);
    let ctrl_start = out.len();
    out.resize(ctrl_start + ctrl_len, 0);
    out.reserve(n * 2);

    let mut group_idx = 0usize;
    let mut chunks = vals.chunks_exact(4);
    for q in &mut chunks {
        let l0 = svb_byte_len(q[0]);
        let l1 = svb_byte_len(q[1]);
        let l2 = svb_byte_len(q[2]);
        let l3 = svb_byte_len(q[3]);
        out[ctrl_start + group_idx] =
            (l0 - 1) | ((l1 - 1) << 2) | ((l2 - 1) << 4) | ((l3 - 1) << 6);
        group_idx += 1;
        out.extend_from_slice(&q[0].to_le_bytes()[..l0 as usize]);
        out.extend_from_slice(&q[1].to_le_bytes()[..l1 as usize]);
        out.extend_from_slice(&q[2].to_le_bytes()[..l2 as usize]);
        out.extend_from_slice(&q[3].to_le_bytes()[..l3 as usize]);
    }
    let rem = chunks.remainder();
    if !rem.is_empty() {
        let mut ctrl = 0u8;
        for (lane, &v) in rem.iter().enumerate() {
            let l = svb_byte_len(v);
            ctrl |= (l - 1) << (lane * 2);
            out.extend_from_slice(&v.to_le_bytes()[..l as usize]);
        }
        out[ctrl_start + group_idx] = ctrl;
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn svb_decode_quad_neon(data_ptr: *const u8, shuf: &[u8; 16]) -> [u32; 4] {
    use std::arch::aarch64::*;
    unsafe {
        let raw = vld1q_u8(data_ptr);
        let idx = vld1q_u8(shuf.as_ptr());
        // `vqtbl1q_u8` maps out-of-range indices (`0xFF`) to `0x00`, zero-extending 1/2/3-byte ints!
        let unpacked = vreinterpretq_u32_u8(vqtbl1q_u8(raw, idx));
        let mut res = [0u32; 4];
        vst1q_u32(res.as_mut_ptr(), unpacked);
        res
    }
}

#[inline(always)]
fn read_svb_lane_scalar(slice: &[u8], len: u8) -> u32 {
    match len {
        1 => slice[0] as u32,
        2 => u16::from_le_bytes([slice[0], slice[1]]) as u32,
        3 => (slice[0] as u32) | ((slice[1] as u32) << 8) | ((slice[2] as u32) << 16),
        _ => u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]),
    }
}

/// Decode `count` `u32` integers encoded by [`streamvbyte_encode_u32`] from `input`, appending
/// them to `out` and returning the exact number of bytes consumed from `input`.
///
/// Uses `aarch64` NEON `vqtbl1q_u8` 16-byte register table-lookup vectorization whenever at least
/// 16 bytes remain in the data stream, falling back cleanly to bounds-checked scalar tail reads.
pub fn streamvbyte_decode_u32(
    input: &[u8],
    count: usize,
    out: &mut Vec<u32>,
) -> Result<usize, Error> {
    if count == 0 {
        return Ok(0);
    }
    let ctrl_len = count.div_ceil(4);
    if input.len() < ctrl_len {
        return Err(io_err("truncated streamvbyte control header"));
    }
    let ctrls = &input[..ctrl_len];
    let data = &input[ctrl_len..];
    let mut dpos = 0usize;
    out.reserve(count);

    let full_quads = count / 4;
    #[cfg(target_arch = "aarch64")]
    let has_neon = std::arch::is_aarch64_feature_detected!("neon");

    for &ctrl in &ctrls[..full_quads] {
        let (step, lens, offs, ref shuf) = SVB_DECODE_TABLE[ctrl as usize];
        let step_usize = step as usize;
        if dpos + step_usize > data.len() {
            return Err(io_err("truncated streamvbyte quad payload"));
        }
        #[cfg(target_arch = "aarch64")]
        if has_neon && dpos + 16 <= data.len() {
            // SAFETY: `dpos + 16 <= data.len()` verified above and `neon` feature checked.
            let quad = unsafe { svb_decode_quad_neon(data.as_ptr().add(dpos), shuf) };
            out.extend_from_slice(&quad);
            dpos += step_usize;
            continue;
        }
        let _ = shuf;
        let base = &data[dpos..dpos + step_usize];
        out.push(read_svb_lane_scalar(&base[offs[0] as usize..], lens[0]));
        out.push(read_svb_lane_scalar(&base[offs[1] as usize..], lens[1]));
        out.push(read_svb_lane_scalar(&base[offs[2] as usize..], lens[2]));
        out.push(read_svb_lane_scalar(&base[offs[3] as usize..], lens[3]));
        dpos += step_usize;
    }

    let rem = count % 4;
    if rem > 0 {
        let ctrl = ctrls[full_quads];
        let (_, lens, _, _) = SVB_DECODE_TABLE[ctrl as usize];
        for &l in &lens[..rem] {
            let lu = l as usize;
            if dpos + lu > data.len() {
                return Err(io_err("truncated streamvbyte tail payload"));
            }
            out.push(read_svb_lane_scalar(&data[dpos..dpos + lu], l));
            dpos += lu;
        }
    }

    Ok(ctrl_len + dpos)
}

/// Encode sorted monotonically non-decreasing `doc_ids` as delta-compressed **StreamVByte**.
pub fn streamvbyte_encode_deltas(sorted_ids: &[u32], out: &mut Vec<u8>) {
    if sorted_ids.is_empty() {
        return;
    }
    let mut deltas = Vec::with_capacity(sorted_ids.len());
    let mut prev = 0u32;
    for (i, &id) in sorted_ids.iter().enumerate() {
        let d = if i == 0 { id } else { id.wrapping_sub(prev) };
        deltas.push(d);
        prev = id;
    }
    streamvbyte_encode_u32(&deltas, out);
}

/// Decode `count` delta-compressed **StreamVByte** `doc_ids` back into ascending `u32` IDs.
pub fn streamvbyte_decode_deltas(
    input: &[u8],
    count: usize,
    out: &mut Vec<u32>,
) -> Result<usize, Error> {
    let start_idx = out.len();
    let consumed = streamvbyte_decode_u32(input, count, out)?;
    let mut acc = 0u32;
    for slot in &mut out[start_idx..] {
        acc = acc
            .checked_add(*slot)
            .ok_or_else(|| io_err("streamvbyte delta prefix-sum overflow"))?;
        *slot = acc;
    }
    Ok(consumed)
}

/// Metadata and `Arc<MmapFtsSegment>` handle for a single immutable run in [`LsmFtsIndex`].
#[derive(Debug, Clone)]
pub struct LsmFtsRun {
    pub level: u8,
    pub run_seq: u64,
    pub base_doc_id: u32,
    pub num_docs: u32,
    pub seg_stem: String,
    pub segment: Arc<MmapFtsSegment>,
}

/// Immutable FTS runs with atomic publication and background tier compaction.
#[derive(Debug)]
pub struct LsmFtsIndex {
    core: Arc<LsmCore>,
    max_runs_per_level: usize,
    worker: std::sync::Mutex<Option<CompactionWorker>>,
}

#[derive(Debug)]
struct CompactionWorker {
    tx: std::sync::mpsc::Sender<CompactionCommand>,
    queued: Arc<std::sync::atomic::AtomicBool>,
    handle: std::thread::JoinHandle<()>,
}

#[derive(Debug)]
enum CompactionCommand {
    Maintain(usize),
    Wait(std::sync::mpsc::Sender<Result<(), Error>>),
}

#[derive(Debug)]
struct LsmCore {
    data_dir: PathBuf,
    collection: String,
    fields: Vec<String>,
    state: std::sync::RwLock<LsmState>,
    next_seq: std::sync::atomic::AtomicU64,
    compact: std::sync::Mutex<()>,
    #[cfg(test)]
    before_compacted_open: std::sync::Mutex<Option<OpenHook>>,
}

#[cfg(test)]
#[derive(Debug)]
enum OpenHook {
    RemoveCopies,
    Pause(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>),
}

#[derive(Debug, Clone, Default)]
struct LsmState {
    next_doc_id: u32,
    runs: Vec<StoredRun>,
    tombstones: Arc<FxHashSet<u32>>,
    /// Segment stems dropped by a manifest that was published but not yet
    /// durably synced. A crash may still restore the previous manifest, so the
    /// files stay until a later manifest save proves its rename reached the disk.
    retired: Vec<String>,
}

#[derive(Debug, Clone)]
struct StoredRun {
    info: LsmFtsRun,
    /// Optional dense local->global `doc_id` mapping for compacted sparse runs (eliminates gap-padding RAM blowup!).
    /// When `None`, global `doc_id` is `info.base_doc_id + local_doc_id`.
    doc_ids: Option<Arc<[u32]>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedLsmRun {
    level: u8,
    run_seq: u64,
    base_doc_id: u32,
    num_docs: u32,
    seg_stem: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    doc_ids: Option<Vec<u32>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PersistedLsmManifest {
    next_doc_id: u32,
    next_seq: u64,
    fields: Vec<String>,
    runs: Vec<PersistedLsmRun>,
    tombstones: Vec<u32>,
}

// A rename can be visible even when its directory sync fails. Callers must retain
// the published state and every file needed by either manifest in that case.
enum ManifestSaveError {
    BeforePublication(Error),
    Published(Error),
}

impl LsmCore {
    fn manifest_path(data_dir: &Path, collection: &str) -> PathBuf {
        let safe = collection.replace(['/', '\\', '\0'], "_");
        data_dir.join(FTS_DIR).join(format!("{safe}_lsm_manifest.json"))
    }

    fn save_manifest(&self, state: &mut LsmState) -> Result<(), ManifestSaveError> {
        let mut tombstones: Vec<u32> = state.tombstones.iter().copied().collect();
        tombstones.sort_unstable();
        let persisted = PersistedLsmManifest {
            next_doc_id: state.next_doc_id,
            next_seq: self.next_seq.load(std::sync::atomic::Ordering::Relaxed),
            fields: self.fields.clone(),
            runs: state
                .runs
                .iter()
                .map(|r| PersistedLsmRun {
                    level: r.info.level,
                    run_seq: r.info.run_seq,
                    base_doc_id: r.info.base_doc_id,
                    num_docs: r.info.num_docs,
                    seg_stem: r.info.seg_stem.clone(),
                    doc_ids: r.doc_ids.as_ref().map(|ids| ids.to_vec()),
                })
                .collect(),
            tombstones,
        };
        let bytes = serde_json::to_vec(&persisted)
            .map_err(|err| ManifestSaveError::BeforePublication(io_err(err)))?;
        let dst = Self::manifest_path(&self.data_dir, &self.collection);
        let tmp = dst.with_extension("json.tmp");
        let dir = self.data_dir.join(FTS_DIR);
        // Segment contents are already synced; persist their names before referencing them.
        crate::persist::sync_dir_checked(&dir).map_err(ManifestSaveError::BeforePublication)?;
        write_through_tmp(&dst, &tmp, &bytes).map_err(ManifestSaveError::BeforePublication)?;
        // Victims may only be removed after the manifest rename is durable.
        crate::persist::sync_dir_checked(&dir).map_err(ManifestSaveError::Published)?;
        // A durable manifest is the one recovery reads, so segments it no longer
        // references can go. A failed post-sync keeps them in `retired`.
        for stem in std::mem::take(&mut state.retired) {
            self.remove_files(&stem);
        }
        Ok(())
    }

    fn remove_files(&self, stem: &str) {
        let _ = fs::remove_file(fts_seg_path(&self.data_dir, stem));
        let _ = fs::remove_file(fts_seg_bak_path(&self.data_dir, stem));
    }

    fn build_run(&self, level: u8, rows: &[Row]) -> Result<LsmFtsRun, Error> {
        let engine = FtsEngineV3::build(rows, &self.fields);
        self.write_and_open_engine_run(level, &engine)
    }

    fn write_and_open_engine_run(&self, level: u8, engine: &FtsEngineV3) -> Result<LsmFtsRun, Error> {
        let seq = self
            .next_seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let stem = format!("{}_lsm_L{level}_{seq:06}", self.collection);
        let segment = write_fts_v3_redundant(&self.data_dir, &stem, seq, engine).and_then(|()| {
            #[cfg(test)]
            if level > 0
                && let Some(hook) = self.before_compacted_open.lock().unwrap().take()
            {
                match hook {
                    OpenHook::RemoveCopies => self.remove_files(&stem),
                    OpenHook::Pause(entered, gate) => {
                        entered.send(()).unwrap();
                        let _ = gate.recv();
                    }
                }
            }
            MmapFtsSegment::open_redundant(&self.data_dir, &stem)
        });
        match segment {
            Ok(segment) => Ok(LsmFtsRun {
                level,
                run_seq: seq,
                base_doc_id: 0,
                num_docs: engine.num_docs,
                seg_stem: stem,
                segment: Arc::new(segment),
            }),
            Err(err) => {
                self.remove_files(&stem);
                Err(err)
            }
        }
    }

    /// Merge victim `MmapFtsSegment`s directly from `mmap` posting blocks without holding `Arc<[Row]>` in RAM
    /// and without allocating gap-padding dummy rows!
    fn merge_victim_segments_dense(
        &self,
        victims: &[StoredRun],
        deleted: &FxHashSet<u32>,
    ) -> Result<Option<(FtsEngineV3, u32, Option<Arc<[u32]>>)>, Error> {
        let mut actual_fields = self.fields.clone();
        if !actual_fields.iter().any(|f| f == "snippet") {
            actual_fields.push("snippet".to_string());
        }
        let mut global_to_local: FxHashMap<u32, u32> = FxHashMap::default();
        let mut dense_global_ids: Vec<u32> = Vec::new();
        for v in victims {
            let n_local = v.info.segment.num_docs();
            for local_id in 0..n_local {
                let global_id = match &v.doc_ids {
                    Some(map) => match map.get(local_id as usize) {
                        Some(&gid) => gid,
                        None => continue,
                    },
                    None => v.info.base_doc_id + local_id,
                };
                if !deleted.contains(&global_id) && !global_to_local.contains_key(&global_id) {
                    dense_global_ids.push(global_id);
                    global_to_local.insert(global_id, 0);
                }
            }
        }
        if dense_global_ids.is_empty() {
            return Ok(None);
        }
        dense_global_ids.sort_unstable();
        for (local_idx, &gid) in dense_global_ids.iter().enumerate() {
            global_to_local.insert(gid, local_idx as u32);
        }

        let mut merged_terms: FxHashMap<Arc<str>, Vec<DocPostingV3>> = FxHashMap::default();
        let mut live_doc_seen = vec![false; dense_global_ids.len()];

        for v in victims {
            let seg = &v.info.segment;
            let nterms = seg.primary_layout.nterms;
            for tid in 0..nterms {
                let term_s = MmapFtsSegment::term_str_at(&seg.primary, &seg.primary_layout, tid);
                let (_, fb, bc) = seg.dict_entry_meta(tid);
                let term_arc: Arc<str> = Arc::from(term_s);
                let list = merged_terms.entry(term_arc).or_default();
                for bi in 0..bc {
                    let (_, entries) = seg.read_verified_block(fb + bi)?;
                    for mut e in entries {
                        let global_id = match &v.doc_ids {
                            Some(map) => match map.get(e.doc_id as usize) {
                                Some(&gid) => gid,
                                None => continue,
                            },
                            None => v.info.base_doc_id + e.doc_id,
                        };
                        if let Some(&new_local) = global_to_local.get(&global_id) {
                            e.doc_id = new_local;
                            live_doc_seen[new_local as usize] = true;
                            list.push(e);
                        }
                    }
                }
            }
        }

        let num_docs = dense_global_ids.len() as u32;
        let live_docs = live_doc_seen.iter().filter(|&&b| b).count() as u32;
        let mut pairs: Vec<(Arc<str>, Vec<DocPostingV3>)> = merged_terms
            .into_iter()
            .filter(|(_, docs)| !docs.is_empty())
            .collect();
        pairs.sort_unstable_by(|a, b| a.0.cmp(&b.0));

        let mut sorted_terms = Vec::with_capacity(pairs.len());
        let mut term_postings = Vec::with_capacity(pairs.len());
        let mut term_lookup = FxHashMap::with_capacity_and_hasher(pairs.len(), Default::default());

        for (tid, (term, mut docs)) in pairs.into_iter().enumerate() {
            docs.sort_unstable_by_key(|d| d.doc_id);
            docs.dedup_by_key(|d| d.doc_id);
            let doc_freq = docs.len() as u32;
            let mut global_max_impact = 0.0f32;
            let mut blocks = Vec::with_capacity(docs.len().div_ceil(WAND_BLOCK_SIZE));
            for chunk in docs.chunks(WAND_BLOCK_SIZE) {
                let last_doc = chunk.last().unwrap().doc_id;
                let mut max_imp = 0.0f32;
                let mut max_raw_tf = 0u32;
                for d in chunk {
                    if d.default_norm_impact > max_imp {
                        max_imp = d.default_norm_impact;
                    }
                    let raw_tf: u32 = d.field_tfs.iter().map(|&(_, c)| c as u32).sum();
                    if raw_tf > max_raw_tf {
                        max_raw_tf = raw_tf;
                    }
                }
                if max_imp > global_max_impact {
                    global_max_impact = max_imp;
                }
                blocks.push(WandBlockV3 {
                    last_doc,
                    max_default_impact: max_imp,
                    max_raw_tf,
                    min_doc_len: 1.0,
                    entries: chunk.to_vec(),
                });
            }
            term_lookup.insert(Arc::clone(&term), tid as u32);
            sorted_terms.push(term);
            term_postings.push(TermPostingsV3 {
                doc_freq,
                global_max_default_impact: global_max_impact,
                blocks,
            });
        }

        let trigrams = TrigramIndex::build(&sorted_terms);
        let nfields = actual_fields.len();
        let avg_field_lens: SmallVec<[f32; 4]> = smallvec::smallvec![1.0; nfields];
        let engine = FtsEngineV3 {
            fields: actual_fields,
            num_docs,
            live_docs: live_docs.max(if sorted_terms.is_empty() { 0 } else { 1 }),
            doc_field_lens: Vec::new(),
            avg_field_lens,
            avg_default_weighted_dl: 1.0,
            sorted_terms,
            term_postings,
            term_lookup,
            trigrams,
        };

        let base = dense_global_ids[0];
        let is_contiguous = dense_global_ids
            .iter()
            .enumerate()
            .all(|(i, &gid)| gid == base + (i as u32));
        let doc_ids_map = if is_contiguous {
            None
        } else {
            Some(Arc::<[u32]>::from(dense_global_ids))
        };
        Ok(Some((engine, base, doc_ids_map)))
    }

    fn compact_tier(&self, level: u8) -> Result<usize, Error> {
        // Only compactors serialize. Writers append fresh runs while the replacement is built.
        let _guard = self.compact.lock().unwrap();
        let (mut victims, deleted) = {
            let state = self.state.read().unwrap();
            let victims: Vec<_> = state
                .runs
                .iter()
                .filter(|r| r.info.level == level)
                .cloned()
                .collect();
            (victims, Arc::clone(&state.tombstones))
        };
        if victims.is_empty() {
            return Ok(0);
        }
        victims.sort_unstable_by_key(|r| r.info.base_doc_id);
        let replacement = match self.merge_victim_segments_dense(&victims, &deleted)? {
            Some((engine, base, doc_ids)) => {
                let mut info = self.write_and_open_engine_run(level.saturating_add(1), &engine)?;
                info.base_doc_id = base;
                Some(StoredRun { info, doc_ids })
            }
            None => None,
        };
        let ids: FxHashSet<_> = victims.iter().map(|r| r.info.run_seq).collect();
        let replacement_stem = replacement.as_ref().map(|r| r.info.seg_stem.clone());
        {
            let mut state = self.state.write().unwrap();
            let mut next_state = (*state).clone();
            next_state.runs.retain(|r| !ids.contains(&r.info.run_seq));
            next_state.runs.extend(replacement);
            // Purge tombstones whose global `doc_id` fell in one of the compacted victims AND was
            // ALREADY known to the compactor (`deleted.contains(&gid)`). Any concurrent `mark_deleted`
            // added while `merge_victim_segments_dense` ran is NOT in `deleted` and MUST remain in
            // `tombstones` so queries continue filtering it out of `replacement`!
            let mut purged_ids: FxHashSet<u32> = FxHashSet::default();
            for v in &victims {
                let n_local = v.info.segment.num_docs();
                for local_id in 0..n_local {
                    let gid = match &v.doc_ids {
                        Some(map) => match map.get(local_id as usize) {
                            Some(&g) => g,
                            None => continue,
                        },
                        None => v.info.base_doc_id + local_id,
                    };
                    if deleted.contains(&gid) {
                        purged_ids.insert(gid);
                    }
                }
            }
            if !purged_ids.is_empty() {
                Arc::make_mut(&mut next_state.tombstones).retain(|id| !purged_ids.contains(id));
            }
            match self.save_manifest(&mut next_state) {
                Ok(()) => *state = next_state,
                Err(ManifestSaveError::BeforePublication(err)) => {
                    drop(state);
                    if let Some(stem) = replacement_stem {
                        self.remove_files(&stem);
                    }
                    return Err(err);
                }
                Err(ManifestSaveError::Published(err)) => {
                    // Match the visible manifest, but retain the victims: a crash may
                    // restore the previous manifest, which still references them. They are
                    // deleted once a later manifest save proves its rename reached the disk.
                    next_state
                        .retired
                        .extend(victims.iter().map(|v| v.info.seg_stem.clone()));
                    *state = next_state;
                    return Err(err);
                }
            }
        }
        for victim in &victims {
            self.remove_files(&victim.info.seg_stem);
        }
        Ok(victims.len())
    }

    fn maintain(&self, limit: usize) -> Result<(), Error> {
        for level in 0..6 {
            if self
                .state
                .read()
                .unwrap()
                .runs
                .iter()
                .filter(|r| r.info.level == level)
                .count()
                > limit
            {
                self.compact_tier(level)?;
            }
        }
        Ok(())
    }
}

impl LsmFtsIndex {
    /// Open or recover an LSM-FTS index in the supplied directory.
    pub fn open(
        data_dir: impl AsRef<Path>,
        collection: impl Into<String>,
        fields: Vec<String>,
    ) -> Result<Self, Error> {
        let collection = collection.into();
        validate_fts_collection_name(&collection)?;
        let data_dir = data_dir.as_ref().to_path_buf();
        fs::create_dir_all(data_dir.join(FTS_DIR)).map_err(io_err)?;
        crate::persist::sync_dir_checked(&data_dir)?;

        let manifest_path = LsmCore::manifest_path(&data_dir, &collection);
        let mut init_state = LsmState::default();
        let mut init_seq = 1u64;
        if manifest_path.exists() {
            let raw = fs::read(&manifest_path).map_err(io_err)?;
            let pm: PersistedLsmManifest = serde_json::from_slice(&raw).map_err(io_err)?;
            init_state.next_doc_id = pm.next_doc_id;
            init_seq = pm.next_seq.max(1);
            let mut tombs = FxHashSet::default();
            for t in pm.tombstones {
                tombs.insert(t);
            }
            init_state.tombstones = Arc::new(tombs);
            for pr in pm.runs {
                let seg = MmapFtsSegment::open_redundant(&data_dir, &pr.seg_stem)?;
                init_seq = init_seq.max(pr.run_seq.saturating_add(1));
                init_state.runs.push(StoredRun {
                    info: LsmFtsRun {
                        level: pr.level,
                        run_seq: pr.run_seq,
                        base_doc_id: pr.base_doc_id,
                        num_docs: pr.num_docs,
                        seg_stem: pr.seg_stem,
                        segment: Arc::new(seg),
                    },
                    doc_ids: pr.doc_ids.map(Arc::from),
                });
            }
        }

        Ok(Self {
            core: Arc::new(LsmCore {
                data_dir,
                collection,
                fields,
                state: std::sync::RwLock::new(init_state),
                next_seq: init_seq.into(),
                compact: Default::default(),
                #[cfg(test)]
                before_compacted_open: Default::default(),
            }),
            max_runs_per_level: 4,
            worker: Default::default(),
        })
    }

    pub fn with_max_runs_per_level(mut self, max_runs: usize) -> Self {
        self.max_runs_per_level = max_runs.max(2);
        self
    }

    pub fn run_count(&self) -> usize {
        self.core.state.read().unwrap().runs.len()
    }

    pub fn runs_at_level(&self, level: u8) -> usize {
        self.core
            .state
            .read()
            .unwrap()
            .runs
            .iter()
            .filter(|r| r.info.level == level)
            .count()
    }

    pub fn snapshot_segments(&self) -> Vec<Arc<MmapFtsSegment>> {
        self.core
            .state
            .read()
            .unwrap()
            .runs
            .iter()
            .map(|r| Arc::clone(&r.info.segment))
            .collect()
    }

    /// Publish the new run immediately. Automatic compaction completes independently;
    /// call wait_for_compaction to observe its outcome.
    pub fn flush_run(&self, rows: &[Row]) -> Result<(u32, u32), Error> {
        let count = u32::try_from(rows.len())
            .map_err(|_| io_err("LSM-FTS run exceeds u32::MAX documents"))?;
        if count == 0 {
            let next = self.core.state.read().unwrap().next_doc_id;
            return Ok((next, next));
        }
        let mut info = self.core.build_run(0, rows)?;
        let (base, end, maintain) = {
            let mut state = self.core.state.write().unwrap();
            let base = state.next_doc_id;
            let Some(end) = base.checked_add(count) else {
                self.core.remove_files(&info.seg_stem);
                return Err(io_err("LSM-FTS global doc_id space overflow"));
            };
            info.base_doc_id = base;
            state.runs.push(StoredRun {
                info,
                doc_ids: None,
            });
            state.next_doc_id = end;
            match self.core.save_manifest(&mut state) {
                Ok(()) => {}
                Err(ManifestSaveError::BeforePublication(err)) => {
                    if let Some(popped) = state.runs.pop() {
                        self.core.remove_files(&popped.info.seg_stem);
                    }
                    state.next_doc_id = base;
                    return Err(err);
                }
                Err(ManifestSaveError::Published(err)) => {
                    // The run may already be referenced on disk. Never delete it or reuse its IDs.
                    return Err(err);
                }
            }
            (
                base,
                end,
                state.runs.iter().filter(|r| r.info.level == 0).count() > self.max_runs_per_level,
            )
        };
        if maintain {
            self.schedule_compaction();
        }
        Ok((base, end))
    }

    fn schedule_compaction(&self) {
        let mut slot = self.worker.lock().unwrap();
        let worker = slot.get_or_insert_with(|| {
            let (tx, rx) = std::sync::mpsc::channel();
            let queued = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let pending = Arc::clone(&queued);
            let core = Arc::clone(&self.core);
            let handle = std::thread::spawn(move || {
                let mut error = None;
                while let Ok(command) = rx.recv() {
                    match command {
                        CompactionCommand::Maintain(limit) => {
                            pending.store(false, std::sync::atomic::Ordering::Release);
                            if let Err(err) = core.maintain(limit) {
                                error = Some(err);
                            }
                        }
                        CompactionCommand::Wait(reply) => {
                            let _ = reply.send(error.take().map_or(Ok(()), Err));
                        }
                    }
                }
            });
            CompactionWorker { tx, handle, queued }
        });
        if !worker
            .queued
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            let _ = worker
                .tx
                .send(CompactionCommand::Maintain(self.max_runs_per_level));
        }
    }

    /// Wait for previously scheduled maintenance and report any compaction failure.
    pub fn wait_for_compaction(&self) -> Result<(), Error> {
        let tx = self.worker.lock().unwrap().as_ref().map(|w| w.tx.clone());
        if let Some(tx) = tx {
            let (reply, result) = std::sync::mpsc::channel();
            tx.send(CompactionCommand::Wait(reply)).map_err(io_err)?;
            result.recv().map_err(io_err)??;
        }
        Ok(())
    }

    /// Persist a tombstone, returning whether it was newly inserted.
    /// A published tombstone is retained if its directory sync fails; retrying
    /// an existing tombstone retries durability before returning `Ok(false)`.
    pub fn mark_deleted(&self, doc_id: u32) -> Result<bool, Error> {
        let mut state = self.core.state.write().unwrap();
        let inserted = Arc::make_mut(&mut state.tombstones).insert(doc_id);
        match self.core.save_manifest(&mut state) {
            Ok(()) => Ok(inserted),
            Err(ManifestSaveError::BeforePublication(err)) => {
                if inserted {
                    Arc::make_mut(&mut state.tombstones).remove(&doc_id);
                }
                Err(err)
            }
            Err(ManifestSaveError::Published(err)) => Err(err),
        }
    }

    /// Force compaction and return its outcome. Searches and flushes can use the same index meanwhile.
    pub fn compact_tier(&self, level: u8) -> Result<usize, Error> {
        self.core.compact_tier(level)
    }

    /// Execute ranked `BM25F` Block-Max WAND search across all active `mmap` runs, aggregating
    /// global corpus `N` and `df` across runs, filtering tombstoned `doc_id`s, and merging top-`k` hits.
    pub fn search_bm25f(&self, query: &str, k: usize) -> Result<Vec<FtsScoredHit>, Error> {
        if k == 0 {
            return Ok(Vec::new());
        }
        let (runs, deleted) = {
            let state = self.core.state.read().unwrap();
            let runs: Vec<_> = state
                .runs
                .iter()
                .map(|r| {
                    (
                        r.info.base_doc_id,
                        r.doc_ids.clone(),
                        Arc::clone(&r.info.segment),
                    )
                })
                .collect();
            (runs, Arc::clone(&state.tombstones))
        };
        if runs.is_empty() {
            return Ok(Vec::new());
        }

        // Aggregate global `live_docs` and per-term `df` across runs so rare-in-L0 / common-in-L1 terms
        // receive globally consistent BM25 IDF weights! Subtract only tombstones that actually match
        // a document still physically present in one of `runs` (never double-subtracting purged or
        // out-of-range tombstones).
        let mut total_live_docs = 0u32;
        let mut unpurged_tombstones_in_runs = 0u32;
        for (base, doc_ids_map, seg) in &runs {
            total_live_docs = total_live_docs.saturating_add(seg.live_docs());
            if !deleted.is_empty() {
                let n_local = seg.num_docs();
                match doc_ids_map {
                    Some(map) => {
                        for &gid in map.iter() {
                            if deleted.contains(&gid) {
                                unpurged_tombstones_in_runs += 1;
                            }
                        }
                    }
                    None => {
                        let end = base.saturating_add(n_local);
                        for &tid in deleted.iter() {
                            if tid >= *base && tid < end {
                                unpurged_tombstones_in_runs += 1;
                            }
                        }
                    }
                }
            }
        }
        total_live_docs = total_live_docs
            .saturating_sub(unpurged_tombstones_in_runs)
            .max(1);

        let mut scratch = String::new();
        let lowered = lowercased(query, &mut scratch);
        let mut global_dfs: FxHashMap<String, u32> = FxHashMap::default();
        for_each_word(lowered, |tok| {
            if let Some(prefix) = tok.strip_suffix('*') {
                if !prefix.is_empty() {
                    for (_, _, seg) in &runs {
                        let mut lo = 0u32;
                        let mut hi = seg.primary_layout.nterms;
                        while lo < hi {
                            let mid = lo + (hi - lo) / 2;
                            if MmapFtsSegment::term_str_at(&seg.primary, &seg.primary_layout, mid)
                                < prefix
                            {
                                lo = mid + 1;
                            } else {
                                hi = mid;
                            }
                        }
                        let mut taken = 0usize;
                        while lo < seg.primary_layout.nterms && taken < 64 {
                            let s =
                                MmapFtsSegment::term_str_at(&seg.primary, &seg.primary_layout, lo);
                            if !s.starts_with(prefix) {
                                break;
                            }
                            let (df, _, _) = seg.dict_entry_meta(lo);
                            *global_dfs.entry(s.to_string()).or_insert(0) += df;
                            lo += 1;
                            taken += 1;
                        }
                    }
                }
            } else if !global_dfs.contains_key(tok) {
                let mut sum_df = 0u32;
                for (_, _, seg) in &runs {
                    if let Some((df, _, _)) = seg.lookup_term(tok) {
                        sum_df = sum_df.saturating_add(df);
                    }
                }
                if sum_df > 0 {
                    global_dfs.insert(tok.to_string(), sum_df);
                }
            }
        });

        let per_run_k = k.saturating_add(deleted.len()).max(32);
        let mut heap: BinaryHeap<MinHeapHit> = BinaryHeap::with_capacity(k + 1);
        let mut seen: FxHashSet<u32> = FxHashSet::default();

        for (base, doc_ids_opt, segment) in runs.into_iter().rev() {
            let hits = segment.search_bm25f_wand_global(
                query,
                per_run_k,
                Some((total_live_docs, &global_dfs)),
            )?;
            for h in hits {
                let global_doc = match &doc_ids_opt {
                    Some(map) => match map.get(h.doc_id as usize) {
                        Some(&gid) => gid,
                        None => continue,
                    },
                    None => base + h.doc_id,
                };
                if deleted.contains(&global_doc) {
                    continue;
                }
                if seen.insert(global_doc) {
                    push_top_k(&mut heap, k, global_doc, h.score);
                }
            }
        }
        Ok(drain_sorted_hits(heap))
    }

    /// Execute exact positional phrase search (`"..."`) across all active `mmap` runs.
    pub fn search_phrase(&self, phrase: &str, k: usize) -> Result<Vec<FtsScoredHit>, Error> {
        self.search_runs(phrase, k, MmapFtsSegment::search_phrase)
    }

    fn search_runs(
        &self,
        query: &str,
        k: usize,
        search: fn(&MmapFtsSegment, &str, usize) -> Result<Vec<FtsScoredHit>, Error>,
    ) -> Result<Vec<FtsScoredHit>, Error> {
        if k == 0 {
            return Ok(Vec::new());
        }
        let (runs, deleted) = {
            let state = self.core.state.read().unwrap();
            let runs: Vec<_> = state
                .runs
                .iter()
                .map(|r| {
                    (
                        r.info.base_doc_id,
                        r.doc_ids.clone(),
                        Arc::clone(&r.info.segment),
                    )
                })
                .collect();
            (runs, Arc::clone(&state.tombstones))
        };
        let per_run_k = k.saturating_add(deleted.len()).max(32);
        let mut heap: BinaryHeap<MinHeapHit> = BinaryHeap::with_capacity(k + 1);
        let mut seen: FxHashSet<u32> = FxHashSet::default();

        for (base, doc_ids_opt, segment) in runs.into_iter().rev() {
            let hits = search(&segment, query, per_run_k)?;
            for h in hits {
                let global_doc = match &doc_ids_opt {
                    Some(map) => match map.get(h.doc_id as usize) {
                        Some(&gid) => gid,
                        None => continue,
                    },
                    None => base + h.doc_id,
                };
                if deleted.contains(&global_doc) {
                    continue;
                }
                if seen.insert(global_doc) {
                    push_top_k(&mut heap, k, global_doc, h.score);
                }
            }
        }
        Ok(drain_sorted_hits(heap))
    }
}

impl Drop for LsmFtsIndex {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.get_mut().unwrap().take() {
            drop(worker.tx);
            let _ = worker.handle.join();
        }
    }
}

#[cfg(test)]
mod lsm_compaction_tests {
    use super::*;

    fn row() -> Row {
        let mut row = Row::new();
        row.insert("title", Cell::from("atomic segment"));
        row
    }

    #[test]
    fn open_retries_parent_directory_sync() {
        use crate::persist::fault_fs::{FaultErrorKind, FaultFs, FaultOp, FaultRule};
        let dir = std::env::temp_dir().join(format!("lin-lsm-parent-sync-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let faults = FaultFs::new();
        let _guard = FaultFs::attach_dir(&dir, &faults);
        faults.add_rule(FaultRule::after(FaultOp::SyncDir, 0, 1, FaultErrorKind::DirSyncFail));
        assert!(LsmFtsIndex::open(&dir, "docs", vec!["title".into()]).is_err());
        faults.clear_rules();
        let index = LsmFtsIndex::open(&dir, "docs", vec!["title".into()]).unwrap();
        index.flush_run(&[row()]).unwrap();
        drop(index);
        let reopened = LsmFtsIndex::open(&dir, "docs", vec!["title".into()]).unwrap();
        assert_ids(&reopened, &[0]);
        drop(reopened);
        fs::remove_dir_all(dir).unwrap();
    }

    fn assert_ids(index: &LsmFtsIndex, expected: &[u32]) {
        for hits in [
            index.search_bm25f("atomic", 10).unwrap(),
            index.search_phrase("atomic segment", 10).unwrap(),
        ] {
            let mut ids: Vec<_> = hits.into_iter().map(|h| h.doc_id).collect();
            ids.sort_unstable();
            assert_eq!(ids, expected);
        }
    }

    fn delete_dir_sync_failure(published: bool) {
        use crate::persist::fault_fs::{FaultErrorKind, FaultFs, FaultOp, FaultRule};
        let dir = std::env::temp_dir().join(format!(
            "lin-lsm-delete-sync-{published}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let open = || LsmFtsIndex::open(&dir, "docs", vec!["title".into()]).unwrap();
        let index = open();
        index.flush_run(&[row()]).unwrap();
        let manifest = LsmCore::manifest_path(&dir, "docs");
        let previous = fs::read(&manifest).unwrap();
        let faults = FaultFs::new();
        let _guard = FaultFs::attach_dir(&dir, &faults);
        faults.add_rule(FaultRule::after(
            FaultOp::SyncDir,
            usize::from(published),
            1,
            FaultErrorKind::DirSyncFail,
        ));
        assert!(index.mark_deleted(0).is_err());
        let expected: &[u32] = if published { &[] } else { &[0] };
        assert_ids(&index, expected);
        assert_ids(&open(), expected);
        assert_eq!(fs::read(&manifest).unwrap() == previous, !published);

        // A retry must perform I/O even when the tombstone was already published.
        // A pre-publication retry failure must not roll back that existing tombstone.
        faults.clear_rules();
        faults.add_rule(FaultRule::after(
            FaultOp::SyncDir,
            0,
            1,
            FaultErrorKind::DirSyncFail,
        ));
        assert!(index.mark_deleted(0).is_err());
        assert_ids(&index, expected);
        assert_ids(&open(), expected);
        faults.clear_rules();
        assert_eq!(index.mark_deleted(0).unwrap(), !published);
        assert!(!index.mark_deleted(0).unwrap());
        assert_ids(&index, &[]);
        drop(index);
        let reopened = open();
        assert_ids(&reopened, &[]);
        assert!(!reopened.mark_deleted(0).unwrap());
        drop(reopened);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn delete_pre_publication_dir_sync_failure() {
        delete_dir_sync_failure(false);
    }

    #[test]
    fn delete_post_publication_dir_sync_failure() {
        delete_dir_sync_failure(true);
    }

    fn dir_sync_failure(compact: bool, published: bool) {
        use crate::persist::fault_fs::{FaultErrorKind, FaultFs, FaultOp, FaultRule};
        let dir = std::env::temp_dir().join(format!(
            "lin-lsm-sync-{compact}-{published}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let open = || {
            LsmFtsIndex::open(&dir, "docs", vec!["title".into()])
                .unwrap()
                .with_max_runs_per_level(10)
        };
        let index = open();
        index.flush_run(&[row()]).unwrap();
        let victims: Vec<_> = index.core.state.read().unwrap().runs
            .iter()
            .map(|r| r.info.seg_stem.clone())
            .collect();
        let manifest = LsmCore::manifest_path(&dir, "docs");
        let previous = fs::read(&manifest).unwrap();
        let faults = FaultFs::new();
        let _guard = FaultFs::attach_dir(&dir, &faults);
        faults.add_rule(FaultRule::after(
            FaultOp::SyncDir,
            usize::from(published),
            1,
            FaultErrorKind::DirSyncFail,
        ));
        let result = if compact {
            index.compact_tier(0).map(|_| ())
        } else {
            index.flush_run(&[row()]).map(|_| ())
        };
        assert!(result.is_err(), "directory sync failure must be reported");
        assert!(faults.operation_log().iter().any(|op| op.injected.is_some()));
        if published {
            assert_ne!(fs::read(&manifest).unwrap(), previous);
        } else {
            assert_eq!(fs::read(&manifest).unwrap(), previous);
        }
        // Even after publication, the old manifest may survive a crash: keep its files.
        for stem in &victims {
            assert!(fts_seg_path(&dir, stem).exists());
            assert!(fts_seg_bak_path(&dir, stem).exists());
        }
        let expected: &[u32] = if !compact && published { &[0, 1] } else { &[0] };
        assert_ids(&index, expected);
        let reopened = open();
        assert_ids(&reopened, expected);
        assert_eq!(reopened.core.state.read().unwrap().next_doc_id, expected.len() as u32);
        drop(reopened);
        faults.clear_rules();
        if compact {
            assert_eq!(index.compact_tier(if published { 1 } else { 0 }).unwrap(), 1);
            // The retained victims are unlinked once a later manifest is durable; only
            // the deferred list can reclaim them after a published-but-unsynced save.
            for stem in &victims {
                assert!(!fts_seg_path(&dir, stem).exists());
                assert!(!fts_seg_bak_path(&dir, stem).exists());
            }
        }
        let next = expected.len() as u32;
        assert_eq!(index.flush_run(&[row()]).unwrap(), (next, next + 1));
        let expected: Vec<_> = (0..=next).collect();
        assert_ids(&index, &expected);
        drop(index);
        assert_ids(&open(), &expected);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn flush_pre_publication_dir_sync_failure() {
        dir_sync_failure(false, false);
    }

    #[test]
    fn flush_post_publication_dir_sync_failure() {
        dir_sync_failure(false, true);
    }

    #[test]
    fn compaction_pre_publication_dir_sync_failure() {
        dir_sync_failure(true, false);
    }

    #[test]
    fn compaction_post_publication_dir_sync_failure() {
        dir_sync_failure(true, true);
    }

    #[test]
    fn failed_compaction_keeps_search_results() {
        let dir = std::env::temp_dir().join(format!("lin-lsm-fault-{}", std::process::id()));
        let index = LsmFtsIndex::open(&dir, "docs", vec!["title".into()]).unwrap();
        index.flush_run(&[row()]).unwrap();
        index.flush_run(&[row()]).unwrap();
        let blocked = fts_seg_path(&dir, "docs_lsm_L1_000003");
        fs::create_dir(&blocked).unwrap();
        assert!(index.compact_tier(0).is_err());
        fs::remove_dir(blocked).unwrap();
        assert_eq!(index.search_bm25f("atomic", 10).unwrap().len(), 2);
        assert_eq!(index.compact_tier(0).unwrap(), 2);
        assert_eq!(index.search_phrase("atomic segment", 10).unwrap().len(), 2);
        drop(index);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_open_keeps_runs_and_allows_retry() {
        let dir = std::env::temp_dir().join(format!("lin-lsm-open-{}", std::process::id()));
        let index = LsmFtsIndex::open(&dir, "docs", vec!["title".into()]).unwrap();
        index.flush_run(&[row(), row()]).unwrap();
        *index.core.before_compacted_open.lock().unwrap() = Some(OpenHook::RemoveCopies);
        assert!(index.compact_tier(0).is_err());
        assert_eq!(index.runs_at_level(0), 1);
        assert_eq!(index.search_phrase("atomic segment", 10).unwrap().len(), 2);
        assert_eq!(index.compact_tier(0).unwrap(), 1);
        assert_eq!(index.search_bm25f("atomic", 10).unwrap().len(), 2);
        drop(index);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn background_compaction_failure_preserves_acknowledged_flush() {
        let dir = std::env::temp_dir().join(format!("lin-lsm-background-{}", std::process::id()));
        let index = LsmFtsIndex::open(&dir, "docs", vec!["title".into()])
            .unwrap()
            .with_max_runs_per_level(2);
        index.flush_run(&[row()]).unwrap();
        index.flush_run(&[row()]).unwrap();
        *index.core.before_compacted_open.lock().unwrap() = Some(OpenHook::RemoveCopies);

        assert_eq!(index.flush_run(&[row()]).unwrap(), (2, 3));
        assert!(index.wait_for_compaction().is_err());
        assert_eq!(index.runs_at_level(0), 3);
        assert_eq!(index.search_bm25f("atomic", 10).unwrap().len(), 3);

        assert_eq!(index.flush_run(&[row()]).unwrap(), (3, 4));
        index.wait_for_compaction().unwrap();
        assert_eq!(index.runs_at_level(1), 1);
        let mut ids: Vec<_> = index
            .search_phrase("atomic segment", 10)
            .unwrap()
            .into_iter()
            .map(|hit| hit.doc_id)
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, [0, 1, 2, 3]);
        drop(index);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reads_and_writes_complete_while_compaction_is_paused() {
        use std::sync::mpsc::channel;
        use std::time::Duration;
        let timeout = Duration::from_secs(10);
        let dir = std::env::temp_dir().join(format!("lin-lsm-concurrent-{}", std::process::id()));
        let index = Arc::new(
            LsmFtsIndex::open(&dir, "docs", vec!["title".into()])
                .unwrap()
                .with_max_runs_per_level(2),
        );
        let (entered, started) = channel();
        let (resume, gate) = channel();
        *index.core.before_compacted_open.lock().unwrap() = Some(OpenHook::Pause(entered, gate));
        index.flush_run(&[row()]).unwrap();
        index.flush_run(&[row()]).unwrap();
        let before = index.snapshot_segments();
        let shared = Arc::clone(&index);
        let (done, completed) = channel();
        let writer = std::thread::spawn(move || {
            assert_eq!(shared.flush_run(&[row()]).unwrap(), (2, 3));
            started.recv_timeout(timeout).unwrap();
            assert_eq!(shared.search_bm25f("atomic", 10).unwrap().len(), 3);
            assert_eq!(shared.flush_run(&[row()]).unwrap(), (3, 4));
            assert!(shared.mark_deleted(1).unwrap());
            let ids = |hits: Vec<FtsScoredHit>| {
                let mut ids: Vec<_> = hits.into_iter().map(|h| h.doc_id).collect();
                ids.sort_unstable();
                ids
            };
            assert_eq!(
                ids(shared.search_phrase("atomic segment", 10).unwrap()),
                [0, 2, 3]
            );
            done.send(()).unwrap();
        });
        let progress = completed.recv_timeout(timeout);
        drop(resume);
        writer.join().unwrap();
        progress.unwrap();
        index.wait_for_compaction().unwrap();
        assert_eq!(index.runs_at_level(1), 1);
        assert_eq!(index.runs_at_level(0), 1);
        let mut ids: Vec<_> = index
            .search_bm25f("atomic", 10)
            .unwrap()
            .into_iter()
            .map(|h| h.doc_id)
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, [0, 2, 3]);
        assert_eq!(before[0].search_bm25f_wand("atomic", 10).unwrap().len(), 1);
        drop(before);
        drop(index);
        fs::remove_dir_all(dir).unwrap();
    }
}
