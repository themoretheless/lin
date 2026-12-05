//! High-performance Compressed Sparse Row / Column (`CsrGraph`) index on dense `u32`
//! vertex IDs (`Vid`), bitset-driven visited sets, sorted neighbor set intersections,
//! and zero-copy memory-mapped cold graph segments (`DiskGraphSegment`, `LGRF\x01` + `LCRC`).
//!
//! Key invariant: Vertex IDs `0..V` are assigned in strictly ascending UTF-8 lexicographical
//! order (`vertex_str(u) < vertex_str(v)` iff `u < v`), and every CSR/CSC neighbor slice
//! `&[u32]` is sorted ascending without duplicates. Consequently:
//! - Iterating `u32` neighbors or `VisitedBitset` `1`-bits yields canonically sorted `&str`
//!   keys in `O(1)` per item with zero string comparisons and zero sorting allocations.
//! - Intersecting two neighbor slices (triangles / WCOJ) reduces to sorted `&[u32]` merge/gallop.
//! - Cold `mmap` segments resolve string vertex keys in `O(log V)` via binary search over
//!   the mapped string table with zero heap allocations.

use std::cmp::Ordering;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use memmap2::Mmap;
use rustc_hash::FxHashMap;

use crate::crc::hardware_crc32c;
use crate::error::Error;
use crate::store::{Cell, Edge};

pub type Vid = u32;
pub type RelId = u16;

const COLD_GRAPH_MAGIC: [u8; 8] = *b"LGRF\x01\x00\x00\x00";
const TRAILER_MAGIC: [u8; 4] = *b"LCRC";
const HEADER_SIZE: usize = 64;
const REL_DIR_ENTRY_SIZE: usize = 64;
const TRAILER_SIZE: usize = 8;

/// Dense `u64`-word bitset for tracking visited `Vid`s (`0..num_vertices`).
#[derive(Debug, Clone)]
pub struct VisitedBitset {
    words: Vec<u64>,
    len_bits: usize,
    count: usize,
}

impl VisitedBitset {
    #[inline]
    pub fn with_vertices(num_vertices: usize) -> Self {
        let num_words = num_vertices.div_ceil(64);
        Self {
            words: vec![0u64; num_words],
            len_bits: num_vertices,
            count: 0,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.count
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    #[inline]
    pub fn capacity_vertices(&self) -> usize {
        self.len_bits
    }

    #[inline]
    pub fn clear(&mut self) {
        self.words.fill(0);
        self.count = 0;
    }

    #[inline]
    pub fn contains(&self, vid: Vid) -> bool {
        let idx = vid as usize;
        if idx >= self.len_bits {
            return false;
        }
        let word = self.words[idx >> 6];
        ((word >> (idx & 63)) & 1) != 0
    }

    /// Mark `vid` visited; returns `true` iff it was not previously set.
    #[inline]
    pub fn insert(&mut self, vid: Vid) -> bool {
        let idx = vid as usize;
        if idx >= self.len_bits {
            return false;
        }
        let mask = 1u64 << (idx & 63);
        let slot = &mut self.words[idx >> 6];
        let prev = *slot;
        if (prev & mask) != 0 {
            return false;
        }
        *slot = prev | mask;
        self.count += 1;
        true
    }

    /// Iterate all set `Vid`s in strictly ascending (= lexicographical string!) order.
    #[inline]
    pub fn iter_ones(&self) -> VisitedOnesIter<'_> {
        VisitedOnesIter {
            words: &self.words,
            word_idx: 0,
            cur_word: self.words.first().copied().unwrap_or(0),
        }
    }
}

pub struct VisitedOnesIter<'a> {
    words: &'a [u64],
    word_idx: usize,
    cur_word: u64,
}

impl Iterator for VisitedOnesIter<'_> {
    type Item = Vid;

    #[inline]
    fn next(&mut self) -> Option<Vid> {
        while self.cur_word == 0 {
            self.word_idx += 1;
            if self.word_idx >= self.words.len() {
                return None;
            }
            self.cur_word = self.words[self.word_idx];
        }
        let tz = self.cur_word.trailing_zeros();
        self.cur_word &= self.cur_word - 1;
        Some(((self.word_idx as u32) << 6) + tz)
    }
}

/// Stack-inline visited set for point/shallow walks (`<= 32` vertices) that spills
/// into a dense [`VisitedBitset`] on broader expansions — zero heap alloc on point walks!
pub struct AdaptiveVisitedVids {
    num_vertices: usize,
    inline: smallvec::SmallVec<[Vid; 32]>,
    bitset: Option<VisitedBitset>,
}

impl AdaptiveVisitedVids {
    #[inline]
    pub fn new(num_vertices: usize) -> Self {
        Self {
            num_vertices,
            inline: smallvec::SmallVec::new(),
            bitset: None,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        match &self.bitset {
            Some(bs) => bs.len(),
            None => self.inline.len(),
        }
    }

    #[inline]
    pub fn contains(&self, vid: Vid) -> bool {
        match &self.bitset {
            Some(bs) => bs.contains(vid),
            None => self.inline.contains(&vid),
        }
    }

    #[inline]
    pub fn insert(&mut self, vid: Vid) -> bool {
        if let Some(bs) = &mut self.bitset {
            return bs.insert(vid);
        }
        if self.inline.contains(&vid) {
            return false;
        }
        if self.inline.len() < 32 {
            self.inline.push(vid);
            return true;
        }
        let mut bs = VisitedBitset::with_vertices(self.num_vertices);
        for &v in &self.inline {
            bs.insert(v);
        }
        self.inline.clear();
        bs.insert(vid);
        self.bitset = Some(bs);
        true
    }
}

/// Intersect two strictly ascending `&[Vid]` slices using linear merge or galloping
/// binary search when slice sizes are skewed (`>= 8x`), invoking `on_hit` for each match.
#[inline]
pub fn intersect_sorted_vids(a: &[Vid], b: &[Vid], mut on_hit: impl FnMut(Vid)) {
    if a.is_empty() || b.is_empty() {
        return;
    }
    if a.len() > b.len() {
        return intersect_sorted_vids(b, a, on_hit);
    }
    if b.len() >= a.len().saturating_mul(8) {
        let mut lo = 0usize;
        for &x in a {
            if lo >= b.len() {
                break;
            }
            match b[lo..].binary_search(&x) {
                Ok(pos) => {
                    on_hit(x);
                    lo += pos + 1;
                }
                Err(pos) => {
                    lo += pos;
                }
            }
        }
        return;
    }
    let mut i = 0usize;
    let mut j = 0usize;
    while i < a.len() && j < b.len() {
        let va = a[i];
        let vb = b[j];
        match va.cmp(&vb) {
            Ordering::Less => i += 1,
            Ordering::Greater => j += 1,
            Ordering::Equal => {
                on_hit(va);
                i += 1;
                j += 1;
            }
        }
    }
}

/// Per-relation Compressed Sparse Row (forward) and Compressed Sparse Column (reverse).
#[derive(Debug, Clone)]
pub struct RelCsr {
    pub rel: Arc<str>,
    pub edge_count: usize,
    pub distinct_sources: usize,
    pub distinct_targets: usize,
    pub max_out_degree: usize,
    pub max_in_degree: usize,
    pub fwd_offsets: Box<[u32]>,
    pub fwd_targets: Box<[Vid]>,
    pub rev_offsets: Box<[u32]>,
    pub rev_sources: Box<[Vid]>,
}

impl RelCsr {
    #[inline]
    pub fn out_neighbors(&self, vid: Vid) -> &[Vid] {
        let u = vid as usize;
        if u + 1 >= self.fwd_offsets.len() {
            return &[];
        }
        let start = self.fwd_offsets[u] as usize;
        let end = self.fwd_offsets[u + 1] as usize;
        &self.fwd_targets[start..end]
    }

