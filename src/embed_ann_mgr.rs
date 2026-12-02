//! Background non-blocking HNSW compaction (`LIN-1065`), strict memory-bounded ANN
//! rebuilds (`LIN-1066`), and atomic generational ANN swaps with delta catch-up (`LIN-1067`).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;

use serde::{Deserialize, Serialize};

use crate::embed::{HnswConfig, HnswIndex, HnswIndexSq8, VectorIndex, quantize_sq8};
use crate::error::{Error, ErrorCode};

// ============================================================================
// LIN-1066: AnnRebuildBudget & Telemetry
// ============================================================================

/// Memory cap and chunking configuration for bounded ANN graph construction (`LIN-1066`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnnRebuildBudget {
    /// Hard ceiling on estimated + live HNSW resident memory during rebuild.
    pub max_rebuild_bytes: usize,
    /// Number of vectors ingested per budget-checked chunk.
    pub chunk_size: usize,
}

impl Default for AnnRebuildBudget {
    fn default() -> Self {
        Self {
            max_rebuild_bytes: 256 * 1024 * 1024,
            chunk_size: 256,
        }
    }
}

impl AnnRebuildBudget {
    pub fn new(max_rebuild_bytes: usize, chunk_size: usize) -> Self {
        Self {
            max_rebuild_bytes,
            chunk_size: chunk_size.max(1),
        }
    }
}

/// Peak-memory and chunk-ingestion telemetry emitted by [`AnnRebuildBudget`] (`LIN-1066`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AnnRebuildTelemetry {
    pub vectors_ingested: usize,
    pub chunks_processed: usize,
    pub peak_bytes: usize,
    pub final_bytes: usize,
    pub aborted_for_budget: bool,
    pub canceled: bool,
}

impl AnnRebuildBudget {
    /// Build a compacted `f32` [`HnswIndex`] chunk-by-chunk, aborting early with
    /// [`ErrorCode::ResourceLimitExceeded`] (`ErrorCode::ResourceLimit`) if `max_rebuild_bytes` is exceeded.
    pub fn build_f32(
        &self,
        dim: usize,
        cfg: HnswConfig,
        snapshot: &[(usize, Arc<[f32]>)],
        cancel_flag: Option<&AtomicBool>,
    ) -> Result<(HnswIndex, AnnRebuildTelemetry), Error> {
        let mut index = HnswIndex::with_config(dim, cfg);
        let mut telemetry = AnnRebuildTelemetry::default();
        let init_mem = index.resident_memory();
        telemetry.peak_bytes = init_mem;
        if init_mem > self.max_rebuild_bytes {
            return Err(Error::resource_limit(format!(
                "ANN rebuild initial footprint ({init_mem} B) exceeds max_rebuild_bytes ({} B)",
                self.max_rebuild_bytes
            ))
            .with_code(ErrorCode::ResourceLimitExceeded));
        }

        let per_node_min_est =
            dim.saturating_mul(std::mem::size_of::<f32>()) + cfg.m.max(4) * 16 + 64;

        for chunk in snapshot.chunks(self.chunk_size.max(1)) {
            if cancel_flag.is_some_and(|f| f.load(Ordering::Acquire)) {
                return Err(Error::canceled("background ANN rebuild canceled"));
            }
            // Pre-check conservative chunk lower bound before allocating graph nodes.
            let projected = index
                .resident_memory()
                .saturating_add(chunk.len().saturating_mul(per_node_min_est));
            if projected > self.max_rebuild_bytes {
                // Step vector-by-vector inside the boundary chunk for exact budget enforcement.
                for (id, vec) in chunk {
                    if cancel_flag.is_some_and(|f| f.load(Ordering::Acquire)) {
                        return Err(Error::canceled("background ANN rebuild canceled"));
                    }
                    let next_est = index.resident_memory().saturating_add(per_node_min_est);
                    if next_est > self.max_rebuild_bytes {
                        return Err(Error::resource_limit(format!(
                            "ANN rebuild memory ({next_est} B) exceeded max_rebuild_bytes ({} B) after {} vectors",
                            self.max_rebuild_bytes, telemetry.vectors_ingested
                        ))
                        .with_code(ErrorCode::ResourceLimitExceeded));
                    }
                    index.insert(*id, Arc::clone(vec));
                    telemetry.vectors_ingested += 1;
                    let live = index.resident_memory();
                    if live > telemetry.peak_bytes {
                        telemetry.peak_bytes = live;
                    }
                    if live > self.max_rebuild_bytes {
                        return Err(Error::resource_limit(format!(
                            "ANN rebuild resident memory ({live} B) exceeded max_rebuild_bytes ({} B)",
                            self.max_rebuild_bytes
                        ))
                        .with_code(ErrorCode::ResourceLimitExceeded));
                    }
                }
                telemetry.chunks_processed += 1;
                continue;
            }

            for (id, vec) in chunk {
                index.insert(*id, Arc::clone(vec));
                telemetry.vectors_ingested += 1;
            }
            telemetry.chunks_processed += 1;
            let live = index.resident_memory();
            if live > telemetry.peak_bytes {
                telemetry.peak_bytes = live;
            }
            if live > self.max_rebuild_bytes {
                return Err(Error::resource_limit(format!(
                    "ANN rebuild resident memory ({live} B) exceeded max_rebuild_bytes ({} B)",
                    self.max_rebuild_bytes
                ))
                .with_code(ErrorCode::ResourceLimitExceeded));
            }
        }

        telemetry.final_bytes = index.resident_memory();
        Ok((index, telemetry))
    }

