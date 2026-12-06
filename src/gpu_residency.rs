//! GPU device residency, intermediate GPU batches, explicit pinning handles, VRAM admission
//! control, multi-client fair GPU dispatch queues, and cooperative cancellation fences
//! (`D29`: `LIN-1142`, `LIN-1143`, `LIN-1144`, `LIN-1157`, `LIN-1158`, `LIN-1159`).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::gpu::{ComputeKernel, GpuCompute};

// ============================================================================
// LIN-1159: GpuCancellationFence (Cooperative Pipeline Cancellation)
// ============================================================================

/// Pipeline execution stage inspected by [`GpuCancellationFence`] (`LIN-1159`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum GpuPipelineStage {
    None = 0,
    BeforeUpload = 1,
    BetweenDispatches = 2,
    BeforeReadback = 3,
}

impl GpuPipelineStage {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::BeforeUpload,
            2 => Self::BetweenDispatches,
            3 => Self::BeforeReadback,
            _ => Self::None,
        }
    }
}

/// Cooperative GPU pipeline cancellation fence checked before buffer upload, between chained
/// compute dispatches, and before host readback so multi-step GPU pipelines abort immediately
/// and drop transient device buffers (`LIN-1159`).
#[derive(Clone, Debug)]
pub struct GpuCancellationFence {
    cancelled: Arc<AtomicBool>,
    aborted_stage: Arc<AtomicU8>,
    aborted_count: Arc<AtomicU64>,
}

impl Default for GpuCancellationFence {
    fn default() -> Self {
        Self::new()
    }
}

impl GpuCancellationFence {
    pub fn new() -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
            aborted_stage: Arc::new(AtomicU8::new(0)),
            aborted_count: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub fn reset(&self) {
        self.cancelled.store(false, Ordering::Release);
        self.aborted_stage.store(0, Ordering::Release);
    }

    #[inline]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub fn last_aborted_stage(&self) -> GpuPipelineStage {
        GpuPipelineStage::from_u8(self.aborted_stage.load(Ordering::Acquire))
    }

    pub fn aborted_count(&self) -> u64 {
        self.aborted_count.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn check(&self, stage: GpuPipelineStage) -> Result<(), Error> {
        if self.is_cancelled() {
            self.aborted_stage.store(stage as u8, Ordering::Release);
            self.aborted_count.fetch_add(1, Ordering::Relaxed);
            return Err(Error::canceled(format!(
                "GPU pipeline canceled at checkpoint {stage:?}"
            )));
        }
        Ok(())
    }
}

// ============================================================================
// LIN-1142 & LIN-1144: GpuResidentTable, GpuResidentColumn & GpuResidencyHandle
// ============================================================================

/// Cache lookup key `(table_id, col_name, epoch)` for device-resident GPU columns (`LIN-1142`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ResidentColKey {
    pub table_id: String,
    pub col_name: String,
    pub epoch: u64,
}

impl ResidentColKey {
    pub fn new(table_id: impl Into<String>, col_name: impl Into<String>, epoch: u64) -> Self {
        Self {
            table_id: table_id.into(),
            col_name: col_name.into(),
            epoch,
        }
    }
}

/// Element scalar type of a [`GpuResidentColumn`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GpuElemKind {
    I32,
    U32,
    F32,
}

/// Device-resident `wgpu::Buffer` column shared across repeated GPU queries (`LIN-1142`).
pub struct GpuResidentColumn {
    key: ResidentColKey,
    kind: GpuElemKind,
    row_count: usize,
    byte_len: u64,
    generation: u64,
    buffer: wgpu::Buffer,
    pin_count: Arc<AtomicUsize>,
}

impl std::fmt::Debug for GpuResidentColumn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GpuResidentColumn")
            .field("key", &self.key)
            .field("kind", &self.kind)
            .field("row_count", &self.row_count)
            .field("byte_len", &self.byte_len)
            .field("generation", &self.generation)
            .field("pin_count", &self.pin_count.load(Ordering::Relaxed))
            .finish()
    }
}

impl GpuResidentColumn {
    pub fn key(&self) -> &ResidentColKey {
        &self.key
    }

    pub fn kind(&self) -> GpuElemKind {
        self.kind
    }

    pub fn row_count(&self) -> usize {
        self.row_count
    }

    pub fn byte_len(&self) -> u64 {
        self.byte_len
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn buffer(&self) -> &wgpu::Buffer {
        &self.buffer
    }

    pub fn pin_count(&self) -> usize {
        self.pin_count.load(Ordering::Acquire)
    }

    pub fn is_pinned(&self) -> bool {
        self.pin_count() > 0
    }
}

/// Explicit RAII residency pinning handle (`LIN-1144`).
/// Protects the underlying [`GpuResidentColumn`] from LRU byte-budget eviction while alive;
/// cloning via [`Self::pin`] increments the pin count, and [`Self::unpin`] / `Drop` decrements it.
pub struct GpuResidencyHandle {
    column: Arc<GpuResidentColumn>,
    active: bool,
}

impl std::fmt::Debug for GpuResidencyHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GpuResidencyHandle")
            .field("column", &self.column)
            .field("active", &self.active)
            .finish()
    }
}

impl GpuResidencyHandle {
    fn acquire(column: Arc<GpuResidentColumn>) -> Self {
        column.pin_count.fetch_add(1, Ordering::AcqRel);
        Self {
            column,
            active: true,
        }
    }

    /// Acquire an additional RAII pin on the same resident GPU column.
    pub fn pin(&self) -> Self {
        Self::acquire(Arc::clone(&self.column))
    }

    /// Explicitly release this residency pin before scope end.
    pub fn unpin(mut self) {
        if self.active {
            self.column.pin_count.fetch_sub(1, Ordering::AcqRel);
            self.active = false;
        }
    }

    pub fn byte_len(&self) -> u64 {
        self.column.byte_len
    }

    pub fn generation(&self) -> u64 {
        self.column.generation
    }

    pub fn pin_count(&self) -> usize {
        self.column.pin_count()
    }

    pub fn column(&self) -> &Arc<GpuResidentColumn> {
        &self.column
    }
}

impl Drop for GpuResidencyHandle {
    fn drop(&mut self) {
        if self.active {
            self.column.pin_count.fetch_sub(1, Ordering::AcqRel);
            self.active = false;
        }
    }
}

/// Cache telemetry for [`GpuResidentTable`] (`LIN-1142`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct GpuResidencyStats {
    pub resident_columns: usize,
    pub pinned_columns: usize,
    pub resident_bytes: u64,
    pub max_budget_bytes: u64,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub evicted_columns: u64,
    pub evicted_bytes: u64,
}

struct ResidentSlot {
    col: Arc<GpuResidentColumn>,
    last_touch_tick: u64,
}

struct ResidentTableState {
    slots: HashMap<ResidentColKey, ResidentSlot>,
    resident_bytes: u64,
    reserved_bytes: u64,
    clock: u64,
    next_generation: u64,
    cache_hits: u64,
    cache_misses: u64,
    evicted_columns: u64,
    evicted_bytes: u64,
}

