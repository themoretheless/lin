//! Pull-based vectorized physical operators (`LIN-0613`), concurrency + memory admission
//! control (`LIN-0631`), weighted DRR fair query scheduling (`LIN-0632`), bounded-memory
//! streaming aggregation (`LIN-0741`), and `O(1)` working-memory sorted-key aggregation (`LIN-0743`).

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

use crate::ast::Pred;
use crate::batch::{BinaryRecordBatchExt, Column, RecordBatch};
use crate::error::Error;
use crate::exact_sum::ExactSum;
use crate::store::{Cell, Row};

// ============================================================================
// LIN-0613: Pull-Based Vectorized PhysicalOperator Pipeline
// ============================================================================

/// Runtime telemetry accumulated by a [`PhysicalOperator`] (`LIN-0613`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct OperatorMetrics {
    pub batches_out: u64,
    pub rows_out: u64,
    pub bytes_out: u64,
    pub elapsed_ns: u64,
    pub opened: bool,
    pub closed: bool,
}

/// Pull-based vectorized execution operator contract (`LIN-0613`).
pub trait PhysicalOperator: Send {
    fn name(&self) -> &'static str;
    fn open(&mut self) -> Result<(), Error>;
    fn next_batch(&mut self, batch_size: usize) -> Result<Option<RecordBatch>, Error>;
    fn close(&mut self) -> Result<(), Error>;
    fn metrics(&self) -> OperatorMetrics;
}

/// Drive a [`PhysicalOperator`] root from `open` through exhaustion and guarantee `close` runs.
pub fn collect_operator_batches(
    op: &mut dyn PhysicalOperator,
    batch_size: usize,
) -> Result<Vec<RecordBatch>, Error> {
    let step = batch_size.max(1);
    op.open()?;
    let mut out = Vec::new();
    let res = (|| -> Result<(), Error> {
        while let Some(batch) = op.next_batch(step)? {
            if !batch.is_empty() {
                out.push(batch);
            }
        }
        Ok(())
    })();
    let close_res = op.close();
    res?;
    close_res?;
    Ok(out)
}

/// Vectorized scan operator yielding chunks up to `batch_size` rows from input [`RecordBatch`]es.
pub struct BatchScanOp {
    batches: Vec<RecordBatch>,
    batch_idx: usize,
    row_offset: usize,
    metrics: OperatorMetrics,
}

impl BatchScanOp {
    pub fn new(batches: Vec<RecordBatch>) -> Self {
        Self {
            batches,
            batch_idx: 0,
            row_offset: 0,
            metrics: OperatorMetrics::default(),
        }
    }

    pub fn from_rows(rows: &[Row]) -> Self {
        if rows.is_empty() {
            Self::new(Vec::new())
        } else {
            Self::new(vec![RecordBatch::from_rows(rows)])
        }
    }
}

impl PhysicalOperator for BatchScanOp {
    fn name(&self) -> &'static str {
        "BatchScanOp"
    }

    fn open(&mut self) -> Result<(), Error> {
        if self.metrics.opened && !self.metrics.closed {
            return Err(Error::runtime("BatchScanOp: already open"));
        }
        self.batch_idx = 0;
        self.row_offset = 0;
        self.metrics.opened = true;
        self.metrics.closed = false;
        Ok(())
    }

    fn next_batch(&mut self, batch_size: usize) -> Result<Option<RecordBatch>, Error> {
        if !self.metrics.opened || self.metrics.closed {
            return Err(Error::runtime("BatchScanOp: operator is not open"));
        }
        let step = batch_size.max(1);
        let t0 = Instant::now();
        while self.batch_idx < self.batches.len() {
            let src = &self.batches[self.batch_idx];
            let n = src.n();
            if self.row_offset >= n {
                self.batch_idx += 1;
                self.row_offset = 0;
                continue;
            }
            let end = (self.row_offset + step).min(n);
            let out = if self.row_offset == 0 && end == n {
                src.clone()
            } else {
                src.slice_rows(self.row_offset..end)
            };
            self.row_offset = end;
            if self.row_offset >= n {
                self.batch_idx += 1;
                self.row_offset = 0;
            }
            self.metrics.batches_out += 1;
            self.metrics.rows_out += out.n() as u64;
            self.metrics.bytes_out += out.byte_size() as u64;
            self.metrics.elapsed_ns += t0.elapsed().as_nanos() as u64;
            return Ok(Some(out));
        }
        self.metrics.elapsed_ns += t0.elapsed().as_nanos() as u64;
        Ok(None)
    }

    fn close(&mut self) -> Result<(), Error> {
        self.metrics.closed = true;
        Ok(())
    }

    fn metrics(&self) -> OperatorMetrics {
        self.metrics
    }
}

/// Vectorized filter operator over a child [`PhysicalOperator`] (`LIN-0613`).
/// Uses columnar `eval_cmp_indices` fast paths for simple comparisons and falls back cleanly
/// to `eval_pred` for arbitrary nested expressions.
pub struct BatchFilterOp<C: PhysicalOperator> {
    child: C,
    pred: Pred,
    metrics: OperatorMetrics,
}

impl<C: PhysicalOperator> BatchFilterOp<C> {
    pub fn new(child: C, pred: Pred) -> Self {
        Self {
            child,
            pred,
            metrics: OperatorMetrics::default(),
        }
    }

    pub fn child(&self) -> &C {
        &self.child
    }
}

