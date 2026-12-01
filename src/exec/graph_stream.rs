//! Immutable snapshot-pinned graph cursors (`LIN-1229`), lazy bounded-memory streaming
//! path iterators (`LIN-1230`), and authenticated stateless continuation tokens (`LIN-1232`).
//!
//! Backed directly by [`Arc<CsrGraph>`] so pinning a [`GraphSnapshotCursor`] from [`Db`] or
//! [`ReadDb`] is **`O(1)`** once the CSR snapshot is sealed, with zero string sorting or
//! hash-map cloning per cursor.

use std::collections::VecDeque;
use std::sync::Arc;

use rustc_hash::FxHashSet;
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

use crate::error::{Error, ErrorCode};
use crate::exec::{Db, ReadDb};
use crate::store::Store;
use crate::store::graph_csr::{CsrGraph, RelId, Vid, VisitedBitset};

// ============================================================================
// LIN-1229: GraphSnapshotCursor (O(1) Immutable CSR-Pinned Adjacency Cursor)
// ============================================================================

/// Immutable snapshot-pinned graph adjacency cursor isolated from concurrent edge
/// insertions and deletions on the writer [`Db`] (`LIN-1229`).
#[derive(Debug, Clone)]
pub struct GraphSnapshotCursor {
    csr: Arc<CsrGraph>,
    snapshot_gen: u64,
    active_rel: Option<RelId>,
    active_vid: Option<Vid>,
    active_reverse: bool,
    pos: usize,
}

impl GraphSnapshotCursor {
    /// Pin an immutable CSR graph snapshot from a [`Db`] at its current `store.gen` (`O(1)` once sealed).
    pub fn from_db(db: &Db) -> Self {
        Self::from_store(&db.store)
    }

    /// Pin an immutable CSR graph snapshot from a [`ReadDb`] snapshot (`O(1)` once sealed).
    pub fn from_read_db(rdb: &ReadDb) -> Self {
        Self::from_store(rdb.store_ref())
    }

    /// Pin an immutable CSR graph snapshot directly from a [`Store`].
    pub fn from_store(store: &Store) -> Self {
        Self {
            csr: store.csr_graph(),
            snapshot_gen: store.r#gen,
            active_rel: None,
            active_vid: None,
            active_reverse: false,
            pos: 0,
        }
    }

    #[inline]
    pub fn snapshot_gen(&self) -> u64 {
        self.snapshot_gen
    }

    #[inline]
    pub fn edge_count(&self) -> usize {
        self.csr.total_edges()
    }

    #[inline]
    pub fn csr(&self) -> &Arc<CsrGraph> {
        &self.csr
    }

    /// Borrow sorted neighbor `Vid`s of `node` along `rel` in `O(1)` zero-copy slice lookup.
    #[inline]
    pub fn neighbors_vids(&self, rel: &str, node: &str, reverse: bool) -> &[Vid] {
        let Some(rid) = self.csr.lookup_rel(rel) else {
            return &[];
        };
        let Some(vid) = self.csr.lookup_vid(node) else {
            return &[];
        };
        self.csr.neighbors(rid, vid, reverse)
    }

    /// Iterate all neighbor string keys of `node` along `rel` in canonical lexicographical order.
    #[inline]
    pub fn neighbors<'a>(
        &'a self,
        rel: &str,
        node: &str,
        reverse: bool,
    ) -> impl ExactSizeIterator<Item = &'a str> {
        let vids = self.neighbors_vids(rel, node, reverse);
        vids.iter().map(move |&vid| self.csr.vertex_str(vid))
    }

    /// Position this cursor on `(rel, node, reverse)` for step-by-step neighbor iteration.
    pub fn seek(&mut self, rel: &str, node: &str, reverse: bool) {
        self.active_rel = self.csr.lookup_rel(rel);
        self.active_vid = self.csr.lookup_vid(node);
        self.active_reverse = reverse;
        self.pos = 0;
    }

    /// Advance and return the next neighbor in the currently sought CSR adjacency slice (`O(1)`).
    pub fn next_neighbor(&mut self) -> Option<&str> {
        let rid = self.active_rel?;
        let vid = self.active_vid?;
        let list = self.csr.neighbors(rid, vid, self.active_reverse);
        let &dst_vid = list.get(self.pos)?;
        self.pos += 1;
        Some(self.csr.vertex_str(dst_vid))
    }

    /// Construct a lazy [`StreamingPathIter`] over this pinned CSR snapshot (`LIN-1230`).
    pub fn streaming_paths(
        &self,
        seeds: &[&str],
        rel: &str,
        reverse: bool,
        max_depth: usize,
        max_frontier_nodes: usize,
    ) -> StreamingPathIter {
        StreamingPathIter::new(
            Arc::clone(&self.csr),
            self.snapshot_gen,
            seeds,
            rel,
            reverse,
            max_depth,
            max_frontier_nodes,
        )
    }
}

