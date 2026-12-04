use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{BinaryHeap, VecDeque};
use std::path::Path;
use std::sync::{Arc, OnceLock};

use rustc_hash::FxHashSet;
use smallvec::SmallVec;

use crate::ast::MatchHop;
use crate::error::Error;
pub use crate::store::edges::{GraphConsistencyReport, GraphDegreeStats};
use crate::store::graph_csr::{
    AdaptiveVisitedVids, CsrGraph, GraphView, RelId, Vid, VisitedBitset,
};
use crate::store::row::FieldSlot;
use crate::store::{Cell, Row, RowShape, Store, row_text};

use super::{Db, ReadDb};

/// Resource limits for bounded shortest-path graph traversals (`LIN-1222`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GraphPathBudget {
    pub max_depth: usize,
    pub max_frontier_nodes: usize,
    pub max_frontier_bytes: usize,
}

impl Default for GraphPathBudget {
    fn default() -> Self {
        Self {
            max_depth: 64,
            max_frontier_nodes: 100_000,
            max_frontier_bytes: 16 * 1024 * 1024,
        }
    }
}

/// Traversal counters and reconstructed shortest path (`LIN-1220`, `LIN-1239`).
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
pub struct GraphTraversalExplanation {
    pub visited_nodes: usize,
    pub expanded_edges: usize,
    pub max_frontier_len: usize,
    pub path: Vec<Cell>,
}

#[inline]
fn edge_shape() -> &'static Arc<RowShape> {
    static SHAPE: OnceLock<Arc<RowShape>> = OnceLock::new();
    SHAPE.get_or_init(|| Row::shape_of(&["from", "rel", "to"]))
}

#[inline]
pub(crate) fn edge_row(rel: &str, from: &str, to: &str) -> Row {
    Row::from_parts(
        Arc::clone(edge_shape()),
        [
            Cell::from_text(from),
            Cell::from_text(rel),
            Cell::from_text(to),
        ],
    )
}

/// Zero-allocation visited set for small string-keyed fallback walks (`<= 16` nodes).
struct VisitedNodes<'a> {
    inline: SmallVec<[&'a str; 16]>,
    spilled: Option<FxHashSet<&'a str>>,
}

impl<'a> VisitedNodes<'a> {
    #[inline]
    fn new() -> Self {
        Self {
            inline: SmallVec::new(),
            spilled: None,
        }
    }

    #[inline]
    fn len(&self) -> usize {
        match &self.spilled {
            Some(set) => set.len(),
            None => self.inline.len(),
        }
    }

    #[inline]
    fn insert(&mut self, s: &'a str) -> bool {
        if let Some(set) = &mut self.spilled {
            return set.insert(s);
        }
        if self.inline.contains(&s) {
            return false;
        }
        if self.inline.len() < 16 {
            self.inline.push(s);
            return true;
        }
        let mut set: FxHashSet<&'a str> =
            FxHashSet::with_capacity_and_hasher(32, Default::default());
        for &prev in &self.inline {
            set.insert(prev);
        }
        self.inline.clear();
        set.insert(s);
        self.spilled = Some(set);
        true
    }
}

/// Zero-allocation visited edge set (`(from_vid << 32) | to_vid`) for CSR `graph_edges` walks.
struct VisitedPackedEdges {
    inline: SmallVec<[u64; 32]>,
    spilled: Option<FxHashSet<u64>>,
}

impl VisitedPackedEdges {
    #[inline]
    fn new() -> Self {
        Self {
            inline: SmallVec::new(),
            spilled: None,
        }
    }

    #[inline]
    fn insert(&mut self, from_vid: Vid, to_vid: Vid) -> bool {
        let packed = ((from_vid as u64) << 32) | (to_vid as u64);
        if let Some(set) = &mut self.spilled {
            return set.insert(packed);
        }
        if self.inline.contains(&packed) {
            return false;
        }
        if self.inline.len() < 32 {
            self.inline.push(packed);
            return true;
        }
        let mut set: FxHashSet<u64> = FxHashSet::with_capacity_and_hasher(64, Default::default());
        for &prev in &self.inline {
            set.insert(prev);
        }
        self.inline.clear();
        set.insert(packed);
        self.spilled = Some(set);
        true
    }
}

/// Fallback string-pair visited edge set when dynamic `GraphAdjIndex` is used unsealed.
struct VisitedStrEdges<'a> {
    inline: SmallVec<[(&'a str, &'a str); 16]>,
    spilled: Option<FxHashSet<(&'a str, &'a str)>>,
}

impl<'a> VisitedStrEdges<'a> {
    #[inline]
    fn new() -> Self {
        Self {
            inline: SmallVec::new(),
            spilled: None,
        }
    }

    #[inline]
    fn insert(&mut self, edge: (&'a str, &'a str)) -> bool {
        if let Some(set) = &mut self.spilled {
            return set.insert(edge);
        }
        if self.inline.contains(&edge) {
            return false;
        }
        if self.inline.len() < 16 {
            self.inline.push(edge);
            return true;
        }
        let mut set: FxHashSet<(&'a str, &'a str)> =
            FxHashSet::with_capacity_and_hasher(32, Default::default());
        for &prev in &self.inline {
            set.insert(prev);
        }
        self.inline.clear();
        set.insert(edge);
        self.spilled = Some(set);
        true
    }
}

impl Db {
    /// Borrow or build the shared Copy-on-Write [`CsrGraph`] snapshot (`O(1)` once sealed).
    #[inline]
    pub fn csr_graph(&self) -> Arc<CsrGraph> {
        self.store.csr_graph()
    }

    /// Spill all graph edges into a CRC32C-verified memory-mapped cold CSR segment (`LGRF\x01`).
    pub fn spill_graph_to_cold(&mut self, path: impl AsRef<Path>) -> Result<usize, Error> {
        if self.read_only || self.follower {
            return Err(Error::permission_denied(
                "cannot spill graph on a read-only or follower database",
            ));
        }
        if let Some(policy) = &self.capability_policy {
            policy.check_stmt_allowed("ddl", None)?;
            if policy.allowed_import_root.is_some() {
                policy.validate_sandboxed_path(path.as_ref())?;
            }
        }
        self.reader_cache = None;
        self.store.spill_graph_to_cold(path)
    }