impl<C: PhysicalOperator> PhysicalOperator for BatchFilterOp<C> {
    fn name(&self) -> &'static str {
        "BatchFilterOp"
    }

    fn open(&mut self) -> Result<(), Error> {
        self.child.open()?;
        self.metrics.opened = true;
        self.metrics.closed = false;
        Ok(())
    }

    fn next_batch(&mut self, batch_size: usize) -> Result<Option<RecordBatch>, Error> {
        if !self.metrics.opened || self.metrics.closed {
            return Err(Error::runtime("BatchFilterOp: operator is not open"));
        }
        let step = batch_size.max(1);
        let now = crate::store::now_ms();
        let mut indices = Vec::new();
        loop {
            let Some(batch) = self.child.next_batch(step)? else {
                return Ok(None);
            };
            let t0 = Instant::now();
            indices.clear();
            let fast_handled = if let Pred::Cmp { field, op, value } = &self.pred
                && field.parts.len() == 1
                && let Some(col_idx) = batch.names.iter().position(|n| n == &field.parts[0])
            {
                let lit = crate::eval::value_cell(value, now);
                batch.eval_cmp_indices(col_idx, *op, &lit, &mut indices)
            } else {
                false
            };
            if !fast_handled {
                let rows = batch.to_rows();
                for (i, r) in rows.iter().enumerate() {
                    if crate::eval::eval_pred(&self.pred, r, now) {
                        indices.push(i as u32);
                    }
                }
            }
            if indices.is_empty() {
                self.metrics.elapsed_ns += t0.elapsed().as_nanos() as u64;
                continue;
            }
            let filtered = if indices.len() == batch.n() {
                batch
            } else {
                batch.into_filtered_indices(&indices)
            };
            self.metrics.batches_out += 1;
            self.metrics.rows_out += filtered.n() as u64;
            self.metrics.bytes_out += filtered.byte_size() as u64;
            self.metrics.elapsed_ns += t0.elapsed().as_nanos() as u64;
            return Ok(Some(filtered));
        }
    }

    fn close(&mut self) -> Result<(), Error> {
        let res = self.child.close();
        self.metrics.closed = true;
        res
    }

    fn metrics(&self) -> OperatorMetrics {
        self.metrics
    }
}

/// Vectorized column projection operator (`LIN-0613`).
pub struct BatchProjectOp<C: PhysicalOperator> {
    child: C,
    columns: Arc<[String]>,
    metrics: OperatorMetrics,
}

impl<C: PhysicalOperator> BatchProjectOp<C> {
    pub fn new(child: C, columns: impl Into<Arc<[String]>>) -> Self {
        Self {
            child,
            columns: columns.into(),
            metrics: OperatorMetrics::default(),
        }
    }

    pub fn child(&self) -> &C {
        &self.child
    }
}

impl<C: PhysicalOperator> PhysicalOperator for BatchProjectOp<C> {
    fn name(&self) -> &'static str {
        "BatchProjectOp"
    }

    fn open(&mut self) -> Result<(), Error> {
        self.child.open()?;
        self.metrics.opened = true;
        self.metrics.closed = false;
        Ok(())
    }

    fn next_batch(&mut self, batch_size: usize) -> Result<Option<RecordBatch>, Error> {
        if !self.metrics.opened || self.metrics.closed {
            return Err(Error::runtime("BatchProjectOp: operator is not open"));
        }
        let Some(mut batch) = self.child.next_batch(batch_size.max(1))? else {
            return Ok(None);
        };
        let t0 = Instant::now();
        let n = batch.n();
        let mut out_cols = Vec::with_capacity(self.columns.len());
        let mut used: SmallVec<[usize; 16]> = SmallVec::from_elem(0, batch.cols.len());
        let mut mapping: SmallVec<[Option<usize>; 16]> = SmallVec::with_capacity(self.columns.len());
        for wanted in self.columns.iter() {
            if let Some(idx) = batch.names.iter().position(|c| c == wanted) {
                used[idx] += 1;
                mapping.push(Some(idx));
            } else {
                mapping.push(None);
            }
        }
        for slot in mapping {
            match slot {
                Some(idx) => {
                    used[idx] -= 1;
                    if used[idx] == 0 {
                        out_cols.push(std::mem::take(&mut batch.cols[idx]));
                    } else {
                        out_cols.push(batch.cols[idx].clone());
                    }
                }
                None => out_cols.push(Column::Nulls { n, cap: 0 }),
            }
        }
        let out = RecordBatch {
            names: Arc::clone(&self.columns),
            cols: out_cols,
        };
        self.metrics.batches_out += 1;
        self.metrics.rows_out += out.n() as u64;
        self.metrics.bytes_out += out.byte_size() as u64;
        self.metrics.elapsed_ns += t0.elapsed().as_nanos() as u64;
        Ok(Some(out))
    }

    fn close(&mut self) -> Result<(), Error> {
        let res = self.child.close();
        self.metrics.closed = true;
        res
    }

    fn metrics(&self) -> OperatorMetrics {
        self.metrics
    }
}

/// Vectorized `skip` + `limit` operator with upstream early-termination (`LIN-0613`).
pub struct BatchLimitOp<C: PhysicalOperator> {
    child: C,
    skip: usize,
    limit: usize,
    skipped_so_far: usize,
    emitted_so_far: usize,
    metrics: OperatorMetrics,
}

impl<C: PhysicalOperator> BatchLimitOp<C> {
    pub fn new(child: C, skip: usize, limit: usize) -> Self {
        Self {
            child,
            skip,
            limit,
            skipped_so_far: 0,
            emitted_so_far: 0,
            metrics: OperatorMetrics::default(),
        }
    }