impl ReadDb {
    #[inline]
    pub(crate) fn store_ref(&self) -> &Store {
        &self.inner.store
    }
}

// ============================================================================
// LIN-1230: StreamingPathIter & GraphPath (Vid-Frontier & Bitset Backed)
// ============================================================================

/// One incrementally yielded reachable path from [`StreamingPathIter`] (`LIN-1230`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphPath {
    pub rel: String,
    pub depth: usize,
    /// Ordered node IDs from seed (`nodes[0]`) to destination (`*nodes.last().unwrap()`).
    pub nodes: Vec<String>,
}

impl GraphPath {
    pub fn target(&self) -> &str {
        self.nodes.last().map(String::as_str).unwrap_or("")
    }
}

/// Lazy bounded-memory BFS / shortest-path iterator yielding [`GraphPath`] items
/// one by one over [`CsrGraph`] without materializing all reachable paths upfront (`LIN-1230`).
#[derive(Debug)]
pub struct StreamingPathIter {
    csr: Arc<CsrGraph>,
    snapshot_gen: u64,
    rel: String,
    rel_id: Option<RelId>,
    reverse: bool,
    max_depth: usize,
    max_frontier_nodes: usize,
    /// Queue of `Vid` paths whose tail vertex still needs CSR neighbor expansion.
    frontier: VecDeque<SmallVec<[Vid; 8]>>,
    /// Buffer of discovered paths ready to yield before expanding further hops.
    ready: VecDeque<GraphPath>,
    visited_vids: VisitedBitset,
    /// Seeds absent from the CSR dictionary (have zero incident edges, tracked for exact `visited_count`).
    extra_visited: FxHashSet<String>,
    peak_frontier: usize,
    emitted_count: u64,
    aborted: bool,
}

impl StreamingPathIter {
    fn new(
        csr: Arc<CsrGraph>,
        snapshot_gen: u64,
        seeds: &[&str],
        rel: &str,
        reverse: bool,
        max_depth: usize,
        max_frontier_nodes: usize,
    ) -> Self {
        let cap = max_frontier_nodes.max(1);
        let rel_id = csr.lookup_rel(rel);
        let mut visited_vids = VisitedBitset::with_vertices(csr.num_vertices());
        let mut extra_visited = FxHashSet::default();
        let mut frontier: VecDeque<SmallVec<[Vid; 8]>> = VecDeque::new();
        for &seed in seeds {
            if let Some(vid) = csr.lookup_vid(seed) {
                if visited_vids.insert(vid) && max_depth >= 1 {
                    let mut p = SmallVec::new();
                    p.push(vid);
                    frontier.push_back(p);
                }
            } else {
                extra_visited.insert(seed.to_string());
            }
        }
        let peak_frontier = frontier.len();
        Self {
            csr,
            snapshot_gen,
            rel: rel.to_string(),
            rel_id,
            reverse,
            max_depth,
            max_frontier_nodes: cap,
            frontier,
            ready: VecDeque::new(),
            visited_vids,
            extra_visited,
            peak_frontier,
            emitted_count: 0,
            aborted: false,
        }
    }

    pub fn snapshot_gen(&self) -> u64 {
        self.snapshot_gen
    }

    pub fn peak_frontier_len(&self) -> usize {
        self.peak_frontier
    }

    pub fn visited_count(&self) -> usize {
        self.visited_vids.len() + self.extra_visited.len()
    }

    pub fn emitted_count(&self) -> u64 {
        self.emitted_count
    }