    #[inline]
    pub fn in_neighbors(&self, vid: Vid) -> &[Vid] {
        let u = vid as usize;
        if u + 1 >= self.rev_offsets.len() {
            return &[];
        }
        let start = self.rev_offsets[u] as usize;
        let end = self.rev_offsets[u + 1] as usize;
        &self.rev_sources[start..end]
    }

    #[inline]
    pub fn neighbors(&self, vid: Vid, reverse: bool) -> &[Vid] {
        if reverse {
            self.in_neighbors(vid)
        } else {
            self.out_neighbors(vid)
        }
    }

    #[inline]
    pub fn has_edge(&self, src: Vid, dst: Vid) -> bool {
        let out = self.out_neighbors(src);
        let inn = self.in_neighbors(dst);
        if out.len() <= inn.len() {
            out.binary_search(&dst).is_ok()
        } else {
            inn.binary_search(&src).is_ok()
        }
    }
}

/// Sealed, immutable Compressed Sparse Row + Column graph snapshot shared zero-copy
/// across `Store`, `ReadDb`, and `GraphSnapshotCursor`.
#[derive(Debug, Default)]
pub struct CsrGraph {
    vertex_keys: Box<[Arc<str>]>,
    vertex_to_id: FxHashMap<Arc<str>, Vid>,
    rels: Box<[RelCsr]>,
    rel_to_id: FxHashMap<Arc<str>, RelId>,
    total_edges: usize,
}

impl CsrGraph {
    /// Build a deduplicated, lexicographically indexed CSR + CSC snapshot from hot edges
    /// and an optional memory-mapped cold graph segment.
    pub fn build(hot_edges: &[Edge], cold: Option<&DiskGraphSegment>) -> Arc<Self> {
        let est_edges = hot_edges
            .len()
            .saturating_add(cold.map_or(0, DiskGraphSegment::total_edges));
        if est_edges == 0 {
            return Arc::new(Self::default());
        }

        // 1. Collect unique vertex strings and relation names.
        let mut raw_vertices: Vec<Arc<str>> = Vec::with_capacity(est_edges.saturating_mul(2));
        let mut raw_rels: Vec<Arc<str>> = Vec::with_capacity(8);
        let mut vertex_seen: FxHashMap<&str, ()> =
            FxHashMap::with_capacity_and_hasher(est_edges, Default::default());
        let mut rel_seen: FxHashMap<&str, ()> = FxHashMap::default();

        for e in hot_edges {
            if !vertex_seen.contains_key(e.from.as_str()) {
                vertex_seen.insert(e.from.as_str(), ());
            }
            if !vertex_seen.contains_key(e.to.as_str()) {
                vertex_seen.insert(e.to.as_str(), ());
            }
            if !rel_seen.contains_key(e.rel.as_str()) {
                rel_seen.insert(e.rel.as_str(), ());
            }
        }
        if let Some(cg) = cold {
            for v in 0..cg.num_vertices() as u32 {
                if let Some(s) = cg.vertex_str(v)
                    && !vertex_seen.contains_key(s)
                {
                    vertex_seen.insert(s, ());
                }
            }
            for r in 0..cg.num_rels() {
                if let Some(rn) = cg.rel_name(r as RelId)
                    && !rel_seen.contains_key(rn)
                {
                    rel_seen.insert(rn, ());
                }
            }
        }

        let mut sorted_v_strs: Vec<&str> = vertex_seen.keys().copied().collect();
        sorted_v_strs.sort_unstable();
        for s in sorted_v_strs {
            raw_vertices.push(Arc::from(s));
        }

        let mut sorted_r_strs: Vec<&str> = rel_seen.keys().copied().collect();
        sorted_r_strs.sort_unstable();
        for r in sorted_r_strs {
            raw_rels.push(Arc::from(r));
        }

        let num_vertices = raw_vertices.len();
        let num_rels = raw_rels.len();
        drop(vertex_seen);
        drop(rel_seen);

        let mut vertex_to_id: FxHashMap<Arc<str>, Vid> =
            FxHashMap::with_capacity_and_hasher(num_vertices, Default::default());
        for (i, k) in raw_vertices.iter().enumerate() {
            vertex_to_id.insert(Arc::clone(k), i as Vid);
        }

        let mut rel_to_id: FxHashMap<Arc<str>, RelId> =
            FxHashMap::with_capacity_and_hasher(num_rels, Default::default());
        for (i, r) in raw_rels.iter().enumerate() {
            rel_to_id.insert(Arc::clone(r), i as RelId);
        }

        // 2. Bucket packed `(src_vid << 32) | dst_vid` pairs per relation.
        let mut per_rel_pairs: Vec<Vec<u64>> = vec![Vec::new(); num_rels];
        for e in hot_edges {
            let rid = rel_to_id[e.rel.as_str()] as usize;
            let u = vertex_to_id[e.from.as_str()];
            let v = vertex_to_id[e.to.as_str()];
            per_rel_pairs[rid].push(((u as u64) << 32) | (v as u64));
        }
        if let Some(cg) = cold {
            // Map cold Vid -> merged Vid once (`O(V_cold)`).
            let mut cold_vid_map: Vec<Vid> = Vec::with_capacity(cg.num_vertices());
            for cv in 0..cg.num_vertices() as u32 {
                let s = cg.vertex_str(cv).unwrap_or("");
                cold_vid_map.push(vertex_to_id[s]);
            }
            for cr in 0..cg.num_rels() {
                let cr_id = cr as RelId;
                let Some(rn) = cg.rel_name(cr_id) else {
                    continue;
                };
                let rid = rel_to_id[rn] as usize;
                let bucket = &mut per_rel_pairs[rid];
                for cv in 0..cg.num_vertices() as u32 {
                    let u = cold_vid_map[cv as usize];
                    for &cdst in cg.neighbors_vids(cr_id, cv, false) {
                        let v = cold_vid_map[cdst as usize];
                        bucket.push(((u as u64) << 32) | (v as u64));
                    }
                }
            }
        }

        // 3. Build flat CSR + CSC arrays per relation via cache-local `u64` sort + prefix sums.
        let mut rels_out = Vec::with_capacity(num_rels);
        let mut total_edges = 0usize;

        for (rid, mut fwd_packed) in per_rel_pairs.into_iter().enumerate() {
            fwd_packed.sort_unstable();
            fwd_packed.dedup();
            let m = fwd_packed.len();
            total_edges += m;

            let mut fwd_offsets = vec![0u32; num_vertices + 1];
            let mut fwd_targets = Vec::with_capacity(m);
            for &pair in &fwd_packed {
                let u = (pair >> 32) as usize;
                let v = (pair & 0xFFFF_FFFF) as Vid;
                fwd_offsets[u + 1] += 1;
                fwd_targets.push(v);
            }
            let mut distinct_sources = 0usize;
            let mut max_out_degree = 0usize;
            for u in 0..num_vertices {
                let deg = fwd_offsets[u + 1] as usize;
                if deg > 0 {
                    distinct_sources += 1;
                    if deg > max_out_degree {
                        max_out_degree = deg;
                    }
                }
                fwd_offsets[u + 1] += fwd_offsets[u];
            }

            // Reverse CSC: swap `(u, v) -> (v, u)` in-place and sort!
            for pair in &mut fwd_packed {
                let u = *pair >> 32;
                let v = *pair & 0xFFFF_FFFF;
                *pair = (v << 32) | u;
            }
            fwd_packed.sort_unstable();

            let mut rev_offsets = vec![0u32; num_vertices + 1];
            let mut rev_sources = Vec::with_capacity(m);
            for &pair in &fwd_packed {
                let dst = (pair >> 32) as usize;
                let src = (pair & 0xFFFF_FFFF) as Vid;
                rev_offsets[dst + 1] += 1;
                rev_sources.push(src);
            }
            let mut distinct_targets = 0usize;
            let mut max_in_degree = 0usize;
            for v in 0..num_vertices {
                let deg = rev_offsets[v + 1] as usize;
                if deg > 0 {
                    distinct_targets += 1;
                    if deg > max_in_degree {
                        max_in_degree = deg;
                    }
                }
                rev_offsets[v + 1] += rev_offsets[v];
            }

            rels_out.push(RelCsr {
                rel: Arc::clone(&raw_rels[rid]),
                edge_count: m,
                distinct_sources,
                distinct_targets,
                max_out_degree,
                max_in_degree,
                fwd_offsets: fwd_offsets.into_boxed_slice(),
                fwd_targets: fwd_targets.into_boxed_slice(),
                rev_offsets: rev_offsets.into_boxed_slice(),
                rev_sources: rev_sources.into_boxed_slice(),
            });
        }

        Arc::new(Self {
            vertex_keys: raw_vertices.into_boxed_slice(),
            vertex_to_id,
            rels: rels_out.into_boxed_slice(),
            rel_to_id,
            total_edges,
        })
    }

