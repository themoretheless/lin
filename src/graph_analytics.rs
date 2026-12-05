//! Graph Engine 2.0 (`Property Graph`, `WCOJ`, `PageRank` / `Personalized PageRank`, `WCC`, and `GraphRAG`):
//! - **ACID Property Graph Edges** (`_edge_props` durable backing + `O(1)` `by_id` lookup + weighted shortest path);
//! - **Uncapped Multi-Hop BFS** (`hop_uncapped` without the legacy `depth <= 3` or `300`-row cap);
//! - **Worst-Case Optimal Join (`WCOJ`)** galloping triangle enumeration & counting over CSR / Cold `mmap`;
//! - **Graph Analytics**: `PageRank`, `Personalized PageRank (PPR)`, and `Weakly Connected Components (WCC)`;
//! - **Unified `GraphRAG`**: Tri-modal fusion of `BM25F` (Block-Max WAND) + `HNSW` (Vector) + `Personalized PageRank`
//!   over the knowledge graph with automatic RLS enforcement and UTF-8 snippet highlighting.

use std::collections::BinaryHeap;
use std::sync::Arc;

use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

use crate::error::Error;
use crate::exec::Db;
use crate::exec::graph_ops::{GraphPathBudget, shortest_weighted_path};
use crate::fts_engine::{Bm25fConfig, highlight_snippet};
use crate::store::graph_csr::{Vid, VisitedBitset, intersect_sorted_vids};
use crate::store::{Cell, Row, row_text};

/// Reserved durable collection storing typed properties for `(rel, from, to)` property-graph edges.
pub const EDGE_PROPS_COLLECTION: &str = "_edge_props";

/// Weighted shortest-path result returned by [`Db::shortest_property_path`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PropertyGraphPath {
    pub total_cost: f64,
    pub nodes: Vec<String>,
    pub visited_nodes: usize,
    pub expanded_edges: usize,
}

#[inline]
pub fn edge_prop_id(rel: &str, from: &str, to: &str) -> String {
    format!("{rel}\x1f{from}\x1f{to}")
}

/// Configuration for [`Db::pagerank`] and [`Db::personalized_pagerank`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PageRankConfig {
    /// Damping factor (`0.85` standard).
    pub damping: f64,
    /// Maximum power-iteration rounds (`50` default).
    pub max_iters: usize,
    /// L1 convergence tolerance (`1e-6` default).
    pub tolerance: f64,
}

impl Default for PageRankConfig {
    fn default() -> Self {
        Self {
            damping: 0.85,
            max_iters: 50,
            tolerance: 1e-6,
        }
    }
}

/// Vertex score returned by [`Db::pagerank`] / [`Db::personalized_pagerank`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RankedVertex {
    pub vertex: Arc<str>,
    pub score: f64,
}

/// Connected-components summary returned by [`Db::connected_components`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectedComponentsReport {
    pub num_vertices: usize,
    pub num_components: usize,
    pub largest_component_size: usize,
    /// Component assignment `(vertex_key, component_id)` ordered by `vertex_key`.
    pub assignments: Vec<(Arc<str>, u32)>,
}

/// Configuration for tri-modal [`Db::graph_rag`] (`BM25F` + `HNSW` + `Personalized PageRank`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GraphRagConfig {
    /// Weight of normalized `BM25F` lexical relevance (`0.0..=1.0`, default `0.45`).
    pub bm25_weight: f64,
    /// Weight of `HNSW` vector cosine similarity (`0.0..=1.0`, default `0.25`).
    pub vec_weight: f64,
    /// Weight of `Personalized PageRank` graph centrality seeded by anchor hits (`0.0..=1.0`, default `0.30`).
    pub graph_ppr_weight: f64,
    /// Number of initial lexical/vector seed anchors injected into PPR (`default: 16`).
    pub seed_anchors: usize,
    /// PPR damping factor (`default: 0.80`).
    pub ppr_damping: f64,
    /// Maximum UTF-8 bytes in the generated `snippet_highlight` (`default: 160`).
    pub snippet_max_bytes: usize,
}

impl Default for GraphRagConfig {
    fn default() -> Self {
        Self {
            bm25_weight: 0.45,
            vec_weight: 0.25,
            graph_ppr_weight: 0.30,
            seed_anchors: 16,
            ppr_damping: 0.80,
            snippet_max_bytes: 160,
        }
    }
}