    fn expand_until_ready(&mut self) -> Result<bool, Error> {
        let Some(rid) = self.rel_id else {
            self.frontier.clear();
            return Ok(!self.ready.is_empty());
        };
        while self.ready.is_empty() {
            let Some(prefix) = self.frontier.pop_front() else {
                return Ok(false);
            };
            let cur_depth = prefix.len().saturating_sub(1);
            if cur_depth >= self.max_depth {
                continue;
            }
            let tail = *prefix.last().unwrap();
            let nbrs = self.csr.neighbors(rid, tail, self.reverse);
            for &dst_vid in nbrs {
                if self.visited_vids.insert(dst_vid) {
                    let next_depth = prefix.len();
                    if next_depth < self.max_depth {
                        if self.frontier.len() + 1 > self.max_frontier_nodes {
                            self.aborted = true;
                            return Err(Error::resource_limit(format!(
                                "StreamingPathIter frontier exceeded max_frontier_nodes ({})",
                                self.max_frontier_nodes
                            )));
                        }
                        let mut next_vid_path = prefix.clone();
                        next_vid_path.push(dst_vid);
                        self.frontier.push_back(next_vid_path);
                        if self.frontier.len() > self.peak_frontier {
                            self.peak_frontier = self.frontier.len();
                        }
                    }
                    let mut nodes = Vec::with_capacity(prefix.len() + 1);
                    for &v in &prefix {
                        nodes.push(self.csr.vertex_str(v).to_owned());
                    }
                    nodes.push(self.csr.vertex_str(dst_vid).to_owned());
                    self.ready.push_back(GraphPath {
                        rel: self.rel.clone(),
                        depth: next_depth,
                        nodes,
                    });
                }
            }
        }
        Ok(true)
    }

    /// Pull up to `page_size` paths and emit a signed [`TraversalContinuationToken`] (`None` when exhausted).
    pub fn next_page(
        &mut self,
        page_size: usize,
        secret: &[u8],
    ) -> Result<(Vec<GraphPath>, Option<String>), Error> {
        let limit = page_size.max(1);
        let mut page = Vec::with_capacity(limit.min(64));
        for _ in 0..limit {
            match self.next() {
                Some(Ok(path)) => page.push(path),
                Some(Err(e)) => return Err(e),
                None => return Ok((page, None)),
            }
        }
        let has_more = if !self.ready.is_empty() {
            true
        } else {
            self.expand_until_ready()?
        };
        if !has_more {
            return Ok((page, None));
        }
        let token = self.export_token();
        Ok((page, Some(token.encode_hex(secret)?)))
    }

    /// Snapshot the current traversal state into a [`TraversalContinuationToken`] (`LIN-1232`).
    pub fn export_token(&self) -> TraversalContinuationToken {
        let mut visited: Vec<String> = Vec::with_capacity(self.visited_count());
        for vid in self.visited_vids.iter_ones() {
            visited.push(self.csr.vertex_str(vid).to_owned());
        }
        if !self.extra_visited.is_empty() {
            visited.extend(self.extra_visited.iter().cloned());
            visited.sort();
        }
        let frontier: Vec<Vec<String>> = self
            .frontier
            .iter()
            .map(|p| {
                p.iter()
                    .map(|&v| self.csr.vertex_str(v).to_owned())
                    .collect()
            })
            .collect();
        TraversalContinuationToken {
            snapshot_gen: self.snapshot_gen,
            rel: self.rel.clone(),
            reverse: self.reverse,
            max_depth: self.max_depth,
            max_frontier_nodes: self.max_frontier_nodes,
            frontier,
            ready: self.ready.iter().cloned().collect(),
            visited,
            emitted_count: self.emitted_count,
        }
    }