    #[inline]
    pub fn num_vertices(&self) -> usize {
        self.vertex_keys.len()
    }

    #[inline]
    pub fn num_rels(&self) -> usize {
        self.rels.len()
    }

    #[inline]
    pub fn total_edges(&self) -> usize {
        self.total_edges
    }

    #[inline]
    pub fn lookup_vid(&self, key: &str) -> Option<Vid> {
        self.vertex_to_id.get(key).copied()
    }

    #[inline]
    pub fn vertex_arc(&self, vid: Vid) -> &Arc<str> {
        &self.vertex_keys[vid as usize]
    }

    #[inline]
    pub fn vertex_keys(&self) -> &[Arc<str>] {
        &self.vertex_keys
    }

    #[inline]
    pub fn vertex_str(&self, vid: Vid) -> &str {
        self.vertex_keys[vid as usize].as_ref()
    }

    #[inline]
    pub fn vertex_cell(&self, vid: Vid) -> Cell {
        Cell::from_arc_str(&self.vertex_keys[vid as usize])
    }

    #[inline]
    pub fn lookup_rel(&self, rel: &str) -> Option<RelId> {
        self.rel_to_id.get(rel).copied()
    }

    #[inline]
    pub fn rel_csr(&self, rel_id: RelId) -> Option<&RelCsr> {
        self.rels.get(rel_id as usize)
    }

    #[inline]
    pub fn rel_by_name(&self, rel: &str) -> Option<&RelCsr> {
        let rid = self.lookup_rel(rel)?;
        self.rel_csr(rid)
    }

    #[inline]
    pub fn rels(&self) -> &[RelCsr] {
        &self.rels
    }

    #[inline]
    pub fn neighbors(&self, rel_id: RelId, vid: Vid, reverse: bool) -> &[Vid] {
        match self.rels.get(rel_id as usize) {
            Some(rc) => rc.neighbors(vid, reverse),
            None => &[],
        }
    }