    /// Attach an existing `LGRF\x01` cold CSR segment via zero-copy `mmap`.
    pub fn attach_cold_graph(&mut self, path: impl AsRef<Path>) -> Result<usize, Error> {
        if self.read_only || self.follower {
            return Err(Error::permission_denied(
                "cannot attach cold graph on a read-only or follower database",
            ));
        }
        if let Some(policy) = &self.capability_policy {
            policy.check_stmt_allowed("ddl", None)?;
            if policy.allowed_import_root.is_some() {
                policy.validate_sandboxed_path(path.as_ref())?;
            }
        }
        self.reader_cache = None;
        self.store.attach_cold_graph(path)
    }

    /// Promote an attached cold CSR graph segment back into hot `Store::edges`.
    pub fn promote_cold_graph(&mut self) -> usize {
        if self.read_only || self.follower {
            return 0;
        }
        if let Some(policy) = &self.capability_policy
            && policy.check_stmt_allowed("ddl", None).is_err()
        {
            return 0;
        }
        self.reader_cache = None;
        self.store.promote_cold_graph()
    }

    /// Unconstrained bidirectional shortest path over flat `u32` CSR+CSC arrays (`O(b^(d/2))`).
    pub fn bidirectional_shortest_path(
        &self,
        rel: &str,
        start: &str,
        goal: &str,
        max_depth: usize,
    ) -> Option<Vec<Arc<str>>> {
        if self.require_read_col("docs").is_err() {
            return None;
        }
        let (edge_rel, reverse) = match self.catalog.rel(rel).and_then(|r| r.reverse_of.as_deref())
        {
            Some(of) => (of, true),
            _ => (rel, false),
        };
        if self.has_active_graph_rls("docs") {
            let now = super::now_ms();
            let allow_node = |k: &str| self.vertex_passes_rls("docs", k, now);
            let allow_edge = |_: &str, _: &str| true;
            return shortest_unweighted_path(
                &self.store,
                edge_rel,
                start,
                goal,
                reverse,
                GraphPathBudget {
                    max_depth,
                    ..GraphPathBudget::default()
                },
                &allow_node,
                &allow_edge,
            )
            .ok()
            .flatten()
            .map(|exp| {
                exp.path
                    .into_iter()
                    .filter_map(|c| c.text().map(Arc::<str>::from))
                    .collect()
            });
        }
        self.store
            .csr_graph_ref()
            .bidirectional_shortest_path(edge_rel, start, goal, reverse, max_depth)
    }

    pub(super) fn hop(
        &self,
        primary: &str,
        rows: &[Row],
        rel: &str,
        depth: i64,
    ) -> Result<Vec<Row>, Error> {
        if let Some(policy) = &self.capability_policy {
            let col_opt = (!primary.is_empty()).then_some(primary);
            policy.check_stmt_allowed("hop", col_opt)?;
        }
        let (edge_rel, reverse) = match self.catalog.rel(rel).and_then(|r| r.reverse_of.as_deref())
        {
            Some(of) => (of, true),
            _ => (rel, false),
        };
        #[cfg(feature = "gpu")]
        if self.gpu.is_some() {
            return self.gpu_walk_rows(primary, rows, edge_rel, reverse, depth, false);
        }
        if rows.is_empty() || !self.store.has_any_edges() {
            return Ok(Vec::new());
        }

        let mut seeds: SmallVec<[&str; 8]> = SmallVec::new();
        let mut id_slot = FieldSlot::new("id");
        let mut uri_slot = FieldSlot::new("uri");
        for r in rows {
            if let Some(id) = id_slot.get(r).and_then(Cell::text) {
                seeds.push(id);
            }
            if let Some(uri) = uri_slot.get(r).and_then(Cell::text) {
                seeds.push(uri);
            }
        }
        self.hop_seeds(primary, &seeds, edge_rel, reverse, depth)
    }

    pub(crate) fn hop_seeds(
        &self,
        primary: &str,
        seeds: &[&str],
        edge_rel: &str,
        reverse: bool,
        depth: i64,
    ) -> Result<Vec<Row>, Error> {
        if seeds.is_empty() || !self.store.has_any_edges() {
            return Ok(Vec::new());
        }

        if let Some(gv) = self.store.adaptive_graph_view() {
            return self.hop_seeds_csr(gv, primary, seeds, edge_rel, reverse, depth);
        }

        // Single-shot unsealed fallback over CoW `GraphAdjIndex` (`O(1)` after single-edge write).
        let mut reached: Vec<&str> = Vec::new();
        if self.store.is_adj_synced() {
            let g = &self.store.graph_adj.inner;
            let map = if reverse { &g.edges_in } else { &g.edges_out };
            let Some(by_node) = map.get(edge_rel) else {
                return Ok(Vec::new());
            };
            let mut frontier: SmallVec<[&str; 8]> = SmallVec::new();
            let mut next: SmallVec<[&str; 8]> = SmallVec::new();
            let mut seen = VisitedNodes::new();
            for &s in seeds {
                if seen.insert(s) {
                    frontier.push(s);
                }
            }
            if frontier.is_empty() {
                return Ok(Vec::new());
            }
            let rls_active = self.has_active_graph_rls(primary);
            let rls_now = if rls_active {
                crate::store::now_ms()
            } else {
                0
            };
            let depth = depth.clamp(1, 3);
            for _ in 0..depth {
                next.clear();
                for &src in &frontier {
                    if let Some(list) = by_node.get(src) {
                        for dst_arc in list {
                            let dst = dst_arc.as_ref();
                            if seen.insert(dst) {
                                if rls_active && !self.vertex_passes_rls(primary, dst, rls_now) {
                                    continue;
                                }
                                next.push(dst);
                                reached.push(dst);
                            }
                        }
                    }
                }
                if seen.len() > self.quotas.max_graph_expansion {
                    return Err(Error::runtime(format!(
                        "graph expansion count {} exceeds max_graph_expansion quota {}",
                        seen.len(),
                        self.quotas.max_graph_expansion
                    )));
                }
                if reached.len() >= 300 || next.is_empty() {
                    break;
                }
                std::mem::swap(&mut frontier, &mut next);
            }
        } else {
            return self.hop_seeds_csr(
                self.store.graph_view(),
                primary,
                seeds,
                edge_rel,
                reverse,
                depth,
            );
        }

        if reached.is_empty() {
            return Ok(Vec::new());
        }
        reached.sort_unstable();
        self.materialize_hop_keys(primary, reached.into_iter())
    }

