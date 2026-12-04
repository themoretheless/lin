//! Experimental native GPU compute. Scores use f32, unlike the CPU f64 accumulator.
use crate::Error;
#[path = "gpu_regex.rs"]
mod regex_compute;
use wgpu::util::DeviceExt;

/// Deterministic fault-injection modes for GPU buffer `map_async` readback qualification (`D29`: `LIN-1133`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum GpuReadbackFaultMode {
    #[default]
    None,
    /// Inject a deterministic `BufferAsyncError` failure during `map_async` readback.
    FailMapAsync,
    /// Inject a missing readback callback condition after initiating `map_async`.
    FailCallbackMissing,
}

impl GpuReadbackFaultMode {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::FailMapAsync,
            2 => Self::FailCallbackMissing,
            _ => Self::None,
        }
    }

    fn as_u8(self) -> u8 {
        match self {
            Self::None => 0,
            Self::FailMapAsync => 1,
            Self::FailCallbackMissing => 2,
        }
    }
}

/// Cooperative cancellation token for in-flight or mapped GPU readbacks (`D29`: `LIN-1134`).
#[derive(Clone, Debug, Default)]
pub struct GpuCancelToken {
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    cancel_after_map: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl GpuCancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    /// Signal immediate cooperative cancellation.
    pub fn cancel(&self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Arm deterministic cancellation right after `map_async` completes (while buffer is mapped)
    /// to verify [`GpuReadbackGuard`] unmaps cleanly before returning `ErrorCode::Canceled` (`LIN-1134`).
    pub fn arm_cancel_while_mapped(&self) {
        self.cancel_after_map
            .store(true, std::sync::atomic::Ordering::Release);
    }

    #[inline]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::Acquire)
    }

    #[inline]
    fn check_post_map_cancel(&self) -> bool {
        if self
            .cancel_after_map
            .swap(false, std::sync::atomic::Ordering::AcqRel)
        {
            self.cancel();
            return true;
        }
        self.is_cancelled()
    }
}

/// RAII guard guaranteeing `wgpu::Buffer::unmap()` runs deterministically if a readback fails
/// to map (`LIN-1133`), panics, or is cancelled while pending/mapped (`LIN-1134`).
pub struct GpuReadbackGuard<'a> {
    buffer: &'a wgpu::Buffer,
    needs_unmap: bool,
}

impl<'a> GpuReadbackGuard<'a> {
    #[inline]
    pub fn new(buffer: &'a wgpu::Buffer) -> Self {
        Self {
            buffer,
            needs_unmap: false,
        }
    }

    #[inline]
    pub fn mark_map_started(&mut self) {
        self.needs_unmap = true;
    }

    #[inline]
    pub fn is_active(&self) -> bool {
        self.needs_unmap
    }

    #[inline]
    pub fn unmap_now(&mut self) {
        if self.needs_unmap {
            self.buffer.unmap();
            self.needs_unmap = false;
        }
    }
}

impl Drop for GpuReadbackGuard<'_> {
    fn drop(&mut self) {
        if self.needs_unmap {
            self.buffer.unmap();
            self.needs_unmap = false;
        }
    }
}

/// Reusable hardware compute backend, shared with `Arc` across readers.
/// The opaque backend keeps GPU driver types out of async caller trait resolution.
pub struct GpuCompute {
    inner: Box<dyn ComputeBackend>,
    comparison_dispatches: std::sync::atomic::AtomicU64,
    text_dispatches: std::sync::atomic::AtomicU64,
    count_dispatches: std::sync::atomic::AtomicU64,
    sum_dispatches: std::sync::atomic::AtomicU64,
    graph_dispatches: std::sync::atomic::AtomicU64,
    weight_dispatches: std::sync::atomic::AtomicU64,
    rrf_dispatches: std::sync::atomic::AtomicU64,
    regex_dispatches: std::sync::atomic::AtomicU64,
    join_dispatches: std::sync::atomic::AtomicU64,
    sort_dispatches: std::sync::atomic::AtomicU64,
    bytes_uploaded: std::sync::atomic::AtomicU64,
    bytes_readback: std::sync::atomic::AtomicU64,
    readback_fault_mode: std::sync::atomic::AtomicU8,
}
trait ComputeBackend: Send + Sync {
    fn device(&self) -> &wgpu::Device;
    fn queue(&self) -> &wgpu::Queue;
    fn validation_lock(&self) -> &std::sync::Mutex<()>;
    fn adapter_info(&self) -> &wgpu::AdapterInfo;
    fn cosine_batch(
        &self,
        query: &[f32],
        vectors: &[&[f32]],
        fault_mode: GpuReadbackFaultMode,
        cancel: Option<&GpuCancelToken>,
    ) -> Result<Vec<f32>, Error>;
    fn pool(&self) -> &std::sync::Mutex<GpuBufferPool>;
    fn kernels(&self) -> &std::sync::Mutex<BuiltinKernels>;
}
impl ComputeBackend for WgpuCompute {
    fn device(&self) -> &wgpu::Device {
        &self.device
    }
    fn queue(&self) -> &wgpu::Queue {
        &self.queue
    }
    fn validation_lock(&self) -> &std::sync::Mutex<()> {
        &self.validation_lock
    }
    fn adapter_info(&self) -> &wgpu::AdapterInfo {
        &self.adapter
    }
    fn cosine_batch(
        &self,
        query: &[f32],
        vectors: &[&[f32]],
        fault_mode: GpuReadbackFaultMode,
        cancel: Option<&GpuCancelToken>,
    ) -> Result<Vec<f32>, Error> {
        WgpuCompute::cosine_batch(self, query, vectors, fault_mode, cancel)
    }
    fn pool(&self) -> &std::sync::Mutex<GpuBufferPool> {
        &self.pool
    }
    fn kernels(&self) -> &std::sync::Mutex<BuiltinKernels> {
        &self.kernels
    }
}
/// Backend selection and capabilities requested at device creation.
#[derive(Clone, Debug)]
pub struct GpuOptions {
    pub backends: wgpu::Backends,
    pub power_preference: wgpu::PowerPreference,
    pub features: wgpu::Features,
    pub limits: wgpu::Limits,
}
impl Default for GpuOptions {
    fn default() -> Self {
        Self {
            backends: wgpu::Backends::all(),
            power_preference: wgpu::PowerPreference::HighPerformance,
            features: wgpu::Features::empty(),
            limits: wgpu::Limits::default(),
        }
    }
}
impl GpuCompute {
    pub fn new() -> Result<Self, Error> {
        Ok(Self {
            inner: Box::new(WgpuCompute::new(GpuOptions::default())?),
            comparison_dispatches: Default::default(),
            text_dispatches: Default::default(),
            count_dispatches: Default::default(),
            sum_dispatches: Default::default(),
            graph_dispatches: Default::default(),
            weight_dispatches: Default::default(),
            rrf_dispatches: Default::default(),
            regex_dispatches: Default::default(),
            join_dispatches: Default::default(),
            sort_dispatches: Default::default(),
            bytes_uploaded: Default::default(),
            bytes_readback: Default::default(),
            readback_fault_mode: std::sync::atomic::AtomicU8::new(0),
        })
    }
    /// Request optional shader features and device limits explicitly.
    pub fn with_options(options: GpuOptions) -> Result<Self, Error> {
        Ok(Self {
            inner: Box::new(WgpuCompute::new(options)?),
            comparison_dispatches: Default::default(),
            text_dispatches: Default::default(),
            count_dispatches: Default::default(),
            sum_dispatches: Default::default(),
            graph_dispatches: Default::default(),
            weight_dispatches: Default::default(),
            rrf_dispatches: Default::default(),
            regex_dispatches: Default::default(),
            join_dispatches: Default::default(),
            sort_dispatches: Default::default(),
            bytes_uploaded: Default::default(),
            bytes_readback: Default::default(),
            readback_fault_mode: std::sync::atomic::AtomicU8::new(0),
        })
    }
    /// Configure deterministic readback fault injection (`D29`: `LIN-1133`).
    pub fn set_readback_fault_mode(&self, mode: GpuReadbackFaultMode) {
        self.readback_fault_mode
            .store(mode.as_u8(), std::sync::atomic::Ordering::Release);
    }
    /// Read current readback fault-injection mode (`LIN-1133`).
    pub fn readback_fault_mode(&self) -> GpuReadbackFaultMode {
        GpuReadbackFaultMode::from_u8(
            self.readback_fault_mode
                .load(std::sync::atomic::Ordering::Acquire),
        )
    }
    pub fn adapter_info(&self) -> &wgpu::AdapterInfo {
        self.inner.adapter_info()
    }
    /// Generate a structured capability and hardware architecture report.
    pub fn adapter_report(&self) -> GpuAdapterReport {
        let info = self.adapter_info();
        let limits = self.device().limits();
        let is_uma = matches!(info.device_type, wgpu::DeviceType::IntegratedGpu);
        GpuAdapterReport {
            name: info.name.clone(),
            backend: format!("{:?}", info.backend),
            device_type: format!("{:?}", info.device_type),
            driver: info.driver.clone(),
            driver_info: info.driver_info.clone(),
            is_uma,
            max_buffer_size: limits.max_buffer_size,
            max_storage_buffer_binding_size: limits.max_storage_buffer_binding_size as u64,
            max_compute_workgroups_per_dimension: limits.max_compute_workgroups_per_dimension,
            max_compute_invocations_per_workgroup: limits.max_compute_invocations_per_workgroup,
        }
    }
    /// Cumulative bytes transferred from CPU to GPU buffers.
    pub fn bytes_uploaded(&self) -> u64 {
        self.bytes_uploaded
            .load(std::sync::atomic::Ordering::Relaxed)
    }
    /// Cumulative bytes read back from GPU buffers to CPU memory.
    pub fn bytes_readback(&self) -> u64 {
        self.bytes_readback
            .load(std::sync::atomic::Ordering::Relaxed)
    }
    /// f32 cosine scores, in input order; variable lengths use the shared prefix.
    pub fn cosine_batch(&self, query: &[f32], vectors: &[&[f32]]) -> Result<Vec<f32>, Error> {
        self.inner
            .cosine_batch(query, vectors, self.readback_fault_mode(), None)
    }
    /// Cooperative cancellable variant of [`Self::cosine_batch`] (`LIN-1134`).
    pub fn cosine_batch_cancellable(
        &self,
        query: &[f32],
        vectors: &[&[f32]],
        cancel: Option<&GpuCancelToken>,
    ) -> Result<Vec<f32>, Error> {
        self.inner
            .cosine_batch(query, vectors, self.readback_fault_mode(), cancel)
    }
}

/// Report on GPU hardware capabilities, limits, and Unified Memory Architecture (UMA) status.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GpuAdapterReport {
    pub name: String,
    pub backend: String,
    pub device_type: String,
    pub driver: String,
    pub driver_info: String,
    pub is_uma: bool,
    pub max_buffer_size: u64,
    pub max_storage_buffer_binding_size: u64,
    pub max_compute_workgroups_per_dimension: u32,
    pub max_compute_invocations_per_workgroup: u32,
}

type MapSignal = std::sync::Arc<std::sync::Mutex<Option<Result<(), wgpu::BufferAsyncError>>>>;

/// Reusable Scratch/Pool buffers for cosine_batch and readback to eliminate per-call allocations.
struct GpuBufferPool {
    cosine: Option<CosineScratch>,
    readback: Option<wgpu::Buffer>,
    packed_f32: Vec<f32>,
    lengths_u32: Vec<u32>,
    map_signal: MapSignal,
}

impl Default for GpuBufferPool {
    fn default() -> Self {
        Self {
            cosine: None,
            readback: None,
            packed_f32: Vec::new(),
            lengths_u32: Vec::new(),
            map_signal: std::sync::Arc::new(std::sync::Mutex::new(None)),
        }
    }
}

#[inline]
pub(crate) fn bind_entries<const N: usize>(
    buffers: [&wgpu::Buffer; N],
) -> [wgpu::BindGroupEntry<'_>; N] {
    std::array::from_fn(|i| wgpu::BindGroupEntry {
        binding: i as u32,
        resource: buffers[i].as_entire_binding(),
    })
}