struct ResidencyUploadReservation<'a> {
    state: &'a Mutex<ResidentTableState>,
    bytes: u64,
    active: bool,
}

impl Drop for ResidencyUploadReservation<'_> {
    fn drop(&mut self) {
        if self.active {
            if let Ok(mut g) = self.state.lock() {
                g.reserved_bytes = g.reserved_bytes.saturating_sub(self.bytes);
            }
            self.active = false;
        }
    }
}

/// Shared device-resident GPU column cache with LRU byte-budget eviction and pin protection (`LIN-1142`).
pub struct GpuResidentTable {
    gpu: Arc<GpuCompute>,
    max_budget_bytes: u64,
    state: Mutex<ResidentTableState>,
}

impl GpuResidentTable {
    pub fn new(gpu: Arc<GpuCompute>, max_budget_bytes: u64) -> Self {
        Self {
            gpu,
            max_budget_bytes: max_budget_bytes.max(4),
            state: Mutex::new(ResidentTableState {
                slots: HashMap::new(),
                resident_bytes: 0,
                reserved_bytes: 0,
                clock: 0,
                next_generation: 1,
                cache_hits: 0,
                cache_misses: 0,
                evicted_columns: 0,
                evicted_bytes: 0,
            }),
        }
    }

    pub fn gpu(&self) -> &Arc<GpuCompute> {
        &self.gpu
    }

    pub fn max_budget_bytes(&self) -> u64 {
        self.max_budget_bytes
    }

    pub fn stats(&self) -> GpuResidencyStats {
        let g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let pinned_columns = g.slots.values().filter(|s| s.col.is_pinned()).count();
        GpuResidencyStats {
            resident_columns: g.slots.len(),
            pinned_columns,
            resident_bytes: g.resident_bytes,
            max_budget_bytes: self.max_budget_bytes,
            cache_hits: g.cache_hits,
            cache_misses: g.cache_misses,
            evicted_columns: g.evicted_columns,
            evicted_bytes: g.evicted_bytes,
        }
    }

    /// Pin a cached column by key, returning an eviction-protected [`GpuResidencyHandle`] (`LIN-1144`).
    pub fn pin(&self, key: &ResidentColKey) -> Option<GpuResidencyHandle> {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        g.clock += 1;
        let tick = g.clock;
        let slot = g.slots.get_mut(key)?;
        slot.last_touch_tick = tick;
        Some(GpuResidencyHandle::acquire(Arc::clone(&slot.col)))
    }

    /// Drop unpinned cached columns for `table_id` whose `epoch < min_valid_epoch`.
    pub fn invalidate_table_before_epoch(&self, table_id: &str, min_valid_epoch: u64) -> usize {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let victims: Vec<ResidentColKey> = g
            .slots
            .iter()
            .filter(|(k, s)| {
                k.table_id == table_id && k.epoch < min_valid_epoch && !s.col.is_pinned()
            })
            .map(|(k, _)| k.clone())
            .collect();
        let mut count = 0usize;
        for k in victims {
            if let Some(removed) = g.slots.remove(&k) {
                g.resident_bytes = g.resident_bytes.saturating_sub(removed.col.byte_len);
                g.evicted_columns += 1;
                g.evicted_bytes += removed.col.byte_len;
                count += 1;
            }
        }
        count
    }

    pub fn get_or_upload_i32(
        &self,
        key: ResidentColKey,
        values: &[i32],
        fence: Option<&GpuCancellationFence>,
    ) -> Result<Arc<GpuResidentColumn>, Error> {
        self.get_or_upload_raw(
            key,
            GpuElemKind::I32,
            values.len(),
            bytemuck::cast_slice(values),
            fence,
        )
    }

    pub fn get_or_upload_u32(
        &self,
        key: ResidentColKey,
        values: &[u32],
        fence: Option<&GpuCancellationFence>,
    ) -> Result<Arc<GpuResidentColumn>, Error> {
        self.get_or_upload_raw(
            key,
            GpuElemKind::U32,
            values.len(),
            bytemuck::cast_slice(values),
            fence,
        )
    }

    pub fn get_or_upload_f32(
        &self,
        key: ResidentColKey,
        values: &[f32],
        fence: Option<&GpuCancellationFence>,
    ) -> Result<Arc<GpuResidentColumn>, Error> {
        self.get_or_upload_raw(
            key,
            GpuElemKind::F32,
            values.len(),
            bytemuck::cast_slice(values),
            fence,
        )
    }

    fn get_or_upload_raw(
        &self,
        key: ResidentColKey,
        kind: GpuElemKind,
        row_count: usize,
        raw_bytes: &[u8],
        fence: Option<&GpuCancellationFence>,
    ) -> Result<Arc<GpuResidentColumn>, Error> {
        if let Some(f) = fence {
            f.check(GpuPipelineStage::BeforeUpload)?;
        }
        {
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            g.clock += 1;
            let tick = g.clock;
            if let Some(existing) = g.slots.get_mut(&key) {
                if existing.col.kind != kind || existing.col.row_count != row_count {
                    return Err(Error::check(format!(
                        "GPU resident column `{}.{}` metadata mismatch (cached {:?}/{} rows, requested {:?}/{} rows)",
                        key.table_id,
                        key.col_name,
                        existing.col.kind,
                        existing.col.row_count,
                        kind,
                        row_count
                    )));
                }
                existing.last_touch_tick = tick;
                let col = Arc::clone(&existing.col);
                g.cache_hits += 1;
                return Ok(col);
            }
        }

        let upload_slice: &[u8] = if raw_bytes.is_empty() {
            &[0u8; 4]
        } else {
            raw_bytes
        };
        let byte_len = upload_slice.len() as u64;
        if byte_len > self.max_budget_bytes {
            return Err(Error::resource_limit(format!(
                "GPU resident column `{}.{}` ({byte_len} B) exceeds residency budget ({} B)",
                key.table_id, key.col_name, self.max_budget_bytes
            )));
        }

        // Evict LRU unpinned columns and reserve `byte_len` in-flight under lock before uploading.
        let generation = {
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            while g
                .resident_bytes
                .saturating_add(g.reserved_bytes)
                .saturating_add(byte_len)
                > self.max_budget_bytes
            {
                let lru_key = g
                    .slots
                    .iter()
                    .filter(|(_, s)| !s.col.is_pinned())
                    .min_by_key(|(_, s)| s.last_touch_tick)
                    .map(|(k, _)| k.clone());
                let Some(victim_key) = lru_key else {
                    return Err(Error::resource_limit(format!(
                        "GPU residency budget exhausted by pinned/in-flight columns (resident={} B, in_flight={} B, needed={byte_len} B, budget={} B)",
                        g.resident_bytes, g.reserved_bytes, self.max_budget_bytes
                    )));
                };
                if let Some(victim) = g.slots.remove(&victim_key) {
                    g.resident_bytes = g.resident_bytes.saturating_sub(victim.col.byte_len);
                    g.evicted_columns += 1;
                    g.evicted_bytes += victim.col.byte_len;
                }
            }
            g.reserved_bytes = g.reserved_bytes.saturating_add(byte_len);
            let r#gen = g.next_generation;
            g.next_generation += 1;
            r#gen
        };
        let mut _reservation = ResidencyUploadReservation {
            state: &self.state,
            bytes: byte_len,
            active: true,
        };

        let buffer = self.gpu.storage_buffer(upload_slice)?;
        let col = Arc::new(GpuResidentColumn {
            key: key.clone(),
            kind,
            row_count,
            byte_len,
            generation,
            buffer,
            pin_count: Arc::new(AtomicUsize::new(0)),
        });

        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        g.reserved_bytes = g.reserved_bytes.saturating_sub(byte_len);
        _reservation.active = false;
        g.clock += 1;
        let tick = g.clock;
        if let Some(raced) = g.slots.get_mut(&key) {
            if raced.col.kind != kind || raced.col.row_count != row_count {
                return Err(Error::check(format!(
                    "GPU resident column `{}.{}` metadata mismatch after concurrent upload",
                    key.table_id, key.col_name
                )));
            }
            raced.last_touch_tick = tick;
            let col = Arc::clone(&raced.col);
            g.cache_hits += 1;
            return Ok(col);
        }
        g.cache_misses += 1;
        g.resident_bytes += byte_len;
        g.slots.insert(
            key,
            ResidentSlot {
                col: Arc::clone(&col),
                last_touch_tick: tick,
            },
        );
        Ok(col)
    }
}