    fn hop_seeds_csr<'a>(
        &self,
        gv: GraphView<'a>,
        primary: &str,
        seeds: &[&str],
        edge_rel: &str,
        reverse: bool,
        depth: i64,
    ) -> Result<Vec<Row>, Error> {
        let Some(rid) = gv.lookup_rel(edge_rel) else {
            return Ok(Vec::new());
        };
        let num_v = gv.num_vertices();
        let mut seen = AdaptiveVisitedVids::new(num_v);
        let mut frontier: SmallVec<[Vid; 16]> = SmallVec::new();
        let mut next: SmallVec<[Vid; 16]> = SmallVec::new();
        // Count distinct seed strings (even seeds absent from `gv` count toward visited quota).
        let mut extra_seed_count = 0usize;
        let mut extra_seeds: SmallVec<[&str; 4]> = SmallVec::new();
        for &s in seeds {
            if let Some(vid) = gv.lookup_vid(s) {
                if seen.insert(vid) {
                    frontier.push(vid);
                }
            } else if !extra_seeds.contains(&s) {
                extra_seeds.push(s);
                extra_seed_count += 1;
            }
        }
        if frontier.is_empty() {
            return Ok(Vec::new());
        }

        let mut reached_vids: SmallVec<[Vid; 32]> = SmallVec::new();
        let rls_active = self.has_active_graph_rls(primary);
        let rls_now = if rls_active {
            crate::store::now_ms()
        } else {
            0
        };
        let depth = depth.clamp(1, 3);
        for _ in 0..depth {
            next.clear();
            for &u in &frontier {
                for &v in gv.neighbors(rid, u, reverse) {
                    if seen.insert(v) {
                        if rls_active && !self.vertex_passes_rls(primary, gv.vertex_str(v), rls_now)
                        {
                            continue;
                        }
                        next.push(v);
                        reached_vids.push(v);
                    }
                }
            }
            let total_seen = seen.len() + extra_seed_count;
            if total_seen > self.quotas.max_graph_expansion {
                return Err(Error::runtime(format!(
                    "graph expansion count {} exceeds max_graph_expansion quota {}",
                    total_seen, self.quotas.max_graph_expansion
                )));
            }
            if reached_vids.len() >= 300 || next.is_empty() {
                break;
            }
            std::mem::swap(&mut frontier, &mut next);
        }

        if reached_vids.is_empty() {
            return Ok(Vec::new());
        }
        // `Vid` order IS UTF-8 lexicographical order — integer sort replaces string comparisons!
        reached_vids.sort_unstable();
        self.materialize_hop_keys(
            primary,
            reached_vids.into_iter().map(|vid| gv.vertex_str(vid)),
        )
    }

    #[inline]
    pub(crate) fn row_passes_col_filter(&self, collection: &str, row: &Row, now: i64) -> bool {
        self.catalog
            .collection(collection)
            .and_then(|c| c.filter.as_ref())
            .is_none_or(|pred| crate::eval::eval_pred(pred, row, now))
    }

    #[inline]
    pub(crate) fn has_active_graph_rls(&self, primary: &str) -> bool {
        self.catalog
            .collection("docs")
            .and_then(|c| c.filter.as_ref())
            .is_some()
            || (!primary.is_empty()
                && primary != "docs"
                && self
                    .catalog
                    .collection(primary)
                    .and_then(|c| c.filter.as_ref())
                    .is_some())
    }

    pub(crate) fn vertex_passes_rls(&self, primary: &str, key: &str, now: i64) -> bool {
        if self.store.is_disk_backed("docs") {
            if let Some(r) = self
                .store
                .disk_point_row("docs", "id", key)
                .or_else(|| self.store.disk_point_row("docs", "uri", key))
            {
                if self.row_passes_col_filter("docs", &r, now) {
                    return true;
                }
                if primary == "docs" || primary.is_empty() {
                    return false;
                }
            }
        } else if let Some(r) = self.store.find_doc_key(key) {
            if self.row_passes_col_filter("docs", r, now) {
                return true;
            }
            if primary == "docs" || primary.is_empty() {
                return false;
            }
        }
        if !primary.is_empty() && primary != "docs" {
            if self.store.is_disk_backed(primary) {
                if let Some(r) = self.store.disk_point_row(primary, "id", key) {
                    return self.row_passes_col_filter(primary, &r, now);
                }
            } else if let Some(r) = self.store.get_by_id(primary, key) {
                return self.row_passes_col_filter(primary, r, now);
            }
        }
        true
    }

    fn materialize_hop_keys<'a>(
        &self,
        primary: &str,
        reached: impl Iterator<Item = &'a str>,
    ) -> Result<Vec<Row>, Error> {
        let now = crate::store::now_ms();
        let docs_allowed = self.capability_policy.as_ref().is_none_or(|p| {
            p.per_collection.is_empty() || p.check_stmt_allowed("hop", Some("docs")).is_ok()
        });
        let primary_allowed = self.capability_policy.as_ref().is_none_or(|p| {
            primary.is_empty()
                || p.per_collection.is_empty()
                || p.check_stmt_allowed("hop", Some(primary)).is_ok()
        });
        let mut out = Vec::new();
        let docs_cold = self.store.is_disk_backed("docs");
        let primary_cold = self.store.is_disk_backed(primary);
        if docs_cold || primary_cold {
            for key in reached {
                let row = if !docs_allowed {
                    None
                } else if docs_cold {
                    self.store
                        .disk_point_row("docs", "id", key)
                        .or_else(|| self.store.disk_point_row("docs", "uri", key))
                } else {
                    self.store.find_doc_key(key).cloned()
                };
                let row = match row.filter(|r| self.row_passes_col_filter("docs", r, now)) {
                    Some(row) => Some(row),
                    None if primary != "docs" && primary_allowed => {
                        let cand = if primary_cold {
                            self.store.disk_point_row(primary, "id", key)
                        } else {
                            self.store.get_by_id(primary, key).cloned()
                        };
                        cand.filter(|r| self.row_passes_col_filter(primary, r, now))
                    }
                    None => None,
                };
                if let Some(row) = row {
                    out.push(row);
                    if out.len() >= 300 {
                        break;
                    }
                }
            }
            return Ok(out);
        }

        let primary_rows = if primary != "docs" && primary_allowed {
            self.store.collection(primary)
        } else {
            &[]
        };
        let mut prim_id_slot = FieldSlot::new("id");
        for key in reached {
            if docs_allowed
                && let Some(row) = self
                    .store
                    .find_doc_key(key)
                    .filter(|r| self.row_passes_col_filter("docs", r, now))
            {
                out.push(row.clone());
            } else if primary != "docs" && primary_allowed {
                if let Some(row) = self
                    .store
                    .get_by_id(primary, key)
                    .filter(|r| self.row_passes_col_filter(primary, r, now))
                {
                    out.push(row.clone());
                } else if let Some(row) = primary_rows
                    .iter()
                    .find(|r| prim_id_slot.get(r).and_then(Cell::text) == Some(key))
                    .filter(|r| self.row_passes_col_filter(primary, r, now))
                {
                    out.push(row.clone());
                }
            }
            if out.len() >= 300 {
                break;
            }
        }
        Ok(out)
    }

    /// Subgraph edges reachable from `rows` via `rel` (same walk as [`Self::hop`]).
    pub(super) fn graph_edges(
        &self,
        rows: &[Row],
        rel: &str,
        depth: i64,
    ) -> Result<Vec<Row>, Error> {
        let (edge_rel, reverse) = match self.catalog.rel(rel).and_then(|r| r.reverse_of.as_deref())
        {
            Some(of) => (of, true),
            _ => (rel, false),
        };
        #[cfg(feature = "gpu")]
        if self.gpu.is_some() {
            return self.gpu_walk_rows("docs", rows, edge_rel, reverse, depth, true);
        }
        if rows.is_empty() || !self.store.has_any_edges() {
            return Ok(Vec::new());
        }

        let mut seeds: SmallVec<[&str; 8]> = SmallVec::new();
        let mut id_slot = FieldSlot::new("id");
        let mut uri_slot = FieldSlot::new("uri");
        for r in rows {
            if let Some(id) = id_slot.get(r).and_then(Cell::text) {
                seeds.push(id);
            }
            if let Some(uri) = uri_slot.get(r).and_then(Cell::text) {
                seeds.push(uri);
            }
        }
        let rel_cell = Cell::from_text(edge_rel);
        self.graph_edges_seeds(&seeds, edge_rel, &rel_cell, reverse, depth)
    }

    pub(crate) fn graph_edges_seeds(
        &self,
        seeds: &[&str],
        edge_rel: &str,
        rel_cell: &Cell,
        reverse: bool,
        depth: i64,
    ) -> Result<Vec<Row>, Error> {
        if seeds.is_empty() || !self.store.has_any_edges() {
            return Ok(Vec::new());
        }

        if let Some(gv) = self.store.adaptive_graph_view() {
            return self.graph_edges_seeds_csr(gv, seeds, edge_rel, rel_cell, reverse, depth);
        }

        // Single-shot unsealed fallback over CoW `GraphAdjIndex`.
        if !self.store.is_adj_synced() {
            return self.graph_edges_seeds_csr(
                self.store.graph_view(),
                seeds,
                edge_rel,
                rel_cell,
                reverse,
                depth,
            );
        }
        let g = &self.store.graph_adj.inner;
        let map = if reverse { &g.edges_in } else { &g.edges_out };
        let Some(by_node) = map.get(edge_rel) else {
            return Ok(Vec::new());
        };
        let mut frontier: SmallVec<[&str; 8]> = SmallVec::new();
        let mut next: SmallVec<[&str; 8]> = SmallVec::new();
        let mut seen_nodes = VisitedNodes::new();
        for &s in seeds {
            if seen_nodes.insert(s) {
                frontier.push(s);
            }
        }
        if frontier.is_empty() {
            return Ok(Vec::new());
        }

        let mut seen_edges = VisitedStrEdges::new();
        let mut out = Vec::new();
        let depth = depth.clamp(1, 3);
        let shape = edge_shape();

        for _ in 0..depth {
            next.clear();
            frontier.sort_unstable();
            for &src in &frontier {
                if let Some((src_arc, list)) = by_node.get_key_value(src)
                    && !list.is_empty()
                {
                    let src_s = src_arc.as_ref();
                    let src_cell = Cell::from_arc_str(src_arc);
                    let mut sorted_dsts: SmallVec<[&Arc<str>; 16]> = list.iter().collect();
                    sorted_dsts.sort_unstable();
                    for dst_arc in sorted_dsts {
                        let dst_s = dst_arc.as_ref();
                        let edge_pair = if reverse {
                            (dst_s, src_s)
                        } else {
                            (src_s, dst_s)
                        };
                        if seen_edges.insert(edge_pair) {
                            let (from_cell, to_cell) = if reverse {
                                (Cell::from_arc_str(dst_arc), src_cell.clone_for_borrow())
                            } else {
                                (src_cell.clone_for_borrow(), Cell::from_arc_str(dst_arc))
                            };
                            out.push(Row::from_parts(
                                Arc::clone(shape),
                                [from_cell, rel_cell.clone_for_borrow(), to_cell],
                            ));
                            if out.len() >= 300 {
                                return Ok(out);
                            }
                        }
                        if seen_nodes.insert(dst_s) {
                            next.push(dst_s);
                        }
                    }
                }
            }
            if seen_nodes.len() > self.quotas.max_graph_expansion {
                return Err(Error::runtime(format!(
                    "graph expansion count {} exceeds max_graph_expansion quota {}",
                    seen_nodes.len(),
                    self.quotas.max_graph_expansion
                )));
            }
            if next.is_empty() {
                break;
            }
            std::mem::swap(&mut frontier, &mut next);
        }
        Ok(out)
    }

    fn graph_edges_seeds_csr(
        &self,
        gv: GraphView<'_>,
        seeds: &[&str],
        edge_rel: &str,
        rel_cell: &Cell,
        reverse: bool,
        depth: i64,
    ) -> Result<Vec<Row>, Error> {
        let Some(rid) = gv.lookup_rel(edge_rel) else {
            return Ok(Vec::new());
        };
        let num_v = gv.num_vertices();
        let mut seen_nodes = AdaptiveVisitedVids::new(num_v);
        let mut frontier: SmallVec<[Vid; 16]> = SmallVec::new();
        let mut next: SmallVec<[Vid; 16]> = SmallVec::new();
        let mut extra_seed_count = 0usize;
        let mut extra_seeds: SmallVec<[&str; 4]> = SmallVec::new();
        for &s in seeds {
            if let Some(vid) = gv.lookup_vid(s) {
                if seen_nodes.insert(vid) {
                    frontier.push(vid);
                }
            } else if !extra_seeds.contains(&s) {
                extra_seeds.push(s);
                extra_seed_count += 1;
            }
        }
        if frontier.is_empty() {
            return Ok(Vec::new());
        }

        let mut seen_edges = VisitedPackedEdges::new();
        let mut out = Vec::new();
        let depth = depth.clamp(1, 3);
        let shape = edge_shape();

        for _ in 0..depth {
            next.clear();
            if frontier.len() > 1 {
                frontier.sort_unstable();
            }
            for &src_vid in &frontier {
                let nbrs = gv.neighbors(rid, src_vid, reverse);
                if nbrs.is_empty() {
                    continue;
                }
                let src_cell = gv.vertex_cell(src_vid);
                for &dst_vid in nbrs {
                    let (from_vid, to_vid) = if reverse {
                        (dst_vid, src_vid)
                    } else {
                        (src_vid, dst_vid)
                    };
                    if seen_edges.insert(from_vid, to_vid) {
                        let (from_cell, to_cell) = if reverse {
                            (gv.vertex_cell(dst_vid), src_cell.clone_for_borrow())
                        } else {
                            (src_cell.clone_for_borrow(), gv.vertex_cell(dst_vid))
                        };
                        out.push(Row::from_parts(
                            Arc::clone(shape),
                            [from_cell, rel_cell.clone_for_borrow(), to_cell],
                        ));
                        if out.len() >= 300 {
                            return Ok(out);
                        }
                    }
                    if seen_nodes.insert(dst_vid) {
                        next.push(dst_vid);
                    }
                }
            }
            let total_seen = seen_nodes.len() + extra_seed_count;
            if total_seen > self.quotas.max_graph_expansion {
                return Err(Error::runtime(format!(
                    "graph expansion count {} exceeds max_graph_expansion quota {}",
                    total_seen, self.quotas.max_graph_expansion
                )));
            }
            if next.is_empty() {
                break;
            }
            std::mem::swap(&mut frontier, &mut next);
        }
        Ok(out)
    }

    /// Expand `match` hops; bound nodes as `bind.field`, optional edge as `e.rel|from|to`.
    pub(super) fn match_path(
        &self,
        primary: &str,
        rows: Vec<Row>,
        start: Option<&str>,
        hops: &[MatchHop],
    ) -> Result<Vec<Row>, Error> {
        if let Some(policy) = &self.capability_policy {
            let col_opt = (!primary.is_empty()).then_some(primary);
            policy.check_stmt_allowed("match", col_opt)?;
        }
        let mut cur = rows;
        if let Some(alias) = start {
            for row in &mut cur {
                let snap = row.clone();
                for (k, v) in &snap {
                    super::join::insert_prefixed(row, alias, k, v.clone_for_borrow());
                }
            }
        }
        if !self.store.has_any_edges() {
            return if hops.is_empty() {
                Ok(cur)
            } else {
                Ok(Vec::new())
            };
        }
        let gv = self.store.graph_view();
        let mut prev_bind = start;
        for hop in hops {
            if cur.is_empty() {
                break;
            }
            let (edge_rel, rev_catalog) = match self
                .catalog
                .rel(&hop.rel)
                .and_then(|r| r.reverse_of.as_deref())
            {
                Some(of) => (of, true),
                _ => (hop.rel.as_str(), false),
            };
            let reverse = hop.reverse ^ rev_catalog;
            let (id_key_buf, uri_key_buf);
            let (id_key, uri_key): (&str, &str) = match prev_bind {
                Some(b) => {
                    id_key_buf = format!("{b}.id");
                    uri_key_buf = format!("{b}.uri");
                    (&id_key_buf, &uri_key_buf)
                }
                None => ("id", "uri"),
            };
            let edge_out_keys = hop.edge.as_ref().map(|eb| {
                (
                    format!("{eb}.rel"),
                    format!("{eb}.from"),
                    format!("{eb}.to"),
                )
            });
            let rel_cell = Cell::from_text(edge_rel);
            let rid_opt = gv.lookup_rel(edge_rel);

            let mut id_slot = FieldSlot::new(id_key);
            let mut uri_slot = FieldSlot::new(uri_key);
            let mut next_rows = Vec::new();
            for row in &cur {
                let mut keys: SmallVec<[&str; 2]> = SmallVec::new();
                if let Some(id) = id_slot.get(row).and_then(Cell::text) {
                    keys.push(id);
                }
                if let Some(uri) = uri_slot.get(row).and_then(Cell::text) {
                    keys.push(uri);
                }
                if keys.is_empty() {
                    continue;
                }
                #[cfg(feature = "gpu")]
                if self.gpu.is_some() {
                    let owned_keys: Vec<String> = keys.iter().map(|s| (*s).to_owned()).collect();
                    self.gpu_match_expand(
                        primary,
                        row,
                        hop,
                        &owned_keys,
                        edge_rel,
                        reverse,
                        &mut next_rows,
                    )?;
                    if next_rows.len() >= 300 {
                        return Ok(next_rows);
                    }
                    continue;
                }
                if let Some(rid) = rid_opt {
                    self.match_expand_hop_csr(
                        gv,
                        rid,
                        primary,
                        row,
                        hop,
                        &keys,
                        &rel_cell,
                        reverse,
                        edge_out_keys.as_ref(),
                        &mut next_rows,
                    )?;
                    if next_rows.len() >= 300 {
                        return Ok(next_rows);
                    }
                }
            }
            cur = next_rows;
            prev_bind = Some(hop.bind.as_str());
        }
        Ok(cur)
    }

    #[allow(clippy::too_many_arguments)]
    fn match_expand_hop_csr(
        &self,
        gv: GraphView<'_>,
        rid: RelId,
        primary: &str,
        row: &Row,
        hop: &MatchHop,
        keys: &[&str],
        rel_cell: &Cell,
        reverse: bool,
        edge_out_keys: Option<&(String, String, String)>,
        out: &mut Vec<Row>,
    ) -> Result<(), Error> {
        type VisitedPath = SmallVec<[Vid; 8]>;
        type GraphSearchFrame = (Vid, i64, VisitedPath, Option<(Vid, Vid)>);

        for &start_key in keys {
            let Some(start_vid) = gv.lookup_vid(start_key) else {
                continue;
            };
            let mut stack: Vec<GraphSearchFrame> = vec![(start_vid, 0, SmallVec::new(), None)];
            let mut expansions = 0usize;
            while let Some((at, depth, mut visited, last_edge)) = stack.pop() {
                expansions += 1;
                if expansions > self.quotas.max_graph_expansion {
                    return Err(Error::runtime(format!(
                        "graph expansion count {} exceeds max_graph_expansion quota {}",
                        expansions, self.quotas.max_graph_expansion
                    )));
                }
                if depth > 0
                    && depth >= hop.min_depth
                    && depth <= hop.max_depth
                    && let Some(node) = self.resolve_node_cow(primary, gv.vertex_str(at))
                {
                    let mut merged = row.clone();
                    for (k, v) in node.as_ref() {
                        super::join::insert_prefixed(
                            &mut merged,
                            &hop.bind,
                            k,
                            v.clone_for_borrow(),
                        );
                    }
                    if let (Some((k_rel, k_from, k_to)), Some((f_vid, t_vid))) =
                        (edge_out_keys, last_edge)
                    {
                        merged.insert(k_rel.as_str(), rel_cell.clone_for_borrow());
                        merged.insert(k_from.as_str(), gv.vertex_cell(f_vid));
                        merged.insert(k_to.as_str(), gv.vertex_cell(t_vid));
                    }
                    out.push(merged);
                    if out.len() >= 300 {
                        return Ok(());
                    }
                }
                if depth >= hop.max_depth {
                    continue;
                }
                if depth > 0
                    && self.has_active_graph_rls(primary)
                    && !self.vertex_passes_rls(primary, gv.vertex_str(at), crate::store::now_ms())
                {
                    continue;
                }
                visited.push(at);
                for &dst in gv.neighbors(rid, at, reverse) {
                    if visited.contains(&dst) {
                        continue;
                    }
                    let (from_v, to_v) = if reverse { (dst, at) } else { (at, dst) };
                    stack.push((dst, depth + 1, visited.clone(), Some((from_v, to_v))));
                }
            }
        }
        Ok(())
    }

    #[cfg(feature = "gpu")]
    pub(super) fn resolve_node_ref(&self, primary: &str, key: &str) -> Option<&Row> {
        let now = crate::store::now_ms();
        if let Some(row) = self
            .store
            .find_doc_key(key)
            .filter(|r| self.row_passes_col_filter("docs", r, now))
        {
            return Some(row);
        }
        if primary != "docs" {
            if let Some(row) = self
                .store
                .get_by_id(primary, key)
                .filter(|r| self.row_passes_col_filter(primary, r, now))
            {
                return Some(row);
            }
            return self
                .store
                .collection(primary)
                .iter()
                .find(|r| row_text(r, "id") == Some(key))
                .filter(|r| self.row_passes_col_filter(primary, r, now));
        }
        None
    }

    fn resolve_node_cow(&self, primary: &str, key: &str) -> Option<Cow<'_, Row>> {
        let now = crate::store::now_ms();
        if self.store.is_disk_backed("docs") {
            if let Some(r) = self
                .store
                .disk_point_row("docs", "id", key)
                .or_else(|| self.store.disk_point_row("docs", "uri", key))
                .filter(|r| self.row_passes_col_filter("docs", r, now))
            {
                return Some(Cow::Owned(r));
            }
        } else if let Some(row) = self
            .store
            .find_doc_key(key)
            .filter(|r| self.row_passes_col_filter("docs", r, now))
        {
            return Some(Cow::Borrowed(row));
        }
        if primary != "docs" {
            if self.store.is_disk_backed(primary) {
                if let Some(r) = self
                    .store
                    .disk_point_row(primary, "id", key)
                    .filter(|r| self.row_passes_col_filter(primary, r, now))
                {
                    return Some(Cow::Owned(r));
                }
            } else if let Some(row) = self
                .store
                .get_by_id(primary, key)
                .filter(|r| self.row_passes_col_filter(primary, r, now))
            {
                return Some(Cow::Borrowed(row));
            } else if let Some(row) = self
                .store
                .collection(primary)
                .iter()
                .find(|r| row_text(r, "id") == Some(key))
                .filter(|r| self.row_passes_col_filter(primary, r, now))
            {
                return Some(Cow::Borrowed(row));
            }
        }
        None
    }

    /// Summarize edge degrees across all relations or one specific relation (`LIN-1237`).
    pub fn graph_degree_stats(&self, rel: Option<&str>) -> GraphDegreeStats {
        self.store.graph_degree_stats(rel)
    }

    /// Verify forward/reverse adjacency symmetry and node existence (`LIN-1238`).
    pub fn inspect_graph_consistency(&self) -> GraphConsistencyReport {
        self.store.inspect_graph_consistency()
    }

    /// Unweighted shortest path (BFS) resolving reverse relations via the catalog (`LIN-1215`).
    pub fn shortest_unweighted_path(
        &self,
        rel: &str,
        start: &str,
        goal: &str,
        budget: GraphPathBudget,
        allow_node: &dyn Fn(&str) -> bool,
        allow_edge: &dyn Fn(&str, &str) -> bool,
    ) -> Result<Option<GraphTraversalExplanation>, Error> {
        let (edge_rel, reverse) = match self.catalog.rel(rel).and_then(|r| r.reverse_of.as_deref())
        {
            Some(of) => (of, true),
            _ => (rel, false),
        };
        self.require_read_col("docs")?;
        let active_rls = self.has_active_graph_rls("docs");
        let now = if active_rls { super::now_ms() } else { 0 };
        let combined_allow = |k: &str| -> bool {
            allow_node(k) && (!active_rls || self.vertex_passes_rls("docs", k, now))
        };
        shortest_unweighted_path(
            &self.store,
            edge_rel,
            start,
            goal,
            reverse,
            budget,
            &combined_allow,
            allow_edge,
        )
    }

    /// Weighted shortest path (Dijkstra) resolving reverse relations via the catalog (`LIN-1216`).
    pub fn shortest_weighted_path(
        &self,
        rel: &str,
        start: &str,
        goal: &str,
        budget: GraphPathBudget,
        allow_node: &dyn Fn(&str) -> bool,
        edge_weight: &dyn Fn(&str, &str) -> Option<f64>,
    ) -> Result<Option<(f64, GraphTraversalExplanation)>, Error> {
        let (edge_rel, reverse) = match self.catalog.rel(rel).and_then(|r| r.reverse_of.as_deref())
        {
            Some(of) => (of, true),
            _ => (rel, false),
        };
        self.require_read_col("docs")?;
        let active_rls = self.has_active_graph_rls("docs");
        let now = if active_rls { super::now_ms() } else { 0 };
        let combined_allow = |k: &str| -> bool {
            allow_node(k) && (!active_rls || self.vertex_passes_rls("docs", k, now))
        };
        shortest_weighted_path(
            &self.store,
            edge_rel,
            start,
            goal,
            reverse,
            budget,
            &combined_allow,
            edge_weight,
        )
    }
}