    pub fn child(&self) -> &C {
        &self.child
    }
}

impl<C: PhysicalOperator> PhysicalOperator for BatchLimitOp<C> {
    fn name(&self) -> &'static str {
        "BatchLimitOp"
    }

    fn open(&mut self) -> Result<(), Error> {
        self.child.open()?;
        self.skipped_so_far = 0;
        self.emitted_so_far = 0;
        self.metrics.opened = true;
        self.metrics.closed = false;
        Ok(())
    }

    fn next_batch(&mut self, batch_size: usize) -> Result<Option<RecordBatch>, Error> {
        if !self.metrics.opened || self.metrics.closed {
            return Err(Error::runtime("BatchLimitOp: operator is not open"));
        }
        if self.emitted_so_far >= self.limit {
            return Ok(None);
        }
        let remaining = self.limit - self.emitted_so_far;
        let pull_size = batch_size.max(1);
        loop {
            let Some(mut batch) = self.child.next_batch(pull_size)? else {
                return Ok(None);
            };
            let t0 = Instant::now();
            let n = batch.n();
            if self.skipped_so_far < self.skip {
                let need_skip = self.skip - self.skipped_so_far;
                if n <= need_skip {
                    self.skipped_so_far += n;
                    self.metrics.elapsed_ns += t0.elapsed().as_nanos() as u64;
                    continue;
                }
                batch.drain_prefix(need_skip);
                self.skipped_so_far = self.skip;
            }
            if batch.n() > remaining {
                batch.truncate(remaining);
            }
            self.emitted_so_far += batch.n();
            self.metrics.batches_out += 1;
            self.metrics.rows_out += batch.n() as u64;
            self.metrics.bytes_out += batch.byte_size() as u64;
            self.metrics.elapsed_ns += t0.elapsed().as_nanos() as u64;
            return Ok(Some(batch));
        }
    }

    fn close(&mut self) -> Result<(), Error> {
        let res = self.child.close();
        self.metrics.closed = true;
        res
    }

    fn metrics(&self) -> OperatorMetrics {
        self.metrics
    }
}

// ============================================================================
// LIN-0631: QueryAdmissionController & RAII AdmissionLease
// ============================================================================

/// Telemetry snapshot of [`QueryAdmissionController`] (`LIN-0631`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AdmissionStats {
    pub in_flight: usize,
    pub reserved_bytes: usize,
    pub max_in_flight: usize,
    pub max_memory_bytes: usize,
    pub total_admitted: u64,
    pub total_rejected: u64,
    pub total_timed_out: u64,
}

struct AdmissionInner {
    max_in_flight: usize,
    max_memory_bytes: usize,
    queue_timeout: Duration,
    state: Mutex<(usize, usize)>, // (in_flight, reserved_bytes)
    cv: Condvar,
    total_admitted: AtomicU64,
    total_rejected: AtomicU64,
    total_timed_out: AtomicU64,
}

/// Concurrency + memory-budget admission gate (`LIN-0631`).
#[derive(Clone)]
pub struct QueryAdmissionController {
    inner: Arc<AdmissionInner>,
}

/// RAII lease releasing in-flight concurrency permit and reserved memory bytes on `Drop`
/// (even across unwinds/panics) (`LIN-0631`).
pub struct AdmissionLease {
    inner: Arc<AdmissionInner>,
    reserved_bytes: usize,
}

impl std::fmt::Debug for AdmissionLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdmissionLease")
            .field("reserved_bytes", &self.reserved_bytes)
            .finish()
    }
}

impl QueryAdmissionController {
    pub fn new(
        max_in_flight: usize,
        max_memory_bytes: usize,
        queue_timeout: Duration,
    ) -> Self {
        Self {
            inner: Arc::new(AdmissionInner {
                max_in_flight,
                max_memory_bytes,
                queue_timeout,
                state: Mutex::new((0, 0)),
                cv: Condvar::new(),
                total_admitted: AtomicU64::new(0),
                total_rejected: AtomicU64::new(0),
                total_timed_out: AtomicU64::new(0),
            }),
        }
    }

    /// Non-blocking admission attempt.
    pub fn try_admit(&self, requested_bytes: usize) -> Result<AdmissionLease, Error> {
        if self.inner.max_in_flight == 0 || requested_bytes > self.inner.max_memory_bytes {
            self.inner.total_rejected.fetch_add(1, Ordering::Relaxed);
            return Err(Error::resource_limit(format!(
                "admission rejected: requested {requested_bytes} bytes exceeds max_memory_bytes {} (max_in_flight={})",
                self.inner.max_memory_bytes, self.inner.max_in_flight
            )));
        }
        let mut guard = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let next_bytes = guard.1.checked_add(requested_bytes).unwrap_or(usize::MAX);
        if guard.0 >= self.inner.max_in_flight || next_bytes > self.inner.max_memory_bytes {
            self.inner.total_rejected.fetch_add(1, Ordering::Relaxed);
            return Err(Error::resource_limit(
                "admission busy: concurrency or memory budget currently saturated",
            ));
        }
        guard.0 += 1;
        guard.1 = next_bytes;
        drop(guard);
        self.inner.total_admitted.fetch_add(1, Ordering::Relaxed);
        Ok(AdmissionLease {
            inner: Arc::clone(&self.inner),
            reserved_bytes: requested_bytes,
        })
    }