    /// Ultra-fast unconstrained bidirectional BFS over flat `u32` CSR + CSC arrays.
    /// Always expands whichever frontier (forward from `start` vs backward from `goal`)
    /// has fewer active edges, cutting exponential fanout from `O(b^d)` to `O(b^(d/2))`.
    pub fn bidirectional_shortest_path(
        &self,
        rel: &str,
        start: &str,
        goal: &str,
        reverse: bool,
        max_depth: usize,
    ) -> Option<Vec<Arc<str>>> {
        let rc = self.rel_by_name(rel)?;
        let s = self.lookup_vid(start)?;
        let t = self.lookup_vid(goal)?;
        if s == t {
            return Some(vec![Arc::clone(self.vertex_arc(s))]);
        }
        if max_depth == 0 {
            return None;
        }
        let n = self.num_vertices();
        let mut parent_f = vec![u32::MAX; n];
        let mut parent_b = vec![u32::MAX; n];
        let mut vis_f = VisitedBitset::with_vertices(n);
        let mut vis_b = VisitedBitset::with_vertices(n);
        vis_f.insert(s);
        vis_b.insert(t);

        let mut front_f: Vec<Vid> = vec![s];
        let mut front_b: Vec<Vid> = vec![t];
        let mut next_buf: Vec<Vid> = Vec::new();
        let mut depth_f = 0usize;
        let mut depth_b = 0usize;

        while !front_f.is_empty() && !front_b.is_empty() {
            if depth_f + depth_b >= max_depth {
                return None;
            }
            // Choose direction with smaller frontier work; tie-break forward for canonical min-Vid path.
            let work_f: usize = front_f
                .iter()
                .map(|&u| rc.neighbors(u, reverse).len())
                .sum();
            let work_b: usize = front_b
                .iter()
                .map(|&u| rc.neighbors(u, !reverse).len())
                .sum();

            next_buf.clear();
            if work_f <= work_b {
                let mut best_meet: Option<Vid> = None;
                // Sort frontier by Vid for deterministic canonical shortest path reconstruction.
                front_f.sort_unstable();
                for &u in &front_f {
                    for &v in rc.neighbors(u, reverse) {
                        if vis_f.insert(v) {
                            parent_f[v as usize] = u;
                            if vis_b.contains(v) && best_meet.is_none() {
                                best_meet = Some(v);
                            }
                            next_buf.push(v);
                        }
                    }
                }
                depth_f += 1;
                if let Some(meet) = best_meet {
                    return Some(self.reconstruct_bidir_path(s, t, meet, &parent_f, &parent_b));
                }
                std::mem::swap(&mut front_f, &mut next_buf);
            } else {
                let mut best_meet: Option<(Vid, Vid)> = None; // (pred_in_fwd, meet_in_bwd)
                front_b.sort_unstable();
                for &v in &front_b {
                    for &u in rc.neighbors(v, !reverse) {
                        if vis_b.insert(u) {
                            parent_b[u as usize] = v;
                            if vis_f.contains(u) {
                                let cand = (u, v);
                                if best_meet.is_none_or(|prev| cand < prev) {
                                    best_meet = Some(cand);
                                }
                            }
                            next_buf.push(u);
                        }
                    }
                }
                depth_b += 1;
                if let Some((meet, _)) = best_meet {
                    return Some(self.reconstruct_bidir_path(s, t, meet, &parent_f, &parent_b));
                }
                std::mem::swap(&mut front_b, &mut next_buf);
            }
        }
        None
    }