/// Rich GraphRAG retrieval item with decomposed score attribution and highlighted context snippet.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GraphRagHit {
    pub key: String,
    pub total_score: f64,
    pub bm25_score: f64,
    pub vec_score: f64,
    pub graph_ppr_score: f64,
    pub highlighted_snippet: String,
    pub row: Row,
}

impl Db {
    // ========================================================================
    // 1. ACID Property Graph 2.0 (`_edge_props` + Weighted Dijkstra)
    // ========================================================================

    fn ensure_edge_props_schema(&mut self) -> Result<(), Error> {
        if self.catalog.collection(EDGE_PROPS_COLLECTION).is_none() {
            self.run(&format!(
                "col {EDGE_PROPS_COLLECTION} {{ id: text, rel: text, from_key: text, to_key: text, weight: f64, props_json: text }}"
            ))?;
        }
        Ok(())
    }

    /// Insert or update an ACID-durable **Property Graph** edge `(rel, from, to)` carrying a numeric
    /// `weight` and arbitrary JSON/key-value properties (`props`), persisted through WAL, FEC, and PITR.
    pub fn upsert_property_edge(
        &mut self,
        rel: &str,
        from: &str,
        to: &str,
        weight: f64,
        props: serde_json::Value,
    ) -> Result<(), Error> {
        if !weight.is_finite() || weight < 0.0 {
            return Err(Error::runtime(
                "property edge weight must be finite and non-negative",
            ));
        }
        self.ensure_edge_props_schema()?;
        if self.catalog.rel(rel).is_none() {
            self.run(&format!("rel {rel}"))?;
        }
        let pid = edge_prop_id(rel, from, to);
        let props_str = serde_json::to_string(&props).map_err(|e| Error::runtime(e.to_string()))?;

        let mut tx = self.transaction()?;
        tx.run(&format!("append edges [ {rel} {from:?} -> {to:?} ]"))?;
        if tx.db.store.get_by_id(EDGE_PROPS_COLLECTION, &pid).is_some() {
            tx.run(&format!(
                "update {EDGE_PROPS_COLLECTION}[id == {pid:?}] cas each {{ weight: {weight}, props_json: {props_str:?} }}"
            ))?;
        } else {
            tx.run(&format!(
                "insert {EDGE_PROPS_COLLECTION} {{ id: {pid:?}, rel: {rel:?}, from_key: {from:?}, to_key: {to:?}, weight: {weight}, props_json: {props_str:?} }}"
            ))?;
        }
        tx.commit()
    }

    /// `O(1)` lookup of `(weight, props_json)` for a property edge `(rel, from, to)`.
    pub fn get_edge_props(
        &self,
        rel: &str,
        from: &str,
        to: &str,
    ) -> Option<(f64, serde_json::Value)> {
        if self.require_read_col(EDGE_PROPS_COLLECTION).is_err()
            && self.require_read_col("docs").is_err()
        {
            return None;
        }
        let pid = edge_prop_id(rel, from, to);
        let row = if self.store.is_disk_backed(EDGE_PROPS_COLLECTION) {
            self.store.disk_point_row(EDGE_PROPS_COLLECTION, "id", &pid)
        } else {
            self.store.get_by_id(EDGE_PROPS_COLLECTION, &pid).cloned()
        }?;
        let w = row.get("weight").and_then(Cell::as_f64).unwrap_or(1.0);
        let js = row
            .get("props_json")
            .and_then(Cell::text)
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or(serde_json::Value::Null);
        Some((w, js))
    }

    /// Compute the minimum-cost weighted shortest path from `start` to `goal` over `rel`
    /// using per-edge weights stored in `_edge_props` (defaulting to `1.0` for unweighted edges)
    /// while respecting collection RLS filters!
    pub fn shortest_property_path(
        &self,
        collection: &str,
        rel: &str,
        start: &str,
        goal: &str,
        budget: GraphPathBudget,
    ) -> Result<Option<PropertyGraphPath>, Error> {
        if let Some(policy) = &self.capability_policy {
            policy.check_stmt_allowed("hop", Some(collection))?;
        }
        let (edge_rel, reverse) = match self.catalog.rel(rel).and_then(|r| r.reverse_of.as_deref())
        {
            Some(of) => (of, true),
            _ => (rel, false),
        };
        let now = crate::store::now_ms();
        let res = shortest_weighted_path(
            &self.store,
            edge_rel,
            start,
            goal,
            reverse,
            budget,
            &|v| {
                self.store
                    .get_by_id(collection, v)
                    .or_else(|| self.store.find_doc_key(v))
                    .is_none_or(|r| self.row_passes_col_filter(collection, r, now))
            },
            &|u, v| {
                let (f, t) = if reverse { (v, u) } else { (u, v) };
                self.get_edge_props(edge_rel, f, t)
                    .map(|(w, _)| w)
                    .or(Some(1.0))
            },
        )?;
        Ok(res.map(|(total_cost, expl)| PropertyGraphPath {
            total_cost,
            nodes: expl
                .path
                .iter()
                .filter_map(|c| c.text().map(str::to_string))
                .collect(),
            visited_nodes: expl.visited_nodes,
            expanded_edges: expl.expanded_edges,
        }))
    }