// ============================================================================
// LIN-1143: GpuResidentBatch (Zero-CPU-Roundtrip Chained GPU Predicates)
// ============================================================================

/// Predicate comparison operator executed directly on a [`GpuResidentBatch`] (`LIN-1143`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u32)]
pub enum GpuCmpOp {
    Eq = 0,
    Ne = 1,
    Lt = 2,
    Le = 3,
    Gt = 4,
    Ge = 5,
}

const MAX_GPU_WORKGROUPS_PER_DIM: u32 = 65_535;

#[inline]
fn workgroups_2d_for_rows(row_count: usize) -> [u32; 3] {
    let total_wg = (row_count as u64).div_ceil(64).min(u64::from(u32::MAX)) as u32;
    if total_wg <= MAX_GPU_WORKGROUPS_PER_DIM {
        [total_wg.max(1), 1, 1]
    } else {
        let x = MAX_GPU_WORKGROUPS_PER_DIM;
        let y = total_wg.div_ceil(MAX_GPU_WORKGROUPS_PER_DIM);
        [x, y, 1]
    }
}

const RESIDENT_FILTER_I32_WGSL: &str = r#"
@group(0) @binding(0) var<storage, read> col: array<i32>;
@group(0) @binding(1) var<storage, read> prev_mask: array<u32>;
@group(0) @binding(2) var<storage, read> params: array<i32>; // [op, rhs, use_prev, row_count]
@group(0) @binding(3) var<storage, read_write> out_mask: array<u32>;

@compute @workgroup_size(64)
fn main(
    @builtin(global_invocation_id) gid: vec3<u32>,
    @builtin(num_workgroups) num_wg: vec3<u32>,
) {
    let idx = gid.y * (num_wg.x * 64u) + gid.x;
    let n = u32(params[3]);
    if (idx >= n) {
        return;
    }
    let use_prev = params[2] != 0;
    if (use_prev && prev_mask[idx] == 0u) {
        out_mask[idx] = 0u;
        return;
    }
    let lhs = col[idx];
    let op = params[0];
    let rhs = params[1];
    var matched = false;
    if (op == 0) { matched = lhs == rhs; }
    else if (op == 1) { matched = lhs != rhs; }
    else if (op == 2) { matched = lhs < rhs; }
    else if (op == 3) { matched = lhs <= rhs; }
    else if (op == 4) { matched = lhs > rhs; }
    else { matched = lhs >= rhs; }
    out_mask[idx] = select(0u, 1u, matched);
}
"#;

const RESIDENT_COUNT_MASK_WGSL: &str = r#"
@group(0) @binding(0) var<storage, read> mask: array<u32>;
@group(0) @binding(1) var<storage, read> params: array<u32>; // [row_count]
@group(0) @binding(2) var<storage, read_write> total: atomic<u32>;

@compute @workgroup_size(64)
fn main(
    @builtin(global_invocation_id) gid: vec3<u32>,
    @builtin(num_workgroups) num_wg: vec3<u32>,
) {
    let idx = gid.y * (num_wg.x * 64u) + gid.x;
    if (idx < params[0] && mask[idx] != 0u) {
        atomicAdd(&total, 1u);
    }
}
"#;

/// Device-resident intermediate batch keeping column buffers and selection bitmaps on the GPU
/// across multi-step filter/project pipelines without CPU round-trips (`LIN-1143`).
#[derive(Clone)]
pub struct GpuResidentBatch {
    gpu: Arc<GpuCompute>,
    row_count: usize,
    columns: BTreeMap<String, Arc<GpuResidentColumn>>,
    selection_mask: Option<Arc<wgpu::Buffer>>,
    filter_kernel_i32: Arc<ComputeKernel>,
    count_kernel: Arc<ComputeKernel>,
    chained_dispatches: u64,
}

impl std::fmt::Debug for GpuResidentBatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GpuResidentBatch")
            .field("row_count", &self.row_count)
            .field("columns", &self.columns.keys().collect::<Vec<_>>())
            .field("has_mask", &self.selection_mask.is_some())
            .field("chained_dispatches", &self.chained_dispatches)
            .finish()
    }
}

impl GpuResidentBatch {
    pub fn from_columns(
        gpu: Arc<GpuCompute>,
        columns: impl IntoIterator<Item = (String, Arc<GpuResidentColumn>)>,
    ) -> Result<Self, Error> {
        let mut map = BTreeMap::new();
        let mut expected_rows: Option<usize> = None;
        for (name, col) in columns {
            if let Some(n) = expected_rows {
                if col.row_count() != n {
                    return Err(Error::check(format!(
                        "GpuResidentBatch column `{name}` row count {} != {n}",
                        col.row_count()
                    )));
                }
            } else {
                expected_rows = Some(col.row_count());
            }
            map.insert(name, col);
        }
        let filter_kernel_i32 = Arc::new(gpu.compile_wgsl(RESIDENT_FILTER_I32_WGSL, "main")?);
        let count_kernel = Arc::new(gpu.compile_wgsl(RESIDENT_COUNT_MASK_WGSL, "main")?);
        Ok(Self {
            gpu,
            row_count: expected_rows.unwrap_or(0),
            columns: map,
            selection_mask: None,
            filter_kernel_i32,
            count_kernel,
            chained_dispatches: 0,
        })
    }