    /// Build a compacted 8-bit scalar-quantized [`HnswIndexSq8`] chunk-by-chunk under `max_rebuild_bytes`.
    pub fn build_sq8(
        &self,
        dim: usize,
        cfg: HnswConfig,
        snapshot: &[(usize, Arc<[f32]>)],
        cancel_flag: Option<&AtomicBool>,
    ) -> Result<(HnswIndexSq8, AnnRebuildTelemetry), Error> {
        let mut index = HnswIndexSq8::with_config(dim, cfg);
        let mut telemetry = AnnRebuildTelemetry::default();
        let init_mem = index.resident_memory();
        telemetry.peak_bytes = init_mem;
        if init_mem > self.max_rebuild_bytes {
            return Err(Error::resource_limit(format!(
                "ANN SQ8 rebuild initial footprint ({init_mem} B) exceeds max_rebuild_bytes ({} B)",
                self.max_rebuild_bytes
            ))
            .with_code(ErrorCode::ResourceLimitExceeded));
        }

        let per_node_min_est = dim + cfg.m.max(4) * 16 + 64;

        for chunk in snapshot.chunks(self.chunk_size.max(1)) {
            if cancel_flag.is_some_and(|f| f.load(Ordering::Acquire)) {
                return Err(Error::canceled("background ANN SQ8 rebuild canceled"));
            }
            for (id, vec) in chunk {
                let next_est = index.resident_memory().saturating_add(per_node_min_est);
                if next_est > self.max_rebuild_bytes {
                    return Err(Error::resource_limit(format!(
                        "ANN SQ8 rebuild memory ({next_est} B) exceeded max_rebuild_bytes ({} B)",
                        self.max_rebuild_bytes
                    ))
                    .with_code(ErrorCode::ResourceLimitExceeded));
                }
                index.insert(*id, quantize_sq8(vec));
                telemetry.vectors_ingested += 1;
                let live = index.resident_memory();
                if live > telemetry.peak_bytes {
                    telemetry.peak_bytes = live;
                }
                if live > self.max_rebuild_bytes {
                    return Err(Error::resource_limit(format!(
                        "ANN SQ8 rebuild resident memory ({live} B) exceeded max_rebuild_bytes ({} B)",
                        self.max_rebuild_bytes
                    ))
                    .with_code(ErrorCode::ResourceLimitExceeded));
                }
            }
            telemetry.chunks_processed += 1;
        }

        telemetry.final_bytes = index.resident_memory();
        Ok((index, telemetry))
    }
}

// ============================================================================
// LIN-1065: BackgroundAnnRebuilder (Non-Blocking Background Compaction Worker)
// ============================================================================

/// Output artifact of a completed [`BackgroundAnnRebuilder`] job (`LIN-1065`).
#[derive(Debug, Clone)]
pub struct RebuiltAnnArtifact {
    pub snapshot_seq: u64,
    pub index: VectorIndex,
    pub telemetry: AnnRebuildTelemetry,
}