    // ========================================================================
    // 2. Uncapped Multi-Hop Walk & Worst-Case Optimal Join (`WCOJ`) Triangles
    // ========================================================================

    /// Uncapped BFS multi-hop traversal (`max_depth` up to `u32::MAX`, `limit` unconstrained by `300`)
    /// over `GraphView` (`CsrGraph` or zero-copy `DiskGraphSegment`), enforcing RLS and `CapabilityPolicy`.
    pub fn hop_uncapped(
        &self,
        collection: &str,
        seeds: &[&str],
        rel: &str,
        max_depth: usize,
        limit: Option<usize>,
    ) -> Result<Vec<Row>, Error> {
        if let Some(policy) = &self.capability_policy {
            policy.check_stmt_allowed("hop", Some(collection))?;
        }
        if seeds.is_empty() || max_depth == 0 || limit == Some(0) || !self.store.has_any_edges() {
            return Ok(Vec::new());
        }
        let (edge_rel, reverse) = match self.catalog.rel(rel).and_then(|r| r.reverse_of.as_deref())
        {
            Some(of) => (of, true),
            _ => (rel, false),
        };
        let gv = self.store.graph_view();
        let Some(rid) = gv.lookup_rel(edge_rel) else {
            return Ok(Vec::new());
        };

        let mut seen = VisitedBitset::with_vertices(gv.num_vertices());
        let mut frontier: Vec<Vid> = Vec::new();
        let mut next: Vec<Vid> = Vec::new();
        for &s in seeds {
            if let Some(vid) = gv.lookup_vid(s)
                && seen.insert(vid)
            {
                frontier.push(vid);
            }
        }
        if frontier.is_empty() {
            return Ok(Vec::new());
        }

        let now = crate::store::now_ms();
        let cap = limit.unwrap_or(usize::MAX);
        let mut reached_vids: Vec<Vid> = Vec::new();
        let mut visited_total = frontier.len();

        for _ in 0..max_depth {
            next.clear();
            for &u in &frontier {
                for &v in gv.neighbors(rid, u, reverse) {
                    if seen.insert(v) {
                        visited_total += 1;
                        if visited_total > self.quotas.max_graph_expansion {
                            return Err(Error::runtime(format!(
                                "graph expansion count {visited_total} exceeds max_graph_expansion quota {}",
                                self.quotas.max_graph_expansion
                            )));
                        }
                        let v_key = gv.vertex_str(v);
                        let allowed = self
                            .store
                            .get_by_id(collection, v_key)
                            .or_else(|| self.store.find_doc_key(v_key))
                            .is_none_or(|r| self.row_passes_col_filter(collection, r, now));
                        if !allowed {
                            continue;
                        }
                        next.push(v);
                        reached_vids.push(v);
                        if reached_vids.len() >= cap {
                            break;
                        }
                    }
                }
                if reached_vids.len() >= cap {
                    break;
                }
            }
            if reached_vids.len() >= cap || next.is_empty() {
                break;
            }
            std::mem::swap(&mut frontier, &mut next);
        }

        reached_vids.sort_unstable();
        let mut out = Vec::with_capacity(reached_vids.len());
        for vid in reached_vids {
            let key = gv.vertex_str(vid);
            let row = if collection == "docs" {
                self.store.find_doc_key(key).cloned()
            } else {
                self.store
                    .get_by_id(collection, key)
                    .or_else(|| self.store.find_doc_key(key))
                    .cloned()
            };
            if let Some(r) = row
                && self.row_passes_col_filter(collection, &r, now)
            {
                out.push(r);
            }
        }
        Ok(out)
    }