fn map_read_guarded<'a>(
    device: &wgpu::Device,
    buffer: &'a wgpu::Buffer,
    size: u64,
    submission: wgpu::SubmissionIndex,
    signal: &MapSignal,
    fault_mode: GpuReadbackFaultMode,
    cancel: Option<&GpuCancelToken>,
) -> Result<(GpuReadbackGuard<'a>, wgpu::BufferSlice<'a>), Error> {
    if let Some(tok) = cancel
        && tok.is_cancelled()
    {
        device.poll(wgpu::Maintain::WaitForSubmissionIndex(submission));
        return Err(Error::canceled("GPU readback canceled before map_async"));
    }
    let slice = buffer.slice(..size);
    let mut guard = GpuReadbackGuard::new(buffer);
    let sig_owner = if std::sync::Arc::strong_count(signal) == 1 {
        if let Ok(mut slot) = signal.lock() {
            *slot = None;
        }
        std::sync::Arc::clone(signal)
    } else {
        std::sync::Arc::new(std::sync::Mutex::new(None))
    };
    let sig_cb = std::sync::Arc::clone(&sig_owner);
    slice.map_async(wgpu::MapMode::Read, move |result| {
        if let Ok(mut slot) = sig_cb.lock() {
            *slot = Some(result);
        }
    });
    guard.mark_map_started();
    if let Some(tok) = cancel
        && tok.is_cancelled()
    {
        // Unmap cancels pending map cleanly before polling submission completion.
        guard.unmap_now();
        device.poll(wgpu::Maintain::WaitForSubmissionIndex(submission));
        return Err(Error::canceled(
            "GPU readback canceled while map_async in flight",
        ));
    }
    device.poll(wgpu::Maintain::WaitForSubmissionIndex(submission));

    match fault_mode {
        GpuReadbackFaultMode::FailMapAsync => {
            let _ = sig_owner.lock().ok().and_then(|mut s| s.take());
            return Err(Error::gpu(
                "GPU mapping: injected FailMapAsync readback failure",
            ));
        }
        GpuReadbackFaultMode::FailCallbackMissing => {
            let _ = sig_owner.lock().ok().and_then(|mut s| s.take());
            return Err(Error::gpu(
                "GPU readback: callback missing (injected fault)",
            ));
        }
        GpuReadbackFaultMode::None => {}
    }

    let res = sig_owner
        .lock()
        .map_err(|_| Error::gpu("GPU readback: lock poisoned"))?
        .take()
        .ok_or_else(|| Error::gpu("GPU readback: callback missing"))?;
    res.map_err(|e| Error::gpu(format!("GPU mapping: {e}")))?;

    if let Some(tok) = cancel
        && tok.check_post_map_cancel()
    {
        // `guard` drops right here and calls `buffer.unmap()` deterministically!
        return Err(Error::canceled(
            "GPU readback canceled while buffer was mapped",
        ));
    }
    Ok((guard, slice))
}

struct CosineScratch {
    vectors: wgpu::Buffer,
    query: wgpu::Buffer,
    lengths: wgpu::Buffer,
    scores: wgpu::Buffer,
    readback: wgpu::Buffer,
}

/// Cached built-in WGSL compute kernels compiled once per GpuCompute device.
#[derive(Default)]
pub(crate) struct BuiltinKernels {
    pub(crate) cosine: Option<ComputeKernel>,
    pub(crate) compare: Option<ComputeKernel>,
    pub(crate) boolean: Option<ComputeKernel>,
    pub(crate) text: Option<ComputeKernel>,
    pub(crate) count: Option<ComputeKernel>,
    pub(crate) join: Option<ComputeKernel>,
    pub(crate) join_id_build: Option<ComputeKernel>,
    pub(crate) join_id_probe: Option<ComputeKernel>,
    pub(crate) sort: Option<ComputeKernel>,
    pub(crate) sum: Option<ComputeKernel>,
    pub(crate) rrf: Option<ComputeKernel>,
    pub(crate) weights: Option<ComputeKernel>,
    pub(crate) walk: Option<ComputeKernel>,
    pub(crate) match_dfs: Option<ComputeKernel>,
    pub(crate) regex: Option<ComputeKernel>,
}

/// Reusable device and cosine compute pipeline. Share with `Arc` across readers.
struct WgpuCompute {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::ComputePipeline,
    adapter: wgpu::AdapterInfo,
    validation_lock: std::sync::Mutex<()>,
    pool: std::sync::Mutex<GpuBufferPool>,
    kernels: std::sync::Mutex<BuiltinKernels>,
}

impl WgpuCompute {
    /// Select a hardware adapter; software adapters are rejected.
    fn new(options: GpuOptions) -> Result<Self, Error> {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends: options.backends,
            ..Default::default()
        });
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: options.power_preference,
            force_fallback_adapter: false,
            compatible_surface: None,
        }))
        .ok_or_else(|| Error::runtime("no GPU adapter available"))?;
        let info = adapter.get_info();
        if matches!(info.device_type, wgpu::DeviceType::Cpu) {
            return Err(Error::runtime("software GPU adapter rejected"));
        }
        if !adapter.features().contains(options.features)
            || !options.limits.check_limits(&adapter.limits())
        {
            return Err(Error::runtime("requested GPU capabilities are unsupported"));
        }
        if options.limits.max_storage_buffers_per_shader_stage < 4
            || options.limits.max_compute_invocations_per_workgroup < 64
            || options.limits.max_compute_workgroup_size_x < 64
        {
            return Err(Error::runtime(
                "GPU limits cannot run the built-in cosine shader",
            ));
        }
        let (device, queue) = pollster::block_on(adapter.request_device(
            &wgpu::DeviceDescriptor {
                required_features: options.features,
                required_limits: options.limits,
                ..Default::default()
            },
            None,
        ))
        .map_err(|e| Error::runtime(format!("GPU device: {e}")))?;
        device.push_error_scope(wgpu::ErrorFilter::Validation);
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("lin cosine"),
            source: wgpu::ShaderSource::Wgsl(include_str!("shaders/cosine.wgsl").into()),
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("lin cosine"),
            layout: None,
            module: &shader,
            entry_point: Some("main"),
            compilation_options: Default::default(),
            cache: None,
        });
        if let Some(error) = pollster::block_on(device.pop_error_scope()) {
            return Err(Error::runtime(format!("GPU cosine pipeline: {error}")));
        }
        Ok(Self {
            device,
            queue,
            pipeline,
            adapter: info,
            validation_lock: std::sync::Mutex::new(()),
            pool: std::sync::Mutex::new(GpuBufferPool::default()),
            kernels: std::sync::Mutex::new(BuiltinKernels::default()),
        })
    }

    /// Score variable-length vectors using the shared prefix, as on CPU.
    /// Batches are bounded by device buffer and dispatch limits.
    pub fn cosine_batch(
        &self,
        query: &[f32],
        vectors: &[&[f32]],
        fault_mode: GpuReadbackFaultMode,
        cancel: Option<&GpuCancelToken>,
    ) -> Result<Vec<f32>, Error> {
        if query.is_empty() || vectors.is_empty() {
            return Ok(vec![0.0; vectors.len()]);
        }
        if !query
            .iter()
            .chain(vectors.iter().flat_map(|v| v.iter()))
            .all(|x| x.is_finite())
        {
            return Err(Error::runtime("GPU cosine requires finite vectors"));
        }
        let limits = self.device.limits();
        let row_bytes = query
            .len()
            .checked_mul(4)
            .ok_or_else(|| Error::runtime("GPU dimension overflow"))?;
        let max_bytes = (limits.max_storage_buffer_binding_size as u64).min(limits.max_buffer_size);
        if row_bytes as u64 > max_bytes {
            return Err(Error::runtime("GPU vector exceeds buffer limit"));
        }
        let chunk_rows = (max_bytes as usize / row_bytes)
            .min(max_bytes as usize / 4)
            .min(limits.max_compute_workgroups_per_dimension as usize);
        if chunk_rows == 0 {
            return Err(Error::runtime("GPU workgroup or buffer limit is zero"));
        }
        let mut out = Vec::with_capacity(vectors.len());
        for chunk in vectors.chunks(chunk_rows) {
            out.extend(self.score_chunk(query, chunk, fault_mode, cancel)?);
        }
        Ok(out)
    }

    fn score_chunk(
        &self,
        query: &[f32],
        vectors: &[&[f32]],
        fault_mode: GpuReadbackFaultMode,
        cancel: Option<&GpuCancelToken>,
    ) -> Result<Vec<f32>, Error> {
        let mut pool = self
            .pool
            .lock()
            .map_err(|_| Error::runtime("GPU buffer pool lock poisoned"))?;
        let GpuBufferPool {
            cosine,
            packed_f32,
            lengths_u32,
            map_signal,
            ..
        } = &mut *pool;

        let is_uma = matches!(self.adapter.device_type, wgpu::DeviceType::IntegratedGpu);
        let dim = query.len();
        let rows = vectors.len();
        let total_f32 = dim
            .checked_mul(rows)
            .ok_or_else(|| Error::runtime("GPU cosine matrix dimension overflow"))?;
        let q_bytes = bytemuck::cast_slice::<f32, u8>(query);
        let q_size = q_bytes.len() as u64;
        let v_size = u64::try_from(total_f32)
            .ok()
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| Error::runtime("GPU cosine matrix byte size overflow"))?;
        let n_size = u64::try_from(rows)
            .ok()
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| Error::runtime("GPU cosine lengths byte size overflow"))?;
        let s_size = n_size;

        lengths_u32.clear();
        lengths_u32.reserve(rows);
        packed_f32.clear();
        packed_f32.reserve(total_f32);
        for v in vectors {
            let n = dim.min(v.len());
            lengths_u32.push(n as u32);
            if v.len() >= dim {
                packed_f32.extend_from_slice(&v[..dim]);
            } else {
                packed_f32.extend_from_slice(&v[..n]);
                packed_f32.resize(packed_f32.len() + (dim - n), 0.0);
            }
        }
        let v_bytes = bytemuck::cast_slice::<f32, u8>(packed_f32);
        let n_bytes = bytemuck::cast_slice::<u32, u8>(lengths_u32);

        let needs_alloc = cosine.as_ref().is_none_or(|c| {
            c.vectors.size() < v_size
                || c.query.size() < q_size
                || c.lengths.size() < n_size
                || c.scores.size() < s_size
                || c.readback.size() < s_size
        });

        let mut uploaded_at_creation = false;
        let _val_guard = self
            .validation_lock
            .lock()
            .map_err(|_| Error::runtime("GPU validation lock poisoned"))?;
        self.device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let pop_scopes = || -> Result<(), Error> {
            let validation = pollster::block_on(self.device.pop_error_scope());
            let allocation = pollster::block_on(self.device.pop_error_scope());
            if let Some(error) = validation.or(allocation) {
                return Err(Error::runtime(format!("GPU: {error}")));
            }
            Ok(())
        };

        if needs_alloc {
            let storage_dst = wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST;
            let prev_v = cosine.as_ref().map_or(0, |c| c.vectors.size());
            let prev_q = cosine.as_ref().map_or(0, |c| c.query.size());
            let prev_n = cosine.as_ref().map_or(0, |c| c.lengths.size());
            let prev_s = cosine.as_ref().map_or(0, |c| c.scores.size());
            let alloc_v = v_size.max(prev_v);
            let alloc_q = q_size.max(prev_q);
            let alloc_n = n_size.max(prev_n);
            let alloc_s = s_size.max(prev_s);

            let create_upload = |label, alloc_size: u64, data: &[u8]| {
                let buf = self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some(label),
                    size: alloc_size,
                    usage: storage_dst,
                    mapped_at_creation: is_uma,
                });
                if is_uma {
                    buf.slice(..data.len() as u64)
                        .get_mapped_range_mut()
                        .copy_from_slice(data);
                    buf.unmap();
                }
                buf
            };
            *cosine = Some(CosineScratch {
                vectors: create_upload("vectors", alloc_v, v_bytes),
                query: create_upload("query", alloc_q, q_bytes),
                lengths: create_upload("lengths", alloc_n, n_bytes),
                scores: self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("scores"),
                    size: alloc_s,
                    usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
                    mapped_at_creation: false,
                }),
                readback: self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("readback"),
                    size: alloc_s,
                    usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                }),
            });
            uploaded_at_creation = is_uma;
        }

        let scratch = cosine.as_ref().expect("allocated cosine scratch");
        if !uploaded_at_creation {
            self.queue.write_buffer(&scratch.vectors, 0, v_bytes);
            self.queue.write_buffer(&scratch.query, 0, q_bytes);
            self.queue.write_buffer(&scratch.lengths, 0, n_bytes);
        }

        let entries = [
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: &scratch.query,
                    offset: 0,
                    size: std::num::NonZeroU64::new(q_size),
                }),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: &scratch.vectors,
                    offset: 0,
                    size: std::num::NonZeroU64::new(v_size),
                }),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: &scratch.lengths,
                    offset: 0,
                    size: std::num::NonZeroU64::new(n_size),
                }),
            },
            wgpu::BindGroupEntry {
                binding: 3,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: &scratch.scores,
                    offset: 0,
                    size: std::num::NonZeroU64::new(s_size),
                }),
            },
        ];
        let group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("cosine"),
            layout: &self.pipeline.get_bind_group_layout(0),
            entries: &entries,
        });
        let mut encoder = self.device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_compute_pass(&Default::default());
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &group, &[]);
            pass.dispatch_workgroups(rows as u32, 1, 1);
        }
        encoder.copy_buffer_to_buffer(&scratch.scores, 0, &scratch.readback, 0, s_size);
        let submission = self.queue.submit([encoder.finish()]);
        if let Err(err) = pop_scopes() {
            if needs_alloc {
                *cosine = None;
            }
            return Err(err);
        }
        drop(_val_guard);
        let (mut guard, slice) = map_read_guarded(
            &self.device,
            &scratch.readback,
            s_size,
            submission,
            map_signal,
            fault_mode,
            cancel,
        )?;
        let result = {
            let mapped = slice.get_mapped_range();
            bytemuck::cast_slice::<u8, f32>(&mapped).to_vec()
        };
        guard.unmap_now();
        Ok(result)
    }
}