/// Handle to an in-flight background HNSW rebuild worker (`LIN-1065`).
pub struct BackgroundRebuildJob {
    snapshot_seq: u64,
    cancel: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    handle: Option<JoinHandle<Result<RebuiltAnnArtifact, Error>>>,
}

impl BackgroundRebuildJob {
    pub fn snapshot_seq(&self) -> u64 {
        self.snapshot_seq
    }

    pub fn is_finished(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
    }

    pub fn wait(mut self) -> Result<RebuiltAnnArtifact, Error> {
        let Some(h) = self.handle.take() else {
            return Err(Error::runtime("background ANN rebuild job already joined"));
        };
        h.join()
            .map_err(|_| Error::runtime("background ANN rebuild worker panicked"))?
    }
}

/// Spawns background threads to build fresh compacted `HnswIndex` / `HnswIndexSq8` instances
/// from immutable vector snapshots while foreground readers continue querying uninterrupted (`LIN-1065`).
#[derive(Debug, Clone)]
pub struct BackgroundAnnRebuilder {
    dim: usize,
    cfg: HnswConfig,
    use_sq8: bool,
    budget: AnnRebuildBudget,
}

impl BackgroundAnnRebuilder {
    pub fn new(dim: usize, cfg: HnswConfig, use_sq8: bool, budget: AnnRebuildBudget) -> Self {
        Self {
            dim,
            cfg,
            use_sq8,
            budget,
        }
    }

    /// Spawn a background worker building a compacted [`VectorIndex`] from `snapshot` at `snapshot_seq`.
    pub fn spawn_rebuild(
        &self,
        snapshot_seq: u64,
        snapshot: Arc<[(usize, Arc<[f32]>)]>,
    ) -> Result<BackgroundRebuildJob, Error> {
        let dim = self.dim;
        let cfg = self.cfg;
        let use_sq8 = self.use_sq8;
        let budget = self.budget;
        let cancel = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let done_bg = Arc::clone(&done);

        let handle = std::thread::Builder::new()
            .name("lin-ann-rebuild".to_string())
            .spawn(move || {
                let res = if use_sq8 {
                    budget
                        .build_sq8(dim, cfg, &snapshot, Some(&cancel_bg))
                        .map(|(g, t)| (VectorIndex::Sq8(g), t))
                } else {
                    budget
                        .build_f32(dim, cfg, &snapshot, Some(&cancel_bg))
                        .map(|(g, t)| (VectorIndex::F32(g), t))
                };
                done_bg.store(true, Ordering::Release);
                res.map(|(index, telemetry)| RebuiltAnnArtifact {
                    snapshot_seq,
                    index,
                    telemetry,
                })
            })
            .map_err(|e| Error::io(format!("failed to spawn background ANN rebuild thread: {e}")))?;

        Ok(BackgroundRebuildJob {
            snapshot_seq,
            cancel,
            done,
            handle: Some(handle),
        })
    }
}

// ============================================================================
// LIN-1067: AnnGenerationManager (Atomic Generation Swaps + Delta Catch-Up)
// ============================================================================

/// Mutation logged while a background ANN rebuild is in flight so zero concurrent updates are lost (`LIN-1067`).
#[derive(Debug, Clone)]
pub enum AnnDeltaOp {
    Upsert { id: usize, vector: Arc<[f32]> },
    Remove { id: usize },
    MoveId { from: usize, to: usize },
}

/// Reader-pinned immutable snapshot of a specific ANN generation (`LIN-1067`).
/// Remains valid via `Arc` even after newer generations are published!
#[derive(Clone, Debug)]
pub struct PinnedAnnGeneration {
    generation: u64,
    index: Arc<VectorIndex>,
}

impl PinnedAnnGeneration {
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn len(&self) -> usize {
        self.index.len()
    }

    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    pub fn search(&self, query: &[f32], k: usize, ef_search: usize) -> Vec<(f64, usize)> {
        self.index.search(query, k, ef_search)
    }

    pub fn index(&self) -> &VectorIndex {
        &self.index
    }
}

struct DeltaLogState {
    next_seq: u64,
    active_rebuilds: BTreeMap<u64, usize>,
    last_published_seq: Option<u64>,
    entries: Vec<(u64, AnnDeltaOp)>,
}