    /// **Worst-Case Optimal Join (`WCOJ`)** directed triangle enumeration (`a -rel_ab-> b`,
    /// `b -rel_bc-> c`, `a -rel_ac-> c`) using galloping sorted-list intersection directly
    /// over `GraphView` (`CsrGraph` or cold `mmap` `DiskGraphSegment`) in AGM-optimal time!
    pub fn wcoj_triangles(
        &self,
        rel_ab: &str,
        rel_bc: &str,
        rel_ac: &str,
        limit: Option<usize>,
    ) -> Result<Vec<(Arc<str>, Arc<str>, Arc<str>)>, Error> {
        if let Some(policy) = &self.capability_policy {
            policy.check_stmt_allowed("match", None)?;
        }
        if limit == Some(0) || !self.store.has_any_edges() {
            return Ok(Vec::new());
        }
        let gv = self.store.graph_view();
        let (Some(r_ab), Some(r_bc), Some(r_ac)) = (
            gv.lookup_rel(rel_ab),
            gv.lookup_rel(rel_bc),
            gv.lookup_rel(rel_ac),
        ) else {
            return Ok(Vec::new());
        };

        let cap = limit.unwrap_or(usize::MAX);
        let mut out = Vec::new();
        let nv = gv.num_vertices() as u32;
        let rls_mask = self.graph_rls_mask("docs");
        let visible = |i: usize| rls_mask.as_ref().is_none_or(|m| m[i]);

        'outer: for a in 0..nv {
            if !visible(a as usize) {
                continue;
            }
            let ab_list = gv.neighbors(r_ab, a, false);
            if ab_list.is_empty() {
                continue;
            }
            let ac_list = gv.neighbors(r_ac, a, false);
            if ac_list.is_empty() {
                continue;
            }
            for &b in ab_list {
                if b == a || !visible(b as usize) {
                    continue;
                }
                let bc_list = gv.neighbors(r_bc, b, false);
                if bc_list.is_empty() {
                    continue;
                }
                intersect_sorted_vids(bc_list, ac_list, |c| {
                    if c != a && c != b && visible(c as usize) && out.len() < cap {
                        out.push((
                            Arc::<str>::from(gv.vertex_str(a)),
                            Arc::<str>::from(gv.vertex_str(b)),
                            Arc::<str>::from(gv.vertex_str(c)),
                        ));
                    }
                });
                if out.len() >= cap {
                    break 'outer;
                }
            }
        }
        Ok(out)
    }

    /// Count directed triangles `(a -> b, b -> c, a -> c)` without materializing `Arc<str>` tuples.
    pub fn wcoj_triangle_count(&self, rel_ab: &str, rel_bc: &str, rel_ac: &str) -> usize {
        if self.require_read_col("docs").is_err() || !self.store.has_any_edges() {
            return 0;
        }
        let active_rls = self.has_active_graph_rls("docs");
        let now = if active_rls {
            crate::store::now_ms()
        } else {
            0
        };
        let gv = self.store.graph_view();
        let (Some(r_ab), Some(r_bc), Some(r_ac)) = (
            gv.lookup_rel(rel_ab),
            gv.lookup_rel(rel_bc),
            gv.lookup_rel(rel_ac),
        ) else {
            return 0;
        };
        let mut count = 0usize;
        let nv = gv.num_vertices() as u32;
        for a in 0..nv {
            if active_rls && !self.vertex_passes_rls("docs", gv.vertex_str(a), now) {
                continue;
            }
            let ab_list = gv.neighbors(r_ab, a, false);
            let ac_list = gv.neighbors(r_ac, a, false);
            if ab_list.is_empty() || ac_list.is_empty() {
                continue;
            }
            for &b in ab_list {
                if b == a || (active_rls && !self.vertex_passes_rls("docs", gv.vertex_str(b), now))
                {
                    continue;
                }
                let bc_list = gv.neighbors(r_bc, b, false);
                if !bc_list.is_empty() {
                    intersect_sorted_vids(bc_list, ac_list, |c| {
                        if c != a
                            && c != b
                            && (!active_rls
                                || self.vertex_passes_rls("docs", gv.vertex_str(c), now))
                        {
                            count += 1;
                        }
                    });
                }
            }
        }
        count
    }

    // ========================================================================
    // 3. Graph Analytics (`PageRank`, `Personalized PageRank`, `WCC`)
    // ========================================================================

    /// Visibility mask for graph analytics over `primary`, or `None` when no RLS filter is active.
    ///
    /// Analytics must run on the RLS-visible subgraph (not just filter the returned list),
    /// otherwise hidden vertices still leak through ranks, component sizes and neighbor counts.
    fn graph_rls_mask(&self, primary: &str) -> Option<Vec<bool>> {
        if !self.has_active_graph_rls(primary) {
            return None;
        }
        let gv = self.store.graph_view();
        let now = crate::store::now_ms();
        Some(
            (0..gv.num_vertices())
                .map(|i| self.vertex_passes_rls(primary, gv.vertex_str(i as u32), now))
                .collect(),
        )
    }

    /// Compute global **PageRank** over `rel` directly on `GraphView` (`CsrGraph` or cold `mmap`),
    /// redistributing dangling-node mass uniformly across all active vertices.
    pub fn pagerank(
        &self,
        rel: &str,
        cfg: PageRankConfig,
        top_k: usize,
    ) -> Result<Vec<RankedVertex>, Error> {
        if let Some(policy) = &self.capability_policy {
            policy.check_stmt_allowed("query", None)?;
        }
        if top_k == 0 || !self.store.has_any_edges() {
            return Ok(Vec::new());
        }
        let gv = self.store.graph_view();
        let Some(rid) = gv.lookup_rel(rel) else {
            return Ok(Vec::new());
        };
        let n = gv.num_vertices();
        if n == 0 {
            return Ok(Vec::new());
        }
        // RLS: analytics operate on the visible subgraph, not merely on the returned list.
        let rls_mask = self.graph_rls_mask("docs");
        let visible = |i: usize| rls_mask.as_ref().is_none_or(|m| m[i]);
        let visible_count = rls_mask
            .as_ref()
            .map_or(n, |m| m.iter().filter(|&&v| v).count());
        if visible_count == 0 {
            return Ok(Vec::new());
        }

        let d = cfg.damping.clamp(0.0, 0.999);
        let inv_n = 1.0 / (visible_count as f64);
        let base_teleport = (1.0 - d) * inv_n;

        let mut rank = vec![0.0f64; n];
        for i in 0..n {
            if visible(i) {
                rank[i] = inv_n;
            }
        }
        let mut next_rank = vec![0.0f64; n];
        let out_deg: Vec<usize> = (0..n)
            .map(|u| {
                if !visible(u) {
                    0
                } else {
                    gv.neighbors(rid, u as u32, false)
                        .iter()
                        .filter(|&&v| visible(v as usize))
                        .count()
                }
            })
            .collect();

        for _ in 0..cfg.max_iters.max(1) {
            let mut dangling_sum = 0.0f64;
            for (u, &deg) in out_deg.iter().enumerate() {
                if deg == 0 && visible(u) {
                    dangling_sum += rank[u];
                }
            }
            let base = base_teleport + d * dangling_sum * inv_n;
            next_rank.fill(0.0);
            for i in 0..n {
                if visible(i) {
                    next_rank[i] = base;
                }
            }

            for u in 0..n {
                if !visible(u) {
                    continue;
                }
                let deg = out_deg[u];
                if deg > 0 {
                    let share = d * (rank[u] / (deg as f64));
                    for &v in gv.neighbors(rid, u as u32, false) {
                        if visible(v as usize) {
                            next_rank[v as usize] += share;
                        }
                    }
                }
            }

            let mut diff = 0.0f64;
            for i in 0..n {
                if visible(i) {
                    diff += (next_rank[i] - rank[i]).abs();
                }
            }
            std::mem::swap(&mut rank, &mut next_rank);
            if diff <= cfg.tolerance {
                break;
            }
        }

        Ok(top_k_vertices(&gv, &rank, top_k))
    }

    /// Compute **Personalized PageRank (`PPR`)** seeded by `(vertex_key, seed_weight)` pairs.
    /// Teleportation jumps exclusively back to the normalized seed distribution!
    pub fn personalized_pagerank(
        &self,
        rel: &str,
        seeds: &[(&str, f64)],
        cfg: PageRankConfig,
        top_k: usize,
    ) -> Result<Vec<RankedVertex>, Error> {
        if let Some(policy) = &self.capability_policy {
            policy.check_stmt_allowed("query", None)?;
        }
        if top_k == 0 || seeds.is_empty() || !self.store.has_any_edges() {
            return Ok(Vec::new());
        }
        let gv = self.store.graph_view();
        let Some(rid) = gv.lookup_rel(rel) else {
            return Ok(Vec::new());
        };
        let n = gv.num_vertices();
        if n == 0 {
            return Ok(Vec::new());
        }
        let rls_mask = self.graph_rls_mask("docs");
        let visible = |i: usize| rls_mask.as_ref().is_none_or(|m| m[i]);

        let mut seed_vec: SmallVec<[(usize, f64); 16]> = SmallVec::new();
        let mut total_w = 0.0f64;
        for &(k, w) in seeds {
            if w > 0.0
                && w.is_finite()
                && let Some(vid) = gv.lookup_vid(k)
                && visible(vid as usize)
            {
                seed_vec.push((vid as usize, w));
                total_w += w;
            }
        }
        if seed_vec.is_empty() || total_w <= 0.0 {
            return Ok(Vec::new());
        }
        for (_, w) in &mut seed_vec {
            *w /= total_w;
        }

        let d = cfg.damping.clamp(0.0, 0.999);
        let mut rank = vec![0.0f64; n];
        for &(idx, w) in &seed_vec {
            rank[idx] += w;
        }
        let mut next_rank = vec![0.0f64; n];
        let out_deg: Vec<usize> = (0..n)
            .map(|u| {
                if !visible(u) {
                    0
                } else {
                    gv.neighbors(rid, u as u32, false)
                        .iter()
                        .filter(|&&v| visible(v as usize))
                        .count()
                }
            })
            .collect();

        for _ in 0..cfg.max_iters.max(1) {
            let mut dangling_sum = 0.0f64;
            for (u, &deg) in out_deg.iter().enumerate() {
                if deg == 0 && rank[u] > 0.0 && visible(u) {
                    dangling_sum += rank[u];
                }
            }
            next_rank.fill(0.0);
            let tele_scale = (1.0 - d) + d * dangling_sum;
            for &(idx, w) in &seed_vec {
                next_rank[idx] += tele_scale * w;
            }

            for u in 0..n {
                if !visible(u) {
                    continue;
                }
                let ru = rank[u];
                let deg = out_deg[u];
                if ru > 0.0 && deg > 0 {
                    let share = d * (ru / (deg as f64));
                    for &v in gv.neighbors(rid, u as u32, false) {
                        if visible(v as usize) {
                            next_rank[v as usize] += share;
                        }
                    }
                }
            }

            let mut diff = 0.0f64;
            for i in 0..n {
                if visible(i) {
                    diff += (next_rank[i] - rank[i]).abs();
                }
            }
            std::mem::swap(&mut rank, &mut next_rank);
            if diff <= cfg.tolerance {
                break;
            }
        }

        Ok(top_k_vertices(&gv, &rank, top_k))
    }

    /// Compute **Weakly Connected Components (`WCC`)** in `O(V + E)` over `GraphView` (`out` + `in` CSR/CSC).
    pub fn connected_components(&self, rel: &str) -> Result<ConnectedComponentsReport, Error> {
        if let Some(policy) = &self.capability_policy {
            policy.check_stmt_allowed("query", None)?;
        }
        if !self.store.has_any_edges() {
            return Ok(ConnectedComponentsReport {
                num_vertices: 0,
                num_components: 0,
                largest_component_size: 0,
                assignments: Vec::new(),
            });
        }
        let gv = self.store.graph_view();
        let Some(rid) = gv.lookup_rel(rel) else {
            return Ok(ConnectedComponentsReport {
                num_vertices: gv.num_vertices(),
                num_components: 0,
                largest_component_size: 0,
                assignments: Vec::new(),
            });
        };
        let n = gv.num_vertices();
        let rls_mask = self.graph_rls_mask("docs");
        let visible = |i: usize| rls_mask.as_ref().is_none_or(|m| m[i]);
        let mut comp_of = vec![u32::MAX; n];
        let mut queue = Vec::with_capacity(64);
        let mut comp_id = 0u32;
        let mut largest = 0usize;

        for start in 0..n {
            if comp_of[start] != u32::MAX || !visible(start) {
                continue;
            }
            let out_n = gv.neighbors(rid, start as u32, false);
            let in_n = gv.neighbors(rid, start as u32, true);
            if out_n.is_empty() && in_n.is_empty() {
                continue;
            }
            comp_of[start] = comp_id;
            queue.clear();
            queue.push(start as u32);
            let mut head = 0usize;
            while head < queue.len() {
                let u = queue[head];
                head += 1;
                for &v in gv
                    .neighbors(rid, u, false)
                    .iter()
                    .chain(gv.neighbors(rid, u, true).iter())
                {
                    let vi = v as usize;
                    if visible(vi) && comp_of[vi] == u32::MAX {
                        comp_of[vi] = comp_id;
                        queue.push(v);
                    }
                }
            }
            largest = largest.max(queue.len());
            comp_id += 1;
        }

        let mut assignments = Vec::new();
        for (i, &cid) in comp_of.iter().enumerate() {
            if cid != u32::MAX && visible(i) {
                assignments.push((Arc::<str>::from(gv.vertex_str(i as u32)), cid));
            }
        }
        Ok(ConnectedComponentsReport {
            num_vertices: assignments.len(),
            num_components: comp_id as usize,
            largest_component_size: largest,
            assignments,
        })
    }

    // ========================================================================
    // 4. Tri-Modal Unified `GraphRAG` (`BM25F/WAND` + `HNSW` + `PPR` + Snippets)
    // ========================================================================

    /// Execute tri-modal **GraphRAG** retrieval over `collection` and relation `rel`:
    /// 1. Scores lexical matches with **FTS v3 `BM25F` Block-Max WAND / Query DSL**;
    /// 2. Scores semantic similarity via **HNSW / Vector Search**;
    /// 3. Seeds **Personalized PageRank (`PPR`)** over `GraphView` (`CsrGraph` / cold `mmap`)
    ///    from the top anchor documents so structurally linked neighborhood documents are
    ///    surfaced even when they lack exact lexical overlap;
    /// 4. Enforces collection RLS & `CapabilityPolicy`, and generates UTF-8 highlighted snippets!
    pub fn graph_rag(
        &self,
        collection: &str,
        query: &str,
        rel: &str,
        cfg: &GraphRagConfig,
        top_k: usize,
    ) -> Result<Vec<GraphRagHit>, Error> {
        if let Some(policy) = &self.capability_policy {
            policy.check_stmt_allowed("search", Some(collection))?;
        }
        if top_k == 0 {
            return Ok(Vec::new());
        }
        let rows = self.store.collection(collection);
        if rows.is_empty() {
            return Ok(Vec::new());
        }

        let now = crate::store::now_ms();
        let candidate_pool = top_k.saturating_mul(6).max(cfg.seed_anchors.max(32));

        // 1. Lexical leg (`BM25F` + DSL):
        let mut bm25_by_idx: FxHashMap<usize, f64> = FxHashMap::default();
        if cfg.bm25_weight > 0.0
            && let Some(fts) = self.store.fts_get(collection)
        {
            let eng = fts.engine_v3(rows);
            let hits = eng.search_dsl(query, &Bm25fConfig::default(), candidate_pool);
            let max_s = hits.first().map_or(1.0, |h| (h.score as f64).max(1e-9));
            for h in hits {
                let idx = h.doc_id as usize;
                if let Some(r) = rows.get(idx)
                    && self.row_passes_col_filter(collection, r, now)
                {
                    bm25_by_idx.insert(idx, (h.score as f64) / max_s);
                }
            }
        }

        // 2. Semantic Vector leg (`HNSW` / cosine):
        let mut vec_by_idx: FxHashMap<usize, f64> = FxHashMap::default();
        if cfg.vec_weight > 0.0
            && self.embedder.is_some()
            && self
                .catalog
                .collection(collection)
                .is_some_and(|c| c.has_vec())
        {
            let v_hits = self.vector_search_indices_with_hint(
                Some(collection),
                rows,
                query,
                Some(candidate_pool),
            )?;
            let max_v = v_hits.first().map_or(1.0, |(s, _)| s.max(1e-9));
            for (s, idx) in v_hits {
                if let Some(r) = rows.get(idx)
                    && self.row_passes_col_filter(collection, r, now)
                {
                    vec_by_idx.insert(idx, (s / max_v).clamp(0.0, 1.0));
                }
            }
        }

        // 3. Build seed anchor distribution for Personalized PageRank:
        let mut anchor_scores: Vec<(usize, f64)> = Vec::new();
        for (&idx, &bs) in &bm25_by_idx {
            let vs = vec_by_idx.get(&idx).copied().unwrap_or(0.0);
            anchor_scores.push((idx, cfg.bm25_weight * bs + cfg.vec_weight * vs));
        }
        for (&idx, &vs) in &vec_by_idx {
            if !bm25_by_idx.contains_key(&idx) {
                anchor_scores.push((idx, cfg.vec_weight * vs));
            }
        }
        anchor_scores.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        anchor_scores.truncate(cfg.seed_anchors.max(1));

        let mut ppr_by_idx: FxHashMap<usize, f64> = FxHashMap::default();
        if cfg.graph_ppr_weight > 0.0 && !anchor_scores.is_empty() && self.store.has_any_edges() {
            let mut seed_pairs: Vec<(&str, f64)> = Vec::with_capacity(anchor_scores.len() * 2);
            for &(idx, w) in &anchor_scores {
                let r = &rows[idx];
                if let Some(id) = row_text(r, "id") {
                    seed_pairs.push((id, w));
                }
                if let Some(uri) = row_text(r, "uri") {
                    seed_pairs.push((uri, w));
                }
            }
            let ppr_hits = self.personalized_pagerank(
                rel,
                &seed_pairs,
                PageRankConfig {
                    damping: cfg.ppr_damping,
                    max_iters: 30,
                    tolerance: 1e-6,
                },
                candidate_pool,
            )?;
            let max_ppr = ppr_hits.first().map_or(1.0, |h| h.score.max(1e-9));
            for h in ppr_hits {
                let key = h.vertex.as_ref();
                let resolved_idx = if collection == "docs" {
                    self.store
                        .by_id
                        .get("docs")
                        .and_then(|m| m.get(key).copied())
                        .or_else(|| self.store.docs_by_uri.get(key).copied())
                } else {
                    self.store
                        .by_id
                        .get(collection)
                        .and_then(|m| m.get(key).copied())
                };
                if let Some(idx) = resolved_idx
                    && let Some(r) = rows.get(idx)
                    && self.row_passes_col_filter(collection, r, now)
                {
                    let norm_p = h.score / max_ppr;
                    let entry = ppr_by_idx.entry(idx).or_insert(0.0);
                    if norm_p > *entry {
                        *entry = norm_p;
                    }
                }
            }
        }

        // 4. Fuse all candidate indices & build highlighted snippets:
        let mut all_idxs: Vec<usize> = bm25_by_idx
            .keys()
            .chain(vec_by_idx.keys())
            .chain(ppr_by_idx.keys())
            .copied()
            .collect();
        all_idxs.sort_unstable();
        all_idxs.dedup();

        let mut hits: Vec<(usize, f64, f64, f64, f64)> = Vec::with_capacity(all_idxs.len());
        for idx in all_idxs {
            let bs = bm25_by_idx.get(&idx).copied().unwrap_or(0.0);
            let vs = vec_by_idx.get(&idx).copied().unwrap_or(0.0);
            let gs = ppr_by_idx.get(&idx).copied().unwrap_or(0.0);
            let total = cfg.bm25_weight * bs + cfg.vec_weight * vs + cfg.graph_ppr_weight * gs;
            if total > 0.0 {
                hits.push((idx, total, bs, vs, gs));
            }
        }
        hits.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        hits.truncate(top_k);

        let mut out = Vec::with_capacity(hits.len());
        for (idx, total, bs, vs, gs) in hits {
            let row = rows[idx].clone();
            let key = row_text(&row, "uri")
                .or_else(|| row_text(&row, "id"))
                .unwrap_or("")
                .to_string();
            let body_or_title = row_text(&row, "body")
                .or_else(|| row_text(&row, "title"))
                .unwrap_or("");
            let highlighted_snippet = highlight_snippet(
                body_or_title,
                query,
                cfg.snippet_max_bytes.max(32),
                "<mark>",
                "</mark>",
            );
            out.push(GraphRagHit {
                key,
                total_score: total,
                bm25_score: bs,
                vec_score: vs,
                graph_ppr_score: gs,
                highlighted_snippet,
                row,
            });
        }
        Ok(out)
    }
}