/// Native resource API for storage/uniform buffers, textures, samplers and layouts.
pub use wgpu as native;

/// A compiled compute entry point. Resources are retained by wgpu handles.
#[derive(Clone)]
pub struct ComputeKernel {
    pipeline: wgpu::ComputePipeline,
}
impl ComputeKernel {
    /// Reflected bind group layout, usable with `GpuCompute::device()`.
    pub fn bind_group_layout(&self, index: u32) -> wgpu::BindGroupLayout {
        self.pipeline.get_bind_group_layout(index)
    }
}
impl GpuCompute {
    /// Obtain a reflected layout with validation errors returned as `Error`.
    pub fn bind_group_layout(
        &self,
        kernel: &ComputeKernel,
        index: u32,
    ) -> Result<wgpu::BindGroupLayout, Error> {
        if index >= self.device().limits().max_bind_groups {
            return Err(Error::runtime("GPU bind group index exceeds device limits"));
        }
        self.checked(|_, _| kernel.bind_group_layout(index))
    }

    /// Access native resource creation, limits and enabled features.
    /// Prefer `checked` when constructing user-provided resources.
    pub fn device(&self) -> &wgpu::Device {
        self.inner.device()
    }
    pub fn queue(&self) -> &wgpu::Queue {
        self.inner.queue()
    }

    /// Serialize validation scopes and convert validation/allocation errors to Lin errors.
    /// Calls inside the closure must not recursively call another checked operation.
    pub fn checked<T>(
        &self,
        operation: impl FnOnce(&wgpu::Device, &wgpu::Queue) -> T,
    ) -> Result<T, Error> {
        let _guard = self
            .inner
            .validation_lock()
            .lock()
            .map_err(|_| Error::runtime("GPU validation lock poisoned"))?;
        let device = self.device();
        device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        device.push_error_scope(wgpu::ErrorFilter::Validation);
        let value = operation(device, self.queue());
        let validation = pollster::block_on(device.pop_error_scope());
        let allocation = pollster::block_on(device.pop_error_scope());
        if let Some(error) = validation.or(allocation) {
            return Err(Error::runtime(format!("GPU: {error}")));
        }
        Ok(value)
    }

    /// Compile arbitrary WGSL compute source and an entry point. Invalid source returns an error.
    pub fn compile_wgsl(&self, source: &str, entry: &str) -> Result<ComputeKernel, Error> {
        self.checked(|device, _| {
            let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("lin user compute"),
                source: wgpu::ShaderSource::Wgsl(source.into()),
            });
            ComputeKernel {
                pipeline: device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some(entry),
                    layout: None,
                    module: &module,
                    entry_point: Some(entry),
                    compilation_options: Default::default(),
                    cache: None,
                }),
            }
        })
    }

    pub(crate) fn builtin_kernel(
        &self,
        slot: impl FnOnce(&mut BuiltinKernels) -> &mut Option<ComputeKernel>,
        source: &str,
        entry: &str,
    ) -> Result<ComputeKernel, Error> {
        let mut kernels = self
            .inner
            .kernels()
            .lock()
            .map_err(|_| Error::runtime("GPU kernel cache lock poisoned"))?;
        let target = slot(&mut kernels);
        if let Some(kernel) = target.as_ref() {
            return Ok(kernel.clone());
        }
        let compiled = self.compile_wgsl(source, entry)?;
        *target = Some(compiled.clone());
        Ok(compiled)
    }

    /// Submit a compute dispatch. Buffers and textures remain on GPU for subsequent dispatches.
    /// Workgroups are three-dimensional; binding/layout/device errors return `Error`.
    pub fn dispatch(
        &self,
        kernel: &ComputeKernel,
        groups: &[&wgpu::BindGroup],
        workgroups: [u32; 3],
    ) -> Result<wgpu::SubmissionIndex, Error> {
        let limit = self.device().limits().max_compute_workgroups_per_dimension;
        if workgroups.iter().any(|&n| n > limit) {
            return Err(Error::runtime("GPU dispatch exceeds device limits"));
        }
        self.checked(|device, queue| {
            let mut encoder = device.create_command_encoder(&Default::default());
            {
                let mut pass = encoder.begin_compute_pass(&Default::default());
                pass.set_pipeline(&kernel.pipeline);
                for (i, group) in groups.iter().enumerate() {
                    pass.set_bind_group(i as u32, *group, &[]);
                }
                pass.dispatch_workgroups(workgroups[0], workgroups[1], workgroups[2]);
            }
            queue.submit([encoder.finish()])
        })
    }

    /// Upload reusable storage data. The buffer supports GPU writes, updates and readback.
    pub fn storage_buffer(&self, bytes: &[u8]) -> Result<wgpu::Buffer, Error> {
        if bytes.is_empty() || bytes.len() % 4 != 0 {
            return Err(Error::runtime(
                "GPU storage size must be a nonzero multiple of 4",
            ));
        }
        self.bytes_uploaded
            .fetch_add(bytes.len() as u64, std::sync::atomic::Ordering::Relaxed);
        self.checked(|device, _| {
            device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("lin storage"),
                contents: bytes,
                usage: wgpu::BufferUsages::STORAGE
                    | wgpu::BufferUsages::COPY_SRC
                    | wgpu::BufferUsages::COPY_DST,
            })
        })
    }

    /// Allocate zero-initialized storage buffer directly on the GPU without CPU memory allocations.
    pub fn zeroed_storage_buffer(&self, size: u64) -> Result<wgpu::Buffer, Error> {
        if size == 0 || size % 4 != 0 {
            return Err(Error::runtime(
                "GPU storage size must be a nonzero multiple of 4",
            ));
        }
        self.checked(|device, _| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("lin zeroed storage"),
                size,
                usage: wgpu::BufferUsages::STORAGE
                    | wgpu::BufferUsages::COPY_SRC
                    | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        })
    }

    /// Read a COPY_SRC buffer after queued computations, without changing its mapping state.
    pub fn read_buffer(&self, source: &wgpu::Buffer) -> Result<Vec<u8>, Error> {
        self.read_buffer_cancellable(source, None)
    }

    /// Read a COPY_SRC buffer with cooperative cancellation and [`GpuReadbackGuard`] unmap cleanup (`LIN-1133`, `LIN-1134`).
    pub fn read_buffer_cancellable(
        &self,
        source: &wgpu::Buffer,
        cancel: Option<&GpuCancelToken>,
    ) -> Result<Vec<u8>, Error> {
        let size = source.size();
        if size == 0 || size % 4 != 0 {
            return Err(Error::runtime(
                "GPU readback size must be a nonzero multiple of 4",
            ));
        }
        let fault_mode = self.readback_fault_mode();
        let mut pool = self
            .inner
            .pool()
            .lock()
            .map_err(|_| Error::runtime("GPU buffer pool lock poisoned"))?;
        let pooled = pool.readback.take().filter(|b| b.size() >= size);
        let (buffer, submission) = self.checked(|device, queue| {
            let buffer = pooled.unwrap_or_else(|| {
                device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("lin readback"),
                    size,
                    mapped_at_creation: false,
                    usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                })
            });
            let mut encoder = device.create_command_encoder(&Default::default());
            encoder.copy_buffer_to_buffer(source, 0, &buffer, 0, size);
            let submission = queue.submit([encoder.finish()]);
            (buffer, submission)
        })?;
        let bytes = {
            let (mut guard, slice) = map_read_guarded(
                self.device(),
                &buffer,
                size,
                submission,
                &pool.map_signal,
                fault_mode,
                cancel,
            )?;
            let copied = slice.get_mapped_range().to_vec();
            guard.unmap_now();
            copied
        };
        self.bytes_readback
            .fetch_add(size, std::sync::atomic::Ordering::Relaxed);
        pool.readback = Some(buffer);
        Ok(bytes)
    }
}