    fn reconstruct_bidir_path(
        &self,
        start: Vid,
        goal: Vid,
        meet: Vid,
        parent_f: &[u32],
        parent_b: &[u32],
    ) -> Vec<Arc<str>> {
        let mut path_vids = Vec::new();
        let mut cur = meet;
        while cur != start {
            path_vids.push(cur);
            cur = parent_f[cur as usize];
        }
        path_vids.push(start);
        path_vids.reverse();

        let mut cur = meet;
        while cur != goal {
            cur = parent_b[cur as usize];
            path_vids.push(cur);
        }
        path_vids
            .into_iter()
            .map(|vid| Arc::clone(self.vertex_arc(vid)))
            .collect()
    }
}

// ============================================================================
// Cold Tier Zero-Copy Memory-Mapped CSR Segment (`LGRF\x01` + `LCRC`)
// ============================================================================

#[derive(Debug, Clone, Copy)]
struct ColdRelMeta {
    name_off: usize,
    name_len: usize,
    edge_count: usize,
    distinct_sources: usize,
    distinct_targets: usize,
    max_out_degree: usize,
    max_in_degree: usize,
    fwd_offsets_off: usize,
    fwd_targets_off: usize,
    rev_offsets_off: usize,
    rev_sources_off: usize,
}

/// Memory-mapped, CRC32C-verified cold CSR+CSC graph segment (`LGRF\x01`).
///
/// Queries (`lookup_vid`, `vertex_str`, `neighbors_vids`, `has_edge_str`) execute
/// directly over OS page-cache memory with **zero heap allocations**.
#[derive(Debug)]
pub struct DiskGraphSegment {
    path: PathBuf,
    mmap: Mmap,
    num_vertices: usize,
    total_edges: usize,
    vertex_offsets_off: usize,
    vertex_bytes_off: usize,
    vertex_bytes_len: usize,
    rel_names_off: usize,
    rels: Box<[ColdRelMeta]>,
}

#[inline]
fn pad8(buf: &mut Vec<u8>) {
    let rem = buf.len() & 7;
    if rem != 0 {
        buf.resize(buf.len() + (8 - rem), 0);
    }
}

#[inline]
fn push_u32_slice_le(buf: &mut Vec<u8>, vals: &[u32]) {
    buf.reserve(vals.len() * 4);
    for &v in vals {
        buf.extend_from_slice(&v.to_le_bytes());
    }
}

impl DiskGraphSegment {
    /// Encode a [`CsrGraph`] into an 8-byte-aligned `LGRF\x01` + `LCRC` byte image.
    pub fn encode_bytes(csr: &CsrGraph) -> Vec<u8> {
        let num_v = csr.num_vertices();
        let num_r = csr.num_rels();
        let mut buf = Vec::with_capacity(HEADER_SIZE + num_v * 16 + csr.total_edges() * 16 + 128);
        buf.resize(HEADER_SIZE, 0);

        // 1. Vertex offsets (`num_v + 1` u32s) + contiguous UTF-8 blob.
        pad8(&mut buf);
        let vertex_offsets_off = buf.len();
        let mut cur_str_off = 0u32;
        buf.reserve((num_v + 1) * 4);
        for v in 0..num_v {
            buf.extend_from_slice(&cur_str_off.to_le_bytes());
            cur_str_off = cur_str_off
                .checked_add(csr.vertex_str(v as Vid).len() as u32)
                .expect("vertex string blob exceeds 4 GiB");
        }
        buf.extend_from_slice(&cur_str_off.to_le_bytes());

        pad8(&mut buf);
        let vertex_bytes_off = buf.len();
        buf.reserve(cur_str_off as usize);
        for v in 0..num_v {
            buf.extend_from_slice(csr.vertex_str(v as Vid).as_bytes());
        }
        let vertex_bytes_len = buf.len() - vertex_bytes_off;

        // 2. Relation names UTF-8 blob.
        pad8(&mut buf);
        let rel_names_off = buf.len();
        let mut rel_name_spans = Vec::with_capacity(num_r);
        for rc in csr.rels() {
            let start = buf.len() - rel_names_off;
            let bytes = rc.rel.as_bytes();
            buf.extend_from_slice(bytes);
            rel_name_spans.push((start as u32, bytes.len() as u32));
        }
        let rel_names_len = (buf.len() - rel_names_off) as u32;

        // 3. Reserve relation directory (`num_r * 64` bytes).
        pad8(&mut buf);
        let rel_dir_off = buf.len();
        buf.resize(rel_dir_off + num_r * REL_DIR_ENTRY_SIZE, 0);

        // 4. Write 8-byte-aligned CSR + CSC `u32` arrays per relation and backfill directory.
        for (i, rc) in csr.rels().iter().enumerate() {
            pad8(&mut buf);
            let fwd_offsets_off = buf.len() as u64;
            push_u32_slice_le(&mut buf, &rc.fwd_offsets);

            pad8(&mut buf);
            let fwd_targets_off = buf.len() as u64;
            push_u32_slice_le(&mut buf, &rc.fwd_targets);

            pad8(&mut buf);
            let rev_offsets_off = buf.len() as u64;
            push_u32_slice_le(&mut buf, &rc.rev_offsets);

            pad8(&mut buf);
            let rev_sources_off = buf.len() as u64;
            push_u32_slice_le(&mut buf, &rc.rev_sources);

            let (name_off, name_len) = rel_name_spans[i];
            let entry_off = rel_dir_off + i * REL_DIR_ENTRY_SIZE;
            let entry = &mut buf[entry_off..entry_off + REL_DIR_ENTRY_SIZE];
            entry[0..4].copy_from_slice(&name_off.to_le_bytes());
            entry[4..8].copy_from_slice(&name_len.to_le_bytes());
            entry[8..16].copy_from_slice(&(rc.edge_count as u64).to_le_bytes());
            entry[16..20].copy_from_slice(&(rc.distinct_sources as u32).to_le_bytes());
            entry[20..24].copy_from_slice(&(rc.distinct_targets as u32).to_le_bytes());
            entry[24..28].copy_from_slice(&(rc.max_out_degree as u32).to_le_bytes());
            entry[28..32].copy_from_slice(&(rc.max_in_degree as u32).to_le_bytes());
            entry[32..40].copy_from_slice(&fwd_offsets_off.to_le_bytes());
            entry[40..48].copy_from_slice(&fwd_targets_off.to_le_bytes());
            entry[48..56].copy_from_slice(&rev_offsets_off.to_le_bytes());
            entry[56..64].copy_from_slice(&rev_sources_off.to_le_bytes());
        }

        // 5. Fill 64-byte header.
        buf[0..8].copy_from_slice(&COLD_GRAPH_MAGIC);
        buf[8..12].copy_from_slice(&(num_v as u32).to_le_bytes());
        buf[12..16].copy_from_slice(&(num_r as u32).to_le_bytes());
        buf[16..24].copy_from_slice(&(csr.total_edges() as u64).to_le_bytes());
        buf[24..32].copy_from_slice(&(vertex_offsets_off as u64).to_le_bytes());
        buf[32..40].copy_from_slice(&(vertex_bytes_off as u64).to_le_bytes());
        buf[40..48].copy_from_slice(&(vertex_bytes_len as u64).to_le_bytes());
        buf[48..56].copy_from_slice(&(rel_dir_off as u64).to_le_bytes());
        buf[56..60].copy_from_slice(&(rel_names_off as u32).to_le_bytes());
        buf[60..64].copy_from_slice(&rel_names_len.to_le_bytes());

        // 6. Append `LCRC` + Castagnoli CRC32C trailer.
        let crc = hardware_crc32c(&buf);
        buf.extend_from_slice(&TRAILER_MAGIC);
        buf.extend_from_slice(&crc.to_le_bytes());
        buf
    }