    pub fn row_count(&self) -> usize {
        self.row_count
    }

    pub fn column_names(&self) -> Vec<&str> {
        self.columns.keys().map(String::as_str).collect()
    }

    pub fn has_device_selection_mask(&self) -> bool {
        self.selection_mask.is_some()
    }

    pub fn chained_dispatches(&self) -> u64 {
        self.chained_dispatches
    }

    /// Zero-copy GPU column projection keeping the device-resident selection mask intact (`LIN-1143`).
    pub fn project(&self, keep_cols: &[&str]) -> Result<Self, Error> {
        let mut next_cols = BTreeMap::new();
        for &name in keep_cols {
            let col = self
                .columns
                .get(name)
                .ok_or_else(|| Error::not_found(format!("GPU resident column `{name}` missing")))?;
            next_cols.insert(name.to_string(), Arc::clone(col));
        }
        Ok(Self {
            gpu: Arc::clone(&self.gpu),
            row_count: self.row_count,
            columns: next_cols,
            selection_mask: self.selection_mask.as_ref().map(Arc::clone),
            filter_kernel_i32: Arc::clone(&self.filter_kernel_i32),
            count_kernel: Arc::clone(&self.count_kernel),
            chained_dispatches: self.chained_dispatches,
        })
    }

    /// Apply an `i32` comparison predicate directly on the GPU, chaining onto the previous
    /// GPU selection mask buffer **without** reading back intermediate masks to CPU memory!
    pub fn filter_i32(
        &self,
        col_name: &str,
        op: GpuCmpOp,
        rhs: i32,
        fence: Option<&GpuCancellationFence>,
    ) -> Result<Self, Error> {
        if let Some(f) = fence {
            f.check(GpuPipelineStage::BetweenDispatches)?;
        }
        let col = self
            .columns
            .get(col_name)
            .ok_or_else(|| Error::not_found(format!("GPU resident column `{col_name}` missing")))?;
        if col.kind() != GpuElemKind::I32 {
            return Err(Error::check(format!(
                "GPU resident column `{col_name}` has kind {:?}, expected I32",
                col.kind()
            )));
        }
        if self.row_count == 0 {
            return Ok(self.clone());
        }

        let row_count_i32 = i32::try_from(self.row_count)
            .map_err(|_| Error::resource_limit("GPU resident batch row_count exceeds i32::MAX"))?;
        let mask_bytes = u64::try_from(self.row_count)
            .ok()
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| Error::resource_limit("GPU resident selection mask size overflow"))?;
        let limits = self.gpu.device().limits();
        let max_bytes =
            u64::from(limits.max_storage_buffer_binding_size).min(limits.max_buffer_size);
        if mask_bytes > max_bytes {
            return Err(Error::resource_limit(format!(
                "GPU resident selection mask ({mask_bytes} B) exceeds device buffer limit ({max_bytes} B)"
            )));
        }

        let dummy_prev;
        let (prev_buf, use_prev): (&wgpu::Buffer, i32) = match &self.selection_mask {
            Some(mask_arc) => (mask_arc.as_ref(), 1),
            None => {
                dummy_prev = self.gpu.zeroed_storage_buffer(4)?;
                (&dummy_prev, 0)
            }
        };

        let params_arr: [i32; 4] = [op as i32, rhs, use_prev, row_count_i32];
        let params_buf = self.gpu.storage_buffer(bytemuck::cast_slice(&params_arr))?;
        let out_mask = self.gpu.zeroed_storage_buffer(mask_bytes)?;
        let layout = self.gpu.bind_group_layout(&self.filter_kernel_i32, 0)?;
        let group = self.gpu.checked(|device, _| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("resident filter i32"),
                layout: &layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: col.buffer().as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: prev_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: params_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: out_mask.as_entire_binding(),
                    },
                ],
            })
        })?;

        let wg = workgroups_2d_for_rows(self.row_count);
        self.gpu.dispatch(&self.filter_kernel_i32, &[&group], wg)?;

        Ok(Self {
            gpu: Arc::clone(&self.gpu),
            row_count: self.row_count,
            columns: self.columns.clone(),
            selection_mask: Some(Arc::new(out_mask)),
            filter_kernel_i32: Arc::clone(&self.filter_kernel_i32),
            count_kernel: Arc::clone(&self.count_kernel),
            chained_dispatches: self.chained_dispatches + 1,
        })
    }

    /// Reduce the GPU selection bitmap to a 4-byte scalar count on-device and read back ONLY 4 bytes!
    pub fn count_selected(&self, fence: Option<&GpuCancellationFence>) -> Result<u32, Error> {
        if let Some(f) = fence {
            f.check(GpuPipelineStage::BetweenDispatches)?;
        }
        if self.row_count == 0 {
            return Ok(0);
        }
        let row_count_u32 = u32::try_from(self.row_count)
            .map_err(|_| Error::resource_limit("GPU resident batch row_count exceeds u32::MAX"))?;
        let Some(ref mask) = self.selection_mask else {
            if let Some(f) = fence {
                f.check(GpuPipelineStage::BeforeReadback)?;
            }
            return Ok(row_count_u32);
        };

        let params_buf = self
            .gpu
            .storage_buffer(bytemuck::bytes_of(&row_count_u32))?;
        let total_buf = self.gpu.zeroed_storage_buffer(4)?;
        let layout = self.gpu.bind_group_layout(&self.count_kernel, 0)?;
        let group = self.gpu.checked(|device, _| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("resident count selected"),
                layout: &layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: mask.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: params_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: total_buf.as_entire_binding(),
                    },
                ],
            })
        })?;

        self.gpu.dispatch(
            &self.count_kernel,
            &[&group],
            workgroups_2d_for_rows(self.row_count),
        )?;

        if let Some(f) = fence {
            f.check(GpuPipelineStage::BeforeReadback)?;
        }
        let bytes = self.gpu.read_buffer(&total_buf)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    /// Materialize selected `i32` values of `col_name` to host memory at the end of a GPU pipeline.
    pub fn materialize_i32(
        &self,
        col_name: &str,
        fence: Option<&GpuCancellationFence>,
    ) -> Result<Vec<i32>, Error> {
        if let Some(f) = fence {
            f.check(GpuPipelineStage::BeforeReadback)?;
        }
        let col = self
            .columns
            .get(col_name)
            .ok_or_else(|| Error::not_found(format!("GPU resident column `{col_name}` missing")))?;
        if col.kind() != GpuElemKind::I32 {
            return Err(Error::check(format!(
                "GPU resident column `{col_name}` is not I32"
            )));
        }
        if self.row_count == 0 {
            return Ok(Vec::new());
        }
        let raw_col = self.gpu.read_buffer(col.buffer())?;
        let vals: &[i32] = &bytemuck::cast_slice(&raw_col)[..self.row_count];
        match &self.selection_mask {
            None => Ok(vals.to_vec()),
            Some(mask_buf) => {
                let raw_mask = self.gpu.read_buffer(mask_buf)?;
                let mask: &[u32] = &bytemuck::cast_slice(&raw_mask)[..self.row_count];
                Ok(vals
                    .iter()
                    .zip(mask.iter())
                    .filter_map(|(&v, &m)| (m != 0).then_some(v))
                    .collect())
            }
        }
    }
}