/// Vector corpus uploaded once. Chunk buffers stay resident between queries.
/// Use it with the `GpuCompute` device that created it.
pub struct GpuVectors {
    dimension: usize,
    rows: usize,
    kernel: ComputeKernel,
    query: Option<wgpu::Buffer>,
    chunks: Vec<ResidentChunk>,
}
struct ResidentChunk {
    vectors: wgpu::Buffer,
    lengths: wgpu::Buffer,
    scores: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    rows: usize,
}
impl GpuVectors {
    pub fn len(&self) -> usize {
        self.rows
    }
    pub fn is_empty(&self) -> bool {
        self.rows == 0
    }
    pub fn dimension(&self) -> usize {
        self.dimension
    }
    /// Total resident bytes occupied by vectors and length buffers in GPU memory.
    pub fn resident_bytes(&self) -> u64 {
        (self.rows * self.dimension * 4 + self.rows * 4) as u64
    }
}
impl GpuCompute {
    /// Upload a corpus once for repeated cosine queries, without repeated corpus transfers.
    pub fn upload_vectors(
        &self,
        dimension: usize,
        vectors: &[&[f32]],
    ) -> Result<GpuVectors, Error> {
        if dimension == 0 {
            return Err(Error::runtime("GPU corpus dimension must be nonzero"));
        }
        if !vectors.iter().flat_map(|v| v.iter()).all(|x| x.is_finite()) {
            return Err(Error::runtime("GPU cosine requires finite vectors"));
        }
        let limits = self.device().limits();
        let row_bytes = dimension
            .checked_mul(4)
            .ok_or_else(|| Error::runtime("GPU dimension overflow"))?;
        let max_bytes = (limits.max_storage_buffer_binding_size as u64).min(limits.max_buffer_size);
        if row_bytes as u64 > max_bytes {
            return Err(Error::runtime("GPU vector exceeds buffer limit"));
        }
        let chunk_rows = (max_bytes as usize / row_bytes)
            .min(limits.max_compute_workgroups_per_dimension as usize);
        if chunk_rows == 0 {
            return Err(Error::runtime("GPU workgroup or buffer limit is zero"));
        }
        let kernel = self.builtin_kernel(
            |k| &mut k.cosine,
            include_str!("shaders/cosine.wgsl"),
            "main",
        )?;
        let query = if vectors.is_empty() {
            None
        } else {
            Some(self.checked(|device, _| {
                device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("resident query"),
                    size: row_bytes as u64,
                    mapped_at_creation: false,
                    usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                })
            })?)
        };
        let is_uma = matches!(
            self.adapter_info().device_type,
            wgpu::DeviceType::IntegratedGpu
        );
        let mut chunks = Vec::new();
        for chunk in vectors.chunks(chunk_rows) {
            let total_f32 = dimension * chunk.len();
            let v_size = (total_f32 * 4) as u64;
            let n_size = (chunk.len() * 4) as u64;
            let s_size = n_size;
            let (vectors_buf, lengths_buf, scores_buf, bind_group) =
                self.checked(|device, _| {
                    let usage = wgpu::BufferUsages::STORAGE
                        | wgpu::BufferUsages::COPY_SRC
                        | wgpu::BufferUsages::COPY_DST;
                    let (vectors_buf, lengths_buf) = if is_uma {
                        let v_buf = device.create_buffer(&wgpu::BufferDescriptor {
                            label: Some("resident vectors"),
                            size: v_size,
                            usage,
                            mapped_at_creation: true,
                        });
                        let n_buf = device.create_buffer(&wgpu::BufferDescriptor {
                            label: Some("resident lengths"),
                            size: n_size,
                            usage,
                            mapped_at_creation: true,
                        });
                        {
                            let mut v_map = v_buf.slice(..).get_mapped_range_mut();
                            let v_slice = bytemuck::cast_slice_mut::<u8, f32>(&mut v_map);
                            let mut n_map = n_buf.slice(..).get_mapped_range_mut();
                            let n_slice = bytemuck::cast_slice_mut::<u8, u32>(&mut n_map);
                            for (i, v) in chunk.iter().enumerate() {
                                let n = dimension.min(v.len());
                                let row_out = &mut v_slice[i * dimension..(i + 1) * dimension];
                                row_out[..n].copy_from_slice(&v[..n]);
                                if n < dimension {
                                    row_out[n..].fill(0.0);
                                }
                                n_slice[i] = n as u32;
                            }
                        }
                        v_buf.unmap();
                        n_buf.unmap();
                        (v_buf, n_buf)
                    } else {
                        let mut packed = vec![0f32; total_f32];
                        let lengths: Vec<u32> = chunk
                            .iter()
                            .enumerate()
                            .map(|(i, v)| {
                                let n = dimension.min(v.len());
                                packed[i * dimension..i * dimension + n].copy_from_slice(&v[..n]);
                                n as u32
                            })
                            .collect();
                        let v_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                            label: Some("resident vectors"),
                            contents: bytemuck::cast_slice(&packed),
                            usage,
                        });
                        let n_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                            label: Some("resident lengths"),
                            contents: bytemuck::cast_slice(&lengths),
                            usage,
                        });
                        (v_buf, n_buf)
                    };
                    let scores_buf = device.create_buffer(&wgpu::BufferDescriptor {
                        label: Some("resident scores"),
                        size: s_size,
                        usage,
                        mapped_at_creation: false,
                    });
                    let q_ref = query.as_ref().expect("non-empty corpus query buffer");
                    let entries = bind_entries([q_ref, &vectors_buf, &lengths_buf, &scores_buf]);
                    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some("resident cosine"),
                        layout: &kernel.bind_group_layout(0),
                        entries: &entries,
                    });
                    (vectors_buf, lengths_buf, scores_buf, bind_group)
                })?;
            chunks.push(ResidentChunk {
                vectors: vectors_buf,
                lengths: lengths_buf,
                scores: scores_buf,
                bind_group,
                rows: chunk.len(),
            });
        }
        let total_uploaded = (vectors.len() * dimension * 4 + vectors.len() * 4) as u64;
        self.bytes_uploaded
            .fetch_add(total_uploaded, std::sync::atomic::Ordering::Relaxed);
        Ok(GpuVectors {
            dimension,
            rows: vectors.len(),
            kernel,
            query,
            chunks,
        })
    }

    /// Score a resident corpus. Only the query and result cross the GPU boundary.
    /// Shared result buffers serialize concurrent calls on the same corpus.
    pub fn cosine_resident(
        &self,
        query: &[f32],
        corpus: &mut GpuVectors,
    ) -> Result<Vec<f32>, Error> {
        if query.len() != corpus.dimension {
            return Err(Error::runtime("GPU query/corpus dimension mismatch"));
        }
        if !query.iter().all(|x| x.is_finite()) {
            return Err(Error::runtime("GPU cosine requires finite vectors"));
        }
        if corpus.is_empty() {
            return Ok(Vec::new());
        }
        let q_buf = corpus.query.as_ref().expect("resident query buffer");
        self.queue()
            .write_buffer(q_buf, 0, bytemuck::cast_slice(query));
        let mut result = Vec::with_capacity(corpus.rows);
        for chunk in &corpus.chunks {
            let _ = (&chunk.vectors, &chunk.lengths);
            let size = chunk.scores.size();
            let mut pool = self
                .inner
                .pool()
                .lock()
                .map_err(|_| Error::runtime("GPU buffer pool lock poisoned"))?;
            let pooled = pool.readback.take().filter(|b| b.size() >= size);
            let (buffer, submission) = self.checked(|device, queue| {
                let buffer = pooled.unwrap_or_else(|| {
                    device.create_buffer(&wgpu::BufferDescriptor {
                        label: Some("lin readback"),
                        size,
                        mapped_at_creation: false,
                        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                    })
                });
                let mut encoder = device.create_command_encoder(&Default::default());
                {
                    let mut pass = encoder.begin_compute_pass(&Default::default());
                    pass.set_pipeline(&corpus.kernel.pipeline);
                    pass.set_bind_group(0, &chunk.bind_group, &[]);
                    pass.dispatch_workgroups(chunk.rows as u32, 1, 1);
                }
                encoder.copy_buffer_to_buffer(&chunk.scores, 0, &buffer, 0, size);
                let submission = queue.submit([encoder.finish()]);
                (buffer, submission)
            })?;
            let fault_mode = self.readback_fault_mode();
            {
                let (mut guard, slice) = map_read_guarded(
                    self.device(),
                    &buffer,
                    size,
                    submission,
                    &pool.map_signal,
                    fault_mode,
                    None,
                )?;
                let mapped = slice.get_mapped_range();
                result.extend_from_slice(bytemuck::cast_slice::<u8, f32>(&mapped));
                drop(mapped);
                guard.unmap_now();
            }
            pool.readback = Some(buffer);
        }
        Ok(result)
    }
}

/// Counters for the executor's resident vector corpus cache.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GpuCacheStats {
    pub uploads: u64,
    pub hits: u64,
    pub resident_rows: usize,
    pub resident_bytes: u64,
}
#[derive(Default)]
pub(crate) struct SearchCache {
    entry: Option<SearchEntry>,
    stats: GpuCacheStats,
}
struct SearchEntry {
    // Retaining Arc owners prevents address reuse and in-place unique mutation.
    vectors: Vec<std::sync::Arc<[f32]>>,
    corpus: Box<dyn CachedCorpus>,
}
trait CachedCorpus: Send + Sync {
    fn dimension(&self) -> usize;
    fn resident_bytes(&self) -> u64;
    fn score(&mut self, gpu: &GpuCompute, query: &[f32]) -> Result<Vec<f32>, Error>;
}
impl CachedCorpus for GpuVectors {
    fn dimension(&self) -> usize {
        self.dimension()
    }
    fn resident_bytes(&self) -> u64 {
        self.resident_bytes()
    }
    fn score(&mut self, gpu: &GpuCompute, query: &[f32]) -> Result<Vec<f32>, Error> {
        gpu.cosine_resident(query, self)
    }
}
impl SearchCache {
    pub(crate) fn stats(&self) -> GpuCacheStats {
        let mut stats = self.stats;
        if let Some(entry) = &self.entry {
            stats.resident_bytes = entry.corpus.resident_bytes();
        }
        stats
    }
    pub(crate) fn score(
        &mut self,
        gpu: &GpuCompute,
        query: &[f32],
        vectors: &[std::sync::Arc<[f32]>],
    ) -> Result<Vec<f32>, Error> {
        if query.is_empty() || vectors.is_empty() {
            return Ok(vec![0.0; vectors.len()]);
        }
        let matches = self.entry.as_ref().is_some_and(|entry| {
            entry.corpus.dimension() == query.len()
                && entry.vectors.len() == vectors.len()
                && entry
                    .vectors
                    .iter()
                    .zip(vectors)
                    .all(|(a, b)| std::sync::Arc::ptr_eq(a, b))
        });
        if matches {
            self.stats.hits += 1;
        } else {
            let refs: Vec<&[f32]> = vectors.iter().map(|v| v.as_ref()).collect();
            let corpus = gpu.upload_vectors(query.len(), &refs)?;
            self.stats.resident_bytes = corpus.resident_bytes();
            self.entry = Some(SearchEntry {
                vectors: vectors.to_vec(),
                corpus: Box::new(corpus),
            });
            self.stats.uploads += 1;
            self.stats.resident_rows = vectors.len();
        }
        self.entry
            .as_mut()
            .expect("uploaded corpus")
            .corpus
            .score(gpu, query)
    }
}

impl GpuCompute {
    /// Number of successfully submitted numeric comparison dispatches.
    pub fn comparison_dispatches(&self) -> u64 {
        self.comparison_dispatches
            .load(std::sync::atomic::Ordering::Relaxed)
    }
    /// Compare ordered 64-bit key pairs. Each record is [left_lo, left_hi,
    /// right_lo, right_hi, comparable]. Incomparable pairs are unequal.
    pub(crate) fn comparison_mask(
        &self,
        records: &[[u32; 5]],
        op: crate::CmpOp,
    ) -> Result<Vec<bool>, Error> {
        if records.is_empty() {
            return Ok(Vec::new());
        }
        let kernel = self.builtin_kernel(
            |k| &mut k.compare,
            include_str!("shaders/compare.wgsl"),
            "main",
        )?;
        let opcode: u32 = match op {
            crate::CmpOp::Eq => 0,
            crate::CmpOp::Ne => 1,
            crate::CmpOp::Gt => 2,
            crate::CmpOp::Lt => 3,
            crate::CmpOp::Ge => 4,
            crate::CmpOp::Le => 5,
        };
        let operation = self.storage_buffer(bytemuck::bytes_of(&opcode))?;
        let limits = self.device().limits();
        let count = (limits.max_storage_buffer_binding_size as usize / 20)
            .min(limits.max_buffer_size as usize / 20)
            .min(limits.max_compute_workgroups_per_dimension as usize * 64);
        if count == 0 {
            return Err(Error::runtime("GPU limits cannot hold a comparison record"));
        }
        let mut result = Vec::with_capacity(records.len());
        for chunk in records.chunks(count) {
            let input = self.storage_buffer(bytemuck::cast_slice(chunk))?;
            let output = self.zeroed_storage_buffer((chunk.len() * 4) as u64)?;
            let group = self.checked(|device, _| {
                device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("numeric comparison"),
                    layout: &kernel.bind_group_layout(0),
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: input.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: operation.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: output.as_entire_binding(),
                        },
                    ],
                })
            })?;
            self.dispatch(
                &kernel,
                &[&group],
                [(chunk.len() as u32).div_ceil(64), 1, 1],
            )?;
            self.comparison_dispatches
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let bytes = self.read_buffer(&output)?;
            result.extend(
                bytemuck::cast_slice::<u8, u32>(&bytes)
                    .iter()
                    .map(|&v| v != 0),
            );
        }
        Ok(result)
    }
}
impl GpuCompute {
    pub(crate) fn combine_masks(
        &self,
        a: &[bool],
        b: &[bool],
        or: bool,
    ) -> Result<Vec<bool>, Error> {
        if a.len() != b.len() {
            return Err(Error::runtime("GPU mask lengths differ"));
        }
        if a.is_empty() {
            return Ok(Vec::new());
        }
        let kernel = self.builtin_kernel(
            |k| &mut k.boolean,
            include_str!("shaders/boolean.wgsl"),
            "main",
        )?;
        let operation = self.storage_buffer(bytemuck::bytes_of(&(or as u32)))?;
        let limits = self.device().limits();
        let count = (limits.max_storage_buffer_binding_size as usize / 4)
            .min(limits.max_buffer_size as usize / 4)
            .min(limits.max_compute_workgroups_per_dimension as usize * 64);
        if count == 0 {
            return Err(Error::runtime("GPU limits cannot hold a boolean mask"));
        }
        let mut result = Vec::with_capacity(a.len());
        let mut a_words = Vec::with_capacity(a.len().min(count));
        let mut b_words = Vec::with_capacity(b.len().min(count));
        for (a, b) in a.chunks(count).zip(b.chunks(count)) {
            a_words.clear();
            a_words.extend(a.iter().map(|v| *v as u32));
            b_words.clear();
            b_words.extend(b.iter().map(|v| *v as u32));
            let a = self.storage_buffer(bytemuck::cast_slice(&a_words))?;
            let b = self.storage_buffer(bytemuck::cast_slice(&b_words))?;
            let output = self.zeroed_storage_buffer(a.size())?;
            let group = self.checked(|device, _| {
                let entries = bind_entries([&a, &b, &operation, &output]);
                device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("boolean masks"),
                    layout: &kernel.bind_group_layout(0),
                    entries: &entries,
                })
            })?;
            self.dispatch(
                &kernel,
                &[&group],
                [((output.size() / 4) as u32).div_ceil(64), 1, 1],
            )?;
            let bytes = self.read_buffer(&output)?;
            result.extend(
                bytemuck::cast_slice::<u8, u32>(&bytes)
                    .iter()
                    .map(|&v| v != 0),
            );
        }
        Ok(result)
    }
}

