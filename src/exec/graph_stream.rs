//! Immutable snapshot-pinned graph cursors (`LIN-1229`), lazy bounded-memory streaming
//! path iterators (`LIN-1230`), and authenticated stateless continuation tokens (`LIN-1232`).

use std::collections::VecDeque;
use std::sync::Arc;

use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};

use crate::error::{Error, ErrorCode};
use crate::exec::{Db, ReadDb};
use crate::store::Store;

// ============================================================================
// LIN-1229: GraphSnapshotCursor (Immutable Snapshot-Pinned Adjacency Cursor)
// ============================================================================

type FrozenRelAdj = FxHashMap<Arc<str>, Arc<[Arc<str>]>>;

#[derive(Debug, Default)]
struct FrozenGraphSnapshot {
    snapshot_gen: u64,
    edge_count: usize,
    edges_out: FxHashMap<Arc<str>, FrozenRelAdj>,
    edges_in: FxHashMap<Arc<str>, FrozenRelAdj>,
}

impl FrozenGraphSnapshot {
    fn capture(store: &Store) -> Arc<Self> {
        let mut out_tmp: FxHashMap<Arc<str>, FxHashMap<Arc<str>, Vec<Arc<str>>>> =
            FxHashMap::default();
        let mut in_tmp: FxHashMap<Arc<str>, FxHashMap<Arc<str>, Vec<Arc<str>>>> =
            FxHashMap::default();

        for e in &store.edges {
            let rel: Arc<str> = Arc::from(e.rel.as_str());
            let from: Arc<str> = Arc::from(e.from.as_str());
            let to: Arc<str> = Arc::from(e.to.as_str());
            out_tmp
                .entry(Arc::clone(&rel))
                .or_default()
                .entry(Arc::clone(&from))
                .or_default()
                .push(Arc::clone(&to));
            in_tmp
                .entry(rel)
                .or_default()
                .entry(to)
                .or_default()
                .push(from);
        }

        let freeze_map =
            |mut m: FxHashMap<Arc<str>, FxHashMap<Arc<str>, Vec<Arc<str>>>>|
             -> FxHashMap<Arc<str>, FrozenRelAdj> {
                m.drain()
                    .map(|(rel, mut by_node)| {
                        let frozen_nodes: FrozenRelAdj = by_node
                            .drain()
                            .map(|(node, mut dsts)| {
                                // Canonical deterministic neighbor ordering for reproducible pagination!
                                dsts.sort();
                                dsts.dedup();
                                (node, dsts.into())
                            })
                            .collect();
                        (rel, frozen_nodes)
                    })
                    .collect()
            };

        Arc::new(Self {
            snapshot_gen: store.r#gen,
            edge_count: store.edges.len(),
            edges_out: freeze_map(out_tmp),
            edges_in: freeze_map(in_tmp),
        })
    }

    #[inline]
    fn neighbors(&self, rel: &str, node: &str, reverse: bool) -> &[Arc<str>] {
        let map = if reverse {
            &self.edges_in
        } else {
            &self.edges_out
        };
        map.get(rel)
            .and_then(|by_node| by_node.get(node))
            .map(Arc::as_ref)
            .unwrap_or(&[])
    }
}

/// Immutable snapshot-pinned graph adjacency cursor isolated from concurrent edge
/// insertions and deletions on the writer [`Db`] (`LIN-1229`).
#[derive(Debug, Clone)]
pub struct GraphSnapshotCursor {
    snapshot: Arc<FrozenGraphSnapshot>,
    active_list: Option<Arc<[Arc<str>]>>,
    pos: usize,
}

impl GraphSnapshotCursor {
    /// Pin an immutable graph adjacency snapshot from a [`Db`] at its current `store.gen`.
    pub fn from_db(db: &Db) -> Self {
        Self::from_store(&db.store)
    }

    /// Pin an immutable graph adjacency snapshot from a [`ReadDb`] snapshot.
    pub fn from_read_db(rdb: &ReadDb) -> Self {
        Self::from_store(rdb.store_ref())
    }

    /// Pin an immutable graph adjacency snapshot directly from a [`Store`].
    pub fn from_store(store: &Store) -> Self {
        Self {
            snapshot: FrozenGraphSnapshot::capture(store),
            active_list: None,
            pos: 0,
        }
    }

    #[inline]
    pub fn snapshot_gen(&self) -> u64 {
        self.snapshot.snapshot_gen
    }

    #[inline]
    pub fn edge_count(&self) -> usize {
        self.snapshot.edge_count
    }

    /// Borrow all neighbors of `node` along `rel` (`reverse == false` outgoing, `true` incoming).
    #[inline]
    pub fn neighbors(&self, rel: &str, node: &str, reverse: bool) -> &[Arc<str>] {
        self.snapshot.neighbors(rel, node, reverse)
    }

    /// Position this cursor on `(rel, node, reverse)` for step-by-step neighbor iteration.
    pub fn seek(&mut self, rel: &str, node: &str, reverse: bool) {
        let map = if reverse {
            &self.snapshot.edges_in
        } else {
            &self.snapshot.edges_out
        };
        self.active_list = map
            .get(rel)
            .and_then(|by_node| by_node.get(node))
            .map(Arc::clone);
        self.pos = 0;
    }