#[derive(Clone, Copy, PartialEq)]
struct MinRankEntry {
    score: f64,
    vid: u32,
}

impl Eq for MinRankEntry {}

impl PartialOrd for MinRankEntry {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for MinRankEntry {
    #[inline]
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other
            .score
            .total_cmp(&self.score)
            .then_with(|| self.vid.cmp(&other.vid))
    }
}

fn top_k_vertices(
    gv: &crate::store::GraphView<'_>,
    scores: &[f64],
    top_k: usize,
) -> Vec<RankedVertex> {
    let mut heap: BinaryHeap<MinRankEntry> = BinaryHeap::with_capacity(top_k.min(scores.len()));
    for (i, &s) in scores.iter().enumerate() {
        if s <= 0.0 {
            continue;
        }
        let cand = MinRankEntry {
            score: s,
            vid: i as u32,
        };
        if heap.len() < top_k {
            heap.push(cand);
        } else if let Some(mut worst) = heap.peek_mut()
            && (s > worst.score || (s == worst.score && (i as u32) < worst.vid))
        {
            *worst = cand;
        }
    }
    let mut out: Vec<(u32, f64)> = heap.into_iter().map(|e| (e.vid, e.score)).collect();
    out.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out.into_iter()
        .map(|(vid, score)| RankedVertex {
            vertex: Arc::<str>::from(gv.vertex_str(vid)),
            score,
        })
        .collect()
}