fn encode_text_into(
    text: &str,
    fold: bool,
    words: bool,
    encoded: &mut Vec<u32>,
    chars: &mut Vec<char>,
) {
    if !words {
        encoded.extend(text.bytes().map(u32::from));
        return;
    }
    if text.is_ascii() {
        let bytes = text.as_bytes();
        let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
        encoded.reserve(bytes.len());
        for (i, &b) in bytes.iter().enumerate() {
            let token = is_word(b);
            let start = token && (i == 0 || !is_word(bytes[i - 1]));
            let end = token && (i + 1 == bytes.len() || !is_word(bytes[i + 1]));
            let folded = if fold { b.to_ascii_lowercase() } else { b };
            let mut word_bits = folded as u32;
            if token {
                word_bits |= 1024;
            }
            if start {
                word_bits |= 256;
            }
            if end {
                word_bits |= 512;
            }
            encoded.push(word_bits);
        }
        return;
    }
    chars.clear();
    chars.extend(text.chars());
    let word = |c: char| c.is_alphanumeric() || c == '_';
    encoded.reserve(text.len());
    for (i, &c) in chars.iter().enumerate() {
        let token = word(c);
        let start = token && (i == 0 || !word(chars[i - 1]));
        let end = token && (i + 1 == chars.len() || !word(chars[i + 1]));
        let from = encoded.len();
        let flag = if token { 1024 } else { 0 };
        let mut buf = [0u8; 4];
        if fold {
            for lc in c.to_lowercase() {
                for &b in lc.encode_utf8(&mut buf).as_bytes() {
                    encoded.push(b as u32 | flag);
                }
            }
        } else {
            for &b in c.encode_utf8(&mut buf).as_bytes() {
                encoded.push(b as u32 | flag);
            }
        }
        if start && from < encoded.len() {
            encoded[from] |= 256;
        }
        if end && from < encoded.len() {
            *encoded.last_mut().unwrap() |= 512;
        }
    }
}
impl GpuCompute {
    /// Successfully submitted text matching dispatches.
    pub fn text_dispatches(&self) -> u64 {
        self.text_dispatches
            .load(std::sync::atomic::Ordering::Relaxed)
    }
    /// Byte substring/equality or whole-token matching. Unicode token metadata and
    /// case folding use Rust's classification, matching Lin's CPU semantics.
    pub(crate) fn text_mask(
        &self,
        texts: &[Option<&str>],
        needle: &str,
        op: u32,
        ci: bool,
    ) -> Result<Vec<bool>, Error> {
        self.text_mask_inner(texts, needle, op, ci, None)
    }
    pub(crate) fn text_accumulate(
        &self,
        texts: &[Option<&str>],
        needle: &str,
        op: u32,
        accumulator: &mut GpuWeightAccumulator<'_>,
        weight: u32,
    ) -> Result<(), Error> {
        if texts.len() != accumulator.rows || !std::ptr::eq(self, accumulator.gpu) {
            return Err(Error::runtime("GPU text scoring accumulator mismatch"));
        }
        self.text_mask_inner(texts, needle, op, false, Some((accumulator, weight)))?;
        Ok(())
    }
    fn text_mask_inner(
        &self,
        texts: &[Option<&str>],
        needle: &str,
        op: u32,
        ci: bool,
        mut accumulation: Option<(&mut GpuWeightAccumulator<'_>, u32)>,
    ) -> Result<Vec<bool>, Error> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let needle_folded: std::borrow::Cow<'_, str> = if op == 3 && ci {
            if needle.is_ascii() {
                std::borrow::Cow::Owned(needle.to_ascii_lowercase())
            } else {
                std::borrow::Cow::Owned(
                    needle
                        .chars()
                        .flat_map(char::to_lowercase)
                        .collect::<String>(),
                )
            }
        } else {
            std::borrow::Cow::Borrowed(needle)
        };
        let limits = self.device().limits();
        let max_words = (limits.max_storage_buffer_binding_size as usize)
            .min(limits.max_buffer_size as usize)
            / 4;
        if needle_folded
            .len()
            .checked_add(2)
            .is_none_or(|n| n > max_words)
        {
            return Err(Error::runtime("GPU text needle exceeds buffer limits"));
        }
        let kernel =
            self.builtin_kernel(|k| &mut k.text, include_str!("shaders/text.wgsl"), "main")?;
        let mut params = Vec::with_capacity(2 + needle_folded.len());
        params.push(op);
        params.push(needle_folded.len() as u32);
        params.extend(needle_folded.bytes().map(u32::from));
        let params = self.storage_buffer(bytemuck::cast_slice(&params))?;
        let row_limit =
            (max_words / 3).min(limits.max_compute_workgroups_per_dimension as usize * 64);
        if row_limit == 0 {
            return Err(Error::runtime("GPU limits cannot hold a text row"));
        }
        let mut result = if accumulation.is_some() {
            Vec::new()
        } else {
            Vec::with_capacity(texts.len())
        };
        let mut position = 0;
        let mut data = Vec::new();
        let mut records = Vec::new();
        let mut scratch_chars = Vec::new();
        while position < texts.len() {
            let batch_start = position;
            data.clear();
            records.clear();
            while position < texts.len() && records.len() / 3 < row_limit {
                let text = texts[position];
                let row_start = data.len();
                if let Some(t) = text {
                    encode_text_into(t, op == 3 && ci, op == 3, &mut data, &mut scratch_chars);
                }
                let encoded_len = data.len() - row_start;
                if encoded_len > max_words {
                    return Err(Error::runtime("GPU text row exceeds buffer limits"));
                }
                if !records.is_empty() && data.len() > max_words {
                    data.truncate(row_start);
                    break;
                }
                records.extend([row_start as u32, encoded_len as u32, text.is_some() as u32]);
                position += 1;
            }
            if data.is_empty() {
                data.push(0);
            }
            let data_buf = self.storage_buffer(bytemuck::cast_slice(&data))?;
            let records_buf = self.storage_buffer(bytemuck::cast_slice(&records))?;
            let count = records_buf.size() / 12;
            let output = self.zeroed_storage_buffer(count * 4)?;
            let group = self.checked(|device, _| {
                let entries = bind_entries([&data_buf, &records_buf, &params, &output]);
                device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("text matching"),
                    layout: &kernel.bind_group_layout(0),
                    entries: &entries,
                })
            })?;
            self.dispatch(&kernel, &[&group], [(count as u32).div_ceil(64), 1, 1])?;
            self.text_dispatches
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if let Some((accumulator, weight)) = accumulation.as_mut() {
                accumulator.add_buffer(&output, batch_start, count as usize, *weight)?;
            } else {
                let bytes = self.read_buffer(&output)?;
                result.extend(
                    bytemuck::cast_slice::<u8, u32>(&bytes)
                        .iter()
                        .map(|&v| v != 0),
                );
            }
        }
        Ok(result)
    }
}
impl GpuCompute {
    /// Successfully submitted group count dispatches.
    pub fn count_dispatches(&self) -> u64 {
        self.count_dispatches
            .load(std::sync::atomic::Ordering::Relaxed)
    }
    /// GPU group counts; chunk results accumulate into i64 without u32 wraparound.
    pub(crate) fn group_counts(&self, ids: &[u32], groups: usize) -> Result<Vec<i64>, Error> {
        if groups == 0 {
            return if ids.is_empty() {
                Ok(Vec::new())
            } else {
                Err(Error::runtime("GPU count requires groups"))
            };
        }
        if ids.iter().any(|&id| id as usize >= groups) {
            return Err(Error::runtime("GPU count group ID out of bounds"));
        }
        let limits = self.device().limits();
        let max_words = (limits.max_storage_buffer_binding_size as usize)
            .min(limits.max_buffer_size as usize)
            / 4;
        if groups > max_words {
            return Err(Error::runtime("GPU count groups exceed buffer limit"));
        }
        let chunk_rows = max_words.min(limits.max_compute_workgroups_per_dimension as usize * 64);
        if chunk_rows == 0 {
            return Err(Error::runtime("GPU limits cannot hold count input"));
        }
        let mut result = vec![0i64; groups];
        if ids.is_empty() {
            return Ok(result);
        }
        let kernel =
            self.builtin_kernel(|k| &mut k.count, include_str!("shaders/count.wgsl"), "main")?;
        for chunk in ids.chunks(chunk_rows) {
            let input = self.storage_buffer(bytemuck::cast_slice(chunk))?;
            let output = self.zeroed_storage_buffer((groups * 4) as u64)?;
            let group = self.checked(|device, _| {
                device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("group count"),
                    layout: &kernel.bind_group_layout(0),
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: input.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: output.as_entire_binding(),
                        },
                    ],
                })
            })?;
            self.dispatch(
                &kernel,
                &[&group],
                [(chunk.len() as u32).div_ceil(64), 1, 1],
            )?;
            self.count_dispatches
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let bytes = self.read_buffer(&output)?;
            for (total, &count) in result
                .iter_mut()
                .zip(bytemuck::cast_slice::<u8, u32>(&bytes))
            {
                *total += count as i64;
            }
        }
        Ok(result)
    }
}
impl GpuCompute {
    /// Successfully submitted join build/probe/matching dispatches.
    pub fn join_dispatches(&self) -> u64 {
        self.join_dispatches
            .load(std::sync::atomic::Ordering::Relaxed)
    }
    /// Match dictionary-encoded join keys (0 = missing). Matrix tiles are bounded
    /// by buffer/dispatch limits. Hits preserve left order, then right order.
    pub(crate) fn join_matches(
        &self,
        left: &[u32],
        right: &[u32],
    ) -> Result<Vec<Vec<usize>>, Error> {
        let mut hits = vec![Vec::new(); left.len()];
        if left.is_empty() || right.is_empty() {
            return Ok(hits);
        }
        let limits = self.device().limits();
        let max_words = (limits.max_storage_buffer_binding_size as usize)
            .min(limits.max_buffer_size as usize)
            / 4;
        let max_dispatch = limits.max_compute_workgroups_per_dimension as usize * 64;
        let left_rows = 64usize.min(max_words).min(max_dispatch);
        if left_rows == 0 {
            return Err(Error::runtime("GPU limits cannot hold join input"));
        }
        let kernel =
            self.builtin_kernel(|k| &mut k.join, include_str!("shaders/join.wgsl"), "main")?;
        for (left_tile, left_keys) in left.chunks(left_rows).enumerate() {
            let left_buffer = self.storage_buffer(bytemuck::cast_slice(left_keys))?;
            let right_rows = 4096usize
                .min(max_words / left_keys.len())
                .min(max_dispatch / left_keys.len());
            for (right_tile, right_keys) in right.chunks(right_rows).enumerate() {
                let right_buffer = self.storage_buffer(bytemuck::cast_slice(right_keys))?;
                let output =
                    self.zeroed_storage_buffer((left_keys.len() * right_keys.len() * 4) as u64)?;
                let group = self.checked(|device, _| {
                    let entries = bind_entries([&left_buffer, &right_buffer, &output]);
                    device.create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some("join tile"),
                        layout: &kernel.bind_group_layout(0),
                        entries: &entries,
                    })
                })?;
                self.dispatch(
                    &kernel,
                    &[&group],
                    [((output.size() / 4) as u32).div_ceil(64), 1, 1],
                )?;
                self.join_dispatches
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let bytes = self.read_buffer(&output)?;
                for (pair, &matched) in bytemuck::cast_slice::<u8, u32>(&bytes).iter().enumerate() {
                    if matched != 0 {
                        let l = left_tile * left_rows + pair / right_keys.len();
                        let r = right_tile * right_rows + pair % right_keys.len();
                        hits[l].push(r);
                    }
                }
            }
        }
        Ok(hits)
    }
}
impl GpuCompute {
    /// ID joins use an atomic dense lookup table. Last duplicate wins, just as
    /// on CPU. Large dictionaries use the bounded matrix kernel instead.
    pub(crate) fn join_id_matches(
        &self,
        left: &[u32],
        right: &[u32],
    ) -> Result<Vec<Option<usize>>, Error> {
        if left.is_empty() || right.is_empty() {
            return Ok(vec![None; left.len()]);
        }
        if right.len() >= u32::MAX as usize {
            return Err(Error::runtime("GPU ID join right rows exceed index range"));
        }
        let limits = self.device().limits();
        let max_words = (limits.max_storage_buffer_binding_size as usize)
            .min(limits.max_buffer_size as usize)
            / 4;
        let groups = left.iter().chain(right).copied().max().unwrap_or(0) as usize + 1;
        if groups > max_words {
            return Ok(self
                .join_matches(left, right)?
                .into_iter()
                .map(|hits| hits.last().copied())
                .collect());
        }
        let chunk_rows = max_words.min(limits.max_compute_workgroups_per_dimension as usize * 64);
        if chunk_rows == 0 {
            return Err(Error::runtime("GPU limits cannot hold ID join input"));
        }
        let source = include_str!("shaders/join_id.wgsl");
        let build = self.builtin_kernel(|k| &mut k.join_id_build, source, "build")?;
        let probe = self.builtin_kernel(|k| &mut k.join_id_probe, source, "probe")?;
        let lookup = self.zeroed_storage_buffer((groups * 4) as u64)?;
        for (tile, keys) in right.chunks(chunk_rows).enumerate() {
            let input = self.storage_buffer(bytemuck::cast_slice(keys))?;
            let bias = (tile * chunk_rows) as u32;
            let params = self.storage_buffer(bytemuck::bytes_of(&bias))?;
            let group = self.checked(|device, _| {
                device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("ID join build"),
                    layout: &build.bind_group_layout(0),
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: input.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: lookup.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: params.as_entire_binding(),
                        },
                    ],
                })
            })?;
            self.dispatch(&build, &[&group], [(keys.len() as u32).div_ceil(64), 1, 1])?;
            self.join_dispatches
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let mut result = Vec::with_capacity(left.len());
        for keys in left.chunks(chunk_rows) {
            let input = self.storage_buffer(bytemuck::cast_slice(keys))?;
            let output = self.zeroed_storage_buffer((keys.len() * 4) as u64)?;
            let group = self.checked(|device, _| {
                device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("ID join probe"),
                    layout: &probe.bind_group_layout(0),
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: input.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: lookup.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 3,
                            resource: output.as_entire_binding(),
                        },
                    ],
                })
            })?;
            self.dispatch(&probe, &[&group], [(keys.len() as u32).div_ceil(64), 1, 1])?;
            self.join_dispatches
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let bytes = self.read_buffer(&output)?;
            result.extend(
                bytemuck::cast_slice::<u8, u32>(&bytes)
                    .iter()
                    .map(|&value| {
                        if value == 0 {
                            None
                        } else {
                            Some(value as usize - 1)
                        }
                    }),
            );
        }
        Ok(result)
    }
}

