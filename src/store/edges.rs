//! Graph edge storage, `O(1)` Copy-on-Write [`EdgeList`] and `GraphAdjIndex`,
//! lazy lock-free [`CsrGraph`] caching, cold `mmap` [`DiskGraphSegment`] integration,
//! and SPO fact triple indexing.

use std::collections::BTreeMap;
use std::ops::Deref;
use std::path::Path;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::Error;

use super::Store;
use super::graph_csr::{CsrGraph, DiskGraphSegment, GraphView};
use super::value::{Cell, Row, spo_key};

static NEXT_GRAPH_EPOCH: AtomicU64 = AtomicU64::new(1);

#[inline]
fn next_graph_epoch() -> u64 {
    NEXT_GRAPH_EPOCH.fetch_add(1, Ordering::Relaxed)
}

#[inline]
pub(super) fn facts_ops_shape() -> &'static Arc<super::row::Shape> {
    static SHAPE: OnceLock<Arc<super::row::Shape>> = OnceLock::new();
    SHAPE.get_or_init(|| Row::shape_of(&["o", "p", "s"]))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Edge {
    pub rel: String,
    pub from: String,
    pub to: String,
}

/// Copy-on-Write edge list (`Arc<Vec<Edge>>`) with monotonic write `epoch` and
/// lock-free shared [`CsrGraph`] cache.
///
/// Cloning [`EdgeList`] (e.g. during `Db::reader()` / `Store::clone_for_read` / `mem_backup`)
/// is **`O(1)`** (three atomic reference count increments) regardless of graph size,
/// and shares any already-built [`CsrGraph`] across writer and readers without locks.
#[derive(Debug)]
pub struct EdgeList {
    vec: Arc<Vec<Edge>>,
    epoch: u64,
    csr_cache: Arc<OnceLock<Arc<CsrGraph>>>,
    reads_since_mutation: Arc<AtomicU32>,
}

impl EdgeList {
    #[inline]
    pub fn new() -> Self {
        Self {
            vec: Arc::new(Vec::new()),
            epoch: next_graph_epoch(),
            csr_cache: Arc::new(OnceLock::new()),
            reads_since_mutation: Arc::new(AtomicU32::new(0)),
        }
    }

    #[inline]
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    #[inline]
    fn touch(&mut self) {
        self.epoch = next_graph_epoch();
        if self.csr_cache.get().is_some() || Arc::strong_count(&self.csr_cache) > 1 {
            self.csr_cache = Arc::new(OnceLock::new());
        }
        if self.reads_since_mutation.load(Ordering::Relaxed) != 0
            || Arc::strong_count(&self.reads_since_mutation) > 1
        {
            self.reads_since_mutation = Arc::new(AtomicU32::new(0));
        }
    }

    #[inline]
    pub(crate) fn invalidate_csr(&mut self) {
        if self.csr_cache.get().is_some() || Arc::strong_count(&self.csr_cache) > 1 {
            self.csr_cache = Arc::new(OnceLock::new());
        }
    }

    #[inline]
    pub(crate) fn peek_csr(&self) -> Option<&Arc<CsrGraph>> {
        self.csr_cache.get()
    }

    #[inline]
    pub(crate) fn note_read_and_should_seal_csr(&self) -> bool {
        if self.csr_cache.get().is_some() {
            return true;
        }
        if self.vec.len() <= 2048 {
            return true;
        }
        let prev = self.reads_since_mutation.fetch_add(1, Ordering::Relaxed);
        prev >= 1
    }

    #[inline]
    pub(crate) fn get_or_init_csr(&self, init: impl FnOnce() -> Arc<CsrGraph>) -> &Arc<CsrGraph> {
        self.csr_cache.get_or_init(init)
    }

    #[inline]
    pub fn reserve(&mut self, additional: usize) {
        if additional > 0 {
            Arc::make_mut(&mut self.vec).reserve(additional);
        }
    }

    #[inline]
    pub fn push(&mut self, edge: Edge) {
        self.touch();
        Arc::make_mut(&mut self.vec).push(edge);
    }

    #[inline]
    pub fn pop(&mut self) -> Option<Edge> {
        self.touch();
        Arc::make_mut(&mut self.vec).pop()
    }

    #[inline]
    pub fn truncate(&mut self, len: usize) {
        if len < self.vec.len() {
            self.touch();
            Arc::make_mut(&mut self.vec).truncate(len);
        }
    }

    #[inline]
    pub fn clear(&mut self) {
        if !self.vec.is_empty() {
            self.touch();
            Arc::make_mut(&mut self.vec).clear();
        }
    }

    #[inline]
    pub fn retain<F: FnMut(&Edge) -> bool>(&mut self, f: F) {
        self.touch();
        Arc::make_mut(&mut self.vec).retain(f);
    }

    #[inline]
    pub fn extend<I: IntoIterator<Item = Edge>>(&mut self, iter: I) {
        self.touch();
        Arc::make_mut(&mut self.vec).extend(iter);
    }

    #[inline]
    pub fn shrink_to_fit(&mut self) -> usize {
        if Arc::strong_count(&self.vec) > 1 {
            return 0;
        }
        let v = Arc::make_mut(&mut self.vec);
        let excess = v.capacity().saturating_sub(v.len());
        v.shrink_to_fit();
        excess * std::mem::size_of::<Edge>()
    }

    #[inline]
    pub fn into_vec(self) -> Vec<Edge> {
        Arc::unwrap_or_clone(self.vec)
    }
}

impl Default for EdgeList {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for EdgeList {
    #[inline]
    fn clone(&self) -> Self {
        Self {
            vec: Arc::clone(&self.vec),
            epoch: self.epoch,
            csr_cache: Arc::clone(&self.csr_cache),
            reads_since_mutation: Arc::clone(&self.reads_since_mutation),
        }
    }
}

impl PartialEq for EdgeList {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.vec, &other.vec) || *self.vec == *other.vec
    }
}

impl Eq for EdgeList {}

impl PartialEq<Vec<Edge>> for EdgeList {
    #[inline]
    fn eq(&self, other: &Vec<Edge>) -> bool {
        self.vec.as_slice() == other.as_slice()
    }
}