impl DeltaLogState {
    #[inline]
    fn min_active_seq(&self) -> Option<u64> {
        self.active_rebuilds.keys().next().copied()
    }
}

/// RAII guard for an in-flight background ANN rebuild snapshot (`A-30`).
/// Releases the snapshot's retained delta floor if the rebuild exits without publishing.
pub struct AnnRebuildGuard<'a> {
    mgr: &'a AnnGenerationManager,
    snapshot_seq: u64,
    active: bool,
}

impl<'a> AnnRebuildGuard<'a> {
    #[inline]
    pub fn snapshot_seq(&self) -> u64 {
        self.snapshot_seq
    }

    /// Disarm the drop cleanup and return the `snapshot_seq` for publication.
    #[inline]
    pub fn into_snapshot_seq(mut self) -> u64 {
        self.active = false;
        self.snapshot_seq
    }
}

impl Drop for AnnRebuildGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            self.mgr.abort_rebuild_snapshot(self.snapshot_seq);
        }
    }
}

/// Generational ANN manager coordinating reader epoch pinning (`Arc`), concurrent foreground
/// mutations, delta catch-up replay, and atomic generation-numbered index swaps (`LIN-1067`).
pub struct AnnGenerationManager {
    active_gen: AtomicU64,
    active: RwLock<PinnedAnnGeneration>,
    delta: Mutex<DeltaLogState>,
}

impl AnnGenerationManager {
    pub fn new(initial: VectorIndex) -> Self {
        Self {
            active_gen: AtomicU64::new(1),
            active: RwLock::new(PinnedAnnGeneration {
                generation: 1,
                index: Arc::new(initial),
            }),
            delta: Mutex::new(DeltaLogState {
                next_seq: 1,
                active_rebuilds: BTreeMap::new(),
                last_published_seq: None,
                entries: Vec::new(),
            }),
        }
    }

    /// Monotonically increasing active generation number (`starts at 1`).
    #[inline]
    pub fn active_generation(&self) -> u64 {
        self.active_gen.load(Ordering::Acquire)
    }

    /// Pin the current active ANN generation via `Arc` (`O(1)` clone) so readers execute
    /// completely lock-free without blocking foreground mutations or background rebuilds.
    pub fn pin_reader(&self) -> PinnedAnnGeneration {
        self.active
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Query the currently active ANN generation directly.
    pub fn search(&self, query: &[f32], k: usize, ef_search: usize) -> Vec<(f64, usize)> {
        let pinned = self.pin_reader();
        pinned.search(query, k, ef_search)
    }

    /// Mark the start of a background rebuild snapshot and return `snapshot_seq` so all subsequent
    /// foreground mutations (`seq > snapshot_seq`) are retained in the delta catch-up log.
    pub fn begin_rebuild_snapshot(&self) -> u64 {
        let mut d = self.delta.lock().unwrap_or_else(|e| e.into_inner());
        let snap_seq = d.next_seq.saturating_sub(1);
        *d.active_rebuilds.entry(snap_seq).or_insert(0) += 1;
        snap_seq
    }

    /// RAII variant of [`Self::begin_rebuild_snapshot`] that cleans up retained delta entries if canceled.
    pub fn begin_rebuild_guarded(&self) -> AnnRebuildGuard<'_> {
        AnnRebuildGuard {
            mgr: self,
            snapshot_seq: self.begin_rebuild_snapshot(),
            active: true,
        }
    }