impl GpuCompute {
    /// Successfully submitted stable merge-sort passes.
    pub fn sort_dispatches(&self) -> u64 {
        self.sort_dispatches
            .load(std::sync::atomic::Ordering::Relaxed)
    }
    /// Stable GPU merge sort over scalar cell keys; returns original row indices.
    pub(crate) fn sort_indices(
        &self,
        cells: &[&crate::Cell],
        desc: bool,
    ) -> Result<Vec<usize>, Error> {
        use crate::Cell;
        if cells.len() < 2 {
            return Ok((0..cells.len()).collect());
        }
        let limits = self.device().limits();
        let max_words = (limits.max_storage_buffer_binding_size as usize)
            .min(limits.max_buffer_size as usize)
            / 4;
        if cells.len() > max_words / 5 || cells.len() > u32::MAX as usize / 2 {
            return Err(Error::runtime("GPU sort keys exceed buffer limits"));
        }
        if cells.len().div_ceil(64) > limits.max_compute_workgroups_per_dimension as usize {
            return Err(Error::runtime("GPU sort exceeds dispatch limits"));
        }
        let mut keys = Vec::with_capacity(cells.len() * 5);
        let mut text = Vec::new();
        let ordered_float = |v: f64| -> u64 {
            let v = if v == 0.0 { 0.0 } else { v };
            let bits = v.to_bits();
            if bits >> 63 != 0 {
                !bits
            } else {
                bits ^ (1u64 << 63)
            }
        };
        for cell in cells {
            let mut compact_buf: Option<String> = None;
            let (kind, value, word3, str_ref) = match cell {
                Cell::Null => (0u32, 0u64, 0u32, None),
                Cell::Text(s) => (1, 0, 0, Some(s.as_ref())),
                Cell::SmallText(s) => (1, 0, 0, Some(s.as_str())),
                Cell::Bool(b) => (2, *b as u64, 0, None),
                Cell::Vec(_) => {
                    let s = compact_buf.insert(cell.compact());
                    (3, 0, 0, Some(s.as_str()))
                }
                Cell::Int(orig) | Cell::Time(orig) => {
                    let n = *orig as f64;
                    let key = ordered_float(n);
                    let approx = n as i128;
                    let tie = (i128::from(*orig) - approx)
                        .clamp(i128::from(i32::MIN) + 2, i128::from(i32::MAX) - 1)
                        as i32;
                    let tie_u32 = (tie as u32) ^ (1u32 << 31);
                    (4, key, tie_u32, None)
                }
                Cell::Float(v) => {
                    if v.is_nan() {
                        (5, 0, 0, None)
                    } else {
                        (4, ordered_float(*v), 1u32 << 31, None)
                    }
                }
            };
            let offset = text.len();
            let length = str_ref.map_or(0, str::len);
            if length > max_words.saturating_sub(offset) {
                return Err(Error::runtime("GPU sort text exceeds buffer limits"));
            }
            if let Some(s) = str_ref {
                text.extend(s.bytes().map(u32::from));
            }
            keys.extend([
                kind,
                (value >> 32) as u32,
                value as u32,
                if str_ref.is_some() {
                    offset as u32
                } else {
                    word3
                },
                length as u32,
            ]);
        }
        if text.is_empty() {
            text.push(0);
        }
        self.sort_encoded(&keys, &text, cells.len(), desc)
    }
    /// Exact integer ranking; unlike scalar mixed-number sorting, no f64 conversion.
    pub(crate) fn rank_i64(&self, scores: &[i64]) -> Result<Vec<usize>, Error> {
        let keys: Vec<u32> = scores
            .iter()
            .flat_map(|&score| {
                let key = (score as u64) ^ (1u64 << 63);
                [4, (key >> 32) as u32, key as u32, 0, 0]
            })
            .collect();
        self.sort_encoded(&keys, &[0], scores.len(), true)
    }
    fn sort_encoded(
        &self,
        keys: &[u32],
        text: &[u32],
        rows: usize,
        desc: bool,
    ) -> Result<Vec<usize>, Error> {
        if rows < 2 {
            return Ok((0..rows).collect());
        }
        let limits = self.device().limits();
        let max_words = (limits.max_storage_buffer_binding_size as usize)
            .min(limits.max_buffer_size as usize)
            / 4;
        if rows > max_words / 5 || rows > u32::MAX as usize / 2 {
            return Err(Error::runtime("GPU sort keys exceed buffer limits"));
        }
        if rows.div_ceil(64) > limits.max_compute_workgroups_per_dimension as usize {
            return Err(Error::runtime("GPU sort exceeds dispatch limits"));
        }
        let keys = self.storage_buffer(bytemuck::cast_slice(keys))?;
        let text = self.storage_buffer(bytemuck::cast_slice(text))?;
        let indices: Vec<u32> = (0..rows as u32).collect();
        let source = self.storage_buffer(bytemuck::cast_slice(&indices))?;
        let target = self.zeroed_storage_buffer((indices.len() * 4) as u64)?;
        let kernel =
            self.builtin_kernel(|k| &mut k.sort, include_str!("shaders/sort.wgsl"), "main")?;
        let mut pass_params: Vec<[u32; 4]> = Vec::with_capacity(32);
        let mut width = 1u32;
        while (width as usize) < rows {
            pass_params.push([width, desc as u32, 0, 0]);
            width *= 2;
        }
        let num_passes = pass_params.len();
        let workgroups = (rows as u32).div_ceil(64);
        self.checked(|device, queue| {
            let params = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("sort parameters"),
                size: 16,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let staging = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("sort pass staging"),
                contents: bytemuck::cast_slice(&pass_params),
                usage: wgpu::BufferUsages::COPY_SRC,
            });
            let entries_ab = bind_entries([&source, &target, &keys, &text, &params]);
            let group_ab = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("stable merge sort A->B"),
                layout: &kernel.bind_group_layout(0),
                entries: &entries_ab,
            });
            let entries_ba = bind_entries([&target, &source, &keys, &text, &params]);
            let group_ba = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("stable merge sort B->A"),
                layout: &kernel.bind_group_layout(0),
                entries: &entries_ba,
            });
            let mut encoder = device.create_command_encoder(&Default::default());
            for pass_idx in 0..num_passes {
                encoder.copy_buffer_to_buffer(&staging, (pass_idx * 16) as u64, &params, 0, 16);
                let active_group = if pass_idx % 2 == 0 {
                    &group_ab
                } else {
                    &group_ba
                };
                let mut pass = encoder.begin_compute_pass(&Default::default());
                pass.set_pipeline(&kernel.pipeline);
                pass.set_bind_group(0, active_group, &[]);
                pass.dispatch_workgroups(workgroups, 1, 1);
            }
            queue.submit([encoder.finish()])
        })?;
        self.sort_dispatches
            .fetch_add(num_passes as u64, std::sync::atomic::Ordering::Relaxed);
        let final_source = if num_passes % 2 == 0 {
            &source
        } else {
            &target
        };
        let bytes = self.read_buffer(final_source)?;
        Ok(bytemuck::cast_slice::<u8, u32>(&bytes)
            .iter()
            .map(|&v| v as usize)
            .collect())
    }
}

impl GpuCompute {
    /// Successfully submitted binary64 group sum dispatches.
    pub fn sum_dispatches(&self) -> u64 {
        self.sum_dispatches
            .load(std::sync::atomic::Ordering::Relaxed)
    }
    /// Source-order IEEE-754 binary64 sums, including on devices without native f64.
    pub fn group_sums(
        &self,
        ids: &[u32],
        values: &[f64],
        groups: usize,
    ) -> Result<Vec<f64>, Error> {
        Ok(self
            .group_sums_compensated(ids, values, groups)?
            .into_iter()
            .map(|[sum, _]| sum)
            .collect())
    }