    /// Resume paginated streaming traversal from an authenticated hex token (`LIN-1232`).
    /// Verifies that the cursor's `snapshot_gen` matches the token's pinned `snapshot_gen`.
    pub fn resume_from_hex(
        cursor: &GraphSnapshotCursor,
        token_hex: &str,
        secret: &[u8],
    ) -> Result<Self, Error> {
        let tok = TraversalContinuationToken::decode_hex(token_hex, secret)?;
        if tok.snapshot_gen != cursor.snapshot_gen() {
            return Err(Error::runtime(format!(
                "continuation token snapshot generation mismatch (token gen={} != cursor gen={})",
                tok.snapshot_gen,
                cursor.snapshot_gen()
            ))
            .with_code(ErrorCode::CasMismatch));
        }
        let csr = Arc::clone(&cursor.csr);
        let rel_id = csr.lookup_rel(&tok.rel);
        let mut visited_vids = VisitedBitset::with_vertices(csr.num_vertices());
        let mut extra_visited = FxHashSet::default();
        for s in tok.visited {
            if let Some(vid) = csr.lookup_vid(&s) {
                visited_vids.insert(vid);
            } else {
                extra_visited.insert(s);
            }
        }
        let mut frontier: VecDeque<SmallVec<[Vid; 8]>> =
            VecDeque::with_capacity(tok.frontier.len());
        for path_strs in tok.frontier {
            let mut vids = SmallVec::with_capacity(path_strs.len());
            let mut all_valid = true;
            for s in &path_strs {
                if let Some(vid) = csr.lookup_vid(s) {
                    vids.push(vid);
                } else {
                    all_valid = false;
                    break;
                }
            }
            if all_valid && !vids.is_empty() {
                frontier.push_back(vids);
            }
        }
        let peak_frontier = frontier.len();
        Ok(Self {
            csr,
            snapshot_gen: tok.snapshot_gen,
            rel: tok.rel,
            rel_id,
            reverse: tok.reverse,
            max_depth: tok.max_depth,
            max_frontier_nodes: tok.max_frontier_nodes.max(1),
            frontier,
            ready: tok.ready.into(),
            visited_vids,
            extra_visited,
            peak_frontier,
            emitted_count: tok.emitted_count,
            aborted: false,
        })
    }
}

impl Iterator for StreamingPathIter {
    type Item = Result<GraphPath, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.aborted {
            return None;
        }
        if let Some(p) = self.ready.pop_front() {
            self.emitted_count += 1;
            return Some(Ok(p));
        }
        match self.expand_until_ready() {
            Ok(true) => self.ready.pop_front().map(|p| {
                self.emitted_count += 1;
                Ok(p)
            }),
            Ok(false) => None,
            Err(e) => Some(Err(e)),
        }
    }
}

// ============================================================================
// LIN-1232: TraversalContinuationToken (Authenticated Hex Cursor Token)
// ============================================================================

const TOKEN_MAGIC: &[u8; 4] = b"LGCT";
const TOKEN_VERSION: u8 = 1;

/// Compact serializable and MAC+CRC32C-authenticated graph traversal cursor token (`LIN-1232`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraversalContinuationToken {
    pub snapshot_gen: u64,
    pub rel: String,
    pub reverse: bool,
    pub max_depth: usize,
    pub max_frontier_nodes: usize,
    pub frontier: Vec<Vec<String>>,
    pub ready: Vec<GraphPath>,
    pub visited: Vec<String>,
    pub emitted_count: u64,
}

/// Compute a 16-byte keyed MAC (HMAC-like inner/outer sponge over 256-bit state) + constant-time verify.
fn compute_token_mac16(secret: &[u8], payload: &[u8]) -> [u8; 16] {
    fn mix64(mut h: u64, x: u64) -> u64 {
        h ^= x.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        h = h.rotate_left(27).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        h ^ (h >> 31)
    }
    fn absorb(mut s0: u64, mut s1: u64, bytes: &[u8]) -> (u64, u64) {
        let mut chunks = bytes.chunks_exact(8);
        for c in &mut chunks {
            let w = u64::from_le_bytes(c.try_into().unwrap());
            s0 = mix64(s0, w);
            s1 = mix64(s1, w.rotate_left(19) ^ s0);
        }
        let rem = chunks.remainder();
        let mut tail = [0u8; 8];
        tail[..rem.len()].copy_from_slice(rem);
        s0 = mix64(s0, u64::from_le_bytes(tail) ^ ((bytes.len() as u64) << 40));
        s1 = mix64(s1, s0 ^ 0x94d0_49bb_1331_11eb);
        (s0, s1)
    }

    let (k0, k1) = absorb(0x736f_6d65_7073_6575, 0x646f_7261_6e64_6f6d, secret);
    let (i0, i1) = absorb(
        k0 ^ 0x3636_3636_3636_3636,
        k1 ^ 0x3636_3636_3636_3636,
        payload,
    );
    let mut inner_bytes = [0u8; 16];
    inner_bytes[..8].copy_from_slice(&i0.to_le_bytes());
    inner_bytes[8..].copy_from_slice(&i1.to_le_bytes());
    let (o0, o1) = absorb(
        k0 ^ 0x5c5c_5c5c_5c5c_5c5c,
        k1 ^ 0x5c5c_5c5c_5c5c_5c5c,
        &inner_bytes,
    );
    let mut tag = [0u8; 16];
    tag[..8].copy_from_slice(&o0.to_le_bytes());
    tag[8..].copy_from_slice(&o1.to_le_bytes());
    tag
}