// ============================================================================
// LIN-1157: GpuAdmissionController (VRAM & In-Flight Dispatch Gate)
// ============================================================================

/// Telemetry snapshot for [`GpuAdmissionController`] (`LIN-1157`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct GpuAdmissionStats {
    pub in_flight_dispatches: usize,
    pub reserved_vram_bytes: u64,
    pub max_in_flight_dispatches: usize,
    pub max_vram_bytes: u64,
    pub max_single_buffer_bytes: u64,
    pub max_workgroups_per_dim: u32,
    pub admitted_total: u64,
    pub rejected_oversized: u64,
    pub rejected_busy_or_timeout: u64,
}

struct GpuAdmissionInner {
    max_vram_bytes: u64,
    max_single_buffer_bytes: u64,
    max_in_flight_dispatches: usize,
    max_workgroups_per_dim: u32,
    queue_timeout: Duration,
    state: Mutex<(usize, u64)>, // (in_flight, reserved_vram)
    cv: Condvar,
    admitted_total: AtomicU64,
    rejected_oversized: AtomicU64,
    rejected_busy_or_timeout: AtomicU64,
}

/// Device VRAM & in-flight dispatch admission gate rejecting oversized dispatches cleanly
/// before triggering driver OOM or GPU watchdog resets (`LIN-1157`).
#[derive(Clone)]
pub struct GpuAdmissionController {
    inner: Arc<GpuAdmissionInner>,
}

/// RAII lease releasing reserved VRAM bytes and dispatch concurrency slot on drop (`LIN-1157`).
pub struct GpuDispatchLease {
    inner: Arc<GpuAdmissionInner>,
    vram_bytes: u64,
}

impl std::fmt::Debug for GpuDispatchLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GpuDispatchLease")
            .field("vram_bytes", &self.vram_bytes)
            .finish()
    }
}

impl GpuDispatchLease {
    pub fn reserved_vram_bytes(&self) -> u64 {
        self.vram_bytes
    }
}

impl Drop for GpuDispatchLease {
    fn drop(&mut self) {
        let mut g = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        g.0 = g.0.saturating_sub(1);
        g.1 = g.1.saturating_sub(self.vram_bytes);
        drop(g);
        self.inner.cv.notify_all();
    }
}

impl GpuAdmissionController {
    /// Construct an admission gate calibrated against physical `GpuCompute` adapter limits.
    pub fn for_device(
        gpu: &GpuCompute,
        vram_budget_bytes: u64,
        max_in_flight_dispatches: usize,
        queue_timeout: Duration,
    ) -> Self {
        let rep = gpu.adapter_report();
        let hw_single_buf = rep.max_buffer_size.min(rep.max_storage_buffer_binding_size);
        Self::with_limits(
            vram_budget_bytes,
            hw_single_buf,
            max_in_flight_dispatches,
            rep.max_compute_workgroups_per_dimension,
            queue_timeout,
        )
    }

    pub fn with_limits(
        max_vram_bytes: u64,
        max_single_buffer_bytes: u64,
        max_in_flight_dispatches: usize,
        max_workgroups_per_dim: u32,
        queue_timeout: Duration,
    ) -> Self {
        Self {
            inner: Arc::new(GpuAdmissionInner {
                max_vram_bytes,
                max_single_buffer_bytes,
                max_in_flight_dispatches,
                max_workgroups_per_dim,
                queue_timeout,
                state: Mutex::new((0, 0)),
                cv: Condvar::new(),
                admitted_total: AtomicU64::new(0),
                rejected_oversized: AtomicU64::new(0),
                rejected_busy_or_timeout: AtomicU64::new(0),
            }),
        }
    }

    fn check_static_caps(&self, vram_bytes: u64, workgroups: [u32; 3]) -> Result<(), Error> {
        if self.inner.max_in_flight_dispatches == 0
            || vram_bytes > self.inner.max_vram_bytes
            || vram_bytes > self.inner.max_single_buffer_bytes
            || workgroups
                .iter()
                .any(|&w| w > self.inner.max_workgroups_per_dim)
        {
            self.inner
                .rejected_oversized
                .fetch_add(1, Ordering::Relaxed);
            return Err(Error::resource_limit(format!(
                "GPU dispatch rejected before driver OOM: requested vram={vram_bytes} B (cap={} B, single_buf={} B), workgroups={workgroups:?} (max_wg={})",
                self.inner.max_vram_bytes,
                self.inner.max_single_buffer_bytes,
                self.inner.max_workgroups_per_dim
            )));
        }
        Ok(())
    }

    /// Non-blocking GPU dispatch admission check.
    pub fn try_admit(
        &self,
        vram_bytes: u64,
        workgroups: [u32; 3],
    ) -> Result<GpuDispatchLease, Error> {
        self.check_static_caps(vram_bytes, workgroups)?;
        let mut g = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let next_vram = g.1.checked_add(vram_bytes).unwrap_or(u64::MAX);
        if g.0 >= self.inner.max_in_flight_dispatches || next_vram > self.inner.max_vram_bytes {
            self.inner
                .rejected_busy_or_timeout
                .fetch_add(1, Ordering::Relaxed);
            return Err(Error::resource_limit(
                "GPU admission saturated: in-flight dispatches or VRAM budget currently full",
            ));
        }
        g.0 += 1;
        g.1 = next_vram;
        drop(g);
        self.inner.admitted_total.fetch_add(1, Ordering::Relaxed);
        Ok(GpuDispatchLease {
            inner: Arc::clone(&self.inner),
            vram_bytes,
        })
    }

    /// Queueing GPU dispatch admission check waiting up to `queue_timeout` for VRAM/slots to clear.
    pub fn admit(&self, vram_bytes: u64, workgroups: [u32; 3]) -> Result<GpuDispatchLease, Error> {
        self.check_static_caps(vram_bytes, workgroups)?;
        let deadline = Instant::now() + self.inner.queue_timeout;
        let mut g = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let next_vram = g.1.checked_add(vram_bytes).unwrap_or(u64::MAX);
            if g.0 < self.inner.max_in_flight_dispatches && next_vram <= self.inner.max_vram_bytes {
                g.0 += 1;
                g.1 = next_vram;
                drop(g);
                self.inner.admitted_total.fetch_add(1, Ordering::Relaxed);
                return Ok(GpuDispatchLease {
                    inner: Arc::clone(&self.inner),
                    vram_bytes,
                });
            }
            let now = Instant::now();
            if now >= deadline {
                self.inner
                    .rejected_busy_or_timeout
                    .fetch_add(1, Ordering::Relaxed);
                return Err(Error::deadline_exceeded(
                    "GPU admission queue timed out waiting for VRAM budget",
                ));
            }
            let (next_g, res) = self
                .inner
                .cv
                .wait_timeout(g, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            g = next_g;
            if res.timed_out() {
                let recheck = g.1.checked_add(vram_bytes).unwrap_or(u64::MAX);
                if g.0 < self.inner.max_in_flight_dispatches && recheck <= self.inner.max_vram_bytes
                {
                    continue;
                }
                self.inner
                    .rejected_busy_or_timeout
                    .fetch_add(1, Ordering::Relaxed);
                return Err(Error::deadline_exceeded(
                    "GPU admission queue timed out waiting for VRAM budget",
                ));
            }
        }
    }