impl PartialEq<[Edge]> for EdgeList {
    #[inline]
    fn eq(&self, other: &[Edge]) -> bool {
        self.vec.as_slice() == other
    }
}

impl Deref for EdgeList {
    type Target = [Edge];

    #[inline]
    fn deref(&self) -> &[Edge] {
        self.vec.as_slice()
    }
}

impl From<Vec<Edge>> for EdgeList {
    #[inline]
    fn from(v: Vec<Edge>) -> Self {
        Self {
            vec: Arc::new(v),
            epoch: next_graph_epoch(),
            csr_cache: Arc::new(OnceLock::new()),
            reads_since_mutation: Arc::new(AtomicU32::new(0)),
        }
    }
}

impl<'a> IntoIterator for &'a EdgeList {
    type Item = &'a Edge;
    type IntoIter = std::slice::Iter<'a, Edge>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.vec.iter()
    }
}

impl IntoIterator for EdgeList {
    type Item = Edge;
    type IntoIter = std::vec::IntoIter<Edge>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        Arc::unwrap_or_clone(self.vec).into_iter()
    }
}

impl Serialize for EdgeList {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.vec.as_slice().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for EdgeList {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let v = Vec::<Edge>::deserialize(deserializer)?;
        Ok(Self::from(v))
    }
}

/// Degree and fanout summary across stored graph edges (`LIN-1237`).
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct GraphDegreeStats {
    pub edge_count: usize,
    pub distinct_sources: usize,
    pub distinct_targets: usize,
    pub max_out_degree: usize,
    pub max_in_degree: usize,
    pub avg_out_degree: f64,
}

/// Forward/reverse adjacency symmetry and endpoint existence report (`LIN-1238`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct GraphConsistencyReport {
    pub valid: bool,
    pub forward_edges: usize,
    pub reverse_edges: usize,
    pub forward_reverse_mismatches: usize,
    pub dangling_sources: usize,
    pub dangling_targets: usize,
}

pub(super) type FactKey = (Arc<str>, Arc<str>, Arc<str>);
pub(crate) type AdjacencyMap = FxHashMap<Arc<str>, FxHashMap<Arc<str>, Vec<Arc<str>>>>;

#[derive(Debug, Clone, Default)]
pub(crate) struct GraphAdjInner {
    pub edge_keys: FxHashSet<(Arc<str>, Arc<str>, Arc<str>)>,
    pub edges_out: AdjacencyMap,
    pub edges_in: AdjacencyMap,
}

/// Copy-on-Write dynamic adjacency index synchronized to [`EdgeList::epoch`].
#[derive(Debug, Clone)]
pub(crate) struct GraphAdjIndex {
    pub inner: Arc<GraphAdjInner>,
    pub synced_epoch: u64,
}

impl GraphAdjIndex {
    #[inline]
    pub fn empty_at(epoch: u64) -> Self {
        Self {
            inner: Arc::new(GraphAdjInner::default()),
            synced_epoch: epoch,
        }
    }

    #[inline]
    pub fn unsynced() -> Self {
        Self {
            inner: Arc::new(GraphAdjInner::default()),
            synced_epoch: 0,
        }
    }

    #[inline]
    pub fn reserve(&mut self, additional: usize) {
        if additional > 0 {
            Arc::make_mut(&mut self.inner).edge_keys.reserve(additional);
        }
    }

    #[inline]
    pub fn shrink_to_fit(&mut self) {
        if Arc::strong_count(&self.inner) > 1 {
            return;
        }
        let g = Arc::make_mut(&mut self.inner);
        g.edge_keys.shrink_to_fit();
        g.edges_out.shrink_to_fit();
        g.edges_in.shrink_to_fit();
    }
}

#[inline]
fn intern_node_arc(
    node: &str,
    rel_out: Option<&FxHashMap<Arc<str>, Vec<Arc<str>>>>,
    rel_in: Option<&FxHashMap<Arc<str>, Vec<Arc<str>>>>,
    by_id: &BTreeMap<String, FxHashMap<Arc<str>, usize>>,
) -> Arc<str> {
    if let Some(m) = rel_out
        && let Some((k, _)) = m.get_key_value(node)
    {
        return Arc::clone(k);
    }
    if let Some(m) = rel_in
        && let Some((k, _)) = m.get_key_value(node)
    {
        return Arc::clone(k);
    }
    for col_map in by_id.values() {
        if let Some((k, _)) = col_map.get_key_value(node) {
            return Arc::clone(k);
        }
    }
    Arc::<str>::from(node)
}

#[inline]
fn spo_contains(
    map: &FxHashMap<FactKey, usize>,
    s: &Arc<str>,
    p: &Arc<str>,
    o: &Arc<str>,
) -> Option<usize> {
    if map.is_empty() {
        return None;
    }
    // SAFETY: `probe` is wrapped in `ManuallyDrop` (never dropped) and only borrowed
    // as `&FactKey` for the duration of `map.get` while `s`, `p`, `o` remain live.
    let probe = std::mem::ManuallyDrop::new(unsafe {
        (std::ptr::read(s), std::ptr::read(p), std::ptr::read(o))
    });
    map.get(&*probe).copied()
}

impl Store {
    #[inline]
    pub(crate) fn is_adj_synced(&self) -> bool {
        self.graph_adj.synced_epoch == self.edges.epoch()
    }

    #[inline]
    pub fn has_any_edges(&self) -> bool {
        !self.edges.is_empty()
            || self
                .cold_graph
                .as_ref()
                .is_some_and(|c| c.total_edges() > 0)
    }

    #[inline]
    pub fn total_edge_count(&self) -> usize {
        if self.cold_graph.is_none() {
            return self.edges.len();
        }
        if self.edges.is_empty() {
            return self.cold_graph.as_ref().map_or(0, |c| c.total_edges());
        }
        self.csr_graph_ref().total_edges()
    }

    /// Seal (if needed) and borrow the shared [`CsrGraph`] (`O(1)` once built).
    #[inline]
    pub fn csr_graph_ref(&self) -> &Arc<CsrGraph> {
        self.edges
            .get_or_init_csr(|| CsrGraph::build(&self.edges, self.cold_graph.as_deref()))
    }