impl ReadDb {
    /// Borrow or build the shared Copy-on-Write [`CsrGraph`] snapshot (`O(1)` once sealed).
    #[inline]
    pub fn csr_graph(&self) -> Arc<CsrGraph> {
        self.store_ref().csr_graph()
    }
}

#[inline]
fn frontier_entry_bytes(node: &str) -> usize {
    node.len().saturating_add(32)
}

fn reconstruct_vid_path(gv: GraphView<'_>, parent: &[u32], start: Vid, goal: Vid) -> Vec<Cell> {
    let mut rev_vids: Vec<Vid> = vec![goal];
    let mut cur = goal;
    while cur != start {
        let prev = parent[cur as usize];
        if prev == u32::MAX {
            break;
        }
        rev_vids.push(prev);
        cur = prev;
    }
    rev_vids
        .into_iter()
        .rev()
        .map(|vid| gv.vertex_cell(vid))
        .collect()
}

/// Unweighted shortest-path BFS over flat `u32` CSR/CSC slices (`GraphView`) with
/// zero per-step string allocations, bitset visited tracking, and frontier caps
/// (`LIN-1215`, `LIN-1217`, `LIN-1218`, `LIN-1220`, `LIN-1222`, `LIN-1228`, `LIN-1239`).
#[allow(clippy::too_many_arguments)]
pub fn shortest_unweighted_path(
    store: &Store,
    rel: &str,
    start: &str,
    goal: &str,
    reverse: bool,
    budget: GraphPathBudget,
    allow_node: &dyn Fn(&str) -> bool,
    allow_edge: &dyn Fn(&str, &str) -> bool,
) -> Result<Option<GraphTraversalExplanation>, Error> {
    if !allow_node(start) || !allow_node(goal) {
        return Ok(None);
    }
    let init_bytes = frontier_entry_bytes(start);
    if budget.max_frontier_nodes == 0 || init_bytes > budget.max_frontier_bytes {
        return Err(Error::resource_limit(format!(
            "graph BFS frontier exceeded budget at seed (max_nodes={}, max_bytes={})",
            budget.max_frontier_nodes, budget.max_frontier_bytes
        )));
    }
    if start == goal {
        return Ok(Some(GraphTraversalExplanation {
            visited_nodes: 1,
            expanded_edges: 0,
            max_frontier_len: 1,
            path: vec![Cell::from_text(start)],
        }));
    }

    let gv = store.graph_view();
    let Some(rid) = gv.lookup_rel(rel) else {
        return Ok(None);
    };
    let Some(start_vid) = gv.lookup_vid(start) else {
        return Ok(None);
    };
    // Note: `goal` may not exist in the graph (`ISLAND`), yet BFS from `start` must still
    // run so tight frontier budget checks trigger deterministically before exhausting!
    let goal_vid_opt = gv.lookup_vid(goal);

    let num_v = gv.num_vertices();
    let mut queue: VecDeque<(Vid, usize)> = VecDeque::new();
    let mut visited = VisitedBitset::with_vertices(num_v);
    let mut parent = vec![u32::MAX; num_v];

    visited.insert(start_vid);
    queue.push_back((start_vid, 0));
    let mut frontier_bytes = init_bytes;
    let mut max_frontier_len = 1usize;
    let mut expanded_edges = 0usize;

    while let Some((curr_vid, depth)) = queue.pop_front() {
        let curr_s = gv.vertex_str(curr_vid);
        frontier_bytes = frontier_bytes.saturating_sub(frontier_entry_bytes(curr_s));
        if depth >= budget.max_depth {
            continue;
        }
        // `gv.neighbors` is already canonically sorted & deduplicated in `O(1)`!
        for &dst_vid in gv.neighbors(rid, curr_vid, reverse) {
            expanded_edges += 1;
            let dst_s = gv.vertex_str(dst_vid);
            if !allow_node(dst_s) || !allow_edge(curr_s, dst_s) {
                continue;
            }
            if !visited.insert(dst_vid) {
                continue;
            }
            parent[dst_vid as usize] = curr_vid;
            if Some(dst_vid) == goal_vid_opt {
                let path = reconstruct_vid_path(gv, &parent, start_vid, dst_vid);
                return Ok(Some(GraphTraversalExplanation {
                    visited_nodes: visited.len(),
                    expanded_edges,
                    max_frontier_len: max_frontier_len.max(queue.len() + 1),
                    path,
                }));
            }
            let entry_b = frontier_entry_bytes(dst_s);
            let next_len = queue.len() + 1;
            let next_bytes = frontier_bytes.saturating_add(entry_b);
            if next_len > budget.max_frontier_nodes || next_bytes > budget.max_frontier_bytes {
                return Err(Error::resource_limit(format!(
                    "graph BFS frontier exceeded budget (nodes={next_len}/{}, bytes={next_bytes}/{})",
                    budget.max_frontier_nodes, budget.max_frontier_bytes
                )));
            }
            frontier_bytes = next_bytes;
            queue.push_back((dst_vid, depth + 1));
            if queue.len() > max_frontier_len {
                max_frontier_len = queue.len();
            }
        }
    }

    Ok(None)
}