    /// Atomically write and `sync_all` a cold CSR graph segment from a [`CsrGraph`].
    pub fn write_from_csr(path: impl AsRef<Path>, csr: &CsrGraph) -> Result<(), Error> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .map_err(|e| Error::runtime(format!("cold graph mkdir: {e}")))?;
        }
        let tmp_path = path.with_extension("lgrf.tmp");
        let bytes = Self::encode_bytes(csr);
        {
            let mut f = File::create(&tmp_path)
                .map_err(|e| Error::runtime(format!("cold graph create: {e}")))?;
            f.write_all(&bytes)
                .map_err(|e| Error::runtime(format!("cold graph write: {e}")))?;
            f.sync_all()
                .map_err(|e| Error::runtime(format!("cold graph fsync: {e}")))?;
        }
        std::fs::rename(&tmp_path, path)
            .map_err(|e| Error::runtime(format!("cold graph rename: {e}")))?;
        Ok(())
    }

    /// Build a [`CsrGraph`] from `edges` and write it as an atomic `LGRF\x01` cold segment.
    pub fn write_from_edges(path: impl AsRef<Path>, edges: &[Edge]) -> Result<(), Error> {
        let csr = CsrGraph::build(edges, None);
        Self::write_from_csr(path, &csr)
    }

    /// Memory-map and validate an `LGRF\x01` cold graph segment, checking magic, CRC32C,
    /// section bounds, `u32` alignment, UTF-8 validity, and monotonic CSR/CSC offsets.
    pub fn open_mmap(path: impl AsRef<Path>) -> Result<Self, Error> {
        let path_ref = path.as_ref();
        let file = File::open(path_ref).map_err(|e| {
            Error::runtime(format!("cold graph open '{}': {e}", path_ref.display()))
        })?;
        // SAFETY: Read-only mmap over an immutable closed-write segment file verified by CRC32C below.
        let mmap = unsafe {
            Mmap::map(&file).map_err(|e| {
                Error::runtime(format!("cold graph mmap '{}': {e}", path_ref.display()))
            })?
        };
        let bytes = &mmap[..];
        if bytes.len() < HEADER_SIZE + TRAILER_SIZE {
            return Err(Error::corrupt(
                "cold graph segment truncated below header+trailer",
            ));
        }
        if bytes[0..8] != COLD_GRAPH_MAGIC {
            return Err(Error::corrupt(
                "cold graph segment bad magic (expected LGRF\\x01)",
            ));
        }
        let payload_end = bytes.len() - TRAILER_SIZE;
        if bytes[payload_end..payload_end + 4] != TRAILER_MAGIC {
            return Err(Error::corrupt("cold graph segment missing LCRC trailer"));
        }
        let stored_crc =
            u32::from_le_bytes(bytes[payload_end + 4..payload_end + 8].try_into().unwrap());
        let actual_crc = hardware_crc32c(&bytes[..payload_end]);
        if stored_crc != actual_crc {
            return Err(Error::corrupt(format!(
                "cold graph segment CRC32C mismatch (expected {stored_crc:#010x}, got {actual_crc:#010x})"
            )));
        }
        if (bytes.as_ptr() as usize) % std::mem::align_of::<u32>() != 0 {
            return Err(Error::corrupt("cold graph segment base pointer unaligned"));
        }

        let num_vertices = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
        let num_rels = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
        let total_edges = u64::from_le_bytes(bytes[16..24].try_into().unwrap()) as usize;
        let vertex_offsets_off = u64::from_le_bytes(bytes[24..32].try_into().unwrap()) as usize;
        let vertex_bytes_off = u64::from_le_bytes(bytes[32..40].try_into().unwrap()) as usize;
        let vertex_bytes_len = u64::from_le_bytes(bytes[40..48].try_into().unwrap()) as usize;
        let rel_dir_off = u64::from_le_bytes(bytes[48..56].try_into().unwrap()) as usize;
        let rel_names_off = u32::from_le_bytes(bytes[56..60].try_into().unwrap()) as usize;
        let rel_names_len = u32::from_le_bytes(bytes[60..64].try_into().unwrap()) as usize;

        let check_u32_slice = |off: usize, count: usize, label: &str| -> Result<&[u32], Error> {
            if off % std::mem::align_of::<u32>() != 0 {
                return Err(Error::corrupt(format!("cold graph unaligned {label}")));
            }
            let byte_len = count
                .checked_mul(4)
                .ok_or_else(|| Error::corrupt(format!("cold graph overflow {label}")))?;
            let end = off
                .checked_add(byte_len)
                .ok_or_else(|| Error::corrupt(format!("cold graph out-of-bounds {label}")))?;
            if end > payload_end {
                return Err(Error::corrupt(format!(
                    "cold graph section {label} exceeds file"
                )));
            }
            // SAFETY: Alignment and bounds within `bytes[..payload_end]` verified above.
            let slice = unsafe {
                std::slice::from_raw_parts(bytes[off..end].as_ptr().cast::<u32>(), count)
            };
            Ok(slice)
        };

        let v_offsets = check_u32_slice(vertex_offsets_off, num_vertices + 1, "vertex_offsets")?;
        let v_bytes_end = vertex_bytes_off
            .checked_add(vertex_bytes_len)
            .ok_or_else(|| Error::corrupt("cold graph vertex_bytes overflow"))?;
        if v_bytes_end > payload_end {
            return Err(Error::corrupt("cold graph vertex_bytes out of bounds"));
        }
        std::str::from_utf8(&bytes[vertex_bytes_off..v_bytes_end])
            .map_err(|_| Error::corrupt("cold graph vertex_bytes invalid UTF-8"))?;

        // Verify monotonic UTF-8 char-boundary offsets for every vertex string.
        let v_str_blob = &bytes[vertex_bytes_off..v_bytes_end];
        let mut prev_vo = 0usize;
        for (idx, &raw_off) in v_offsets.iter().enumerate() {
            let off = u32::from_le(raw_off) as usize;
            if idx == 0 && off != 0 {
                return Err(Error::corrupt("cold graph vertex_offsets[0] != 0"));
            }
            if off < prev_vo || off > vertex_bytes_len {
                return Err(Error::corrupt("cold graph non-monotonic vertex_offsets"));
            }
            // Check UTF-8 char boundary (`(b & 0xC0) != 0x80`).
            if off < vertex_bytes_len && (v_str_blob[off] & 0xC0) == 0x80 {
                return Err(Error::corrupt(
                    "cold graph vertex offset splits UTF-8 codepoint",
                ));
            }
            prev_vo = off;
        }
        if prev_vo != vertex_bytes_len {
            return Err(Error::corrupt("cold graph final vertex offset mismatch"));
        }

        let r_names_end = rel_names_off
            .checked_add(rel_names_len)
            .ok_or_else(|| Error::corrupt("cold graph rel_names overflow"))?;
        if r_names_end > payload_end {
            return Err(Error::corrupt("cold graph rel_names out of bounds"));
        }
        let r_names_str = std::str::from_utf8(&bytes[rel_names_off..r_names_end])
            .map_err(|_| Error::corrupt("cold graph rel_names invalid UTF-8"))?;

        let dir_end = rel_dir_off
            .checked_add(
                num_rels
                    .checked_mul(REL_DIR_ENTRY_SIZE)
                    .ok_or_else(|| Error::corrupt("cold graph rel_dir overflow"))?,
            )
            .ok_or_else(|| Error::corrupt("cold graph rel_dir bounds overflow"))?;
        if dir_end > payload_end {
            return Err(Error::corrupt("cold graph rel_dir exceeds file"));
        }

        let mut rels = Vec::with_capacity(num_rels);
        let mut sum_edges = 0usize;
        for i in 0..num_rels {
            let e = &bytes
                [rel_dir_off + i * REL_DIR_ENTRY_SIZE..rel_dir_off + (i + 1) * REL_DIR_ENTRY_SIZE];
            let name_off = u32::from_le_bytes(e[0..4].try_into().unwrap()) as usize;
            let name_len = u32::from_le_bytes(e[4..8].try_into().unwrap()) as usize;
            let edge_count = u64::from_le_bytes(e[8..16].try_into().unwrap()) as usize;
            let distinct_sources = u32::from_le_bytes(e[16..20].try_into().unwrap()) as usize;
            let distinct_targets = u32::from_le_bytes(e[20..24].try_into().unwrap()) as usize;
            let max_out_degree = u32::from_le_bytes(e[24..28].try_into().unwrap()) as usize;
            let max_in_degree = u32::from_le_bytes(e[28..32].try_into().unwrap()) as usize;
            let fwd_offsets_off = u64::from_le_bytes(e[32..40].try_into().unwrap()) as usize;
            let fwd_targets_off = u64::from_le_bytes(e[40..48].try_into().unwrap()) as usize;
            let rev_offsets_off = u64::from_le_bytes(e[48..56].try_into().unwrap()) as usize;
            let rev_sources_off = u64::from_le_bytes(e[56..64].try_into().unwrap()) as usize;

            let name_end = name_off
                .checked_add(name_len)
                .ok_or_else(|| Error::corrupt("cold graph rel name overflow"))?;
            if name_end > rel_names_len
                || !r_names_str.is_char_boundary(name_off)
                || !r_names_str.is_char_boundary(name_end)
            {
                return Err(Error::corrupt("cold graph invalid rel name span"));
            }

            let fwd_offs = check_u32_slice(fwd_offsets_off, num_vertices + 1, "fwd_offsets")?;
            let fwd_tgts = check_u32_slice(fwd_targets_off, edge_count, "fwd_targets")?;
            let rev_offs = check_u32_slice(rev_offsets_off, num_vertices + 1, "rev_offsets")?;
            let rev_srcs = check_u32_slice(rev_sources_off, edge_count, "rev_sources")?;

            let verify_csr = |offs: &[u32], tgts: &[u32], kind: &str| -> Result<(), Error> {
                let mut prev = 0usize;
                for &raw in offs {
                    let v = u32::from_le(raw) as usize;
                    if v < prev || v > edge_count {
                        return Err(Error::corrupt(format!("cold graph bad {kind} offsets")));
                    }
                    prev = v;
                }
                if prev != edge_count {
                    return Err(Error::corrupt(format!(
                        "cold graph {kind} final offset != edge_count"
                    )));
                }
                for &raw_t in tgts {
                    if (u32::from_le(raw_t) as usize) >= num_vertices {
                        return Err(Error::corrupt(format!(
                            "cold graph {kind} target >= num_vertices"
                        )));
                    }
                }
                Ok(())
            };
            verify_csr(fwd_offs, fwd_tgts, "fwd")?;
            verify_csr(rev_offs, rev_srcs, "rev")?;

            sum_edges = sum_edges.saturating_add(edge_count);
            rels.push(ColdRelMeta {
                name_off,
                name_len,
                edge_count,
                distinct_sources,
                distinct_targets,
                max_out_degree,
                max_in_degree,
                fwd_offsets_off,
                fwd_targets_off,
                rev_offsets_off,
                rev_sources_off,
            });
        }
        if sum_edges != total_edges {
            return Err(Error::corrupt("cold graph total_edges header mismatch"));
        }
        // Reject crafted overlapping CSR target slices claiming more total edges than fit in `mmap`.
        if total_edges.saturating_mul(8) > payload_end {
            return Err(Error::corrupt(
                "cold graph total_edges exceeds physical file capacity",
            ));
        }

        Ok(Self {
            path: path_ref.to_path_buf(),
            mmap,
            num_vertices,
            total_edges,
            vertex_offsets_off,
            vertex_bytes_off,
            vertex_bytes_len,
            rel_names_off,
            rels: rels.into_boxed_slice(),
        })
    }

    #[inline]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[inline]
    pub fn byte_len(&self) -> usize {
        self.mmap.len()
    }

    #[inline]
    pub fn num_vertices(&self) -> usize {
        self.num_vertices
    }

    /// Verify in `O(E log V)` that every edge in `edges` is present in this cold CSR segment.
    pub fn matches_edges(&self, edges: &[super::Edge]) -> bool {
        if edges.len() != self.total_edges {
            return false;
        }
        for e in edges {
            let Some(rid) = self.lookup_rel(&e.rel) else {
                return false;
            };
            let (Some(u), Some(v)) = (self.lookup_vid(&e.from), self.lookup_vid(&e.to)) else {
                return false;
            };
            if self
                .neighbors_vids(rid, u, false)
                .binary_search(&v)
                .is_err()
            {
                return false;
            }
        }
        true
    }

    #[inline]
    pub fn num_rels(&self) -> usize {
        self.rels.len()
    }

    #[inline]
    pub fn total_edges(&self) -> usize {
        self.total_edges
    }

    #[inline]
    fn u32_slice(&self, off: usize, len: usize) -> &[u32] {
        // SAFETY: Verified aligned and in-bounds during `open_mmap`.
        unsafe {
            std::slice::from_raw_parts(self.mmap[off..off + len * 4].as_ptr().cast::<u32>(), len)
        }
    }

    #[inline]
    pub fn vertex_str(&self, vid: Vid) -> Option<&str> {
        let idx = vid as usize;
        if idx >= self.num_vertices {
            return None;
        }
        let offs = self.u32_slice(self.vertex_offsets_off, self.num_vertices + 1);
        let s = u32::from_le(offs[idx]) as usize;
        let e = u32::from_le(offs[idx + 1]) as usize;
        let blob = self
            .mmap
            .get(self.vertex_bytes_off..self.vertex_bytes_off.saturating_add(self.vertex_bytes_len))?;
        blob.get(s..e).and_then(|slice| std::str::from_utf8(slice).ok())
    }

    /// Zero-allocation `O(log V)` binary search over the memory-mapped string dictionary.
    #[inline]
    pub fn lookup_vid(&self, key: &str) -> Option<Vid> {
        let mut lo = 0usize;
        let mut hi = self.num_vertices;
        while lo < hi {
            let mid = lo + ((hi - lo) >> 1);
            let s = self.vertex_str(mid as Vid)?;
            match s.cmp(key) {
                Ordering::Less => lo = mid + 1,
                Ordering::Greater => hi = mid,
                Ordering::Equal => return Some(mid as Vid),
            }
        }
        None
    }

    #[inline]
    pub fn rel_name(&self, rel_id: RelId) -> Option<&str> {
        let m = self.rels.get(rel_id as usize)?;
        let start = self.rel_names_off.checked_add(m.name_off)?;
        let end = start.checked_add(m.name_len)?;
        self.mmap
            .get(start..end)
            .and_then(|slice| std::str::from_utf8(slice).ok())
    }

    /// Zero-allocation `O(log R)` binary search over the sorted relation directory.
    #[inline]
    pub fn lookup_rel(&self, rel: &str) -> Option<RelId> {
        let mut lo = 0usize;
        let mut hi = self.rels.len();
        while lo < hi {
            let mid = lo + ((hi - lo) >> 1);
            let rn = self.rel_name(mid as RelId)?;
            match rn.cmp(rel) {
                Ordering::Less => lo = mid + 1,
                Ordering::Greater => hi = mid,
                Ordering::Equal => return Some(mid as RelId),
            }
        }
        None
    }

    /// Borrow sorted neighbor `Vid`s directly from the memory-mapped segment (`O(1)`, zero-copy).
    #[inline]
    pub fn neighbors_vids(&self, rel_id: RelId, vid: Vid, reverse: bool) -> &[Vid] {
        #[cfg(not(target_endian = "little"))]
        {
            let _ = (rel_id, vid, reverse);
            return &[];
        }
        #[cfg(target_endian = "little")]
        {
            let Some(m) = self.rels.get(rel_id as usize) else {
                return &[];
            };
            let u = vid as usize;
            if u >= self.num_vertices {
                return &[];
            }
            let (offs_off, tgts_off) = if reverse {
                (m.rev_offsets_off, m.rev_sources_off)
            } else {
                (m.fwd_offsets_off, m.fwd_targets_off)
            };
            let offs = self.u32_slice(offs_off, self.num_vertices + 1);
            let start = u32::from_le(offs[u]) as usize;
            let end = u32::from_le(offs[u + 1]) as usize;
            self.u32_slice(tgts_off, m.edge_count)
                .get(start..end)
                .unwrap_or(&[])
        }
    }

    #[inline]
    pub fn has_edge_str(&self, rel: &str, from: &str, to: &str) -> bool {
        let Some(rid) = self.lookup_rel(rel) else {
            return false;
        };
        let Some(u) = self.lookup_vid(from) else {
            return false;
        };
        let Some(v) = self.lookup_vid(to) else {
            return false;
        };
        self.neighbors_vids(rid, u, false).binary_search(&v).is_ok()
    }

    /// Materialize all edges stored in this cold segment as `Vec<Edge>` (e.g. for promotion).
    pub fn materialize_edges(&self) -> Vec<Edge> {
        let mut out = Vec::with_capacity(self.total_edges);
        for r in 0..self.num_rels() {
            let rid = r as RelId;
            let rel_s = self.rel_name(rid).unwrap_or("");
            for u in 0..self.num_vertices as Vid {
                let nbrs = self.neighbors_vids(rid, u, false);
                if nbrs.is_empty() {
                    continue;
                }
                let from_s = self.vertex_str(u).unwrap_or("");
                for &v in nbrs {
                    let to_s = self.vertex_str(v).unwrap_or("");
                    out.push(Edge {
                        rel: rel_s.to_owned(),
                        from: from_s.to_owned(),
                        to: to_s.to_owned(),
                    });
                }
            }
        }
        out
    }

    pub fn degree_stats(&self, rel: Option<&str>) -> crate::store::edges::GraphDegreeStats {
        if let Some(r) = rel {
            let Some(rid) = self.lookup_rel(r) else {
                return Default::default();
            };
            let m = &self.rels[rid as usize];
            let avg_out_degree = if m.distinct_sources > 0 {
                m.edge_count as f64 / m.distinct_sources as f64
            } else {
                0.0
            };
            return crate::store::edges::GraphDegreeStats {
                edge_count: m.edge_count,
                distinct_sources: m.distinct_sources,
                distinct_targets: m.distinct_targets,
                max_out_degree: m.max_out_degree,
                max_in_degree: m.max_in_degree,
                avg_out_degree,
            };
        }
        let mut edge_count = 0usize;
        let mut distinct_sources = 0usize;
        let mut distinct_targets = 0usize;
        let mut max_out_degree = 0usize;
        let mut max_in_degree = 0usize;
        for u in 0..self.num_vertices as Vid {
            let mut out_d = 0usize;
            let mut in_d = 0usize;
            for r in 0..self.num_rels() {
                out_d += self.neighbors_vids(r as RelId, u, false).len();
                in_d += self.neighbors_vids(r as RelId, u, true).len();
            }
            if out_d > 0 {
                distinct_sources += 1;
                edge_count += out_d;
                max_out_degree = max_out_degree.max(out_d);
            }
            if in_d > 0 {
                distinct_targets += 1;
                max_in_degree = max_in_degree.max(in_d);
            }
        }
        let avg_out_degree = if distinct_sources > 0 {
            edge_count as f64 / distinct_sources as f64
        } else {
            0.0
        };
        crate::store::edges::GraphDegreeStats {
            edge_count,
            distinct_sources,
            distinct_targets,
            max_out_degree,
            max_in_degree,
            avg_out_degree,
        }
    }
}