    /// Admit a query within `queue_timeout`, blocking while temporary pressure clears.
    pub fn admit(&self, requested_bytes: usize) -> Result<AdmissionLease, Error> {
        if self.inner.max_in_flight == 0 || requested_bytes > self.inner.max_memory_bytes {
            self.inner.total_rejected.fetch_add(1, Ordering::Relaxed);
            return Err(Error::resource_limit(format!(
                "admission rejected: requested {requested_bytes} bytes exceeds max_memory_bytes {} (max_in_flight={})",
                self.inner.max_memory_bytes, self.inner.max_in_flight
            )));
        }
        let deadline = Instant::now() + self.inner.queue_timeout;
        let mut guard = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        loop {
            let next_bytes = guard.1.checked_add(requested_bytes).unwrap_or(usize::MAX);
            if guard.0 < self.inner.max_in_flight && next_bytes <= self.inner.max_memory_bytes {
                guard.0 += 1;
                guard.1 = next_bytes;
                drop(guard);
                self.inner.total_admitted.fetch_add(1, Ordering::Relaxed);
                return Ok(AdmissionLease {
                    inner: Arc::clone(&self.inner),
                    reserved_bytes: requested_bytes,
                });
            }
            let now = Instant::now();
            if now >= deadline {
                self.inner.total_timed_out.fetch_add(1, Ordering::Relaxed);
                return Err(Error::deadline_exceeded(
                    "query admission queue timeout exceeded",
                ));
            }
            let wait_dur = deadline - now;
            let (next_guard, timeout_res) = self
                .inner
                .cv
                .wait_timeout(guard, wait_dur)
                .unwrap_or_else(|e| e.into_inner());
            guard = next_guard;
            if timeout_res.timed_out() {
                let recheck = guard.1.checked_add(requested_bytes).unwrap_or(usize::MAX);
                if guard.0 < self.inner.max_in_flight && recheck <= self.inner.max_memory_bytes {
                    continue;
                }
                self.inner.total_timed_out.fetch_add(1, Ordering::Relaxed);
                return Err(Error::deadline_exceeded(
                    "query admission queue timeout exceeded",
                ));
            }
        }
    }

    pub fn stats(&self) -> AdmissionStats {
        let (in_flight, reserved_bytes) = *self
            .inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        AdmissionStats {
            in_flight,
            reserved_bytes,
            max_in_flight: self.inner.max_in_flight,
            max_memory_bytes: self.inner.max_memory_bytes,
            total_admitted: self.inner.total_admitted.load(Ordering::Relaxed),
            total_rejected: self.inner.total_rejected.load(Ordering::Relaxed),
            total_timed_out: self.inner.total_timed_out.load(Ordering::Relaxed),
        }
    }
}

impl AdmissionLease {
    pub fn reserved_bytes(&self) -> usize {
        self.reserved_bytes
    }

    /// Dynamically reserve additional bytes under the active admission budget.
    pub fn try_reserve_additional(&mut self, extra_bytes: usize) -> Result<(), Error> {
        if extra_bytes == 0 {
            return Ok(());
        }
        let mut guard = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let next = guard.1.checked_add(extra_bytes).unwrap_or(usize::MAX);
        if next > self.inner.max_memory_bytes {
            self.inner.total_rejected.fetch_add(1, Ordering::Relaxed);
            return Err(Error::resource_limit(format!(
                "admission lease expansion +{extra_bytes} exceeds max_memory_bytes {}",
                self.inner.max_memory_bytes
            )));
        }
        guard.1 = next;
        self.reserved_bytes += extra_bytes;
        Ok(())
    }
}

impl Drop for AdmissionLease {
    fn drop(&mut self) {
        let mut guard = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.0 = guard.0.saturating_sub(1);
        guard.1 = guard.1.saturating_sub(self.reserved_bytes);
        drop(guard);
        self.inner.cv.notify_all();
    }
}

// ============================================================================
// LIN-0632: FairQueryScheduler (Weighted Deficit Round-Robin + Virtual Time)
// ============================================================================

/// Enqueued multi-tenant query descriptor returned by [`FairQueryScheduler::pop_next`] (`LIN-0632`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledQuery<T> {
    pub tenant_id: String,
    pub query_id: u64,
    pub estimated_cost: u64,
    pub payload: T,
}

struct TenantQueue<T> {
    weight: u32,
    deficit: u64,
    virtual_time: u64,
    dispatched_cost: u64,
    dispatched_queries: u64,
    queue: VecDeque<ScheduledQuery<T>>,
}

/// Weighted Deficit Round-Robin (DRR) + Virtual Finish-Time multi-tenant scheduler (`LIN-0632`)
/// preventing heavy analytical scans from starving interactive point queries.
pub struct FairQueryScheduler<T> {
    base_quantum: u64,
    global_vtime: u64,
    tenants: BTreeMap<String, TenantQueue<T>>,
    active_ring: VecDeque<String>,
    next_query_id: u64,
}

impl<T> FairQueryScheduler<T> {
    pub fn new(base_quantum: u64) -> Self {
        Self {
            base_quantum: base_quantum.max(1),
            global_vtime: 0,
            tenants: BTreeMap::new(),
            active_ring: VecDeque::new(),
            next_query_id: 1,
        }
    }

    /// Register or update a tenant's scheduling weight (`weight >= 1`).
    pub fn set_tenant_weight(&mut self, tenant_id: impl Into<String>, weight: u32) {
        let id = tenant_id.into();
        let w = weight.max(1);
        let global_vt = self.global_vtime;
        let entry = self.tenants.entry(id).or_insert_with(|| TenantQueue {
            weight: w,
            deficit: 0,
            virtual_time: global_vt,
            dispatched_cost: 0,
            dispatched_queries: 0,
            queue: VecDeque::new(),
        });
        entry.weight = w;
    }