    pub fn stats(&self) -> GpuAdmissionStats {
        let (in_flight_dispatches, reserved_vram_bytes) =
            *self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        GpuAdmissionStats {
            in_flight_dispatches,
            reserved_vram_bytes,
            max_in_flight_dispatches: self.inner.max_in_flight_dispatches,
            max_vram_bytes: self.inner.max_vram_bytes,
            max_single_buffer_bytes: self.inner.max_single_buffer_bytes,
            max_workgroups_per_dim: self.inner.max_workgroups_per_dim,
            admitted_total: self.inner.admitted_total.load(Ordering::Relaxed),
            rejected_oversized: self.inner.rejected_oversized.load(Ordering::Relaxed),
            rejected_busy_or_timeout: self.inner.rejected_busy_or_timeout.load(Ordering::Relaxed),
        }
    }
}

// ============================================================================
// LIN-1158: FairGpuQueue (Multi-Client Fair Dispatch Queue + Starvation Guard)
// ============================================================================

/// Scheduled GPU dispatch item popped from [`FairGpuQueue`] (`LIN-1158`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledGpuDispatch<T> {
    pub client_id: String,
    pub dispatch_id: u64,
    pub payload_bytes: u64,
    pub payload: T,
}

struct GpuClientSlot<T> {
    deficit_bytes: u64,
    wait_rounds: u32,
    queue: VecDeque<ScheduledGpuDispatch<T>>,
}

/// Multi-client fair GPU dispatch queue interleaving small low-latency dispatches ahead of
/// multi-megabyte batch dispatches with bounded aging starvation protection (`LIN-1158`).
pub struct FairGpuQueue<T> {
    fast_lane_max_bytes: u64,
    quantum_bytes: u64,
    max_starvation_bypasses: u32,
    clients: BTreeMap<String, GpuClientSlot<T>>,
    ring: VecDeque<String>,
    next_dispatch_id: u64,
}

impl<T> FairGpuQueue<T> {
    /// - `fast_lane_max_bytes`: dispatches `<=` this byte size qualify for low-latency interleaving.
    /// - `quantum_bytes`: DRR byte credit granted per scheduling round.
    /// - `max_starvation_bypasses`: maximum number of times a waiting large batch dispatch can be
    ///   overtaken by fast-lane dispatches before being force-promoted to guarantee zero starvation.
    pub fn new(fast_lane_max_bytes: u64, quantum_bytes: u64, max_starvation_bypasses: u32) -> Self {
        Self {
            fast_lane_max_bytes: fast_lane_max_bytes.max(1),
            quantum_bytes: quantum_bytes.max(1),
            max_starvation_bypasses: max_starvation_bypasses.max(1),
            clients: BTreeMap::new(),
            ring: VecDeque::new(),
            next_dispatch_id: 1,
        }
    }

    pub fn enqueue(&mut self, client_id: impl Into<String>, payload_bytes: u64, payload: T) -> u64 {
        let cid = client_id.into();
        let bytes = payload_bytes.max(1);
        let did = self.next_dispatch_id;
        self.next_dispatch_id += 1;
        let was_empty = {
            let slot = self
                .clients
                .entry(cid.clone())
                .or_insert_with(|| GpuClientSlot {
                    deficit_bytes: 0,
                    wait_rounds: 0,
                    queue: VecDeque::new(),
                });
            let empty = slot.queue.is_empty();
            slot.queue.push_back(ScheduledGpuDispatch {
                client_id: cid.clone(),
                dispatch_id: did,
                payload_bytes: bytes,
                payload,
            });
            empty
        };
        if was_empty {
            self.ring.push_back(cid);
        }
        did
    }