    fn run_group_accum_chunks<V: Copy>(
        &self,
        ids: &[u32],
        values: &[V],
        groups: usize,
        chunk_rows: usize,
        kernel: &ComputeKernel,
        label: &'static str,
        counter: &std::sync::atomic::AtomicU64,
        mut pack: impl FnMut(u32, V) -> [u32; 3],
    ) -> Result<Vec<u8>, Error> {
        let output = self.zeroed_storage_buffer((groups * 16) as u64)?;
        let mut words = Vec::with_capacity(ids.len().min(chunk_rows) * 3);
        let wg = groups.div_ceil(64) as u32;
        for (id_chunk, value_chunk) in ids.chunks(chunk_rows).zip(values.chunks(chunk_rows)) {
            words.clear();
            for (&id, &value) in id_chunk.iter().zip(value_chunk) {
                words.extend_from_slice(&pack(id, value));
            }
            let input = self.storage_buffer(bytemuck::cast_slice(&words))?;
            let bind = self.checked(|device, _| {
                let entries = bind_entries([&input, &output]);
                device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some(label),
                    layout: &kernel.bind_group_layout(0),
                    entries: &entries,
                })
            })?;
            self.dispatch(kernel, &[&bind], [wg, 1, 1])?;
            counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        self.read_buffer(&output)
    }

    /// Per-group `[sum, compensation]`: the plain left-to-right binary64 sum together
    /// with the Neumaier compensation the CPU's `ExactSum` keeps, computed with the same
    /// operations in the same order, so `sum + compensation` matches it bit for bit.
    pub(crate) fn group_sums_compensated(
        &self,
        ids: &[u32],
        values: &[f64],
        groups: usize,
    ) -> Result<Vec<[f64; 2]>, Error> {
        if ids.len() != values.len() || ids.iter().any(|&id| id as usize >= groups) {
            return Err(Error::runtime("GPU sum invalid groups or value count"));
        }
        if groups == 0 {
            return Ok(Vec::new());
        }
        let limits = self.device().limits();
        let max_bytes =
            (limits.max_storage_buffer_binding_size as usize).min(limits.max_buffer_size as usize);
        if groups > max_bytes / 16
            || groups.div_ceil(64) > limits.max_compute_workgroups_per_dimension as usize
        {
            return Err(Error::runtime("GPU sum groups exceed device limits"));
        }
        let chunk_rows = (max_bytes / 12).min(4096);
        if chunk_rows == 0 {
            return Err(Error::runtime("GPU limits cannot hold sum input"));
        }
        if ids.is_empty() {
            return Ok(vec![[0.0, 0.0]; groups]);
        }
        let kernel =
            self.builtin_kernel(|k| &mut k.sum, include_str!("shaders/sum.wgsl"), "main")?;
        let bytes = self.run_group_accum_chunks(
            ids,
            values,
            groups,
            chunk_rows,
            &kernel,
            "binary64 group sum",
            &self.sum_dispatches,
            |id, value| {
                let bits = value.to_bits();
                [id, bits as u32, (bits >> 32) as u32]
            },
        )?;
        let word = |lo: u32, hi: u32| f64::from_bits((lo as u64) | ((hi as u64) << 32));
        Ok(bytemuck::cast_slice::<u8, [u32; 4]>(&bytes)
            .iter()
            .map(|&[lo, hi, clo, chi]| [word(lo, hi), word(clo, chi)])
            .collect())
    }
}

impl GpuCompute {
    /// Submitted graph edge membership dispatches.
    pub fn graph_dispatches(&self) -> u64 {
        self.graph_dispatches
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// Internal resident unsigned binary64 integer scoring accumulator.
pub(crate) struct GpuWeightAccumulator<'a> {
    gpu: &'a GpuCompute,
    kernel: Option<ComputeKernel>,
    chunks: Vec<wgpu::Buffer>,
    chunk_rows: usize,
    rows: usize,
}
impl GpuCompute {
    pub fn weight_dispatches(&self) -> u64 {
        self.weight_dispatches
            .load(std::sync::atomic::Ordering::Relaxed)
    }
    pub(crate) fn weight_accumulator(
        &self,
        rows: usize,
    ) -> Result<GpuWeightAccumulator<'_>, Error> {
        let limits = self.device().limits();
        let chunk_rows = ((limits.max_storage_buffer_binding_size as usize)
            .min(limits.max_buffer_size as usize)
            / 8)
        .min(limits.max_compute_workgroups_per_dimension as usize * 64);
        if rows > 0
            && (chunk_rows == 0
                || limits.max_storage_buffer_binding_size < 16
                || limits.max_buffer_size < 16)
        {
            return Err(Error::runtime("GPU limits cannot hold scoring accumulator"));
        }
        let mut chunks = Vec::new();
        let kernel = if rows == 0 {
            None
        } else {
            for start in (0..rows).step_by(chunk_rows) {
                chunks
                    .push(self.zeroed_storage_buffer(((rows - start).min(chunk_rows) * 8) as u64)?);
            }
            Some(self.builtin_kernel(
                |k| &mut k.weights,
                include_str!("shaders/weights.wgsl"),
                "main",
            )?)
        };
        Ok(GpuWeightAccumulator {
            gpu: self,
            kernel,
            chunks,
            chunk_rows,
            rows,
        })
    }
}
impl GpuWeightAccumulator<'_> {
    #[cfg(test)]
    fn add(&mut self, mask: &[bool], weight: u32) -> Result<(), Error> {
        if mask.len() != self.rows {
            return Err(Error::runtime("GPU scoring mask length mismatch"));
        }
        if self.rows == 0 {
            return Ok(());
        }
        for (tile, values) in mask.chunks(self.chunk_rows).enumerate() {
            let words: Vec<u32> = values.iter().map(|&hit| u32::from(hit)).collect();
            let input = self.gpu.storage_buffer(bytemuck::cast_slice(&words))?;
            self.add_buffer(&input, tile * self.chunk_rows, values.len(), weight)?;
        }
        Ok(())
    }
    fn add_buffer(
        &mut self,
        mask: &wgpu::Buffer,
        start: usize,
        count: usize,
        weight: u32,
    ) -> Result<(), Error> {
        if start.checked_add(count).is_none_or(|end| end > self.rows)
            || count > mask.size() as usize / 4
        {
            return Err(Error::runtime("GPU scoring mask range mismatch"));
        }
        let Some(kernel) = &self.kernel else {
            return Ok(());
        };
        if weight == 0 {
            return Ok(());
        }
        for (tile, output) in self.chunks.iter().enumerate() {
            let tile_start = tile * self.chunk_rows;
            let begin = start.max(tile_start);
            let end = (start + count).min(tile_start + output.size() as usize / 8);
            if begin >= end {
                continue;
            }
            let params = [
                weight,
                (begin - start) as u32,
                (begin - tile_start) as u32,
                (end - begin) as u32,
            ];
            let params = self.gpu.storage_buffer(bytemuck::cast_slice(&params))?;
            let group = self.gpu.checked(|device, _| {
                let entries = bind_entries([mask, &params, output]);
                device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("resident score weights"),
                    layout: &kernel.bind_group_layout(0),
                    entries: &entries,
                })
            })?;
            self.gpu
                .dispatch(kernel, &[&group], [(end - begin).div_ceil(64) as u32, 1, 1])?;
            self.gpu
                .weight_dispatches
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(())
    }
    pub(crate) fn finish(self) -> Result<Vec<i64>, Error> {
        let mut result = Vec::with_capacity(self.rows);
        for buffer in &self.chunks {
            let bytes = self.gpu.read_buffer(buffer)?;
            for &[low, high] in bytemuck::cast_slice::<u8, [u32; 2]>(&bytes) {
                let score = i64::try_from((low as u64) | ((high as u64) << 32))
                    .map_err(|_| Error::runtime("GPU scoring overflow"))?;
                result.push(score);
            }
        }
        Ok(result)
    }
}

#[cfg(test)]
mod weight_tests {
    use super::*;
    #[test]
    #[ignore = "requires a hardware GPU"]
    fn resident_weights_carry_across_limbs_tiles_and_masks() {
        let mut options = GpuOptions::default();
        options.limits.max_storage_buffer_binding_size = 16;
        let gpu = GpuCompute::with_options(options).unwrap();
        let mut accumulator = gpu.weight_accumulator(5).unwrap();
        accumulator
            .add(&[true, false, true, false, true], u32::MAX)
            .unwrap();
        accumulator
            .add(&[true, true, true, false, false], 3)
            .unwrap();
        accumulator
            .add(&[false, true, true, true, false], 2)
            .unwrap();
        assert!(accumulator.add(&[false], 1).is_err());
        assert_eq!(
            accumulator.finish().unwrap(),
            [
                u32::MAX as i64 + 3,
                5,
                u32::MAX as i64 + 5,
                2,
                u32::MAX as i64
            ]
        );
        assert_eq!(gpu.weight_dispatches(), 9);
        assert!(
            gpu.weight_accumulator(0)
                .unwrap()
                .finish()
                .unwrap()
                .is_empty()
        );
    }
    #[test]
    #[ignore = "requires a hardware GPU"]
    fn resident_text_masks_cross_accumulator_tile_boundaries() {
        let mut options = GpuOptions::default();
        options.limits.max_storage_buffer_binding_size = 64;
        let gpu = GpuCompute::with_options(options).unwrap();
        let texts = [
            Some("a"),
            Some("ba"),
            None,
            Some(""),
            Some("a a"),
            Some("b"),
            Some("a"),
            Some("ba"),
            Some("a"),
            Some("b"),
            Some(""),
            Some("a"),
            Some("ba"),
            Some("a a"),
            None,
            Some("a"),
            Some("b"),
        ];
        let mut accumulator = gpu.weight_accumulator(texts.len()).unwrap();
        gpu.text_accumulate(&texts, "a", 0, &mut accumulator, 1)
            .unwrap();
        gpu.text_accumulate(&texts, "a", 3, &mut accumulator, 2)
            .unwrap();
        assert_eq!(
            accumulator.finish().unwrap(),
            [3, 1, 0, 0, 3, 0, 3, 1, 3, 0, 0, 3, 1, 3, 0, 3, 0]
        );
        assert!(gpu.weight_dispatches() > 6);
        let mut wrong_length = gpu.weight_accumulator(1).unwrap();
        assert!(
            gpu.text_accumulate(&texts, "a", 0, &mut wrong_length, 1)
                .is_err()
        );
    }
    #[test]
    #[ignore = "requires a hardware GPU"]
    fn integer_ranking_is_exact_above_f64_precision_and_stable_on_ties() {
        let gpu = GpuCompute::new().unwrap();
        let scores = [
            i64::MAX - 1,
            i64::MAX,
            9_007_199_254_740_992,
            9_007_199_254_740_993,
            -1,
            0,
            i64::MIN,
            i64::MAX,
            -2,
        ];
        let mut expected: Vec<_> = (0..scores.len()).collect();
        expected.sort_by_key(|&i| std::cmp::Reverse(scores[i]));
        assert_eq!(gpu.rank_i64(&scores).unwrap(), expected);
        assert!(gpu.sort_dispatches() > 0);
        assert!(gpu.rank_i64(&[]).unwrap().is_empty());
        assert_eq!(gpu.rank_i64(&[42]).unwrap(), [0]);
    }
    #[test]
    #[ignore = "requires a hardware GPU"]
    fn reciprocal_rank_weights_and_group_sums_match_binary64_bits() {
        let gpu = GpuCompute::new().unwrap();
        let mut denominators = vec![
            1u32,
            2,
            3,
            4,
            7,
            8,
            9,
            60,
            61,
            62,
            255,
            256,
            257,
            65535,
            65536,
            65537,
            u32::MAX - 1,
            u32::MAX,
        ];
        let mut state = 0x71488a13u32;
        for _ in 0..2048 {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            denominators.push(state.max(1));
        }
        let ids: Vec<u32> = (0..denominators.len() as u32).collect();
        let scores = gpu.group_rrf(&ids, &denominators, ids.len()).unwrap();
        for (&n, score) in denominators.iter().zip(scores) {
            assert_eq!(
                score.to_bits(),
                (1.0 / n as f64).to_bits(),
                "denominator {n}"
            );
        }
        let ids: Vec<u32> = (0..5003).map(|i| (i % 7) as u32).collect();
        let values: Vec<u32> = (0..5003).map(|i| (61 + i % 503) as u32).collect();
        let mut expected = vec![0.0f64; 7];
        for (&id, &denominator) in ids.iter().zip(&values) {
            expected[id as usize] += 1.0 / denominator as f64;
        }
        let actual = gpu.group_rrf(&ids, &values, 7).unwrap();
        assert_eq!(
            actual.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
            expected.iter().map(|v| v.to_bits()).collect::<Vec<_>>()
        );
        assert!(gpu.rrf_dispatches() >= 3);
        assert!(gpu.group_rrf(&[0], &[0], 1).is_err());
        assert!(gpu.group_rrf(&[1], &[61], 1).is_err());
        let mut options = GpuOptions::default();
        options.limits.max_storage_buffer_binding_size = 16;
        let small = GpuCompute::with_options(options).unwrap();
        let actual = small.group_rrf(&[0, 1, 0], &[61, 62, 63], 2).unwrap();
        assert_eq!(actual[0].to_bits(), (1.0f64 / 61.0 + 1.0 / 63.0).to_bits());
        assert_eq!(actual[1].to_bits(), (1.0f64 / 62.0).to_bits());
        assert_eq!(small.rrf_dispatches(), 3);
    }
}