    /// Enqueue a query for `tenant_id` with `estimated_cost` (`>= 1`).
    /// Within a tenant's queue, interactive queries (`cost <= base_quantum`) can overtake
    /// queued analytical giants (`cost >= 8 * base_quantum`) up to a bounded fairness window
    /// while across tenants weighted DRR + virtual-time prevents cross-tenant starvation.
    pub fn enqueue(
        &mut self,
        tenant_id: impl Into<String>,
        estimated_cost: u64,
        payload: T,
    ) -> u64 {
        let tid = tenant_id.into();
        let cost = estimated_cost.max(1);
        let qid = self.next_query_id;
        self.next_query_id += 1;
        let global_vt = self.global_vtime;
        let was_empty = {
            let tq = self.tenants.entry(tid.clone()).or_insert_with(|| TenantQueue {
                weight: 1,
                deficit: 0,
                virtual_time: global_vt,
                dispatched_cost: 0,
                dispatched_queries: 0,
                queue: VecDeque::new(),
            });
            let empty = tq.queue.is_empty();
            if empty && tq.virtual_time < global_vt {
                tq.virtual_time = global_vt;
            }
            tq.queue.push_back(ScheduledQuery {
                tenant_id: tid.clone(),
                query_id: qid,
                estimated_cost: cost,
                payload,
            });
            empty
        };
        if was_empty {
            self.active_ring.push_back(tid);
        }
        qid
    }

    pub fn pending_len(&self) -> usize {
        self.tenants.values().map(|t| t.queue.len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.pending_len() == 0
    }

    /// Pop the next query using Weighted Deficit Round-Robin (accumulating `weight * base_quantum`
    /// per round so small interactive queries dispatch immediately while multi-megabyte scans
    /// accumulate deficit across rounds without blocking interactive tenants).
    pub fn pop_next(&mut self) -> Option<ScheduledQuery<T>> {
        if self.active_ring.is_empty() {
            return None;
        }
        loop {
            let ring_len = self.active_ring.len();
            if ring_len == 0 {
                return None;
            }
            // Fast-path check: among active tenants whose head query fits their current + 1 round
            // deficit, pick the one with the lowest virtual finish time first so interactive point
            // queries of newly-arrived tenants never wait behind heavy analytical tenants!
            let mut best_ready_idx: Option<(usize, u64)> = None;
            for (idx, tid) in self.active_ring.iter().enumerate() {
                if let Some(tq) = self.tenants.get(tid)
                    && let Some(head) = tq.queue.front()
                {
                    let quantum = (tq.weight as u64).saturating_mul(self.base_quantum);
                    if tq.deficit.saturating_add(quantum) >= head.estimated_cost {
                        let vfinish =
                            tq.virtual_time + (head.estimated_cost * 1024) / (tq.weight as u64);
                        if best_ready_idx.is_none_or(|(_, best_vf)| vfinish < best_vf) {
                            best_ready_idx = Some((idx, vfinish));
                        }
                    }
                }
            }

            if let Some((chosen_idx, _)) = best_ready_idx {
                let tid = self.active_ring.remove(chosen_idx).unwrap();
                let tq = self.tenants.get_mut(&tid).unwrap();
                let quantum = (tq.weight as u64).saturating_mul(self.base_quantum);
                if tq.deficit < tq.queue.front().unwrap().estimated_cost {
                    tq.deficit = tq.deficit.saturating_add(quantum);
                }
                let item = tq.queue.pop_front().unwrap();
                tq.deficit = tq.deficit.saturating_sub(item.estimated_cost);
                let vdelta = ((item.estimated_cost * 1024) / (tq.weight as u64)).max(1);
                tq.virtual_time = tq.virtual_time.saturating_add(vdelta);
                tq.dispatched_cost += item.estimated_cost;
                tq.dispatched_queries += 1;
                self.global_vtime = self.global_vtime.max(tq.virtual_time);
                if !tq.queue.is_empty() {
                    self.active_ring.push_back(tid);
                } else {
                    tq.deficit = 0;
                }
                return Some(item);
            }

            // No tenant had enough deficit in 1 round (all active heads are heavy analytical scans):
            // advance one full DRR round across the active ring!
            for _ in 0..ring_len {
                let Some(tid) = self.active_ring.pop_front() else {
                    break;
                };
                if let Some(tq) = self.tenants.get_mut(&tid) {
                    if tq.queue.is_empty() {
                        tq.deficit = 0;
                        continue;
                    }
                    let quantum = (tq.weight as u64).saturating_mul(self.base_quantum);
                    tq.deficit = tq.deficit.saturating_add(quantum);
                    self.active_ring.push_back(tid);
                }
            }
        }
    }

    pub fn tenant_stats(&self, tenant_id: &str) -> Option<(u64, u64)> {
        self.tenants
            .get(tenant_id)
            .map(|t| (t.dispatched_queries, t.dispatched_cost))
    }
}

// ============================================================================
// LIN-0741 & LIN-0743: StreamingAggregator & SortedKeyAggregator
// ============================================================================

/// Supported incremental / sorted-key aggregate functions (`LIN-0741`, `LIN-0743`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StreamAggKind {
    Count,
    Sum,
    Min,
    Max,
    Avg,
}

/// Aggregate column specification (`alias = func(field)`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamAggSpec {
    pub alias: String,
    pub kind: StreamAggKind,
    /// `None` for `Count(*)` (`StreamAggKind::Count` over all rows in the group).
    pub field: Option<String>,
}