#[inline]
fn ct_eq_16(a: &[u8; 16], b: &[u8; 16]) -> bool {
    let mut diff = 0u8;
    for i in 0..16 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

impl TraversalContinuationToken {
    /// Encode into a compact hex string containing `LGCT` + version + MessagePack state + CRC32C + 128-bit MAC.
    pub fn encode_hex(&self, secret: &[u8]) -> Result<String, Error> {
        let body = rmp_serde::to_vec(self)
            .map_err(|e| Error::runtime(format!("continuation token serialize: {e}")))?;
        let mut frame = Vec::with_capacity(5 + body.len() + 20);
        frame.extend_from_slice(TOKEN_MAGIC);
        frame.push(TOKEN_VERSION);
        frame.extend_from_slice(&body);
        let crc = crate::crc::hardware_crc32c(&frame);
        frame.extend_from_slice(&crc.to_le_bytes());
        let mac = compute_token_mac16(secret, &frame);
        frame.extend_from_slice(&mac);

        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut hex = String::with_capacity(frame.len() * 2);
        for &b in &frame {
            hex.push(HEX[(b >> 4) as usize] as char);
            hex.push(HEX[(b & 0x0f) as usize] as char);
        }
        Ok(hex)
    }

    /// Decode and verify both CRC32C and 128-bit secret authentication tag from hex.
    pub fn decode_hex(hex_str: &str, secret: &[u8]) -> Result<Self, Error> {
        if hex_str.len() % 2 != 0 || hex_str.len() < (5 + 20) * 2 {
            return Err(Error::corrupt("continuation token: invalid hex length"));
        }
        let raw_hex = hex_str.as_bytes();
        let mut frame = Vec::with_capacity(raw_hex.len() / 2);
        for pair in raw_hex.chunks_exact(2) {
            let nib = |b: u8| -> Result<u8, Error> {
                match b {
                    b'0'..=b'9' => Ok(b - b'0'),
                    b'a'..=b'f' => Ok(b - b'a' + 10),
                    b'A'..=b'F' => Ok(b - b'A' + 10),
                    _ => Err(Error::corrupt("continuation token: non-hex character")),
                }
            };
            frame.push((nib(pair[0])? << 4) | nib(pair[1])?);
        }
        if &frame[..4] != TOKEN_MAGIC {
            return Err(Error::corrupt("continuation token: bad magic"));
        }
        if frame[4] != TOKEN_VERSION {
            return Err(Error::unsupported_format(format!(
                "continuation token: unsupported version {}",
                frame[4]
            )));
        }
        let mac_start = frame.len() - 16;
        let crc_start = mac_start - 4;
        let got_mac: [u8; 16] = frame[mac_start..].try_into().unwrap();
        let want_mac = compute_token_mac16(secret, &frame[..mac_start]);
        if !ct_eq_16(&got_mac, &want_mac) {
            return Err(Error::permission_denied(
                "continuation token: MAC authentication failed",
            ));
        }
        let got_crc = u32::from_le_bytes(frame[crc_start..mac_start].try_into().unwrap());
        let want_crc = crate::crc::hardware_crc32c(&frame[..crc_start]);
        if got_crc != want_crc {
            return Err(Error::corrupt("continuation token: CRC32C mismatch"));
        }
        rmp_serde::from_slice(&frame[5..crc_start])
            .map_err(|e| Error::corrupt(format!("continuation token decode: {e}")))
    }
}