/// Unified zero-copy CSR view over either hot in-memory [`CsrGraph`] or pure cold `mmap` [`DiskGraphSegment`].
#[derive(Clone, Copy)]
pub enum GraphView<'a> {
    Hot(&'a CsrGraph),
    Cold(&'a DiskGraphSegment),
}

impl<'a> GraphView<'a> {
    #[inline]
    pub fn num_vertices(self) -> usize {
        match self {
            Self::Hot(g) => g.num_vertices(),
            Self::Cold(g) => g.num_vertices(),
        }
    }

    #[inline]
    pub fn total_edges(self) -> usize {
        match self {
            Self::Hot(g) => g.total_edges(),
            Self::Cold(g) => g.total_edges(),
        }
    }

    #[inline]
    pub fn lookup_vid(self, key: &str) -> Option<Vid> {
        match self {
            Self::Hot(g) => g.lookup_vid(key),
            Self::Cold(g) => g.lookup_vid(key),
        }
    }

    #[inline]
    pub fn vertex_str(self, vid: Vid) -> &'a str {
        match self {
            Self::Hot(g) => g.vertex_str(vid),
            Self::Cold(g) => g.vertex_str(vid).unwrap_or(""),
        }
    }

    #[inline]
    pub fn vertex_cell(self, vid: Vid) -> Cell {
        match self {
            Self::Hot(g) => g.vertex_cell(vid),
            Self::Cold(g) => Cell::from_text(g.vertex_str(vid).unwrap_or("")),
        }
    }

    #[inline]
    pub fn lookup_rel(self, rel: &str) -> Option<RelId> {
        match self {
            Self::Hot(g) => g.lookup_rel(rel),
            Self::Cold(g) => g.lookup_rel(rel),
        }
    }

    #[inline]
    pub fn neighbors(self, rel_id: RelId, vid: Vid, reverse: bool) -> &'a [Vid] {
        match self {
            Self::Hot(g) => g.neighbors(rel_id, vid, reverse),
            Self::Cold(g) => g.neighbors_vids(rel_id, vid, reverse),
        }
    }
}