    /// Abort/cancel a previously registered rebuild snapshot and prune delta entries no longer needed.
    pub fn abort_rebuild_snapshot(&self, snapshot_seq: u64) {
        let mut d = self.delta.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cnt) = d.active_rebuilds.get_mut(&snapshot_seq) {
            if *cnt > 1 {
                *cnt -= 1;
            } else {
                d.active_rebuilds.remove(&snapshot_seq);
            }
        }
        if let Some(min_seq) = d.min_active_seq() {
            d.entries.retain(|(seq, _)| *seq > min_seq);
        } else {
            d.entries.clear();
        }
    }

    /// Apply a live foreground mutation to the active index (CoW on `Arc<VectorIndex>` so pinned
    /// readers on the old `Arc` are untouched!) and append it to the delta log if a rebuild is active.
    pub fn apply_live_mutation(&self, op: AnnDeltaOp) {
        let mut d = self.delta.lock().unwrap_or_else(|e| e.into_inner());
        let seq = d.next_seq;
        d.next_seq += 1;
        if !d.active_rebuilds.is_empty() {
            d.entries.push((seq, op.clone()));
        }
        let mut active_guard = self.active.write().unwrap_or_else(|e| e.into_inner());
        let idx_mut = Arc::make_mut(&mut active_guard.index);
        apply_delta_to_index(idx_mut, &op);
    }

    pub fn upsert(&self, id: usize, vector: Arc<[f32]>) {
        self.apply_live_mutation(AnnDeltaOp::Upsert { id, vector });
    }

    pub fn remove(&self, id: usize) {
        self.apply_live_mutation(AnnDeltaOp::Remove { id });
    }

    pub fn move_id(&self, from: usize, to: usize) {
        self.apply_live_mutation(AnnDeltaOp::MoveId { from, to });
    }

    pub fn pending_delta_len(&self) -> usize {
        self.delta
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .len()
    }

    /// Replay all delta mutations recorded after `artifact.snapshot_seq` onto the newly rebuilt
    /// index and atomically swap it in as `active_generation() + 1` (`LIN-1067`).
    /// Returns `(new_generation, replayed_delta_ops)`.
    pub fn publish_rebuilt(&self, mut artifact: RebuiltAnnArtifact) -> Result<(u64, usize), Error> {
        let mut d = self.delta.lock().unwrap_or_else(|e| e.into_inner());
        if !d.active_rebuilds.contains_key(&artifact.snapshot_seq) {
            return Err(Error::runtime(format!(
                "cannot publish ANN rebuild for inactive or aborted snapshot_seq {}",
                artifact.snapshot_seq
            ))
            .with_code(ErrorCode::CasMismatch));
        }
        if let Some(prev_pub) = d.last_published_seq
            && artifact.snapshot_seq < prev_pub
        {
            return Err(Error::runtime(format!(
                "cannot publish stale ANN rebuild (snapshot_seq {} < last published {prev_pub})",
                artifact.snapshot_seq
            ))
            .with_code(ErrorCode::CasMismatch));
        }
        if let Some(min_seq) = d.min_active_seq()
            && artifact.snapshot_seq < min_seq
        {
            return Err(Error::runtime(format!(
                "cannot publish stale ANN rebuild (snapshot_seq {} < retained delta floor {min_seq})",
                artifact.snapshot_seq
            ))
            .with_code(ErrorCode::CasMismatch));
        }

        let mut replayed = 0usize;
        for (seq, op) in &d.entries {
            if *seq > artifact.snapshot_seq {
                apply_delta_to_index(&mut artifact.index, op);
                replayed += 1;
            }
        }

        let mut active_guard = self.active.write().unwrap_or_else(|e| e.into_inner());
        let next_gen = active_guard.generation + 1;
        *active_guard = PinnedAnnGeneration {
            generation: next_gen,
            index: Arc::new(artifact.index),
        };
        self.active_gen.store(next_gen, Ordering::Release);

        d.last_published_seq = Some(
            d.last_published_seq
                .map_or(artifact.snapshot_seq, |prev| prev.max(artifact.snapshot_seq)),
        );
        if let Some(cnt) = d.active_rebuilds.get_mut(&artifact.snapshot_seq) {
            if *cnt > 1 {
                *cnt -= 1;
            } else {
                d.active_rebuilds.remove(&artifact.snapshot_seq);
            }
        }
        if let Some(next_min) = d.min_active_seq() {
            d.entries.retain(|(seq, _)| *seq > next_min);
        } else {
            d.entries.clear();
        }
        Ok((next_gen, replayed))
    }
}

fn apply_delta_to_index(index: &mut VectorIndex, op: &AnnDeltaOp) {
    match op {
        AnnDeltaOp::Upsert { id, vector } => index.insert(*id, Arc::clone(vector)),
        AnnDeltaOp::Remove { id } => index.remove(*id),
        AnnDeltaOp::MoveId { from, to } => index.move_id(*from, *to),
    }
}