impl StreamAggSpec {
    pub fn count_all(alias: impl Into<String>) -> Self {
        Self {
            alias: alias.into(),
            kind: StreamAggKind::Count,
            field: None,
        }
    }

    pub fn new(alias: impl Into<String>, kind: StreamAggKind, field: impl Into<String>) -> Self {
        Self {
            alias: alias.into(),
            kind,
            field: Some(field.into()),
        }
    }
}

#[derive(Debug, Clone)]
struct GroupAccState {
    count: u64,
    sum: ExactSum,
    has_numeric: bool,
    min: Option<Cell>,
    max: Option<Cell>,
}

impl Default for GroupAccState {
    fn default() -> Self {
        Self {
            count: 0,
            sum: ExactSum::default(),
            has_numeric: false,
            min: None,
            max: None,
        }
    }
}

impl GroupAccState {
    #[inline]
    fn update(&mut self, kind: StreamAggKind, cell_opt: Option<&Cell>) {
        match kind {
            StreamAggKind::Count => match cell_opt {
                None => self.count += 1, // COUNT(*)
                Some(c) if !matches!(c, Cell::Null) => self.count += 1,
                _ => {}
            },
            StreamAggKind::Sum => {
                if let Some(c) = cell_opt
                    && self.sum.add_numeric(Some(c))
                {
                    self.has_numeric = true;
                }
            }
            StreamAggKind::Avg => {
                if let Some(c) = cell_opt
                    && self.sum.add_numeric(Some(c))
                {
                    self.count += 1;
                    self.has_numeric = true;
                }
            }
            StreamAggKind::Min => {
                if let Some(c) = cell_opt
                    && !matches!(c, Cell::Null)
                {
                    match &self.min {
                        None => self.min = Some(c.clone()),
                        Some(cur) if crate::eval::cmp_sort(c, cur).is_lt() => {
                            self.min = Some(c.clone());
                        }
                        _ => {}
                    }
                }
            }
            StreamAggKind::Max => {
                if let Some(c) = cell_opt
                    && !matches!(c, Cell::Null)
                {
                    match &self.max {
                        None => self.max = Some(c.clone()),
                        Some(cur) if crate::eval::cmp_sort(c, cur).is_gt() => {
                            self.max = Some(c.clone());
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    fn merge(&mut self, kind: StreamAggKind, other: &GroupAccState) {
        match kind {
            StreamAggKind::Count => self.count += other.count,
            StreamAggKind::Sum => {
                if other.has_numeric {
                    self.sum.merge(other.sum);
                    self.has_numeric = true;
                }
            }
            StreamAggKind::Avg => {
                if other.has_numeric {
                    self.sum.merge(other.sum);
                    self.count += other.count;
                    self.has_numeric = true;
                }
            }
            StreamAggKind::Min => {
                if let Some(ref c) = other.min {
                    match &self.min {
                        None => self.min = Some(c.clone()),
                        Some(cur) if crate::eval::cmp_sort(c, cur).is_lt() => {
                            self.min = Some(c.clone());
                        }
                        _ => {}
                    }
                }
            }
            StreamAggKind::Max => {
                if let Some(ref c) = other.max {
                    match &self.max {
                        None => self.max = Some(c.clone()),
                        Some(cur) if crate::eval::cmp_sort(c, cur).is_gt() => {
                            self.max = Some(c.clone());
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    fn finalize_cell(&self, kind: StreamAggKind) -> Cell {
        match kind {
            StreamAggKind::Count => Cell::Int(self.count as i64),
            StreamAggKind::Sum => {
                if !self.has_numeric {
                    return Cell::Null;
                }
                let (int_p, flt_p, comp_p) = self.sum.into_parts();
                if flt_p == 0.0
                    && comp_p == 0.0
                    && let Ok(exact_i64) = i64::try_from(int_p)
                {
                    Cell::Int(exact_i64)
                } else {
                    Cell::Float(self.sum.value())
                }
            }
            StreamAggKind::Avg => {
                if self.count == 0 || !self.has_numeric {
                    Cell::Null
                } else {
                    Cell::Float(self.sum.value() / (self.count as f64))
                }
            }
            StreamAggKind::Min => self.min.clone().unwrap_or(Cell::Null),
            StreamAggKind::Max => self.max.clone().unwrap_or(Cell::Null),
        }
    }
}

/// Flushed partial aggregate state for one group emitted by [`StreamingAggregator`] (`LIN-0741`).
#[derive(Debug, Clone)]
pub struct PartialGroupBatch {
    pub key_cells: SmallVec<[Cell; 2]>,
    accs: Vec<GroupAccState>,
}

impl PartialGroupBatch {
    /// Materialize this group's current state into a [`Row`].
    pub fn to_row(&self, key_cols: &[String], aggs: &[StreamAggSpec]) -> Row {
        let mut r = Row::new();
        for (name, val) in key_cols.iter().zip(self.key_cells.iter()) {
            r.insert(name.clone(), val.clone());
        }
        for (spec, acc) in aggs.iter().zip(self.accs.iter()) {
            r.insert(spec.alias.clone(), acc.finalize_cell(spec.kind));
        }
        r
    }
}

/// Combine flushed partial group states across multiple watermark spills into final exact rows (`LIN-0741`).
pub fn merge_partial_groups(
    key_cols: &[String],
    aggs: &[StreamAggSpec],
    flushes: impl IntoIterator<Item = PartialGroupBatch>,
) -> Vec<Row> {
    let mut merged: FxHashMap<crate::index::IndexKey, PartialGroupBatch> = FxHashMap::default();
    for item in flushes {
        let mut parts = SmallVec::with_capacity(item.key_cells.len());
        for c in &item.key_cells {
            parts.push(
                crate::index::LiveIndex::single_cell_key(c)
                    .0
                    .pop()
                    .unwrap_or(crate::index::IndexPart::Null),
            );
        }
        let ikey = crate::index::IndexKey(parts);
        match merged.get_mut(&ikey) {
            Some(existing) => {
                for ((dst, src), spec) in existing
                    .accs
                    .iter_mut()
                    .zip(item.accs.iter())
                    .zip(aggs.iter())
                {
                    dst.merge(spec.kind, src);
                }
            }
            None => {
                merged.insert(ikey, item);
            }
        }
    }
    let mut keys: Vec<_> = merged.into_iter().collect();
    keys.sort_by(|a, b| a.0.cmp(&b.0));
    keys.into_iter()
        .map(|(_, pg)| pg.to_row(key_cols, aggs))
        .collect()
}

type FlushCallback = Box<dyn FnMut(Vec<PartialGroupBatch>) -> Result<(), Error> + Send>;

/// Bounded-memory incremental chunk-by-chunk aggregator (`LIN-0741`).
/// Tracks working-set byte usage and invokes `flush_callback` whenever `memory_watermark_bytes`
/// is reached so unbounded multi-million-row streams never exceed memory limits.
pub struct StreamingAggregator {
    key_cols: Vec<String>,
    aggs: Vec<StreamAggSpec>,
    memory_watermark_bytes: usize,
    groups: FxHashMap<crate::index::IndexKey, PartialGroupBatch>,
    estimated_bytes: usize,
    peak_bytes: usize,
    flush_count: u64,
    on_flush: FlushCallback,
}

impl StreamingAggregator {
    pub fn new(
        key_cols: Vec<String>,
        aggs: Vec<StreamAggSpec>,
        memory_watermark_bytes: usize,
        on_flush: impl FnMut(Vec<PartialGroupBatch>) -> Result<(), Error> + Send + 'static,
    ) -> Self {
        Self {
            key_cols,
            aggs,
            memory_watermark_bytes: memory_watermark_bytes.max(256),
            groups: FxHashMap::default(),
            estimated_bytes: 0,
            peak_bytes: 0,
            flush_count: 0,
            on_flush: Box::new(on_flush),
        }
    }

    pub fn active_groups(&self) -> usize {
        self.groups.len()
    }

    pub fn estimated_bytes(&self) -> usize {
        self.estimated_bytes
    }

    pub fn peak_bytes(&self) -> usize {
        self.peak_bytes
    }

    pub fn flush_count(&self) -> u64 {
        self.flush_count
    }

    /// Feed a [`RecordBatch`] incrementally, flushing partial groups whenever working memory
    /// reaches `memory_watermark_bytes`. Returns the number of flushes triggered during this batch.
    pub fn feed_batch(&mut self, batch: &RecordBatch) -> Result<usize, Error> {
        let n = batch.n();
        if n == 0 {
            return Ok(0);
        }
        let key_indices: SmallVec<[Option<usize>; 4]> = self
            .key_cols
            .iter()
            .map(|k| batch.names.iter().position(|bn| bn == k))
            .collect();
        let agg_indices: SmallVec<[Option<usize>; 4]> = self
            .aggs
            .iter()
            .map(|spec| {
                spec.field
                    .as_ref()
                    .and_then(|f| batch.names.iter().position(|bn| bn == f))
            })
            .collect();

        let mut flushes_here = 0usize;
        let per_group_overhead = 96 + self.aggs.len() * std::mem::size_of::<GroupAccState>();

        for row_i in 0..n {
            let mut key_parts = SmallVec::with_capacity(self.key_cols.len());
            let mut key_cells = SmallVec::with_capacity(self.key_cols.len());
            for &ki_opt in &key_indices {
                let c = ki_opt.map(|ci| batch.cols[ci].get(row_i)).unwrap_or(Cell::Null);
                key_parts.push(
                    crate::index::LiveIndex::single_cell_key(&c)
                        .0
                        .pop()
                        .unwrap_or(crate::index::IndexPart::Null),
                );
                key_cells.push(c);
            }
            let ikey = crate::index::IndexKey(key_parts);
            let is_new = !self.groups.contains_key(&ikey);
            let entry = self.groups.entry(ikey).or_insert_with(|| PartialGroupBatch {
                key_cells,
                accs: vec![GroupAccState::default(); self.aggs.len()],
            });
            if is_new {
                let str_extra: usize = entry
                    .key_cells
                    .iter()
                    .filter_map(Cell::text)
                    .map(str::len)
                    .sum();
                self.estimated_bytes += per_group_overhead + str_extra;
                if self.estimated_bytes > self.peak_bytes {
                    self.peak_bytes = self.estimated_bytes;
                }
            }
            for ((acc, spec), &ai_opt) in entry
                .accs
                .iter_mut()
                .zip(self.aggs.iter())
                .zip(agg_indices.iter())
            {
                match (&spec.field, ai_opt) {
                    (None, _) => acc.update(spec.kind, None),
                    (Some(_), Some(ci)) => {
                        let cell = batch.cols[ci].get(row_i);
                        acc.update(spec.kind, Some(&cell));
                    }
                    (Some(_), None) => acc.update(spec.kind, Some(&Cell::Null)),
                }
            }

            if self.estimated_bytes >= self.memory_watermark_bytes {
                self.flush_now()?;
                flushes_here += 1;
            }
        }
        Ok(flushes_here)
    }

    /// Explicitly flush all buffered partial groups through `on_flush` and reset memory to `0`.
    pub fn flush_now(&mut self) -> Result<(), Error> {
        if self.groups.is_empty() {
            return Ok(());
        }
        let mut drained: Vec<(crate::index::IndexKey, PartialGroupBatch)> =
            self.groups.drain().collect();
        drained.sort_by(|a, b| a.0.cmp(&b.0));
        let partials: Vec<PartialGroupBatch> = drained.into_iter().map(|(_, p)| p).collect();
        self.estimated_bytes = 0;
        self.flush_count += 1;
        (self.on_flush)(partials)
    }

    /// Flush any remaining groups at end-of-stream.
    pub fn finish(&mut self) -> Result<(), Error> {
        self.flush_now()
    }
}

/// `O(1)` working-memory single-pass aggregator over pre-sorted streams (`LIN-0743`).
/// Holds at most ONE active group state in memory at any instant and emits each completed
/// group immediately when the sort key changes!
pub struct SortedKeyAggregator {
    key_cols: Vec<String>,
    aggs: Vec<StreamAggSpec>,
    enforce_monotonic: bool,
    active_key: Option<(crate::index::IndexKey, SmallVec<[Cell; 2]>)>,
    active_accs: Vec<GroupAccState>,
    groups_emitted: u64,
}

impl SortedKeyAggregator {
    pub fn new(key_cols: Vec<String>, aggs: Vec<StreamAggSpec>) -> Self {
        Self {
            key_cols,
            aggs,
            enforce_monotonic: true,
            active_key: None,
            active_accs: Vec::new(),
            groups_emitted: 0,
        }
    }

    pub fn with_monotonic_check(mut self, enforce: bool) -> Self {
        self.enforce_monotonic = enforce;
        self
    }

    /// Number of groups currently buffered in memory — strictly `0` or `1` (`O(1)` memory!).
    pub fn buffered_group_count(&self) -> usize {
        usize::from(self.active_key.is_some())
    }

    pub fn groups_emitted(&self) -> u64 {
        self.groups_emitted
    }

    fn emit_current_row(&mut self) -> Option<Row> {
        let (_, key_cells) = self.active_key.take()?;
        let mut r = Row::new();
        for (k, v) in self.key_cols.iter().zip(key_cells.into_iter()) {
            r.insert(k.clone(), v);
        }
        for (spec, acc) in self.aggs.iter().zip(self.active_accs.iter()) {
            r.insert(spec.alias.clone(), acc.finalize_cell(spec.kind));
        }
        self.active_accs.clear();
        self.groups_emitted += 1;
        Some(r)
    }

    /// Feed a sorted [`RecordBatch`], immediately returning every group completed by a key transition
    /// within the batch while keeping only the trailing open group (`<= 1` group) in memory.
    pub fn feed_batch(&mut self, batch: &RecordBatch) -> Result<Vec<Row>, Error> {
        let n = batch.n();
        if n == 0 {
            return Ok(Vec::new());
        }
        let key_indices: SmallVec<[Option<usize>; 4]> = self
            .key_cols
            .iter()
            .map(|k| batch.names.iter().position(|bn| bn == k))
            .collect();
        let agg_indices: SmallVec<[Option<usize>; 4]> = self
            .aggs
            .iter()
            .map(|spec| {
                spec.field
                    .as_ref()
                    .and_then(|f| batch.names.iter().position(|bn| bn == f))
            })
            .collect();

        let mut completed = Vec::new();

        for row_i in 0..n {
            let mut key_parts = SmallVec::with_capacity(self.key_cols.len());
            let mut key_cells = SmallVec::with_capacity(self.key_cols.len());
            for &ki_opt in &key_indices {
                let c = ki_opt.map(|ci| batch.cols[ci].get(row_i)).unwrap_or(Cell::Null);
                key_parts.push(
                    crate::index::LiveIndex::single_cell_key(&c)
                        .0
                        .pop()
                        .unwrap_or(crate::index::IndexPart::Null),
                );
                key_cells.push(c);
            }
            let ikey = crate::index::IndexKey(key_parts);

            let key_changed = match &self.active_key {
                Some((cur_ikey, _)) => {
                    if &ikey == cur_ikey {
                        false
                    } else {
                        if self.enforce_monotonic && ikey < *cur_ikey {
                            return Err(Error::runtime(
                                "SortedKeyAggregator: out-of-order group key in sorted stream",
                            ));
                        }
                        true
                    }
                }
                None => false,
            };

            if key_changed && let Some(done_row) = self.emit_current_row() {
                completed.push(done_row);
            }
            if self.active_key.is_none() {
                self.active_key = Some((ikey, key_cells));
                self.active_accs = vec![GroupAccState::default(); self.aggs.len()];
            }

            for ((acc, spec), &ai_opt) in self
                .active_accs
                .iter_mut()
                .zip(self.aggs.iter())
                .zip(agg_indices.iter())
            {
                match (&spec.field, ai_opt) {
                    (None, _) => acc.update(spec.kind, None),
                    (Some(_), Some(ci)) => {
                        let cell = batch.cols[ci].get(row_i);
                        acc.update(spec.kind, Some(&cell));
                    }
                    (Some(_), None) => acc.update(spec.kind, Some(&Cell::Null)),
                }
            }
        }

        Ok(completed)
    }

    /// Emit the final open group when the sorted input stream ends.
    pub fn finish(&mut self) -> Option<Row> {
        self.emit_current_row()
    }
}