#[derive(Clone, Copy, Debug)]
struct WeightedVidState {
    cost: f64,
    hops: usize,
    vid: Vid,
}

impl PartialEq for WeightedVidState {
    fn eq(&self, other: &Self) -> bool {
        self.cost.to_bits() == other.cost.to_bits()
            && self.hops == other.hops
            && self.vid == other.vid
    }
}

impl Eq for WeightedVidState {}

impl PartialOrd for WeightedVidState {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for WeightedVidState {
    fn cmp(&self, other: &Self) -> Ordering {
        // Because `Vid` ordering == UTF-8 lexicographical string ordering, comparing `vid`
        // preserves exact deterministic tie-breaking with zero heap string allocations!
        other
            .cost
            .total_cmp(&self.cost)
            .then_with(|| other.hops.cmp(&self.hops))
            .then_with(|| other.vid.cmp(&self.vid))
    }
}

/// Non-negative weighted shortest-path Dijkstra over flat `u32` CSR/CSC slices (`GraphView`)
/// with dense `Vid` arrays and bitsets (`LIN-1216`..`LIN-1222`, `LIN-1228`, `LIN-1239`).
#[allow(clippy::too_many_arguments)]
pub fn shortest_weighted_path(
    store: &Store,
    rel: &str,
    start: &str,
    goal: &str,
    reverse: bool,
    budget: GraphPathBudget,
    allow_node: &dyn Fn(&str) -> bool,
    edge_weight: &dyn Fn(&str, &str) -> Option<f64>,
) -> Result<Option<(f64, GraphTraversalExplanation)>, Error> {
    if !allow_node(start) || !allow_node(goal) {
        return Ok(None);
    }
    let init_bytes = frontier_entry_bytes(start);
    if budget.max_frontier_nodes == 0 || init_bytes > budget.max_frontier_bytes {
        return Err(Error::resource_limit(format!(
            "graph Dijkstra frontier exceeded budget at seed (max_nodes={}, max_bytes={})",
            budget.max_frontier_nodes, budget.max_frontier_bytes
        )));
    }
    if start == goal {
        return Ok(Some((
            0.0,
            GraphTraversalExplanation {
                visited_nodes: 1,
                expanded_edges: 0,
                max_frontier_len: 1,
                path: vec![Cell::from_text(start)],
            },
        )));
    }

    let gv = store.graph_view();
    let Some(rid) = gv.lookup_rel(rel) else {
        return Ok(None);
    };
    let Some(start_vid) = gv.lookup_vid(start) else {
        return Ok(None);
    };
    let goal_vid_opt = gv.lookup_vid(goal);

    let num_v = gv.num_vertices();
    let mut heap: BinaryHeap<WeightedVidState> = BinaryHeap::new();
    let mut best_cost = vec![f64::INFINITY; num_v];
    let mut settled = VisitedBitset::with_vertices(num_v);
    let mut parent = vec![u32::MAX; num_v];

    best_cost[start_vid as usize] = 0.0;
    heap.push(WeightedVidState {
        cost: 0.0,
        hops: 0,
        vid: start_vid,
    });
    let mut frontier_bytes = init_bytes;
    let mut max_frontier_len = 1usize;
    let mut expanded_edges = 0usize;

    while let Some(WeightedVidState { cost, hops, vid }) = heap.pop() {
        let node_s = gv.vertex_str(vid);
        frontier_bytes = frontier_bytes.saturating_sub(frontier_entry_bytes(node_s));
        if !settled.insert(vid) {
            continue;
        }
        if Some(vid) == goal_vid_opt {
            let path = reconstruct_vid_path(gv, &parent, start_vid, vid);
            return Ok(Some((
                cost,
                GraphTraversalExplanation {
                    visited_nodes: settled.len(),
                    expanded_edges,
                    max_frontier_len,
                    path,
                },
            )));
        }
        if hops >= budget.max_depth {
            continue;
        }
        for &dst_vid in gv.neighbors(rid, vid, reverse) {
            expanded_edges += 1;
            if settled.contains(dst_vid) {
                continue;
            }
            let dst_s = gv.vertex_str(dst_vid);
            if !allow_node(dst_s) {
                continue;
            }
            let Some(w) = edge_weight(node_s, dst_s) else {
                continue;
            };
            if !w.is_finite() || w < 0.0 {
                return Err(Error::runtime(format!(
                    "dijkstra edge weight on ({node_s} -> {dst_s}) must be finite and >= 0.0, got {w}"
                )));
            }
            let next_cost = cost + w;
            if next_cost < best_cost[dst_vid as usize] {
                let entry_b = frontier_entry_bytes(dst_s);
                let next_len = heap.len() + 1;
                let next_bytes = frontier_bytes.saturating_add(entry_b);
                if next_len > budget.max_frontier_nodes || next_bytes > budget.max_frontier_bytes {
                    return Err(Error::resource_limit(format!(
                        "graph Dijkstra frontier exceeded budget (nodes={next_len}/{}, bytes={next_bytes}/{})",
                        budget.max_frontier_nodes, budget.max_frontier_bytes
                    )));
                }
                best_cost[dst_vid as usize] = next_cost;
                parent[dst_vid as usize] = vid;
                frontier_bytes = next_bytes;
                heap.push(WeightedVidState {
                    cost: next_cost,
                    hops: hops + 1,
                    vid: dst_vid,
                });
                if heap.len() > max_frontier_len {
                    max_frontier_len = heap.len();
                }
            }
        }
    }

    Ok(None)
}