    /// Advance and return the next neighbor in the currently sought adjacency list.
    pub fn next_neighbor(&mut self) -> Option<&str> {
        let list = self.active_list.as_ref()?;
        let item = list.get(self.pos)?;
        self.pos += 1;
        Some(item.as_ref())
    }

    /// Construct a lazy [`StreamingPathIter`] over this pinned snapshot (`LIN-1230`).
    pub fn streaming_paths(
        &self,
        seeds: &[&str],
        rel: &str,
        reverse: bool,
        max_depth: usize,
        max_frontier_nodes: usize,
    ) -> StreamingPathIter {
        StreamingPathIter::new(
            Arc::clone(&self.snapshot),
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
// LIN-1230: StreamingPathIter & GraphPath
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
/// one by one without materializing all reachable paths upfront (`LIN-1230`).
#[derive(Debug)]
pub struct StreamingPathIter {
    snapshot: Arc<FrozenGraphSnapshot>,
    rel: String,
    reverse: bool,
    max_depth: usize,
    max_frontier_nodes: usize,
    /// Queue of paths whose tail node still needs neighbor expansion or emission.
    frontier: VecDeque<Vec<String>>,
    /// Buffer of discovered paths ready to yield before expanding further hops.
    ready: VecDeque<GraphPath>,
    visited: FxHashSet<String>,
    peak_frontier: usize,
    emitted_count: u64,
    aborted: bool,
}

impl StreamingPathIter {
    fn new(
        snapshot: Arc<FrozenGraphSnapshot>,
        seeds: &[&str],
        rel: &str,
        reverse: bool,
        max_depth: usize,
        max_frontier_nodes: usize,
    ) -> Self {
        let cap = max_frontier_nodes.max(1);
        let mut visited = FxHashSet::default();
        let mut frontier = VecDeque::new();
        for &seed in seeds {
            if visited.insert(seed.to_string()) && max_depth >= 1 {
                frontier.push_back(vec![seed.to_string()]);
            }
        }
        let peak_frontier = frontier.len();
        Self {
            snapshot,
            rel: rel.to_string(),
            reverse,
            max_depth,
            max_frontier_nodes: cap,
            frontier,
            ready: VecDeque::new(),
            visited,
            peak_frontier,
            emitted_count: 0,
            aborted: false,
        }
    }

    pub fn snapshot_gen(&self) -> u64 {
        self.snapshot.snapshot_gen
    }

    pub fn peak_frontier_len(&self) -> usize {
        self.peak_frontier
    }

    pub fn visited_count(&self) -> usize {
        self.visited.len()
    }

    pub fn emitted_count(&self) -> u64 {
        self.emitted_count
    }

    fn expand_until_ready(&mut self) -> Result<bool, Error> {
        while self.ready.is_empty() {
            let Some(prefix) = self.frontier.pop_front() else {
                return Ok(false);
            };
            let cur_depth = prefix.len().saturating_sub(1);
            if cur_depth >= self.max_depth {
                continue;
            }
            let tail = prefix.last().unwrap().as_str();
            let nbrs = self.snapshot.neighbors(&self.rel, tail, self.reverse);
            for dst in nbrs {
                if self.visited.insert(dst.to_string()) {
                    let mut next_path = Vec::with_capacity(prefix.len() + 1);
                    next_path.extend(prefix.iter().cloned());
                    next_path.push(dst.to_string());
                    let next_depth = next_path.len() - 1;
                    if next_depth < self.max_depth {
                        if self.frontier.len() + 1 > self.max_frontier_nodes {
                            self.aborted = true;
                            return Err(Error::resource_limit(format!(
                                "StreamingPathIter frontier exceeded max_frontier_nodes ({})",
                                self.max_frontier_nodes
                            )));
                        }
                        self.frontier.push_back(next_path.clone());
                        if self.frontier.len() > self.peak_frontier {
                            self.peak_frontier = self.frontier.len();
                        }
                    }
                    self.ready.push_back(GraphPath {
                        rel: self.rel.clone(),
                        depth: next_depth,
                        nodes: next_path,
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
        // Peek whether any further work exists so we return `None` token on exact boundary end.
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
        let mut visited: Vec<String> = self.visited.iter().cloned().collect();
        visited.sort();
        TraversalContinuationToken {
            snapshot_gen: self.snapshot.snapshot_gen,
            rel: self.rel.clone(),
            reverse: self.reverse,
            max_depth: self.max_depth,
            max_frontier_nodes: self.max_frontier_nodes,
            frontier: self.frontier.iter().cloned().collect(),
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
        let frontier: VecDeque<Vec<String>> = tok.frontier.into();
        let peak_frontier = frontier.len();
        Ok(Self {
            snapshot: Arc::clone(&cursor.snapshot),
            rel: tok.rel,
            reverse: tok.reverse,
            max_depth: tok.max_depth,
            max_frontier_nodes: tok.max_frontier_nodes.max(1),
            frontier,
            ready: tok.ready.into(),
            visited: tok.visited.into_iter().collect(),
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
    let (i0, i1) = absorb(k0 ^ 0x3636_3636_3636_3636, k1 ^ 0x3636_3636_3636_3636, payload);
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