    /// Clone the shared [`Arc<CsrGraph>`] handle (`O(1)` once built).
    #[inline]
    pub fn csr_graph(&self) -> Arc<CsrGraph> {
        Arc::clone(self.csr_graph_ref())
    }

    /// Return a unified [`GraphView`] without allocating in RAM when backed purely by `cold_graph`.
    #[inline]
    pub fn graph_view(&self) -> GraphView<'_> {
        if self.edges.is_empty()
            && let Some(cg) = self.cold_graph.as_deref()
        {
            return GraphView::Cold(cg);
        }
        GraphView::Hot(self.csr_graph_ref())
    }

    /// Adaptive CSR view for hot traversal paths: returns `Some(GraphView)` immediately if
    /// `cold_graph` is attached, CSR is already warm, the graph has `<= 2048` edges, or at
    /// least one read occurred since the last mutation; otherwise returns `None` so single-shot
    /// point hops interleaved with single-edge writes stay `O(1)` without rebuilding CSR.
    #[inline]
    pub(crate) fn adaptive_graph_view(&self) -> Option<GraphView<'_>> {
        if self.edges.is_empty()
            && let Some(cg) = self.cold_graph.as_deref()
        {
            return Some(GraphView::Cold(cg));
        }
        if self.cold_graph.is_some() || self.edges.note_read_and_should_seal_csr() {
            return Some(GraphView::Hot(self.csr_graph_ref()));
        }
        None
    }

    /// Return all edges across both cold `mmap` (`cold_graph`) and hot (`self.edges`) tiers.
    /// Zero-allocation borrow when `cold_graph` is absent.
    pub fn all_edges_cow(&self) -> std::borrow::Cow<'_, [Edge]> {
        let Some(cg) = self.cold_graph.as_deref() else {
            return std::borrow::Cow::Borrowed(&self.edges);
        };
        let mut merged = cg.materialize_edges();
        if !self.edges.is_empty() {
            let mut seen: rustc_hash::FxHashSet<(String, String, String)> = merged
                .iter()
                .map(|e| (e.rel.clone(), e.from.clone(), e.to.clone()))
                .collect();
            for e in self.edges.iter() {
                if seen.insert((e.rel.clone(), e.from.clone(), e.to.clone())) {
                    merged.push(e.clone());
                }
            }
        }
        std::borrow::Cow::Owned(merged)
    }

    /// Restore exact hot `edges` + `cold_graph` state during overlay transaction savepoint rollback.
    pub(crate) fn restore_edges_snapshot(
        &mut self,
        saved_edges: Vec<Edge>,
        saved_cold: Option<Arc<DiskGraphSegment>>,
    ) {
        self.edges = EdgeList::from(saved_edges);
        self.cold_graph = saved_cold;
        self.edges.invalidate_csr();
        self.rebuild_edge_keys();
    }

    /// Spill all current hot + cold edges into a CRC32C-verified `mmap` [`DiskGraphSegment`] (`LGRF\x01`),
    /// clearing hot `Vec<Edge>` and `GraphAdjIndex` allocations in RAM.
    pub fn spill_graph_to_cold(&mut self, path: impl AsRef<Path>) -> Result<usize, Error> {
        let csr = self.csr_graph();
        let count = csr.total_edges();
        DiskGraphSegment::write_from_csr(path.as_ref(), &csr)?;
        let seg = DiskGraphSegment::open_mmap(path.as_ref())?;
        self.edges.clear();
        self.edges.shrink_to_fit();
        self.graph_adj = GraphAdjIndex::empty_at(self.edges.epoch());
        self.cold_graph = Some(Arc::new(seg));
        self.edges.invalidate_csr();
        Ok(count)
    }

    /// Attach an existing `LGRF\x01` cold graph segment via zero-copy `mmap`.
    pub fn attach_cold_graph(&mut self, path: impl AsRef<Path>) -> Result<usize, Error> {
        let seg = DiskGraphSegment::open_mmap(path)?;
        let count = seg.total_edges();
        self.cold_graph = Some(Arc::new(seg));
        self.edges.invalidate_csr();
        Ok(count)
    }

    /// Promote any attached `cold_graph` segment back into hot `Store::edges`.
    pub fn promote_cold_graph(&mut self) -> usize {
        let Some(cg) = self.cold_graph.take() else {
            return 0;
        };
        self.edges.invalidate_csr();
        let cold_edges = cg.materialize_edges();
        let mut promoted = 0usize;
        self.edges.reserve(cold_edges.len());
        self.graph_adj.reserve(cold_edges.len());
        for e in cold_edges {
            if self.append_edge_parts(&e.rel, &e.from, &e.to) {
                promoted += 1;
            }
        }
        promoted
    }

    pub(super) fn rebuild_edge_keys(&mut self) {
        let mut inner = GraphAdjInner::default();
        inner.edge_keys.reserve(self.edges.len());
        for e in &self.edges {
            let rel_arc = inner
                .edges_out
                .get_key_value(e.rel.as_str())
                .map(|(k, _)| Arc::clone(k))
                .unwrap_or_else(|| Arc::<str>::from(e.rel.as_str()));
            let rel_out = inner.edges_out.get(e.rel.as_str());
            let rel_in = inner.edges_in.get(e.rel.as_str());
            let from_arc = intern_node_arc(e.from.as_str(), rel_out, rel_in, &self.by_id);
            let to_arc = if e.from == e.to {
                Arc::clone(&from_arc)
            } else {
                intern_node_arc(e.to.as_str(), rel_out, rel_in, &self.by_id)
            };
            inner.edge_keys.insert((
                Arc::clone(&rel_arc),
                Arc::clone(&from_arc),
                Arc::clone(&to_arc),
            ));
            inner
                .edges_out
                .entry(Arc::clone(&rel_arc))
                .or_default()
                .entry(Arc::clone(&from_arc))
                .or_default()
                .push(Arc::clone(&to_arc));
            inner
                .edges_in
                .entry(rel_arc)
                .or_default()
                .entry(to_arc)
                .or_default()
                .push(from_arc);
        }
        self.graph_adj = GraphAdjIndex {
            inner: Arc::new(inner),
            synced_epoch: self.edges.epoch(),
        };
    }

    pub(super) fn rollback_edges_to(&mut self, edge_len: usize) {
        if self.edges.len() <= edge_len {
            return;
        }
        if self.is_adj_synced() && self.graph_adj.inner.edge_keys.len() == self.edges.len() {
            let g = Arc::make_mut(&mut self.graph_adj.inner);
            for idx in (edge_len..self.edges.len()).rev() {
                let e = &self.edges[idx];
                if let Some((rel_arc, out_by_node)) = g.edges_out.get_key_value(e.rel.as_str())
                    && let Some((from_arc, _)) = out_by_node.get_key_value(e.from.as_str())
                    && let Some((to_arc, _)) = g
                        .edges_in
                        .get(e.rel.as_str())
                        .and_then(|m| m.get_key_value(e.to.as_str()))
                {
                    let probe = std::mem::ManuallyDrop::new(unsafe {
                        (
                            std::ptr::read(rel_arc),
                            std::ptr::read(from_arc),
                            std::ptr::read(to_arc),
                        )
                    });
                    g.edge_keys.remove(&*probe);
                }
                if let Some(by_node) = g.edges_out.get_mut(e.rel.as_str())
                    && let Some(list) = by_node.get_mut(e.from.as_str())
                {
                    if list.last().is_some_and(|x| x.as_ref() == e.to) {
                        list.pop();
                    } else {
                        list.retain(|x| x.as_ref() != e.to);
                    }
                }
                if let Some(by_node) = g.edges_in.get_mut(e.rel.as_str())
                    && let Some(list) = by_node.get_mut(e.to.as_str())
                {
                    if list.last().is_some_and(|x| x.as_ref() == e.from) {
                        list.pop();
                    } else {
                        list.retain(|x| x.as_ref() != e.from);
                    }
                }
            }
            self.edges.truncate(edge_len);
            self.graph_adj.synced_epoch = self.edges.epoch();
        } else {
            self.edges.truncate(edge_len);
            self.rebuild_edge_keys();
        }
    }

    /// Invoke closure for each outgoing or incoming neighbor key with zero heap/Arc allocations!
    #[inline]
    pub fn for_each_neighbor(&self, rel: &str, node: &str, reverse: bool, mut f: impl FnMut(&str)) {
        if self.cold_graph.is_some() || self.edges.peek_csr().is_some() {
            let gv = self.graph_view();
            if let (Some(rid), Some(vid)) = (gv.lookup_rel(rel), gv.lookup_vid(node)) {
                for &dst_vid in gv.neighbors(rid, vid, reverse) {
                    f(gv.vertex_str(dst_vid));
                }
            }
            return;
        }
        if self.is_adj_synced() {
            let g = &self.graph_adj.inner;
            let map = if reverse { &g.edges_in } else { &g.edges_out };
            if let Some(by_node) = map.get(rel)
                && let Some(list) = by_node.get(node)
            {
                for dst in list {
                    f(dst.as_ref());
                }
            }
            return;
        }
        for e in &self.edges {
            if e.rel == rel {
                if reverse {
                    if e.to == node {
                        f(e.from.as_str());
                    }
                } else if e.from == node {
                    f(e.to.as_str());
                }
            }
        }
    }

    /// Invoke closure for each outgoing or incoming neighbor `Arc<str>` key without string/tuple allocations.
    #[inline]
    pub fn for_each_neighbor_arc(
        &self,
        rel: &Arc<str>,
        node: &Arc<str>,
        reverse: bool,
        mut f: impl FnMut(&Arc<str>),
    ) {
        if self.cold_graph.is_some() {
            let csr = self.csr_graph_ref();
            if let (Some(rid), Some(vid)) =
                (csr.lookup_rel(rel.as_ref()), csr.lookup_vid(node.as_ref()))
            {
                for &dst_vid in csr.neighbors(rid, vid, reverse) {
                    f(csr.vertex_arc(dst_vid));
                }
            }
            return;
        }
        if let Some(csr) = self.edges.peek_csr() {
            if let (Some(rid), Some(vid)) =
                (csr.lookup_rel(rel.as_ref()), csr.lookup_vid(node.as_ref()))
            {
                for &dst_vid in csr.neighbors(rid, vid, reverse) {
                    f(csr.vertex_arc(dst_vid));
                }
            }
            return;
        }
        if self.is_adj_synced() {
            let g = &self.graph_adj.inner;
            let map = if reverse { &g.edges_in } else { &g.edges_out };
            if let Some(by_node) = map.get(rel.as_ref())
                && let Some(list) = by_node.get(node.as_ref())
            {
                for dst in list {
                    f(dst);
                }
            }
            return;
        }
        for e in &self.edges {
            if e.rel == rel.as_ref() {
                if reverse {
                    if e.to == node.as_ref() {
                        let dst_arc = Arc::<str>::from(e.from.as_str());
                        f(&dst_arc);
                    }
                } else if e.from == node.as_ref() {
                    let dst_arc = Arc::<str>::from(e.to.as_str());
                    f(&dst_arc);
                }
            }
        }
    }

    /// Outgoing or incoming neighbor keys for `(rel, node)` in O(1) borrowed lookup.
    #[inline]
    pub fn edge_neighbors(&self, rel: &str, node: &str, reverse: bool) -> Vec<Arc<str>> {
        if self.cold_graph.is_some() || self.edges.peek_csr().is_some() {
            let csr = self.csr_graph_ref();
            let Some(rid) = csr.lookup_rel(rel) else {
                return Vec::new();
            };
            let Some(vid) = csr.lookup_vid(node) else {
                return Vec::new();
            };
            return csr
                .neighbors(rid, vid, reverse)
                .iter()
                .map(|&v| Arc::clone(csr.vertex_arc(v)))
                .collect();
        }
        if !self.is_adj_synced() {
            return self
                .edges
                .iter()
                .filter_map(|e| {
                    if e.rel != rel {
                        return None;
                    }
                    if reverse {
                        (e.to == node).then(|| Arc::<str>::from(e.from.as_str()))
                    } else {
                        (e.from == node).then(|| Arc::<str>::from(e.to.as_str()))
                    }
                })
                .collect();
        }
        let g = &self.graph_adj.inner;
        let map = if reverse { &g.edges_in } else { &g.edges_out };
        map.get(rel)
            .and_then(|by_node| by_node.get(node))
            .cloned()
            .unwrap_or_default()
    }

    /// Idempotent fact insert without constructing/cloning a return `Row` (`Pack::AppendFact`).
    pub(crate) fn append_fact_row_no_ret(&mut self, row: &Row) -> bool {
        if let (Some(Cell::Text(s)), Some(Cell::Text(p)), Some(Cell::Text(o))) =
            (row.get_str("s"), row.get_str("p"), row.get_str("o"))
            && spo_contains(&self.facts_by_spo, s, p, o).is_some()
        {
            return false;
        }
        let Some(key) = spo_key(row) else {
            self.ensure_facts_rows();
            self.collection_mut("facts").push(row.clone());
            self.update_col_count("facts", 1);
            return true;
        };
        if self.facts_by_spo.contains_key(&key) {
            return false;
        }
        let sa = Arc::clone(&key.0);
        let pa = Arc::clone(&key.1);
        let oa = Arc::clone(&key.2);
        let idx = self.facts_s.len();
        self.facts_by_spo.insert(key, idx);
        self.facts_s.push(Arc::clone(&sa));
        self.facts_p.push(Arc::clone(&pa));
        self.facts_o.push(Arc::clone(&oa));
        if self.is_disk_backed("facts") {
            self.facts_rows_stale = true;
        } else if self.facts_rows_stale {
            self.ensure_facts_rows();
        } else {
            let facts = self.collections.entry("facts".into()).or_default();
            if facts.len() == idx {
                facts.push(Row::from_parts(
                    Arc::clone(facts_ops_shape()),
                    [Cell::Text(oa), Cell::Text(pa), Cell::Text(sa)],
                ));
            } else {
                self.facts_rows_stale = true;
                self.ensure_facts_rows();
            }
        }
        self.update_col_count("facts", 1);
        true
    }

    /// Idempotent fact insert. Returns `(row, changed)`.
    pub fn append_fact_row(&mut self, row: &Row) -> (Row, bool) {
        if let (Some(Cell::Text(s)), Some(Cell::Text(p)), Some(Cell::Text(o))) =
            (row.get_str("s"), row.get_str("p"), row.get_str("o"))
            && let Some(idx) = spo_contains(&self.facts_by_spo, s, p, o)
        {
            self.ensure_facts_rows();
            return (self.collection("facts")[idx].clone(), false);
        }
        let Some(key) = spo_key(row) else {
            self.ensure_facts_rows();
            self.collection_mut("facts").push(row.clone());
            self.update_col_count("facts", 1);
            let row = self.collection("facts").last().unwrap().clone();
            return (row, true);
        };
        if let Some(&idx) = self.facts_by_spo.get(&key) {
            self.ensure_facts_rows();
            return (self.collection("facts")[idx].clone(), false);
        }
        let sa = Arc::clone(&key.0);
        let pa = Arc::clone(&key.1);
        let oa = Arc::clone(&key.2);
        let idx = self.facts_s.len();
        self.facts_by_spo.insert(key, idx);
        self.facts_s.push(Arc::clone(&sa));
        self.facts_p.push(Arc::clone(&pa));
        self.facts_o.push(Arc::clone(&oa));
        let built = Row::from_parts(
            Arc::clone(facts_ops_shape()),
            [Cell::Text(oa), Cell::Text(pa), Cell::Text(sa)],
        );
        if self.facts_rows_stale {
            self.ensure_facts_rows();
        } else {
            let facts = self.collections.entry("facts".into()).or_default();
            if facts.len() == idx {
                facts.push(built.clone());
            } else {
                self.facts_rows_stale = true;
                self.ensure_facts_rows();
            }
        }
        self.update_col_count("facts", 1);
        (built, true)
    }

    /// Bulk append facts from columnar s/p/o.
    pub fn append_facts_spo_bulk(
        &mut self,
        s: &[Arc<str>],
        p: &[Arc<str>],
        o: &[Arc<str>],
        want_rows: bool,
    ) -> (Vec<Row>, usize) {
        let n = s.len().min(p.len()).min(o.len());
        self.facts_by_spo.reserve(n);
        self.facts_s.reserve(n);
        self.facts_p.reserve(n);
        self.facts_o.reserve(n);
        let mut rows = if want_rows {
            Vec::with_capacity(n)
        } else {
            Vec::new()
        };
        let shape = facts_ops_shape();
        let mut changed = 0usize;
        let first_new = self.facts_s.len();
        for i in 0..n {
            if spo_contains(&self.facts_by_spo, &s[i], &p[i], &o[i]).is_some() {
                if want_rows {
                    rows.push(Row::from_parts(
                        Arc::clone(shape),
                        [
                            Cell::Text(Arc::clone(&o[i])),
                            Cell::Text(Arc::clone(&p[i])),
                            Cell::Text(Arc::clone(&s[i])),
                        ],
                    ));
                }
                continue;
            }
            let idx = self.facts_s.len();
            let sa = Arc::clone(&s[i]);
            let pa = Arc::clone(&p[i]);
            let oa = Arc::clone(&o[i]);
            self.facts_by_spo
                .insert((Arc::clone(&sa), Arc::clone(&pa), Arc::clone(&oa)), idx);
            self.facts_s.push(sa);
            self.facts_p.push(pa);
            self.facts_o.push(oa);
            changed += 1;
            if want_rows {
                rows.push(Row::from_parts(
                    Arc::clone(shape),
                    [
                        Cell::Text(Arc::clone(&self.facts_o[idx])),
                        Cell::Text(Arc::clone(&self.facts_p[idx])),
                        Cell::Text(Arc::clone(&self.facts_s[idx])),
                    ],
                ));
            }
        }
        if changed > 0 {
            self.update_col_count("facts", changed as isize);
            if self.is_disk_backed("facts") {
                self.facts_rows_stale = true;
            } else {
                let in_step = !self.facts_rows_stale
                    && self.collections.get("facts").map_or(0, Vec::len) == first_new;
                if in_step {
                    let facts = self.collections.entry("facts".into()).or_default();
                    facts.reserve(changed);
                    for idx in first_new..self.facts_s.len() {
                        facts.push(Row::from_parts(
                            Arc::clone(shape),
                            [
                                Cell::Text(Arc::clone(&self.facts_o[idx])),
                                Cell::Text(Arc::clone(&self.facts_p[idx])),
                                Cell::Text(Arc::clone(&self.facts_s[idx])),
                            ],
                        ));
                    }
                } else {
                    self.facts_rows_stale = true;
                    self.ensure_facts_rows();
                }
            }
        }
        (rows, changed)
    }

    pub(crate) fn append_facts_spo_bulk_owned(
        &mut self,
        mut s: Vec<Arc<str>>,
        mut p: Vec<Arc<str>>,
        mut o: Vec<Arc<str>>,
    ) {
        let n = s.len().min(p.len()).min(o.len());
        if n == 0 {
            return;
        }
        s.truncate(n);
        p.truncate(n);
        o.truncate(n);
        if self.facts_s.is_empty() && !self.facts_rows_stale {
            self.facts_by_spo.reserve(n);
            let shape = facts_ops_shape();
            let mut write = 0usize;
            for i in 0..n {
                if spo_contains(&self.facts_by_spo, &s[i], &p[i], &o[i]).is_some() {
                    continue;
                }
                self.facts_by_spo.insert(
                    (Arc::clone(&s[i]), Arc::clone(&p[i]), Arc::clone(&o[i])),
                    write,
                );
                if write != i {
                    s[write] = Arc::clone(&s[i]);
                    p[write] = Arc::clone(&p[i]);
                    o[write] = Arc::clone(&o[i]);
                }
                write += 1;
            }
            s.truncate(write);
            p.truncate(write);
            o.truncate(write);
            if write > 0 {
                self.update_col_count("facts", write as isize);
                if self.is_disk_backed("facts") {
                    self.facts_rows_stale = true;
                } else if self.collections.get("facts").map_or(0, Vec::len) == 0 {
                    let mut facts_vec = Vec::with_capacity(write);
                    for idx in 0..write {
                        facts_vec.push(Row::from_parts(
                            Arc::clone(shape),
                            [
                                Cell::Text(Arc::clone(&o[idx])),
                                Cell::Text(Arc::clone(&p[idx])),
                                Cell::Text(Arc::clone(&s[idx])),
                            ],
                        ));
                    }
                    self.collections.insert("facts".into(), facts_vec);
                } else {
                    self.facts_s = s;
                    self.facts_p = p;
                    self.facts_o = o;
                    self.facts_rows_stale = true;
                    self.ensure_facts_rows();
                    return;
                }
                self.facts_s = s;
                self.facts_p = p;
                self.facts_o = o;
            }
            return;
        }
        let _ = self.append_facts_spo_bulk(&s, &p, &o, false);
    }

    pub(crate) fn append_prepared_facts(
        &mut self,
        s: &[Arc<str>],
        p: &[Arc<str>],
        o: &[Arc<str>],
    ) -> usize {
        self.append_facts_spo_bulk(s, p, o, false).1
    }

    pub fn append_edge_parts(&mut self, rel: &str, from: &str, to: &str) -> bool {
        if let Some(cg) = self.cold_graph.as_deref()
            && cg.has_edge_str(rel, from, to)
        {
            return false;
        }
        if !self.is_adj_synced() {
            self.rebuild_edge_keys();
        }
        if let Some(by_node) = self.graph_adj.inner.edges_out.get(rel)
            && let Some(list) = by_node.get(from)
            && list.len() <= 16
            && list.iter().any(|x| x.as_ref() == to)
        {
            return false;
        }
        let rel_arc = self
            .graph_adj
            .inner
            .edges_out
            .get_key_value(rel)
            .map(|(k, _)| Arc::clone(k))
            .unwrap_or_else(|| Arc::<str>::from(rel));
        let rel_out = self.graph_adj.inner.edges_out.get(rel);
        let rel_in = self.graph_adj.inner.edges_in.get(rel);
        let from_arc = intern_node_arc(from, rel_out, rel_in, &self.by_id);
        let to_arc = if from == to {
            Arc::clone(&from_arc)
        } else {
            intern_node_arc(to, rel_out, rel_in, &self.by_id)
        };
        let key = (
            Arc::clone(&rel_arc),
            Arc::clone(&from_arc),
            Arc::clone(&to_arc),
        );
        let g = Arc::make_mut(&mut self.graph_adj.inner);
        if !g.edge_keys.insert(key) {
            return false;
        }
        g.edges_out
            .entry(Arc::clone(&rel_arc))
            .or_default()
            .entry(Arc::clone(&from_arc))
            .or_default()
            .push(Arc::clone(&to_arc));
        g.edges_in
            .entry(rel_arc)
            .or_default()
            .entry(to_arc)
            .or_default()
            .push(from_arc);
        self.edges.push(Edge {
            rel: rel.to_owned(),
            from: from.to_owned(),
            to: to.to_owned(),
        });
        self.graph_adj.synced_epoch = self.edges.epoch();
        true
    }

    pub fn has_edge(&self, rel: &str, from: &str, to: &str) -> bool {
        if let Some(cg) = self.cold_graph.as_deref()
            && cg.has_edge_str(rel, from, to)
        {
            return true;
        }
        if let Some(csr) = self.edges.peek_csr() {
            let Some(rid) = csr.lookup_rel(rel) else {
                return false;
            };
            let Some(rc) = csr.rel_csr(rid) else {
                return false;
            };
            let (Some(u), Some(v)) = (csr.lookup_vid(from), csr.lookup_vid(to)) else {
                return false;
            };
            return rc.has_edge(u, v);
        }
        if self.is_adj_synced() {
            return self
                .graph_adj
                .inner
                .edges_out
                .get(rel)
                .and_then(|by_node| by_node.get(from))
                .is_some_and(|list| list.iter().any(|x| x.as_ref() == to));
        }
        self.edges
            .iter()
            .any(|e| e.rel == rel && e.from == from && e.to == to)
    }

    pub fn remove_edge(&mut self, rel: &str, from: &str, to: &str) -> bool {
        if let Some(cg) = self.cold_graph.as_deref()
            && cg.has_edge_str(rel, from, to)
        {
            self.promote_cold_graph();
        }
        if !self.is_adj_synced() {
            let before = self.edges.len();
            self.edges
                .retain(|e| !(e.rel == rel && e.from == from && e.to == to));
            if self.edges.len() != before {
                self.rebuild_edge_keys();
                return true;
            }
            return false;
        }
        let has_key = if let Some((rel_arc, out_by_node)) =
            self.graph_adj.inner.edges_out.get_key_value(rel)
            && let Some((from_arc, _)) = out_by_node.get_key_value(from)
            && let Some((to_arc, _)) = self
                .graph_adj
                .inner
                .edges_in
                .get(rel)
                .and_then(|m| m.get_key_value(to))
        {
            let probe = std::mem::ManuallyDrop::new(unsafe {
                (
                    std::ptr::read(rel_arc),
                    std::ptr::read(from_arc),
                    std::ptr::read(to_arc),
                )
            });
            self.graph_adj.inner.edge_keys.contains(&*probe)
        } else {
            false
        };
        let removed = if has_key {
            let g = Arc::make_mut(&mut self.graph_adj.inner);
            let (rel_arc, out_by_node) = g.edges_out.get_key_value(rel).unwrap();
            let (from_arc, _) = out_by_node.get_key_value(from).unwrap();
            let (to_arc, _) = g
                .edges_in
                .get(rel)
                .and_then(|m| m.get_key_value(to))
                .unwrap();
            let probe2 = std::mem::ManuallyDrop::new(unsafe {
                (
                    std::ptr::read(rel_arc),
                    std::ptr::read(from_arc),
                    std::ptr::read(to_arc),
                )
            });
            g.edge_keys.remove(&*probe2)
        } else {
            false
        };
        if !removed {
            return false;
        }
        let g = Arc::make_mut(&mut self.graph_adj.inner);
        if let Some(by_node) = g.edges_out.get_mut(rel)
            && let Some(list) = by_node.get_mut(from)
        {
            list.retain(|x| x.as_ref() != to);
        }
        if let Some(by_node) = g.edges_in.get_mut(rel)
            && let Some(list) = by_node.get_mut(to)
        {
            list.retain(|x| x.as_ref() != from);
        }
        self.edges
            .retain(|e| !(e.rel == rel && e.from == from && e.to == to));
        self.graph_adj.synced_epoch = self.edges.epoch();
        true
    }

    /// Compute graph degree statistics across all edges (`rel = None`) or a single relation (`LIN-1237`).
    pub fn graph_degree_stats(&self, rel: Option<&str>) -> GraphDegreeStats {
        if self.edges.is_empty()
            && let Some(cg) = self.cold_graph.as_deref()
        {
            return cg.degree_stats(rel);
        }
        if let Some(csr) = self
            .edges
            .peek_csr()
            .or_else(|| self.cold_graph.is_some().then(|| self.csr_graph_ref()))
        {
            if let Some(target_rel) = rel {
                let Some(rc) = csr.rel_by_name(target_rel) else {
                    return GraphDegreeStats::default();
                };
                let avg_out_degree = if rc.distinct_sources > 0 {
                    rc.edge_count as f64 / rc.distinct_sources as f64
                } else {
                    0.0
                };
                return GraphDegreeStats {
                    edge_count: rc.edge_count,
                    distinct_sources: rc.distinct_sources,
                    distinct_targets: rc.distinct_targets,
                    max_out_degree: rc.max_out_degree,
                    max_in_degree: rc.max_in_degree,
                    avg_out_degree,
                };
            }
            let mut edge_count = 0usize;
            let mut distinct_sources = 0usize;
            let mut distinct_targets = 0usize;
            let mut max_out_degree = 0usize;
            let mut max_in_degree = 0usize;
            for u in 0..csr.num_vertices() as u32 {
                let mut out_d = 0usize;
                let mut in_d = 0usize;
                for rc in csr.rels() {
                    out_d += rc.out_neighbors(u).len();
                    in_d += rc.in_neighbors(u).len();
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
            return GraphDegreeStats {
                edge_count,
                distinct_sources,
                distinct_targets,
                max_out_degree,
                max_in_degree,
                avg_out_degree,
            };
        }

        if let Some(target_rel) = rel
            && self.is_adj_synced()
        {
            let g = &self.graph_adj.inner;
            let (edge_count, distinct_sources, max_out_degree) =
                if let Some(out_map) = g.edges_out.get(target_rel) {
                    let mut count = 0usize;
                    let mut sources = 0usize;
                    let mut max_out = 0usize;
                    for list in out_map.values() {
                        if !list.is_empty() {
                            sources += 1;
                            count += list.len();
                            max_out = max_out.max(list.len());
                        }
                    }
                    (count, sources, max_out)
                } else {
                    (0, 0, 0)
                };
            let (distinct_targets, max_in_degree) = if let Some(in_map) = g.edges_in.get(target_rel)
            {
                let mut targets = 0usize;
                let mut max_in = 0usize;
                for list in in_map.values() {
                    if !list.is_empty() {
                        targets += 1;
                        max_in = max_in.max(list.len());
                    }
                }
                (targets, max_in)
            } else {
                (0, 0)
            };
            let avg_out_degree = if distinct_sources > 0 {
                edge_count as f64 / distinct_sources as f64
            } else {
                0.0
            };
            return GraphDegreeStats {
                edge_count,
                distinct_sources,
                distinct_targets,
                max_out_degree,
                max_in_degree,
                avg_out_degree,
            };
        }

        let mut out_deg: FxHashMap<&str, usize> = FxHashMap::default();
        let mut in_deg: FxHashMap<&str, usize> = FxHashMap::default();
        let mut edge_count = 0usize;
        for e in &self.edges {
            if rel.is_some_and(|r| e.rel != r) {
                continue;
            }
            edge_count += 1;
            *out_deg.entry(e.from.as_str()).or_default() += 1;
            *in_deg.entry(e.to.as_str()).or_default() += 1;
        }
        let distinct_sources = out_deg.len();
        let distinct_targets = in_deg.len();
        let max_out_degree = out_deg.values().copied().max().unwrap_or(0);
        let max_in_degree = in_deg.values().copied().max().unwrap_or(0);
        let avg_out_degree = if distinct_sources > 0 {
            edge_count as f64 / distinct_sources as f64
        } else {
            0.0
        };
        GraphDegreeStats {
            edge_count,
            distinct_sources,
            distinct_targets,
            max_out_degree,
            max_in_degree,
            avg_out_degree,
        }
    }

    fn node_exists_any(&self, key: &str) -> bool {
        if self.docs_by_uri.contains_key(key) {
            return true;
        }
        for map in self.by_id.values() {
            if map.contains_key(key) {
                return true;
            }
        }
        for (col_name, rows) in self.collections.iter() {
            if !self.by_id.contains_key(col_name) {
                for r in rows {
                    if super::value::row_text(r, "id") == Some(key)
                        || super::value::row_text(r, "uri") == Some(key)
                    {
                        return true;
                    }
                }
            }
        }
        if let Some(ref tier) = self.disk {
            for table in tier.tables.keys() {
                if self.disk_point_row(table, "id", key).is_some()
                    || (table == "docs" && self.disk_point_row(table, "uri", key).is_some())
                {
                    return true;
                }
            }
        }
        false
    }

    /// Inspect forward (`edges_out`) vs reverse (`edges_in`) symmetry and dangling endpoints (`LIN-1238`).
    pub fn inspect_graph_consistency(&self) -> GraphConsistencyReport {
        self.inspect_graph_consistency_with(&|_rel, node, _is_target| self.node_exists_any(node))
    }

    /// Inspect graph consistency using a custom `(rel, node_key, is_target) -> exists` resolver (`LIN-1238`).
    pub fn inspect_graph_consistency_with(
        &self,
        node_exists: &dyn Fn(&str, &str, bool) -> bool,
    ) -> GraphConsistencyReport {
        if self.edges.is_empty()
            && let Some(cg) = self.cold_graph.as_deref()
        {
            let mut forward_edges = 0usize;
            let mut reverse_edges = 0usize;
            let mut forward_reverse_mismatches = 0usize;
            let mut dangling_sources = 0usize;
            let mut dangling_targets = 0usize;
            for r in 0..cg.num_rels() {
                let rid = r as u16;
                let rel_s = cg.rel_name(rid).unwrap_or("");
                for u in 0..cg.num_vertices() as u32 {
                    let from_s = cg.vertex_str(u).unwrap_or("");
                    for &v in cg.neighbors_vids(rid, u, false) {
                        forward_edges += 1;
                        let to_s = cg.vertex_str(v).unwrap_or("");
                        if cg.neighbors_vids(rid, v, true).binary_search(&u).is_err() {
                            forward_reverse_mismatches += 1;
                        }
                        if !node_exists(rel_s, from_s, false) {
                            dangling_sources += 1;
                        }
                        if !node_exists(rel_s, to_s, true) {
                            dangling_targets += 1;
                        }
                    }
                    for &src in cg.neighbors_vids(rid, u, true) {
                        reverse_edges += 1;
                        if cg
                            .neighbors_vids(rid, src, false)
                            .binary_search(&u)
                            .is_err()
                        {
                            forward_reverse_mismatches += 1;
                        }
                    }
                }
            }
            let valid = forward_edges == cg.total_edges()
                && reverse_edges == cg.total_edges()
                && forward_reverse_mismatches == 0
                && dangling_sources == 0
                && dangling_targets == 0;
            return GraphConsistencyReport {
                valid,
                forward_edges,
                reverse_edges,
                forward_reverse_mismatches,
                dangling_sources,
                dangling_targets,
            };
        }

        let mut forward_edges = 0usize;
        let mut reverse_edges = 0usize;
        let mut forward_reverse_mismatches = 0usize;
        let mut dangling_sources = 0usize;
        let mut dangling_targets = 0usize;
        let g = &self.graph_adj.inner;

        for (rel, by_src) in &g.edges_out {
            let in_by_dst = g.edges_in.get(rel.as_ref());
            for (src, dst_list) in by_src {
                for dst in dst_list {
                    forward_edges += 1;
                    let mirrored = in_by_dst
                        .and_then(|m| m.get(dst.as_ref()))
                        .is_some_and(|srcs| srcs.iter().any(|s| s.as_ref() == src.as_ref()));
                    if !mirrored {
                        forward_reverse_mismatches += 1;
                    }
                }
            }
        }

        for (rel, by_dst) in &g.edges_in {
            let out_by_src = g.edges_out.get(rel.as_ref());
            for (dst, src_list) in by_dst {
                for src in src_list {
                    reverse_edges += 1;
                    let mirrored = out_by_src
                        .and_then(|m| m.get(src.as_ref()))
                        .is_some_and(|dsts| dsts.iter().any(|d| d.as_ref() == dst.as_ref()));
                    if !mirrored {
                        forward_reverse_mismatches += 1;
                    }
                }
            }
        }

        for e in &self.edges {
            let in_fwd = g
                .edges_out
                .get(e.rel.as_str())
                .and_then(|m| m.get(e.from.as_str()))
                .is_some_and(|v| v.iter().any(|d| d.as_ref() == e.to.as_str()));
            if !in_fwd {
                forward_reverse_mismatches += 1;
            }
            if !node_exists(e.rel.as_str(), e.from.as_str(), false) {
                dangling_sources += 1;
            }
            if !node_exists(e.rel.as_str(), e.to.as_str(), true) {
                dangling_targets += 1;
            }
        }

        if !self.is_adj_synced() || g.edge_keys.len() != self.edges.len() {
            forward_reverse_mismatches += g.edge_keys.len().abs_diff(self.edges.len()).max(1);
        }

        let valid = forward_edges == self.edges.len()
            && reverse_edges == self.edges.len()
            && forward_reverse_mismatches == 0
            && dangling_sources == 0
            && dangling_targets == 0;

        GraphConsistencyReport {
            valid,
            forward_edges,
            reverse_edges,
            forward_reverse_mismatches,
            dangling_sources,
            dangling_targets,
        }
    }
}