    pub fn len(&self) -> usize {
        self.clients.values().map(|c| c.queue.len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Pop the next GPU dispatch fairly:
    /// 1. Starvation guard: if any client's head has waited `>= max_starvation_bypasses` fast-lane
    ///    bypasses, dispatch it immediately!
    /// 2. Low-latency fast lane: if an active client in ring order has a small dispatch
    ///    (`payload_bytes <= fast_lane_max_bytes`), dispatch it ahead of multi-megabyte batches
    ///    while incrementing `wait_rounds` on bypassed heavy-batch clients!
    /// 3. Standard DRR round progression for multi-megabyte batch dispatches.
    pub fn pop_next(&mut self) -> Option<ScheduledGpuDispatch<T>> {
        if self.ring.is_empty() {
            return None;
        }

        // 1. Starvation protection check.
        let starved_pos = self.ring.iter().position(|cid| {
            self.clients.get(cid).is_some_and(|c| {
                !c.queue.is_empty() && c.wait_rounds >= self.max_starvation_bypasses
            })
        });
        if let Some(pos) = starved_pos {
            let cid = self.ring.remove(pos).unwrap();
            let slot = self.clients.get_mut(&cid).unwrap();
            let item = slot.queue.pop_front().unwrap();
            slot.deficit_bytes = slot.deficit_bytes.saturating_sub(item.payload_bytes);
            slot.wait_rounds = 0;
            if !slot.queue.is_empty() {
                self.ring.push_back(cid);
            }
            return Some(item);
        }

        // 2. Low-latency fast lane for small dispatches (`<= fast_lane_max_bytes`).
        let fast_pos = self.ring.iter().position(|cid| {
            self.clients.get(cid).is_some_and(|c| {
                c.queue
                    .front()
                    .is_some_and(|d| d.payload_bytes <= self.fast_lane_max_bytes)
            })
        });
        if let Some(pos) = fast_pos {
            // Age every bypassed client sitting ahead or holding a heavy batch.
            for (idx, other_cid) in self.ring.iter().enumerate() {
                if idx != pos
                    && let Some(other_slot) = self.clients.get_mut(other_cid)
                    && other_slot
                        .queue
                        .front()
                        .is_some_and(|d| d.payload_bytes > self.fast_lane_max_bytes)
                {
                    other_slot.wait_rounds += 1;
                }
            }
            let cid = self.ring.remove(pos).unwrap();
            let slot = self.clients.get_mut(&cid).unwrap();
            let item = slot.queue.pop_front().unwrap();
            slot.wait_rounds = 0;
            if !slot.queue.is_empty() {
                self.ring.push_back(cid);
            }
            return Some(item);
        }

        // 3. Deficit Round-Robin over heavy batch dispatches.
        loop {
            let cid = self.ring.pop_front()?;
            let Some(slot) = self.clients.get_mut(&cid) else {
                continue;
            };
            let Some(front_bytes) = slot.queue.front().map(|d| d.payload_bytes) else {
                slot.deficit_bytes = 0;
                slot.wait_rounds = 0;
                continue;
            };
            slot.deficit_bytes = slot.deficit_bytes.saturating_add(self.quantum_bytes);
            if slot.deficit_bytes >= front_bytes {
                let item = slot.queue.pop_front().unwrap();
                slot.deficit_bytes -= item.payload_bytes;
                slot.wait_rounds = 0;
                if !slot.queue.is_empty() {
                    self.ring.push_back(cid);
                } else {
                    slot.deficit_bytes = 0;
                }
                return Some(item);
            }
            self.ring.push_back(cid);
        }
    }
}

// ============================================================================
// Graph Engine 2.0 Wave 5: Device-Resident CSR Graph & WGSL Frontier BFS / PageRank
// ============================================================================

const RESIDENT_CSR_BFS_WGSL: &str = r#"
@group(0) @binding(0) var<storage, read> offsets: array<u32>;
@group(0) @binding(1) var<storage, read> targets: array<u32>;
@group(0) @binding(2) var<storage, read> frontier: array<u32>;
@group(0) @binding(3) var<storage, read> params: array<u32>; // [num_vertices]
@group(0) @binding(4) var<storage, read_write> visited: array<atomic<u32>>;
@group(0) @binding(5) var<storage, read_write> next_frontier: array<atomic<u32>>;
@group(0) @binding(6) var<storage, read_write> next_count: atomic<u32>;

@compute @workgroup_size(64)
fn main(
    @builtin(global_invocation_id) gid: vec3<u32>,
    @builtin(num_workgroups) num_wg: vec3<u32>,
) {
    let u = gid.y * (num_wg.x * 64u) + gid.x;
    let nv = params[0];
    if (u >= nv || frontier[u] == 0u) {
        return;
    }
    let start = offsets[u];
    let end = offsets[u + 1u];
    for (var idx = start; idx < end; idx = idx + 1u) {
        let v = targets[idx];
        let prev = atomicExchange(&visited[v], 1u);
        if (prev == 0u) {
            atomicStore(&next_frontier[v], 1u);
            atomicAdd(&next_count, 1u);
        }
    }
}
"#;

const RESIDENT_CSR_PAGERANK_WGSL: &str = r#"
@group(0) @binding(0) var<storage, read> rev_offsets: array<u32>;
@group(0) @binding(1) var<storage, read> rev_sources: array<u32>;
@group(0) @binding(2) var<storage, read> out_deg: array<u32>;
@group(0) @binding(3) var<storage, read> ranks_in: array<f32>;
@group(0) @binding(4) var<storage, read> params_u32: array<u32>; // [num_vertices]
@group(0) @binding(5) var<storage, read> params_f32: array<f32>; // [base_rank, damping]
@group(0) @binding(6) var<storage, read_write> ranks_out: array<f32>;

@compute @workgroup_size(64)
fn main(
    @builtin(global_invocation_id) gid: vec3<u32>,
    @builtin(num_workgroups) num_wg: vec3<u32>,
) {
    let v = gid.y * (num_wg.x * 64u) + gid.x;
    let nv = params_u32[0];
    if (v >= nv) {
        return;
    }
    let start = rev_offsets[v];
    let end = rev_offsets[v + 1u];
    var sum: f32 = 0.0;
    for (var idx = start; idx < end; idx = idx + 1u) {
        let u = rev_sources[idx];
        let deg = out_deg[u];
        if (deg > 0u) {
            sum = sum + (ranks_in[u] / f32(deg));
        }
    }
    ranks_out[v] = params_f32[0] + params_f32[1] * sum;
}
"#;

/// Epoch-keyed device-resident CSR+CSC buffers (`fwd_offsets`, `fwd_targets`, `rev_offsets`,
/// `rev_sources`, `out_deg`) uploaded once per graph generation and reused across repeated
/// WGSL frontier-BFS and SpMV PageRank dispatches.
pub struct GpuResidentCsr {
    gpu: Arc<GpuCompute>,
    epoch: u64,
    num_vertices: usize,
    edge_count: usize,
    out_deg_host: Vec<u32>,
    fwd_offsets_buf: wgpu::Buffer,
    fwd_targets_buf: wgpu::Buffer,
    rev_offsets_buf: wgpu::Buffer,
    rev_sources_buf: wgpu::Buffer,
    out_deg_buf: wgpu::Buffer,
    bfs_kernel: ComputeKernel,
    pr_kernel: ComputeKernel,
}

impl GpuResidentCsr {
    /// Upload a [`crate::store::graph_csr::CsrGraph`] relation slice to GPU storage buffers.
    pub fn upload_from_csr(
        gpu: Arc<GpuCompute>,
        csr: &crate::store::graph_csr::CsrGraph,
        rel: &str,
        epoch: u64,
    ) -> Result<Self, Error> {
        Self::upload_from_csr_directed(gpu, csr, rel, false, epoch)
    }

    /// Upload a [`crate::store::graph_csr::CsrGraph`] relation slice with optional reverse direction
    /// (`reverse = true` swaps CSR/CSC buffers for `RelReverse` backlinks).
    pub fn upload_from_csr_directed(
        gpu: Arc<GpuCompute>,
        csr: &crate::store::graph_csr::CsrGraph,
        rel: &str,
        reverse: bool,
        epoch: u64,
    ) -> Result<Self, Error> {
        let nv = csr.num_vertices();
        let (fwd_off, fwd_tgt, rev_off, rev_src, edge_count) = match csr.rel_by_name(rel) {
            Some(rc) if reverse => (
                rc.rev_offsets.to_vec(),
                rc.rev_sources.to_vec(),
                rc.fwd_offsets.to_vec(),
                rc.fwd_targets.to_vec(),
                rc.edge_count,
            ),
            Some(rc) => (
                rc.fwd_offsets.to_vec(),
                rc.fwd_targets.to_vec(),
                rc.rev_offsets.to_vec(),
                rc.rev_sources.to_vec(),
                rc.edge_count,
            ),
            None => (vec![0u32; nv + 1], Vec::new(), vec![0u32; nv + 1], Vec::new(), 0),
        };
        let mut out_deg = Vec::with_capacity(nv.max(1));
        for u in 0..nv {
            out_deg.push(fwd_off[u + 1] - fwd_off[u]);
        }
        let out_deg_host = out_deg.clone();
        if out_deg.is_empty() {
            out_deg.push(0);
        }
        fn nonempty_u32(v: &[u32]) -> &[u32] {
            if v.is_empty() { &[0u32] } else { v }
        }
        let fwd_offsets_buf = gpu.storage_buffer(bytemuck::cast_slice(nonempty_u32(&fwd_off)))?;
        let fwd_targets_buf = gpu.storage_buffer(bytemuck::cast_slice(nonempty_u32(&fwd_tgt)))?;
        let rev_offsets_buf = gpu.storage_buffer(bytemuck::cast_slice(nonempty_u32(&rev_off)))?;
        let rev_sources_buf = gpu.storage_buffer(bytemuck::cast_slice(nonempty_u32(&rev_src)))?;
        let out_deg_buf = gpu.storage_buffer(bytemuck::cast_slice(&out_deg))?;
        let bfs_kernel = gpu.compile_wgsl(RESIDENT_CSR_BFS_WGSL, "main")?;
        let pr_kernel = gpu.compile_wgsl(RESIDENT_CSR_PAGERANK_WGSL, "main")?;

        Ok(Self {
            gpu,
            epoch,
            num_vertices: nv,
            edge_count,
            out_deg_host,
            fwd_offsets_buf,
            fwd_targets_buf,
            rev_offsets_buf,
            rev_sources_buf,
            out_deg_buf,
            bfs_kernel,
            pr_kernel,
        })
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn num_vertices(&self) -> usize {
        self.num_vertices
    }

    pub fn edge_count(&self) -> usize {
        self.edge_count
    }

    /// Execute `max_depth` frontier-BFS steps on the device-resident CSR without re-uploading edges!
    pub fn frontier_bfs(&self, seed_vids: &[u32], max_depth: usize) -> Result<Vec<u32>, Error> {
        if self.num_vertices == 0 || seed_vids.is_empty() || max_depth == 0 {
            return Ok(Vec::new());
        }
        let nv = self.num_vertices;
        let mut frontier_host = vec![0u32; nv];
        let mut any_seed = false;
        for &s in seed_vids {
            if (s as usize) < nv {
                frontier_host[s as usize] = 1;
                any_seed = true;
            }
        }
        if !any_seed {
            return Ok(Vec::new());
        }
        let nv_u32 = u32::try_from(nv).map_err(|_| Error::resource_limit("CSR nv overflow"))?;
        let params_buf = self.gpu.storage_buffer(bytemuck::bytes_of(&nv_u32))?;
        // Leave `visited_buf` zeroed at step 0 so cycles returning to a seed (`s -> a -> s`)
        // mark `s` as reached while non-cyclic seeds remain excluded, matching CPU `hop`!
        let visited_buf = self.gpu.zeroed_storage_buffer((nv as u64) * 4)?;
        let mut cur_frontier = self.gpu.storage_buffer(bytemuck::cast_slice(&frontier_host))?;
        let layout = self.gpu.bind_group_layout(&self.bfs_kernel, 0)?;
        let wg = workgroups_2d_for_rows(nv);

        for _ in 0..max_depth {
            let next_frontier = self.gpu.zeroed_storage_buffer((nv as u64) * 4)?;
            let next_count = self.gpu.zeroed_storage_buffer(4)?;
            let group = self.gpu.checked(|device, _| {
                device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("resident csr bfs"),
                    layout: &layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: self.fwd_offsets_buf.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: self.fwd_targets_buf.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: cur_frontier.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 3,
                            resource: params_buf.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 4,
                            resource: visited_buf.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 5,
                            resource: next_frontier.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 6,
                            resource: next_count.as_entire_binding(),
                        },
                    ],
                })
            })?;
            self.gpu.dispatch(&self.bfs_kernel, &[&group], wg)?;
            let cnt_bytes = self.gpu.read_buffer(&next_count)?;
            let cnt = u32::from_le_bytes([cnt_bytes[0], cnt_bytes[1], cnt_bytes[2], cnt_bytes[3]]);
            cur_frontier = next_frontier;
            if cnt == 0 {
                break;
            }
        }