impl GpuCompute {
    pub fn rrf_dispatches(&self) -> u64 {
        self.rrf_dispatches
            .load(std::sync::atomic::Ordering::Relaxed)
    }
    pub(crate) fn group_rrf(
        &self,
        ids: &[u32],
        values: &[u32],
        groups: usize,
    ) -> Result<Vec<f64>, Error> {
        if ids.len() != values.len() || ids.iter().any(|&id| id as usize >= groups) {
            return Err(Error::runtime("GPU RRF invalid groups or value count"));
        }
        if groups == 0 {
            return Ok(Vec::new());
        }
        if values.contains(&0) {
            return Err(Error::runtime("GPU RRF denominator must be positive"));
        }
        let limits = self.device().limits();
        let max_bytes =
            (limits.max_storage_buffer_binding_size as usize).min(limits.max_buffer_size as usize);
        if groups > max_bytes / 16
            || groups.div_ceil(64) > limits.max_compute_workgroups_per_dimension as usize
        {
            return Err(Error::runtime("GPU RRF groups exceed device limits"));
        }
        let chunk_rows = (max_bytes / 12).min(4096);
        if chunk_rows == 0 {
            return Err(Error::runtime("GPU limits cannot hold RRF input"));
        }
        if ids.is_empty() {
            return Ok(vec![0.0; groups]);
        }
        let kernel =
            self.builtin_kernel(|k| &mut k.rrf, include_str!("shaders/sum.wgsl"), "rrf")?;
        // Entries are 16 bytes (the sum kernel's total and compensation); RRF uses the first half.
        let bytes = self.run_group_accum_chunks(
            ids,
            values,
            groups,
            chunk_rows,
            &kernel,
            "binary64 rank fusion",
            &self.rrf_dispatches,
            |id, value| [id, value, 0],
        )?;
        Ok(bytemuck::cast_slice::<u8, [u32; 4]>(&bytes)
            .iter()
            .map(|&[lo, hi, _, _]| f64::from_bits((lo as u64) | ((hi as u64) << 32)))
            .collect())
    }
}

impl GpuCompute {
    pub fn regex_dispatches(&self) -> u64 {
        self.regex_dispatches
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl GpuCompute {
    pub(crate) fn walk_graph(
        &self,
        edges: &[[u32; 4]],
        seeds: &[u32],
        nodes: usize,
        identities: usize,
        depth: u32,
        graph: bool,
    ) -> Result<Vec<usize>, Error> {
        if edges.is_empty() || seeds.is_empty() {
            return Ok(Vec::new());
        }
        if seeds.iter().any(|&id| id as usize >= nodes)
            || edges.iter().any(|edge| {
                edge[0] as usize >= nodes
                    || edge[1] as usize >= nodes
                    || edge[2] as usize >= identities
            })
        {
            return Err(Error::runtime("GPU graph walk identity out of bounds"));
        }
        let max_bytes = (self.device().limits().max_storage_buffer_binding_size as usize)
            .min(self.device().limits().max_buffer_size as usize);
        let state_words = nodes
            .checked_mul(4)
            .and_then(|n| n.checked_add(identities))
            .ok_or_else(|| Error::runtime("GPU walk size overflow"))?;
        let output_words = if graph { 301 } else { nodes + 1 };
        if edges.len() > max_bytes / 16
            || state_words > max_bytes / 4
            || output_words > max_bytes / 4
            || seeds.len() + 4 > max_bytes / 4
        {
            return Err(Error::runtime("GPU graph walk exceeds buffer limits"));
        }
        let kernel =
            self.builtin_kernel(|k| &mut k.walk, include_str!("shaders/walk.wgsl"), "main")?;
        let edge_buffer = self.storage_buffer(bytemuck::cast_slice(edges))?;
        let mut params = vec![nodes as u32, depth, graph as u32, 0];
        params.extend(seeds);
        let params = self.storage_buffer(bytemuck::cast_slice(&params))?;
        let state = self.zeroed_storage_buffer((state_words * 4) as u64)?;
        let output = self.zeroed_storage_buffer((output_words * 4) as u64)?;
        let group = self.checked(|device, _| {
            let entries = bind_entries([&edge_buffer, &params, &state, &output]);
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("resident graph walk"),
                layout: &kernel.bind_group_layout(0),
                entries: &entries,
            })
        })?;
        self.dispatch(&kernel, &[&group], [1, 1, 1])?;
        self.graph_dispatches
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let bytes = self.read_buffer(&output)?;
        let words = bytemuck::cast_slice::<u8, u32>(&bytes);
        Ok(if graph {
            words[1..1 + words[0] as usize]
                .iter()
                .map(|&i| i as usize)
                .collect()
        } else {
            words[1..]
                .iter()
                .enumerate()
                .filter_map(|(i, &hit)| (hit != 0).then_some(i))
                .collect()
        })
    }
}

#[cfg(test)]
mod walk_tests {
    use super::*;
    #[test]
    #[ignore = "requires a hardware GPU"]
    fn resident_walk_preserves_cycles_duplicates_and_reports_limits() {
        let mut options = GpuOptions::default();
        options.limits.max_storage_buffer_binding_size = 64;
        let gpu = GpuCompute::with_options(options).unwrap();
        let edges = [[0, 1, 0, 0], [1, 2, 1, 0], [2, 0, 2, 0], [0, 1, 0, 0]];
        assert_eq!(gpu.walk_graph(&edges, &[0], 3, 3, 1, false).unwrap(), [1]);
        assert_eq!(
            gpu.walk_graph(&edges, &[0], 3, 3, 3, false).unwrap(),
            [1, 2]
        );
        assert!(
            gpu.walk_graph(&edges, &[0], 3, 3, 3, true)
                .unwrap_err()
                .to_string()
                .contains("exceeds buffer limits")
        );
        assert!(gpu.walk_graph(&edges, &[3], 3, 3, 3, false).is_err());
        assert!(
            gpu.walk_graph(&edges, &[], 3, 3, 3, true)
                .unwrap()
                .is_empty()
        );
        let gpu = GpuCompute::new().unwrap();
        assert_eq!(
            gpu.walk_graph(&edges, &[0], 3, 3, 3, true).unwrap(),
            [0, 1, 2]
        );
    }
}

impl GpuCompute {
    pub(crate) fn match_dfs(
        &self,
        edges: &[[u32; 4]],
        eligible: &[u32],
        start: u32,
        min_depth: u32,
        max_depth: u32,
        limit: usize,
    ) -> Result<Vec<(usize, usize)>, Error> {
        if edges.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        if max_depth > 3
            || min_depth == 0
            || min_depth > max_depth
            || start as usize >= eligible.len()
            || edges
                .iter()
                .any(|e| e[0] as usize >= eligible.len() || e[1] as usize >= eligible.len())
        {
            return Err(Error::runtime("GPU match invalid traversal parameters"));
        }
        let max_bytes = (self.device().limits().max_storage_buffer_binding_size as usize)
            .min(self.device().limits().max_buffer_size as usize);
        let stack_words = edges
            .len()
            .checked_mul(max_depth as usize)
            .and_then(|n| n.checked_add(1))
            .and_then(|n| n.checked_mul(6))
            .ok_or_else(|| Error::runtime("GPU match stack size overflow"))?;
        let output_words = limit
            .checked_mul(2)
            .and_then(|n| n.checked_add(2))
            .ok_or_else(|| Error::runtime("GPU match output size overflow"))?;
        if edges.len() > max_bytes / 16
            || stack_words > max_bytes / 4
            || eligible.len() + 4 > max_bytes / 4
            || output_words > max_bytes / 4
        {
            return Err(Error::runtime("GPU match exceeds buffer limits"));
        }
        let kernel = self.builtin_kernel(
            |k| &mut k.match_dfs,
            include_str!("shaders/match.wgsl"),
            "main",
        )?;
        let edges = self.storage_buffer(bytemuck::cast_slice(edges))?;
        let mut params = vec![start, min_depth, max_depth, limit as u32];
        params.extend(eligible);
        let params = self.storage_buffer(bytemuck::cast_slice(&params))?;
        let stack = self.zeroed_storage_buffer((stack_words * 4) as u64)?;
        let output = self.zeroed_storage_buffer((output_words * 4) as u64)?;
        let group = self.checked(|device, _| {
            let entries = bind_entries([&edges, &params, &stack, &output]);
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("match DFS"),
                layout: &kernel.bind_group_layout(0),
                entries: &entries,
            })
        })?;
        self.dispatch(&kernel, &[&group], [1, 1, 1])?;
        self.graph_dispatches
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let bytes = self.read_buffer(&output)?;
        let words = bytemuck::cast_slice::<u8, u32>(&bytes);
        if words[1] != 0 {
            return Err(Error::runtime("GPU match stack overflow"));
        }
        let pairs: &[[u32; 2]] = bytemuck::cast_slice(&words[2..2 + words[0] as usize * 2]);
        Ok(pairs
            .iter()
            .map(|&p| (p[0] as usize, p[1] as usize))
            .collect())
    }
}

#[cfg(test)]
mod match_tests {
    use super::*;
    #[test]
    #[ignore = "requires a hardware GPU"]
    fn dfs_preserves_lifo_paths_unresolved_nodes_depth_and_limits() {
        let gpu = GpuCompute::new().unwrap();
        let edges = [
            [0, 1, 0, 0],
            [0, 2, 0, 0],
            [1, 3, 0, 0],
            [2, 3, 0, 0],
            [3, 0, 0, 0],
            [0, 1, 0, 0],
        ];
        assert_eq!(
            gpu.match_dfs(&edges, &[1, 1, 1, 1], 0, 1, 3, 300).unwrap(),
            [(1, 5), (3, 2), (2, 1), (3, 3), (1, 0), (3, 2)]
        );
        assert_eq!(
            gpu.match_dfs(&edges, &[1, 0, 1, 1], 0, 1, 3, 300).unwrap(),
            [(3, 2), (2, 1), (3, 3), (3, 2)]
        );
        assert_eq!(
            gpu.match_dfs(&edges, &[1, 1, 1, 1], 0, 2, 3, 300).unwrap(),
            [(3, 2), (3, 3), (3, 2)]
        );
        assert_eq!(
            gpu.match_dfs(&edges, &[1, 1, 1, 1], 0, 1, 3, 2).unwrap(),
            [(1, 5), (3, 2)]
        );
        assert!(
            gpu.match_dfs(&edges, &[1, 1, 1, 1], 0, 1, 3, 0)
                .unwrap()
                .is_empty()
        );
        assert!(gpu.match_dfs(&edges, &[1, 1, 1, 1], 0, 1, 4, 300).is_err());
        let mut options = GpuOptions::default();
        options.limits.max_storage_buffer_binding_size = 256;
        let small = GpuCompute::with_options(options).unwrap();
        assert!(
            small
                .match_dfs(&edges, &[1, 1, 1, 1], 0, 1, 3, 3)
                .unwrap_err()
                .to_string()
                .contains("exceeds buffer limits")
        );
        assert_eq!(
            small.match_dfs(&edges, &[1, 1, 1, 1], 0, 1, 1, 3).unwrap(),
            [(1, 5), (2, 1), (1, 0)]
        );
    }
}