        let vis_bytes = self.gpu.read_buffer(&visited_buf)?;
        let vis_slice: &[u32] = &bytemuck::cast_slice(&vis_bytes)[..nv];
        let mut out = Vec::new();
        for (vid, &flag) in vis_slice.iter().enumerate() {
            if flag != 0 {
                out.push(vid as u32);
            }
        }
        Ok(out)
    }

    /// Execute `iters` pull-based SpMV PageRank iterations on the device-resident CSC buffers!
    pub fn pagerank_spmv(&self, damping: f32, iters: usize) -> Result<Vec<f32>, Error> {
        if self.num_vertices == 0 {
            return Ok(Vec::new());
        }
        let nv = self.num_vertices;
        let d = damping.clamp(0.0, 0.999);
        let inv_n = 1.0f32 / (nv as f32);
        let init_ranks = vec![inv_n; nv];
        if iters == 0 {
            return Ok(init_ranks);
        }
        let dangling_vids: Vec<usize> = self
            .out_deg_host
            .iter()
            .enumerate()
            .filter_map(|(u, &deg)| (deg == 0).then_some(u))
            .collect();
        let nv_u32 = u32::try_from(nv).map_err(|_| Error::resource_limit("CSR nv overflow"))?;
        let params_u32_buf = self.gpu.storage_buffer(bytemuck::bytes_of(&nv_u32))?;
        let base_teleport = (1.0f32 - d) * inv_n;
        let mut host_ranks = init_ranks;
        let mut ranks_a = self.gpu.storage_buffer(bytemuck::cast_slice(&host_ranks))?;
        let mut ranks_b = self.gpu.zeroed_storage_buffer((nv as u64) * 4)?;
        let layout = self.gpu.bind_group_layout(&self.pr_kernel, 0)?;
        let wg = workgroups_2d_for_rows(nv);

        for iter_idx in 0..iters {
            let mut dangling_sum = 0.0f32;
            for &u in &dangling_vids {
                dangling_sum += host_ranks[u];
            }
            let base_rank = base_teleport + d * dangling_sum * inv_n;
            let params_f32_arr = [base_rank, d];
            let params_f32_buf = self
                .gpu
                .storage_buffer(bytemuck::cast_slice(&params_f32_arr))?;
            let group = self.gpu.checked(|device, _| {
                device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("resident csr pagerank"),
                    layout: &layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: self.rev_offsets_buf.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: self.rev_sources_buf.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: self.out_deg_buf.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 3,
                            resource: ranks_a.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 4,
                            resource: params_u32_buf.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 5,
                            resource: params_f32_buf.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 6,
                            resource: ranks_b.as_entire_binding(),
                        },
                    ],
                })
            })?;
            self.gpu.dispatch(&self.pr_kernel, &[&group], wg)?;
            std::mem::swap(&mut ranks_a, &mut ranks_b);
            if !dangling_vids.is_empty() && iter_idx + 1 < iters {
                let raw = self.gpu.read_buffer(&ranks_a)?;
                host_ranks.copy_from_slice(&bytemuck::cast_slice(&raw)[..nv]);
            }
        }

        let raw = self.gpu.read_buffer(&ranks_a)?;
        Ok(bytemuck::cast_slice(&raw)[..nv].to_vec())
    }
}
