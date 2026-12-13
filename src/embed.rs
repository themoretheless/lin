//! In-process embedders for `search vec` / `search hybrid`.
//!
//! Default is a deterministic feature-hash embedder sized from `embed_id`
//! (`…/768` → dim 768). It is **not** a neural model — swap via
//! [`crate::exec::Db::with_embedder`] when a real backend is available.

use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, OnceLock};

use rustc_hash::{FxHashMap, FxHasher};

/// Text → dense vector. Must be `Send + Sync` for [`crate::exec::ReadDb`] sharing.
pub trait Embedder: Send + Sync {
    /// Stable identity (should match [`crate::catalog::Catalog::embed_id`] when active).
    fn id(&self) -> &str;
    /// Nominal vector dimension produced by this embedder.
    ///
    /// By default (`Db::strict_embed_dim() == false`), `dim()` acts as an advisory capacity
    /// and WAL pre-encoding hint so mixed-dimension vector corpora remain valid; enable
    /// [`crate::exec::Db::with_strict_embed_dim`] to reject any vector whose length differs
    /// from `dim()`.
    fn dim(&self) -> usize;
    fn embed(&self, text: &str) -> Arc<[f32]>;

    /// Embed a slab. Implementations may reuse scratch buffers or issue a
    /// backend-native batch; output order and length must match `texts`.
    fn embed_batch(&self, texts: &[&str]) -> Vec<Arc<[f32]>> {
        texts.iter().map(|text| self.embed(text)).collect()
    }

    /// Return owned vectors while preserving existing batch overrides.
    fn embed_batch_owned(&self, texts: &[&str]) -> Vec<Vec<f32>> {
        self.embed_batch(texts)
            .into_iter()
            .map(|v| v.as_ref().to_vec())
            .collect()
    }

    /// Embed a sequence of rows. Default implementation extracts row text
    /// and delegates to `embed_batch`.
    fn embed_rows(&self, rows: &[&crate::store::Row]) -> Vec<Arc<[f32]>> {
        let texts = rows.iter().map(|r| row_embed_text(r)).collect::<Vec<_>>();
        let refs = texts.iter().map(|t| t.as_ref()).collect::<Vec<_>>();
        self.embed_batch(&refs)
    }

    /// Embed a contiguous mutable slice of rows in-place when all rows need embedding.
    fn embed_rows_in_place(&self, _rows: &mut [crate::store::Row]) -> bool {
        false
    }

    /// If this embedder is a local `HashingEmbedder`, returns `Some(dim)`.
    fn hashing_dim(&self) -> Option<usize> {
        None
    }

    /// Fallible strict single-text embedding used when strict remote failure handling is enabled (`LIN-1111`).
    fn try_embed_strict(&self, text: &str) -> Result<Arc<[f32]>, crate::error::Error> {
        Ok(self.embed(text))
    }

    /// Fallible strict batch embedding used when strict remote failure handling is enabled (`LIN-1111`).
    fn try_embed_batch_strict(
        &self,
        texts: &[&str],
    ) -> Result<Vec<Arc<[f32]>>, crate::error::Error> {
        let mut out = Vec::with_capacity(texts.len());
        for t in texts {
            out.push(self.try_embed_strict(t)?);
        }
        Ok(out)
    }

    /// True when DML / transaction auto-embedding must propagate [`Self::try_embed_batch_strict`] errors
    /// and roll back instead of substituting zero vectors (`LIN-1111`).
    fn is_strict_remote(&self) -> bool {
        false
    }

    /// Optional network model provider identifier checked against
    /// [`crate::security::CapabilityPolicy::check_network_model_allowed`] (`A-11`).
    fn network_provider(&self) -> Option<&str> {
        None
    }
}

/// Local hashing embedder (unigram + char trigrams → L2-normalized bag).
#[derive(Debug, Clone)]
pub struct HashingEmbedder {
    id: String,
    dim: usize,
}

impl HashingEmbedder {
    pub fn new(id: impl Into<String>, dim: usize) -> Self {
        let dim = dim.max(8);
        if dim == 768 {
            bigram_slots();
        }
        Self { id: id.into(), dim }
    }

    /// Parse `name/dim` (e.g. `nomic-embed-text/768`); default dim 768.
    pub fn from_embed_id(embed_id: &str) -> Self {
        let dim = embed_id
            .rsplit('/')
            .next()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(768)
            .max(8);
        Self::new(embed_id, dim)
    }
}

impl Embedder for HashingEmbedder {
    fn id(&self) -> &str {
        &self.id
    }

    fn dim(&self) -> usize {
        self.dim
    }

    fn embed(&self, text: &str) -> Arc<[f32]> {
        EMBED_SCRATCH.with(|cell| {
            let mut guard = cell.borrow_mut();
            let (scratch, lower, _) = &mut *guard;
            scratch.ensure_dim(self.dim);
            self.fill(scratch, crate::fts::lowercased(text, lower));
            scratch.finish()
        })
    }

    fn embed_batch(&self, texts: &[&str]) -> Vec<Arc<[f32]>> {
        let n = texts.len();
        if n < 4096 {
            return self.embed_batch_serial(texts);
        }
        let threads = std::thread::available_parallelism()
            .map(|p| p.get())
            .unwrap_or(1)
            .min(8)
            .min((n + 511) / 512);
        if threads <= 1 {
            return self.embed_batch_serial(texts);
        }
        let chunk_size = (n + threads - 1) / threads;
        let chunks: Vec<&[&str]> = texts.chunks(chunk_size).collect();
        let (first, rest) = chunks.split_first().unwrap();
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(rest.len());
            for &chunk in rest {
                handles.push(scope.spawn(move || self.embed_batch_serial(chunk)));
            }
            let mut out = Vec::with_capacity(n);
            out.extend(self.embed_batch_serial(first));
            for handle in handles {
                out.extend(handle.join().expect("embedding worker panicked"));
            }
            out
        })
    }

    fn embed_rows(&self, rows: &[&crate::store::Row]) -> Vec<Arc<[f32]>> {
        let n = rows.len();
        if n < 4096 {
            return self.embed_rows_serial(rows);
        }
        let threads = std::thread::available_parallelism()
            .map(|p| p.get())
            .unwrap_or(1)
            .min(8)
            .min((n + 511) / 512);
        if threads <= 1 {
            return self.embed_rows_serial(rows);
        }
        let chunk_size = (n + threads - 1) / threads;
        let chunks: Vec<&[&crate::store::Row]> = rows.chunks(chunk_size).collect();
        let (first, rest) = chunks.split_first().unwrap();
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(rest.len());
            for &chunk in rest {
                handles.push(scope.spawn(move || self.embed_rows_serial(chunk)));
            }
            let mut out = Vec::with_capacity(n);
            out.extend(self.embed_rows_serial(first));
            for handle in handles {
                out.extend(handle.join().expect("embedding worker panicked"));
            }
            out
        })
    }

    fn embed_rows_in_place(&self, rows: &mut [crate::store::Row]) -> bool {
        let n = rows.len();
        if n < 256 {
            self.embed_rows_slice_in_place(rows);
            return true;
        }
        if !embed_rows_in_place_pooled(self.dim, rows) {
            self.embed_rows_slice_in_place(rows);
        }
        true
    }

    fn hashing_dim(&self) -> Option<usize> {
        Some(self.dim)
    }
}

#[inline]
pub(crate) fn with_hashing_scratch<R>(dim: usize, f: impl FnOnce(&mut HashingBatch) -> R) -> R {
    EMBED_SCRATCH.with(|cell| {
        let mut guard = cell.borrow_mut();
        let (scratch, lower, text_buf) = &mut *guard;
        scratch.ensure_dim(dim);
        let mut batch = HashingBatch {
            embedder: HashingEmbedder {
                id: String::new(),
                dim,
            },
            scratch,
            lower,
            text_buf,
        };
        f(&mut batch)
    })
}

pub(crate) struct HashingBatch<'a> {
    embedder: HashingEmbedder,
    scratch: &'a mut Scratch,
    lower: &'a mut String,
    text_buf: &'a mut String,
}

impl HashingBatch<'_> {
    #[inline]
    pub(crate) fn embed_parts(&mut self, texts: [Option<&str>; 3]) -> Arc<[f32]> {
        let bytes: usize = texts.iter().flatten().map(|t| t.len()).sum();
        if bytes == 0 {
            return self.scratch.finish();
        }
        if let Some(first) = texts.iter().position(|t| t.is_some_and(|s| !s.is_empty()))
            && texts[first + 1..].iter().all(Option::is_none)
        {
            self.embedder.fill(
                self.scratch,
                crate::fts::lowercased(texts[first].unwrap(), self.lower),
            );
            return self.scratch.finish();
        }
        if texts.iter().flatten().all(|t| t.is_ascii()) {
            self.lower.clear();
            self.lower.reserve(bytes + 2);
            for text in texts.into_iter().flatten() {
                if !self.lower.is_empty() {
                    self.lower.push(' ');
                }
                self.lower.push_str(text);
            }
            self.lower.make_ascii_lowercase();
            self.embedder.fill(self.scratch, self.lower);
            return self.scratch.finish();
        }
        self.text_buf.clear();
        self.text_buf.reserve(bytes + 2);
        for text in texts.into_iter().flatten() {
            if !self.text_buf.is_empty() {
                self.text_buf.push(' ');
            }
            self.text_buf.push_str(text);
        }
        self.embedder.fill(
            self.scratch,
            crate::fts::lowercased(self.text_buf, self.lower),
        );
        self.scratch.finish()
    }
}

struct EmbedInPlaceJob {
    dim: usize,
    ptr: usize,
    len: usize,
}

struct EmbedPool {
    workers: Vec<std::sync::mpsc::SyncSender<EmbedInPlaceJob>>,
    /// One message per finished job: whether it ran to the end.
    done_rx: std::sync::mpsc::Receiver<bool>,
}

/// Waits for every dispatched job before the caller's rows can go away, including when
/// the caller unwinds: workers hold raw pointers into that slice.
struct EmbedDrain<'a> {
    done_rx: &'a std::sync::mpsc::Receiver<bool>,
    pending: usize,
    all_ok: bool,
}

impl EmbedDrain<'_> {
    fn wait(&mut self) {
        while self.pending > 0 {
            self.pending -= 1;
            match self.done_rx.recv() {
                Ok(ok) => self.all_ok &= ok,
                // Every worker is gone, so nothing still touches the rows.
                Err(_) => {
                    self.all_ok = false;
                    self.pending = 0;
                }
            }
        }
    }
}

impl Drop for EmbedDrain<'_> {
    fn drop(&mut self) {
        self.wait();
    }
}

fn embed_rows_in_place_pooled(dim: usize, rows: &mut [crate::store::Row]) -> bool {
    static POOL: OnceLock<std::sync::Mutex<Option<EmbedPool>>> = OnceLock::new();
    let mutex = POOL.get_or_init(|| {
        let threads = std::thread::available_parallelism()
            .map(|p| p.get())
            .unwrap_or(1)
            .min(8);
        if threads <= 1 {
            return std::sync::Mutex::new(None);
        }
        let num_workers = threads - 1;
        let (done_tx, done_rx) = std::sync::mpsc::sync_channel::<bool>(num_workers);
        let mut workers = Vec::with_capacity(num_workers);
        for idx in 0..num_workers {
            let (tx, rx) = std::sync::mpsc::sync_channel::<EmbedInPlaceJob>(1);
            let done = done_tx.clone();
            if std::thread::Builder::new()
                .name(format!("lin-embed-{idx}"))
                .spawn(move || {
                    let mut dummy = HashingEmbedder {
                        id: String::new(),
                        dim: 768,
                    };
                    while let Ok(job) = rx.recv() {
                        dummy.dim = job.dim;
                        let slice = unsafe {
                            std::slice::from_raw_parts_mut(
                                job.ptr as *mut crate::store::Row,
                                job.len,
                            )
                        };
                        // A panic must still be reported: the caller blocks until every
                        // job answers, and the worker stays usable for the next one.
                        let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            dummy.embed_rows_slice_in_place(slice);
                        }))
                        .is_ok();
                        let _ = done.send(ok);
                    }
                })
                .is_ok()
            {
                workers.push(tx);
            }
        }
        if workers.is_empty() {
            std::sync::Mutex::new(None)
        } else {
            std::sync::Mutex::new(Some(EmbedPool { workers, done_rx }))
        }
    });

    let Ok(guard) = mutex.try_lock() else {
        return false;
    };
    let Some(pool) = guard.as_ref() else {
        return false;
    };
    let n = rows.len();
    let total_ways = (pool.workers.len() + 1).min(n.div_ceil(128)).max(1);
    let chunk_size = (n + total_ways - 1) / total_ways;
    let mut chunks = rows.chunks_mut(chunk_size);
    let Some(first_chunk) = chunks.next() else {
        return true;
    };
    let mut drain = EmbedDrain {
        done_rx: &pool.done_rx,
        pending: 0,
        all_ok: true,
    };
    for (worker, chunk) in pool.workers.iter().zip(chunks) {
        let job = EmbedInPlaceJob {
            dim,
            ptr: chunk.as_mut_ptr() as usize,
            len: chunk.len(),
        };
        if worker.send(job).is_ok() {
            drain.pending += 1;
        } else {
            // Dead worker: its chunk was not embedded.
            drain.all_ok = false;
        }
    }
    let dummy = HashingEmbedder {
        id: String::new(),
        dim,
    };
    dummy.embed_rows_slice_in_place(first_chunk);
    drain.wait();
    // On any failure the caller embeds all rows again serially.
    drain.all_ok
}

impl HashingEmbedder {
    fn embed_batch_serial(&self, texts: &[&str]) -> Vec<Arc<[f32]>> {
        EMBED_SCRATCH.with(|cell| {
            let mut guard = cell.borrow_mut();
            let (scratch, lower, _) = &mut *guard;
            scratch.ensure_dim(self.dim);
            let mut out = Vec::with_capacity(texts.len());
            for text in texts {
                self.fill(scratch, crate::fts::lowercased(text, lower));
                out.push(scratch.finish());
            }
            out
        })
    }

    fn embed_rows_slice_in_place(&self, rows: &mut [crate::store::Row]) {
        if rows.is_empty() {
            return;
        }
        EMBED_SCRATCH.with(|cell| {
            let mut guard = cell.borrow_mut();
            let (scratch, lower, text_buf) = &mut *guard;
            scratch.ensure_dim(self.dim);

            let uniform = rows[0].shape_arc().is_some_and(|fs| {
                rows[1..]
                    .iter()
                    .all(|r| r.shape_arc().is_some_and(|s| Arc::ptr_eq(s, fs)))
            });
            if uniform {
                let first_shape = Arc::clone(rows[0].shape_arc().unwrap());
                let title_pos = first_shape.position("title");
                let body_pos = first_shape.position("body");
                let snippet_pos = first_shape.position("snippet");
                let emb_plan = first_shape.prepare_insert("embedding");

                for row in rows {
                    let vec = {
                        let cells = row.cells_slice();
                        let texts = [
                            title_pos.and_then(|p| cells[p].text()),
                            body_pos.and_then(|p| cells[p].text()),
                            snippet_pos.and_then(|p| cells[p].text()),
                        ];
                        match prepare_embed_texts(texts, text_buf) {
                            RowEmbedText::Empty => scratch.finish(),
                            RowEmbedText::Borrowed(text) => {
                                self.fill(scratch, crate::fts::lowercased(text, lower));
                                scratch.finish()
                            }
                            RowEmbedText::Appended => {
                                self.fill(scratch, crate::fts::lowercased(text_buf, lower));
                                scratch.finish()
                            }
                        }
                    };
                    match &emb_plan {
                        Ok(ep) => {
                            row.cells_mut()[*ep] = crate::store::Cell::Vec(vec);
                        }
                        Err((at, new_shape)) => {
                            row.insert_at_new_shape(
                                *at,
                                Arc::clone(new_shape),
                                crate::store::Cell::Vec(vec),
                            );
                        }
                    }
                }
                return;
            }

            let mut slots = [
                crate::store::row::FieldSlot::new("title"),
                crate::store::row::FieldSlot::new("body"),
                crate::store::row::FieldSlot::new("snippet"),
            ];
            for row in rows {
                let vec = match prepare_row_embed_text_slots(row, &mut slots, text_buf) {
                    RowEmbedText::Empty => scratch.finish(),
                    RowEmbedText::Borrowed(text) => {
                        self.fill(scratch, crate::fts::lowercased(text, lower));
                        scratch.finish()
                    }
                    RowEmbedText::Appended => {
                        self.fill(scratch, crate::fts::lowercased(text_buf, lower));
                        scratch.finish()
                    }
                };
                if let Some(cell) = row.get_mut_str("embedding") {
                    *cell = crate::store::Cell::Vec(vec);
                } else {
                    row.insert_str("embedding", crate::store::Cell::Vec(vec));
                }
            }
        });
    }

    fn embed_rows_serial(&self, rows: &[&crate::store::Row]) -> Vec<Arc<[f32]>> {
        EMBED_SCRATCH.with(|cell| {
            let mut guard = cell.borrow_mut();
            let (scratch, lower, text_buf) = &mut *guard;
            scratch.ensure_dim(self.dim);
            let mut slots = [
                crate::store::row::FieldSlot::new("title"),
                crate::store::row::FieldSlot::new("body"),
                crate::store::row::FieldSlot::new("snippet"),
            ];
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                match prepare_row_embed_text_slots(row, &mut slots, text_buf) {
                    RowEmbedText::Empty => {
                        out.push(scratch.finish());
                    }
                    RowEmbedText::Borrowed(text) => {
                        self.fill(scratch, crate::fts::lowercased(text, lower));
                        out.push(scratch.finish());
                    }
                    RowEmbedText::Appended => {
                        self.fill(scratch, crate::fts::lowercased(text_buf, lower));
                        out.push(scratch.finish());
                    }
                }
            }
            out
        })
    }

    /// Add every feature of `lower` (unigrams, char trigrams, string bigrams)
    /// into the accumulator.
    fn fill(&self, s: &mut Scratch, lower: &str) {
        if self.dim == 768 {
            crate::fts::for_each_word(lower, |token| {
                s.bump_token_768(token);
            });
            let slots = bigram_slots();
            for w in lower.as_bytes().windows(2) {
                s.bump_slot_768(
                    slots[usize::from(w[0]) * 256 + usize::from(w[1])] as usize,
                    0.25,
                );
            }
        } else {
            crate::fts::for_each_word(lower, |token| {
                s.bump_token(token);
            });
            for w in lower.as_bytes().windows(2) {
                s.bump(&w[..2], 0.25);
            }
        }
    }
}

// Compute with the active hasher rather than baking platform-dependent hashes.
// Initialization happens once, including its cost in the first constructor.
fn bigram_slots() -> &'static [u16] {
    static SLOTS: OnceLock<Box<[u16]>> = OnceLock::new();
    SLOTS.get_or_init(|| {
        (0..65536usize)
            .map(|key| {
                let bytes = [(key / 256) as u8, key as u8];
                let mut h = FxHasher::default();
                bytes.as_slice().hash(&mut h);
                ((h.finish() as usize) % 768) as u16
            })
            .collect()
    })
}

thread_local! {
    static EMBED_SCRATCH: std::cell::RefCell<(Scratch, String, String)> = std::cell::RefCell::new((
        Scratch::new(768),
        String::with_capacity(256),
        String::with_capacity(256),
    ));
}

/// Dense accumulator plus the list of slots the current row actually wrote, so
/// a batch reuses one allocation and normalizes only its own features.
struct Scratch {
    v: Vec<f32>,
    touched: Vec<u32>,
}

impl Scratch {
    fn new(dim: usize) -> Self {
        Self {
            v: vec![0f32; dim],
            touched: Vec::with_capacity(dim / 4),
        }
    }

    fn ensure_dim(&mut self, dim: usize) {
        if self.v.len() != dim {
            self.v = vec![0f32; dim];
            self.touched.clear();
        }
    }

    #[inline]
    fn bump_token_768(&mut self, token: &str) {
        self.bump_768(token, 1.0);
        let bytes = token.as_bytes();
        if bytes.len() >= 3 {
            for window in bytes.windows(3) {
                self.bump_768(&window[..3], 0.5);
            }
        } else {
            self.bump_768(bytes, 0.5);
        }
    }

    #[inline]
    fn bump_token(&mut self, token: &str) {
        self.bump(token, 1.0);
        let bytes = token.as_bytes();
        if bytes.len() >= 3 {
            for window in bytes.windows(3) {
                self.bump(&window[..3], 0.5);
            }
        } else {
            self.bump(bytes, 0.5);
        }
    }

    #[inline]
    fn bump_768(&mut self, key: impl Hash, w: f32) {
        let mut h = FxHasher::default();
        key.hash(&mut h);
        let i = (h.finish() as usize) % 768;
        self.bump_slot_768(i, w);
    }

    #[inline]
    fn bump_slot_768(&mut self, i: usize, w: f32) {
        let v = &mut self.v[..768];
        let cur = v[i];
        if cur.to_bits() == 0 {
            self.touched.push(i as u32);
        }
        v[i] = cur + w;
    }

    #[inline]
    fn bump(&mut self, key: impl Hash, w: f32) {
        let mut h = FxHasher::default();
        key.hash(&mut h);
        let dim = self.v.len();
        let i = if dim == 768 {
            (h.finish() as usize) % 768
        } else if dim.is_power_of_two() {
            (h.finish() as usize) & (dim - 1)
        } else {
            (h.finish() as usize) % dim
        };
        self.bump_slot(i, w);
    }

    #[inline]
    fn bump_slot(&mut self, i: usize, w: f32) {
        let cur = self.v[i];
        // All feature weights (1.0, 0.5, 0.25) are strictly > 0, so a slot's bits are 0 iff untouched.
        if cur.to_bits() == 0 {
            self.touched.push(i as u32);
        }
        self.v[i] = cur + w;
    }

    /// L2-normalize and hand out the vector. Untouched slots are exact `0.0`, so
    /// skipping them adds nothing to the sum. All feature weights are positive
    /// multiples of 1/4. Below 2^20, squares and their sum are exact multiples
    /// of 1/16 in f32, so visitation order cannot change the result. Larger
    /// sums retain the original ascending-slot order.
    fn finish(&mut self) -> Arc<[f32]> {
        if self.touched.len() * 5 < self.v.len() {
            let mut s = 0f32;
            for &i in &self.touched {
                let x = self.v[i as usize];
                s += x * x;
            }
            if s >= 1_048_576.0 || !s.is_finite() {
                self.touched.sort_unstable();
                s = 0.0;
                for &i in &self.touched {
                    let x = self.v[i as usize];
                    s += x * x;
                }
            }
            if s > 1e-12 {
                let inv = s.sqrt().recip();
                for &i in &self.touched {
                    self.v[i as usize] *= inv;
                }
            }
        } else {
            l2_normalize(&mut self.v);
        }
        let out = Arc::from(&self.v[..]);
        for &i in &self.touched {
            self.v[i as usize] = 0.0;
        }
        self.touched.clear();
        out
    }
}

fn l2_normalize(v: &mut [f32]) {
    let mut s = 0f32;
    for x in v.iter() {
        s += x * x;
    }
    if s <= 1e-12 {
        return;
    }
    let inv = s.sqrt().recip();
    for x in v.iter_mut() {
        *x *= inv;
    }
}

/// Cosine similarity for L2-normalized (or arbitrary) vectors.
///
/// Returns 0.0 for mismatched dimensions, zero norms, or non-finite inputs (NaN, ±inf).
#[inline]
pub fn cosine(a: &[f32], b: &[f32]) -> f64 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    #[cfg(target_arch = "aarch64")]
    {
        return unsafe { cosine_neon(a, b) };
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        cosine_scalar(a, b)
    }
}

#[cfg(target_arch = "aarch64")]
#[inline]
unsafe fn cosine_neon(a: &[f32], b: &[f32]) -> f64 {
    use std::arch::aarch64::*;
    let n = a.len();
    let chunks = n / 16;
    let ap = a.as_ptr();
    let bp = b.as_ptr();

    let (mut dot, mut na, mut nb) = unsafe {
        let mut d0 = vdupq_n_f32(0.0);
        let mut d1 = vdupq_n_f32(0.0);
        let mut d2 = vdupq_n_f32(0.0);
        let mut d3 = vdupq_n_f32(0.0);

        let mut na0 = vdupq_n_f32(0.0);
        let mut na1 = vdupq_n_f32(0.0);
        let mut na2 = vdupq_n_f32(0.0);
        let mut na3 = vdupq_n_f32(0.0);

        let mut nb0 = vdupq_n_f32(0.0);
        let mut nb1 = vdupq_n_f32(0.0);
        let mut nb2 = vdupq_n_f32(0.0);
        let mut nb3 = vdupq_n_f32(0.0);

        for c in 0..chunks {
            let off = c * 16;
            let va0 = vld1q_f32(ap.add(off));
            let va1 = vld1q_f32(ap.add(off + 4));
            let va2 = vld1q_f32(ap.add(off + 8));
            let va3 = vld1q_f32(ap.add(off + 12));

            let vb0 = vld1q_f32(bp.add(off));
            let vb1 = vld1q_f32(bp.add(off + 4));
            let vb2 = vld1q_f32(bp.add(off + 8));
            let vb3 = vld1q_f32(bp.add(off + 12));

            d0 = vfmaq_f32(d0, va0, vb0);
            d1 = vfmaq_f32(d1, va1, vb1);
            d2 = vfmaq_f32(d2, va2, vb2);
            d3 = vfmaq_f32(d3, va3, vb3);

            na0 = vfmaq_f32(na0, va0, va0);
            na1 = vfmaq_f32(na1, va1, va1);
            na2 = vfmaq_f32(na2, va2, va2);
            na3 = vfmaq_f32(na3, va3, va3);

            nb0 = vfmaq_f32(nb0, vb0, vb0);
            nb1 = vfmaq_f32(nb1, vb1, vb1);
            nb2 = vfmaq_f32(nb2, vb2, vb2);
            nb3 = vfmaq_f32(nb3, vb3, vb3);
        }

        let d_sum = vaddq_f32(vaddq_f32(d0, d1), vaddq_f32(d2, d3));
        let na_sum = vaddq_f32(vaddq_f32(na0, na1), vaddq_f32(na2, na3));
        let nb_sum = vaddq_f32(vaddq_f32(nb0, nb1), vaddq_f32(nb2, nb3));
        (
            vaddvq_f32(d_sum) as f64,
            vaddvq_f32(na_sum) as f64,
            vaddvq_f32(nb_sum) as f64,
        )
    };

    for i in (chunks * 16)..n {
        let x = a[i] as f64;
        let y = b[i] as f64;
        dot += x * y;
        na += x * x;
        nb += y * y;
    }

    if !dot.is_finite() || !na.is_finite() || !nb.is_finite() || na <= 1e-18 || nb <= 1e-18 {
        return 0.0;
    }
    let denom = na.sqrt() * nb.sqrt();
    if denom <= 1e-18 || !denom.is_finite() {
        return 0.0;
    }
    let sim = dot / denom;
    if sim.is_nan() {
        0.0
    } else {
        sim.clamp(-1.0, 1.0)
    }
}

#[cfg(not(target_arch = "aarch64"))]
#[inline]
fn cosine_scalar(a: &[f32], b: &[f32]) -> f64 {
    let n = a.len().min(b.len());
    let (a, b) = (&a[..n], &b[..n]);
    let mut a_chunks = a.chunks_exact(8);
    let mut b_chunks = b.chunks_exact(8);
    let mut dot0 = 0.0f32;
    let mut dot1 = 0.0f32;
    let mut dot2 = 0.0f32;
    let mut dot3 = 0.0f32;
    let mut dot4 = 0.0f32;
    let mut dot5 = 0.0f32;
    let mut dot6 = 0.0f32;
    let mut dot7 = 0.0f32;

    let mut na0 = 0.0f32;
    let mut na1 = 0.0f32;
    let mut na2 = 0.0f32;
    let mut na3 = 0.0f32;
    let mut na4 = 0.0f32;
    let mut na5 = 0.0f32;
    let mut na6 = 0.0f32;
    let mut na7 = 0.0f32;

    let mut nb0 = 0.0f32;
    let mut nb1 = 0.0f32;
    let mut nb2 = 0.0f32;
    let mut nb3 = 0.0f32;
    let mut nb4 = 0.0f32;
    let mut nb5 = 0.0f32;
    let mut nb6 = 0.0f32;
    let mut nb7 = 0.0f32;

    for (ac, bc) in (&mut a_chunks).zip(&mut b_chunks) {
        let (a0, a1, a2, a3, a4, a5, a6, a7) =
            (ac[0], ac[1], ac[2], ac[3], ac[4], ac[5], ac[6], ac[7]);
        let (b0, b1, b2, b3, b4, b5, b6, b7) =
            (bc[0], bc[1], bc[2], bc[3], bc[4], bc[5], bc[6], bc[7]);

        dot0 += a0 * b0;
        dot1 += a1 * b1;
        dot2 += a2 * b2;
        dot3 += a3 * b3;
        dot4 += a4 * b4;
        dot5 += a5 * b5;
        dot6 += a6 * b6;
        dot7 += a7 * b7;

        na0 += a0 * a0;
        na1 += a1 * a1;
        na2 += a2 * a2;
        na3 += a3 * a3;
        na4 += a4 * a4;
        na5 += a5 * a5;
        na6 += a6 * a6;
        na7 += a7 * a7;

        nb0 += b0 * b0;
        nb1 += b1 * b1;
        nb2 += b2 * b2;
        nb3 += b3 * b3;
        nb4 += b4 * b4;
        nb5 += b5 * b5;
        nb6 += b6 * b6;
        nb7 += b7 * b7;
    }

    let mut dot = ((dot0 + dot1) + (dot2 + dot3)) as f64 + ((dot4 + dot5) + (dot6 + dot7)) as f64;
    let mut na = ((na0 + na1) + (na2 + na3)) as f64 + ((na4 + na5) + (na6 + na7)) as f64;
    let mut nb = ((nb0 + nb1) + (nb2 + nb3)) as f64 + ((nb4 + nb5) + (nb6 + nb7)) as f64;

    for (&x, &y) in a_chunks.remainder().iter().zip(b_chunks.remainder()) {
        let xd = x as f64;
        let yd = y as f64;
        dot += xd * yd;
        na += xd * xd;
        nb += yd * yd;
    }

    if !dot.is_finite() || !na.is_finite() || !nb.is_finite() || na <= 1e-18 || nb <= 1e-18 {
        return 0.0;
    }
    let denom = na.sqrt() * nb.sqrt();
    if denom <= 1e-18 || !denom.is_finite() {
        return 0.0;
    }
    let sim = dot / denom;
    if sim.is_nan() {
        0.0
    } else {
        sim.clamp(-1.0, 1.0)
    }
}

/// Fast cosine similarity when the query vector norm `q_norm = sqrt(sum(qv[i]^2))` is precomputed.
#[inline]
pub fn cosine_with_q_norm(qv: &[f32], q_norm: f64, v: &[f32]) -> f64 {
    if qv.len() != v.len() || qv.is_empty() || q_norm <= 1e-18 || !q_norm.is_finite() {
        return 0.0;
    }
    #[cfg(target_arch = "aarch64")]
    {
        return unsafe { cosine_with_q_norm_neon(qv, q_norm, v) };
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        cosine_with_q_norm_scalar(qv, q_norm, v)
    }
}

#[cfg(target_arch = "aarch64")]
#[inline]
unsafe fn cosine_with_q_norm_neon(qv: &[f32], q_norm: f64, v: &[f32]) -> f64 {
    use std::arch::aarch64::*;
    let n = qv.len();
    let chunks = n / 16;
    let ap = qv.as_ptr();
    let bp = v.as_ptr();

    let (mut dot, mut nb) = unsafe {
        let mut d0 = vdupq_n_f32(0.0);
        let mut d1 = vdupq_n_f32(0.0);
        let mut d2 = vdupq_n_f32(0.0);
        let mut d3 = vdupq_n_f32(0.0);

        let mut nb0 = vdupq_n_f32(0.0);
        let mut nb1 = vdupq_n_f32(0.0);
        let mut nb2 = vdupq_n_f32(0.0);
        let mut nb3 = vdupq_n_f32(0.0);

        for c in 0..chunks {
            let off = c * 16;
            let va0 = vld1q_f32(ap.add(off));
            let va1 = vld1q_f32(ap.add(off + 4));
            let va2 = vld1q_f32(ap.add(off + 8));
            let va3 = vld1q_f32(ap.add(off + 12));

            let vb0 = vld1q_f32(bp.add(off));
            let vb1 = vld1q_f32(bp.add(off + 4));
            let vb2 = vld1q_f32(bp.add(off + 8));
            let vb3 = vld1q_f32(bp.add(off + 12));

            d0 = vfmaq_f32(d0, va0, vb0);
            d1 = vfmaq_f32(d1, va1, vb1);
            d2 = vfmaq_f32(d2, va2, vb2);
            d3 = vfmaq_f32(d3, va3, vb3);

            nb0 = vfmaq_f32(nb0, vb0, vb0);
            nb1 = vfmaq_f32(nb1, vb1, vb1);
            nb2 = vfmaq_f32(nb2, vb2, vb2);
            nb3 = vfmaq_f32(nb3, vb3, vb3);
        }

        let d_sum = vaddq_f32(vaddq_f32(d0, d1), vaddq_f32(d2, d3));
        let nb_sum = vaddq_f32(vaddq_f32(nb0, nb1), vaddq_f32(nb2, nb3));
        (vaddvq_f32(d_sum) as f64, vaddvq_f32(nb_sum) as f64)
    };

    for i in (chunks * 16)..n {
        let x = qv[i] as f64;
        let y = v[i] as f64;
        dot += x * y;
        nb += y * y;
    }

    if !dot.is_finite() || !nb.is_finite() || nb <= 1e-18 {
        return 0.0;
    }
    let denom = q_norm * nb.sqrt();
    if denom <= 1e-18 || !denom.is_finite() {
        return 0.0;
    }
    let sim = dot / denom;
    if sim.is_nan() {
        0.0
    } else {
        sim.clamp(-1.0, 1.0)
    }
}

#[cfg(not(target_arch = "aarch64"))]
#[inline]
fn cosine_with_q_norm_scalar(qv: &[f32], q_norm: f64, v: &[f32]) -> f64 {
    let n = qv.len().min(v.len());
    let (qv, v) = (&qv[..n], &v[..n]);
    let mut q_chunks = qv.chunks_exact(8);
    let mut v_chunks = v.chunks_exact(8);
    let mut dot0 = 0.0f32;
    let mut dot1 = 0.0f32;
    let mut dot2 = 0.0f32;
    let mut dot3 = 0.0f32;
    let mut dot4 = 0.0f32;
    let mut dot5 = 0.0f32;
    let mut dot6 = 0.0f32;
    let mut dot7 = 0.0f32;

    let mut nb0 = 0.0f32;
    let mut nb1 = 0.0f32;
    let mut nb2 = 0.0f32;
    let mut nb3 = 0.0f32;
    let mut nb4 = 0.0f32;
    let mut nb5 = 0.0f32;
    let mut nb6 = 0.0f32;
    let mut nb7 = 0.0f32;

    for (ac, bc) in (&mut q_chunks).zip(&mut v_chunks) {
        let (a0, a1, a2, a3, a4, a5, a6, a7) =
            (ac[0], ac[1], ac[2], ac[3], ac[4], ac[5], ac[6], ac[7]);
        let (b0, b1, b2, b3, b4, b5, b6, b7) =
            (bc[0], bc[1], bc[2], bc[3], bc[4], bc[5], bc[6], bc[7]);

        dot0 += a0 * b0;
        dot1 += a1 * b1;
        dot2 += a2 * b2;
        dot3 += a3 * b3;
        dot4 += a4 * b4;
        dot5 += a5 * b5;
        dot6 += a6 * b6;
        dot7 += a7 * b7;

        nb0 += b0 * b0;
        nb1 += b1 * b1;
        nb2 += b2 * b2;
        nb3 += b3 * b3;
        nb4 += b4 * b4;
        nb5 += b5 * b5;
        nb6 += b6 * b6;
        nb7 += b7 * b7;
    }

    let mut dot = ((dot0 + dot1) + (dot2 + dot3)) as f64 + ((dot4 + dot5) + (dot6 + dot7)) as f64;
    let mut nb = ((nb0 + nb1) + (nb2 + nb3)) as f64 + ((nb4 + nb5) + (nb6 + nb7)) as f64;

    for (&x, &y) in q_chunks.remainder().iter().zip(v_chunks.remainder()) {
        let xd = x as f64;
        let yd = y as f64;
        dot += xd * yd;
        nb += yd * yd;
    }

    if !dot.is_finite() || !nb.is_finite() || nb <= 1e-18 {
        return 0.0;
    }
    let denom = q_norm * nb.sqrt();
    if denom <= 1e-18 || !denom.is_finite() {
        return 0.0;
    }
    let sim = dot / denom;
    if sim.is_nan() {
        0.0
    } else {
        sim.clamp(-1.0, 1.0)
    }
}

#[inline]
pub(crate) fn l2_norm_f64(v: &[f32]) -> f64 {
    let mut chunks = v.chunks_exact(4);
    let mut s0 = 0.0f64;
    let mut s1 = 0.0f64;
    let mut s2 = 0.0f64;
    let mut s3 = 0.0f64;
    for c in &mut chunks {
        let x0 = c[0] as f64;
        let x1 = c[1] as f64;
        let x2 = c[2] as f64;
        let x3 = c[3] as f64;
        s0 += x0 * x0;
        s1 += x1 * x1;
        s2 += x2 * x2;
        s3 += x3 * x3;
    }
    let mut s = (s0 + s1) + (s2 + s3);
    for &x in chunks.remainder() {
        let xd = x as f64;
        s += xd * xd;
    }
    if s.is_finite() && s > 1e-18 {
        s.sqrt()
    } else {
        0.0
    }
}

/// Candidate in max-heap: highest similarity at the top (popped first).
#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
struct MaxSimNode {
    sim: f64,
    idx: usize,
}

impl PartialEq for MaxSimNode {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.sim == other.sim && self.idx == other.idx
    }
}

impl Eq for MaxSimNode {}

impl PartialOrd for MaxSimNode {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for MaxSimNode {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        self.sim
            .partial_cmp(&other.sim)
            .unwrap_or(Ordering::Equal)
            .then_with(|| other.idx.cmp(&self.idx))
    }
}

/// Dynamic result set in min-heap: lowest similarity at the top (evicted first).
#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
struct MinSimNode {
    sim: f64,
    idx: usize,
}

impl PartialEq for MinSimNode {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.sim == other.sim && self.idx == other.idx
    }
}

impl Eq for MinSimNode {}

impl PartialOrd for MinSimNode {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for MinSimNode {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .sim
            .partial_cmp(&self.sim)
            .unwrap_or(Ordering::Equal)
            .then_with(|| self.idx.cmp(&other.idx))
    }
}

/// Scalar element trait for HNSW vector storage (`f32` or quantized `i8`).
pub trait HnswScalar: Copy + Sized + 'static {
    type QueryCtx: Copy;
    fn prepare_query(q: &[Self]) -> Self::QueryCtx;
    fn sim_ctx(q: &[Self], ctx: Self::QueryCtx, b: &[Self]) -> f64;
    fn sim(a: &[Self], b: &[Self]) -> f64;
}

impl HnswScalar for f32 {
    type QueryCtx = f64;
    #[inline]
    fn prepare_query(q: &[Self]) -> f64 {
        l2_norm_f64(q)
    }
    #[inline]
    fn sim_ctx(q: &[Self], q_norm: f64, b: &[Self]) -> f64 {
        cosine_with_q_norm(q, q_norm, b)
    }
    #[inline]
    fn sim(a: &[Self], b: &[Self]) -> f64 {
        cosine(a, b)
    }
}

impl HnswScalar for i8 {
    type QueryCtx = ();
    #[inline]
    fn prepare_query(_q: &[Self]) {}
    #[inline]
    fn sim_ctx(q: &[Self], _ctx: (), b: &[Self]) -> f64 {
        dot_sq8(q, b)
    }
    #[inline]
    fn sim(a: &[Self], b: &[Self]) -> f64 {
        dot_sq8(a, b)
    }
}

struct HnswSearchScratch {
    visited_gen: Vec<u32>,
    cur_gen: u32,
    candidates: BinaryHeap<MaxSimNode>,
    w: BinaryHeap<MinSimNode>,
}

impl HnswSearchScratch {
    fn new() -> Self {
        Self {
            visited_gen: Vec::new(),
            cur_gen: 0,
            candidates: BinaryHeap::new(),
            w: BinaryHeap::new(),
        }
    }

    #[inline]
    fn prepare(&mut self, node_count: usize) {
        if self.visited_gen.len() < node_count {
            self.visited_gen
                .resize(node_count.next_power_of_two().max(64), 0);
        }
        self.cur_gen = self.cur_gen.wrapping_add(1);
        if self.cur_gen == 0 {
            self.visited_gen.fill(0);
            self.cur_gen = 1;
        }
        self.candidates.clear();
        self.w.clear();
    }

    #[inline]
    fn visit(&mut self, idx: usize) -> bool {
        if self.visited_gen[idx] == self.cur_gen {
            false
        } else {
            self.visited_gen[idx] = self.cur_gen;
            true
        }
    }
}

thread_local! {
    static HNSW_SCRATCH: std::cell::RefCell<HnswSearchScratch> =
        std::cell::RefCell::new(HnswSearchScratch::new());
}

#[derive(Clone, Debug)]
struct HnswNode<T> {
    id: usize,
    vector: Arc<[T]>,
    neighbors: smallvec::SmallVec<[Vec<usize>; 2]>,
}

/// Generic Hierarchical Navigable Small World (HNSW) graph.
#[derive(Clone, Debug)]
pub struct HnswGraph<T> {
    nodes: Vec<HnswNode<T>>,
    id_to_idx: FxHashMap<usize, usize>,
    enter_point: Option<usize>,
    max_level: usize,
    m: usize,
    m0: usize,
    ef_construction: usize,
    ef_search: usize,
    seed: u64,
    max_visited_nodes: Option<usize>,
    dim: Option<usize>,
    ml: f64,
}

/// Configurable construction and traversal parameters for [`HnswIndex`] (`LIN-1053`..`LIN-1056`, `LIN-1076`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HnswConfig {
    pub m: usize,
    pub ef_construction: usize,
    pub ef_search: usize,
    pub seed: u64,
    pub max_visited_nodes: Option<usize>,
}

impl Default for HnswConfig {
    fn default() -> Self {
        Self {
            m: 16,
            ef_construction: 64,
            ef_search: 64,
            seed: 0,
            max_visited_nodes: None,
        }
    }
}

/// Per-query HNSW traversal counters (`LIN-1075`, `LIN-1076`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct HnswSearchStats {
    pub visited_nodes: usize,
    pub distance_evals: usize,
    pub candidate_expansions: usize,
}

/// Structural reachability report for an HNSW graph (`LIN-1074`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct HnswConnectivityReport {
    pub total_nodes: usize,
    pub reachable_from_entry: usize,
    pub disconnected_nodes: usize,
    pub max_layer: usize,
}

/// Vector similarity / closeness metric (`LIN-1097`..`LIN-1099`).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Default, serde::Serialize, serde::Deserialize,
)]
pub enum DistanceMetric {
    #[default]
    Cosine,
    DotProduct,
    EuclideanL2,
}

impl DistanceMetric {
    /// Compute monotonic similarity score between `a` and `b` (higher means closer/more similar).
    /// Returns `0.0` for empty, dimension-mismatched, or non-finite inputs.
    #[inline]
    pub fn score(self, a: &[f32], b: &[f32]) -> f32 {
        if a.len() != b.len() || a.is_empty() {
            return 0.0;
        }
        match self {
            DistanceMetric::Cosine => cosine(a, b) as f32,
            DistanceMetric::DotProduct => {
                let mut sum = 0.0f64;
                for (&x, &y) in a.iter().zip(b.iter()) {
                    if !x.is_finite() || !y.is_finite() {
                        return 0.0;
                    }
                    sum += (x as f64) * (y as f64);
                }
                if sum.is_finite() { sum as f32 } else { 0.0 }
            }
            DistanceMetric::EuclideanL2 => {
                let mut sq = 0.0f64;
                for (&x, &y) in a.iter().zip(b.iter()) {
                    if !x.is_finite() || !y.is_finite() {
                        return 0.0;
                    }
                    let d = (x as f64) - (y as f64);
                    sq += d * d;
                }
                if !sq.is_finite() {
                    return 0.0;
                }
                (1.0 / (1.0 + sq.sqrt())) as f32
            }
        }
    }

    /// Raw Euclidean L2 distance `sqrt(sum((a[i] - b[i])^2))`, or `f32::INFINITY` on invalid input.
    #[inline]
    pub fn l2_distance(a: &[f32], b: &[f32]) -> f32 {
        if a.len() != b.len() || a.is_empty() {
            return f32::INFINITY;
        }
        let mut sq = 0.0f64;
        for (&x, &y) in a.iter().zip(b.iter()) {
            if !x.is_finite() || !y.is_finite() {
                return f32::INFINITY;
            }
            let d = (x as f64) - (y as f64);
            sq += d * d;
        }
        if sq.is_finite() {
            sq.sqrt() as f32
        } else {
            f32::INFINITY
        }
    }
}

/// Hierarchical Navigable Small World (HNSW) index for approximate nearest neighbor search.
pub type HnswIndex = HnswGraph<f32>;

/// Hierarchical Navigable Small World (HNSW) index with 8-bit Scalar Quantization (SQ8).
///
/// Reduces vector memory consumption by 75% (1 byte per dimension vs 4 bytes for `f32`)
/// while retaining > 98% ANN recall with integer dot product acceleration.
pub type HnswIndexSq8 = HnswGraph<i8>;

impl<T: HnswScalar> Default for HnswGraph<T> {
    fn default() -> Self {
        Self::new(16, 64)
    }
}

impl<T: HnswScalar> HnswGraph<T> {
    pub fn new(m: usize, ef_construction: usize) -> Self {
        let m = m.max(4);
        let m0 = m * 2;
        let ef_construction = ef_construction.max(m);
        let ml = 1.0 / (m as f64).ln();
        Self {
            nodes: Vec::new(),
            id_to_idx: FxHashMap::default(),
            enter_point: None,
            max_level: 0,
            m,
            m0,
            ef_construction,
            ef_search: ef_construction,
            seed: 0,
            max_visited_nodes: None,
            dim: None,
            ml,
        }
    }

    /// Construct an HNSW graph with explicit [`HnswConfig`] and nominal dimension (`LIN-1053`..`LIN-1056`).
    pub fn with_config(dim: usize, cfg: HnswConfig) -> Self {
        let m = cfg.m.max(2);
        let m0 = m * 2;
        let ef_construction = cfg.ef_construction.max(m);
        let ef_search = cfg.ef_search.max(1);
        let ml = 1.0 / (m.max(2) as f64).ln();
        Self {
            nodes: Vec::new(),
            id_to_idx: FxHashMap::default(),
            enter_point: None,
            max_level: 0,
            m,
            m0,
            ef_construction,
            ef_search,
            seed: cfg.seed,
            max_visited_nodes: cfg.max_visited_nodes,
            dim: (dim > 0).then_some(dim),
            ml,
        }
    }

    /// Inspect entry-point reachability and layer connectivity (`LIN-1074`).
    pub fn inspect_connectivity(&self) -> HnswConnectivityReport {
        let total_nodes = self.id_to_idx.len();
        if total_nodes == 0 {
            return HnswConnectivityReport::default();
        }
        let max_layer = self
            .nodes
            .iter()
            .filter(|n| n.id != usize::MAX)
            .map(|n| n.neighbors.len().saturating_sub(1))
            .max()
            .unwrap_or(0);

        let Some(ep) = self.enter_point else {
            return HnswConnectivityReport {
                total_nodes,
                reachable_from_entry: 0,
                disconnected_nodes: total_nodes,
                max_layer,
            };
        };

        let mut seen = vec![false; self.nodes.len()];
        let mut queue = std::collections::VecDeque::new();
        seen[ep] = true;
        queue.push_back(ep);
        let mut reachable_from_entry = 0usize;

        while let Some(curr) = queue.pop_front() {
            let node = &self.nodes[curr];
            if node.id != usize::MAX {
                reachable_from_entry += 1;
            }
            for level_nbrs in &node.neighbors {
                for &nbr in level_nbrs {
                    if nbr < seen.len() && !seen[nbr] {
                        seen[nbr] = true;
                        queue.push_back(nbr);
                    }
                }
            }
        }

        HnswConnectivityReport {
            total_nodes,
            reachable_from_entry,
            disconnected_nodes: total_nodes.saturating_sub(reachable_from_entry),
            max_layer,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.id_to_idx.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.id_to_idx.is_empty()
    }

    /// Estimated resident memory in bytes (nodes, vectors, adjacency graph, and lookup map).
    pub fn resident_memory(&self) -> usize {
        let mut total = std::mem::size_of::<Self>();
        total += self.nodes.capacity() * std::mem::size_of::<HnswNode<T>>();
        for node in &self.nodes {
            total += node.vector.len() * std::mem::size_of::<T>();
            if node.neighbors.spilled() {
                total += node.neighbors.capacity() * std::mem::size_of::<Vec<usize>>();
            }
            for level in &node.neighbors {
                total += level.capacity() * std::mem::size_of::<usize>();
            }
        }
        total += self.id_to_idx.capacity() * (std::mem::size_of::<usize>() * 2 + 8);
        total
    }

    pub fn remove(&mut self, id: usize) {
        if let Some(node_idx) = self.id_to_idx.remove(&id) {
            self.nodes[node_idx].id = usize::MAX;
            if self.enter_point == Some(node_idx) {
                self.enter_point = self.id_to_idx.values().next().copied();
            }
        }
    }

    pub fn move_id(&mut self, from: usize, to: usize) {
        if from == to {
            return;
        }
        if let Some(node_idx) = self.id_to_idx.remove(&from) {
            self.nodes[node_idx].id = to;
            self.id_to_idx.insert(to, node_idx);
        }
    }

    pub fn clear(&mut self) {
        self.nodes.clear();
        self.id_to_idx.clear();
        self.enter_point = None;
        self.max_level = 0;
    }

    pub fn build(items: impl IntoIterator<Item = (usize, Arc<[T]>)>) -> Self {
        let mut index = Self::default();
        for (id, vec) in items {
            index.insert(id, vec);
        }
        index
    }

    fn random_level(&self, id: usize) -> usize {
        let raw_hash = if self.seed == 0 {
            let mut h = FxHasher::default();
            id.hash(&mut h);
            h.finish()
        } else {
            let mut z = self
                .seed
                .wrapping_add((id as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15));
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        };
        let raw = raw_hash & 0x000f_ffff_ffff_ffff;
        let r = ((raw as f64) + 1.0) / ((0x0010_0000_0000_0000u64) as f64);
        let r = r.clamp(1e-9, 1.0);
        (-r.ln() * self.ml).floor() as usize
    }

    pub fn insert(&mut self, id: usize, vector: Arc<[T]>) {
        if let Some(&existing_idx) = self.id_to_idx.get(&id) {
            self.nodes[existing_idx].vector = vector;
            return;
        }

        let node_level = self.random_level(id);
        let new_idx = self.nodes.len();
        self.id_to_idx.insert(id, new_idx);

        let mut neighbors = smallvec::SmallVec::with_capacity(node_level + 1);
        for lvl in 0..=node_level {
            let cap = if lvl == 0 { self.m0 + 1 } else { self.m + 1 };
            neighbors.push(Vec::with_capacity(cap));
        }
        let new_node = HnswNode {
            id,
            vector: Arc::clone(&vector),
            neighbors,
        };
        self.nodes.push(new_node);

        let Some(mut curr) = self.enter_point else {
            self.enter_point = Some(new_idx);
            self.max_level = node_level;
            return;
        };

        let curr_max_level = self.max_level;
        let q_ctx = T::prepare_query(&vector);

        // 1. Greedy search from max_level down to node_level + 1
        for level in (node_level + 1..=curr_max_level).rev() {
            let mut curr_sim = T::sim_ctx(&vector, q_ctx, &self.nodes[curr].vector);
            loop {
                let mut changed = false;
                if level < self.nodes[curr].neighbors.len() {
                    for &nbr in &self.nodes[curr].neighbors[level] {
                        let sim = T::sim_ctx(&vector, q_ctx, &self.nodes[nbr].vector);
                        if sim > curr_sim {
                            curr_sim = sim;
                            curr = nbr;
                            changed = true;
                        }
                    }
                }
                if !changed {
                    break;
                }
            }
        }

        // 2. Search layer and connect from min(curr_max_level, node_level) down to 0
        let top_connect_level = curr_max_level.min(node_level);
        let mut entry_points: smallvec::SmallVec<[usize; 64]> = smallvec::smallvec![curr];
        let mut selected: smallvec::SmallVec<[usize; 64]> = smallvec::SmallVec::new();

        for level in (0..=top_connect_level).rev() {
            let mut candidates =
                self.search_layer(&vector, q_ctx, &entry_points, self.ef_construction, level);
            let max_conn = if level == 0 { self.m0 } else { self.m };
            candidates
                .sort_unstable_by(|a, b| b.sim.partial_cmp(&a.sim).unwrap_or(Ordering::Equal));
            selected.clear();
            selected.extend(candidates.iter().take(max_conn).map(|n| n.idx));

            let new_nbrs = &mut self.nodes[new_idx].neighbors[level];
            new_nbrs.clear();
            new_nbrs.extend_from_slice(&selected);

            for &nbr in &selected {
                if level < self.nodes[nbr].neighbors.len() {
                    self.nodes[nbr].neighbors[level].push(new_idx);
                    if self.nodes[nbr].neighbors[level].len() > max_conn {
                        self.prune_neighbors(nbr, level, max_conn);
                    }
                }
            }

            entry_points.clear();
            entry_points.extend(candidates.into_iter().map(|n| n.idx));
        }

        if node_level > self.max_level {
            self.max_level = node_level;
            self.enter_point = Some(new_idx);
        }
    }

    fn search_layer(
        &self,
        query: &[T],
        q_ctx: T::QueryCtx,
        entry_points: &[usize],
        ef: usize,
        level: usize,
    ) -> Vec<MaxSimNode> {
        HNSW_SCRATCH.with(|cell| {
            let mut scratch = cell.borrow_mut();
            scratch.prepare(self.nodes.len());

            for &ep in entry_points {
                if scratch.visit(ep) {
                    let sim = T::sim_ctx(query, q_ctx, &self.nodes[ep].vector);
                    scratch.candidates.push(MaxSimNode { sim, idx: ep });
                    scratch.w.push(MinSimNode { sim, idx: ep });
                }
            }

            while let Some(c) = scratch.candidates.pop() {
                let worst_in_w = scratch.w.peek().map(|d| d.sim).unwrap_or(f64::NEG_INFINITY);
                if c.sim < worst_in_w && scratch.w.len() >= ef {
                    break;
                }

                if level < self.nodes[c.idx].neighbors.len() {
                    for &nbr in &self.nodes[c.idx].neighbors[level] {
                        if scratch.visit(nbr) {
                            let sim = T::sim_ctx(query, q_ctx, &self.nodes[nbr].vector);
                            let worst_in_w =
                                scratch.w.peek().map(|x| x.sim).unwrap_or(f64::NEG_INFINITY);
                            if sim > worst_in_w || scratch.w.len() < ef {
                                scratch.candidates.push(MaxSimNode { sim, idx: nbr });
                                scratch.w.push(MinSimNode { sim, idx: nbr });
                                if scratch.w.len() > ef {
                                    scratch.w.pop();
                                }
                            }
                        }
                    }
                }
            }

            scratch
                .w
                .drain()
                .map(|n| MaxSimNode {
                    sim: n.sim,
                    idx: n.idx,
                })
                .collect()
        })
    }

    fn prune_neighbors(&mut self, node_idx: usize, level: usize, max_conn: usize) {
        let mut scored: smallvec::SmallVec<[MaxSimNode; 64]> = smallvec::SmallVec::new();
        {
            let node_vec = &self.nodes[node_idx].vector;
            let q_ctx = T::prepare_query(node_vec);
            for &nbr in &self.nodes[node_idx].neighbors[level] {
                scored.push(MaxSimNode {
                    sim: T::sim_ctx(node_vec, q_ctx, &self.nodes[nbr].vector),
                    idx: nbr,
                });
            }
        }
        scored.sort_unstable_by(|a, b| b.sim.partial_cmp(&a.sim).unwrap_or(Ordering::Equal));
        scored.truncate(max_conn);
        let nbrs = &mut self.nodes[node_idx].neighbors[level];
        nbrs.clear();
        nbrs.extend(scored.into_iter().map(|d| d.idx));
    }

    fn search_raw(&self, query: &[T], k: usize, ef_search: usize) -> Vec<(f64, usize)> {
        if k == 0 || self.nodes.is_empty() {
            return Vec::new();
        }
        let q_ctx = T::prepare_query(query);

        if self.id_to_idx.len() <= k.max(32) {
            let mut scored: Vec<(f64, usize)> = self
                .nodes
                .iter()
                .filter(|n| n.id != usize::MAX)
                .map(|n| (T::sim_ctx(query, q_ctx, &n.vector), n.id))
                .filter(|(s, _)| *s > 0.0)
                .collect();
            if scored.len() > k {
                scored.select_nth_unstable_by(k - 1, |a, b| {
                    b.0.partial_cmp(&a.0)
                        .unwrap_or(Ordering::Equal)
                        .then_with(|| a.1.cmp(&b.1))
                });
                scored.truncate(k);
            }
            scored.sort_by(|a, b| {
                b.0.partial_cmp(&a.0)
                    .unwrap_or(Ordering::Equal)
                    .then_with(|| a.1.cmp(&b.1))
            });
            return scored;
        }

        let mut curr = match self.enter_point {
            Some(ep) => ep,
            None => return Vec::new(),
        };

        for level in (1..=self.max_level).rev() {
            let mut curr_sim = T::sim_ctx(query, q_ctx, &self.nodes[curr].vector);
            loop {
                let mut changed = false;
                if level < self.nodes[curr].neighbors.len() {
                    for &nbr in &self.nodes[curr].neighbors[level] {
                        let sim = T::sim_ctx(query, q_ctx, &self.nodes[nbr].vector);
                        if sim > curr_sim {
                            curr_sim = sim;
                            curr = nbr;
                            changed = true;
                        }
                    }
                }
                if !changed {
                    break;
                }
            }
        }

        let ef = ef_search.max(k).max(16);
        let candidates = self.search_layer(query, q_ctx, &[curr], ef, 0);

        let mut results: Vec<(f64, usize)> = candidates
            .into_iter()
            .map(|n| (n.sim, self.nodes[n.idx].id))
            .filter(|(s, id)| *s > 0.0 && *id != usize::MAX)
            .collect();

        if results.len() > k {
            results.select_nth_unstable_by(k - 1, |a, b| {
                b.0.partial_cmp(&a.0)
                    .unwrap_or(Ordering::Equal)
                    .then_with(|| a.1.cmp(&b.1))
            });
            results.truncate(k);
        }

        results.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(Ordering::Equal)
                .then_with(|| a.1.cmp(&b.1))
        });

        results
    }
}

impl HnswGraph<f32> {
    /// Search for the `k` approximate nearest neighbors to `query`.
    /// Returns pairs of `(cosine_similarity, external_id)` sorted descending by similarity.
    pub fn search(&self, query: &[f32], k: usize, ef_search: usize) -> Vec<(f64, usize)> {
        self.search_raw(query, k, ef_search)
    }

    /// Search for `k` approximate nearest neighbors with detailed traversal telemetry and optional
    /// `ef_search` / `max_visited_nodes` caps (`LIN-1075`, `LIN-1076`).
    /// Returns `(Vec<(id, score)>, HnswSearchStats)`.
    pub fn search_with_stats(
        &self,
        query: &[f32],
        k: usize,
        ef_override: Option<usize>,
        max_visited: Option<usize>,
    ) -> (Vec<(usize, f32)>, HnswSearchStats) {
        if k == 0
            || self.is_empty()
            || query.is_empty()
            || self.dim.is_some_and(|d| query.len() != d)
        {
            return (Vec::new(), HnswSearchStats::default());
        }
        let visit_cap = max_visited.or(self.max_visited_nodes).unwrap_or(usize::MAX);
        if visit_cap == 0 {
            return (Vec::new(), HnswSearchStats::default());
        }
        let Some(mut curr) = self.enter_point else {
            return (Vec::new(), HnswSearchStats::default());
        };
        let q_norm = l2_norm_f64(query);
        if q_norm == 0.0 {
            return (Vec::new(), HnswSearchStats::default());
        }

        let ef = ef_override.unwrap_or(self.ef_search).max(k).max(1);
        let mut stats = HnswSearchStats::default();

        // Greedy search on upper layers `max_level..=1`.
        if self.max_level >= 1 {
            let mut upper_seen = rustc_hash::FxHashSet::default();
            upper_seen.insert(curr);
            stats.visited_nodes += 1;
            let mut curr_sim = cosine_with_q_norm(query, q_norm, &self.nodes[curr].vector);
            stats.distance_evals += 1;

            'upper: for level in (1..=self.max_level).rev() {
                loop {
                    if stats.visited_nodes >= visit_cap {
                        break 'upper;
                    }
                    let mut changed = false;
                    stats.candidate_expansions += 1;
                    if level < self.nodes[curr].neighbors.len() {
                        for &nbr in &self.nodes[curr].neighbors[level] {
                            if stats.visited_nodes >= visit_cap {
                                break 'upper;
                            }
                            if upper_seen.insert(nbr) {
                                stats.visited_nodes += 1;
                            }
                            let sim = cosine_with_q_norm(query, q_norm, &self.nodes[nbr].vector);
                            stats.distance_evals += 1;
                            if sim > curr_sim {
                                curr_sim = sim;
                                curr = nbr;
                                changed = true;
                            }
                        }
                    }
                    if !changed {
                        break;
                    }
                }
            }
        }

        // Layer-0 bounded beam search.
        let candidates = HNSW_SCRATCH.with(|cell| {
            let mut scratch = cell.borrow_mut();
            scratch.prepare(self.nodes.len());

            if stats.visited_nodes < visit_cap || self.max_level >= 1 {
                if scratch.visit(curr) && self.max_level == 0 {
                    stats.visited_nodes += 1;
                }
                let sim = cosine_with_q_norm(query, q_norm, &self.nodes[curr].vector);
                stats.distance_evals += 1;
                scratch.candidates.push(MaxSimNode { sim, idx: curr });
                scratch.w.push(MinSimNode { sim, idx: curr });
            }

            while let Some(c) = scratch.candidates.pop() {
                let worst_in_w = scratch.w.peek().map(|d| d.sim).unwrap_or(f64::NEG_INFINITY);
                if (c.sim < worst_in_w && scratch.w.len() >= ef) || stats.visited_nodes >= visit_cap
                {
                    break;
                }
                stats.candidate_expansions += 1;
                if let Some(level0) = self.nodes[c.idx].neighbors.first() {
                    for &nbr in level0 {
                        if stats.visited_nodes >= visit_cap {
                            break;
                        }
                        if scratch.visit(nbr) {
                            stats.visited_nodes += 1;
                            let sim = cosine_with_q_norm(query, q_norm, &self.nodes[nbr].vector);
                            stats.distance_evals += 1;
                            let worst_in_w =
                                scratch.w.peek().map(|x| x.sim).unwrap_or(f64::NEG_INFINITY);
                            if sim > worst_in_w || scratch.w.len() < ef {
                                scratch.candidates.push(MaxSimNode { sim, idx: nbr });
                                scratch.w.push(MinSimNode { sim, idx: nbr });
                                if scratch.w.len() > ef {
                                    scratch.w.pop();
                                }
                            }
                        }
                    }
                }
            }

            scratch
                .w
                .drain()
                .map(|n| (self.nodes[n.idx].id, n.sim as f32))
                .filter(|&(id, s)| id != usize::MAX && s > 0.0)
                .collect::<Vec<_>>()
        });

        let mut results = candidates;
        let cmp_hit =
            |a: &(usize, f32), b: &(usize, f32)| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0));
        if results.len() > k {
            results.select_nth_unstable_by(k - 1, cmp_hit);
            results.truncate(k);
        }
        results.sort_unstable_by(cmp_hit);
        (results, stats)
    }

    /// Convert this `f32` HNSW index into a compact SQ8-quantized HNSW index.
    ///
    /// Preserves graph topology while reducing vector storage by 75%.
    pub fn to_sq8(&self) -> HnswIndexSq8 {
        let nodes = self
            .nodes
            .iter()
            .map(|n| HnswNode {
                id: n.id,
                vector: quantize_sq8(&n.vector),
                neighbors: n.neighbors.clone(),
            })
            .collect();
        HnswGraph {
            nodes,
            id_to_idx: self.id_to_idx.clone(),
            enter_point: self.enter_point,
            max_level: self.max_level,
            m: self.m,
            m0: self.m0,
            ef_construction: self.ef_construction,
            ef_search: self.ef_search,
            seed: self.seed,
            max_visited_nodes: self.max_visited_nodes,
            dim: self.dim,
            ml: self.ml,
        }
    }

    /// Convert this `f32` HNSW index into a compact SQ8-quantized HNSW index,
    /// consuming `self` without cloning the graph adjacency lists.
    pub fn into_sq8(self) -> HnswIndexSq8 {
        let nodes = self
            .nodes
            .into_iter()
            .map(|n| HnswNode {
                id: n.id,
                vector: quantize_sq8(&n.vector),
                neighbors: n.neighbors,
            })
            .collect();
        HnswGraph {
            nodes,
            id_to_idx: self.id_to_idx,
            enter_point: self.enter_point,
            max_level: self.max_level,
            m: self.m,
            m0: self.m0,
            ef_construction: self.ef_construction,
            ef_search: self.ef_search,
            seed: self.seed,
            max_visited_nodes: self.max_visited_nodes,
            dim: self.dim,
            ml: self.ml,
        }
    }
}

/// Quantize an L2-normalized `f32` vector into a caller-provided `i8` slice (`out.len() >= v.len()`).
///
/// Maps `[-1.0, 1.0]` into `[-127, 127]` without heap allocation.
#[inline]
pub fn quantize_sq8_into(v: &[f32], out: &mut [i8]) {
    let n = v.len().min(out.len());
    for i in 0..n {
        out[i] = (v[i] * 127.0).round().clamp(-127.0, 127.0) as i8;
    }
}

/// Quantize an L2-normalized `f32` vector into an 8-bit signed integer vector (`i8`).
///
/// Maps `[-1.0, 1.0]` into `[-127, 127]`.
pub fn quantize_sq8(v: &[f32]) -> Arc<[i8]> {
    let mut quantized = vec![0i8; v.len()];
    quantize_sq8_into(v, &mut quantized);
    quantized.into()
}

/// Dequantize an 8-bit SQ8 vector back into `f32`.
pub fn dequantize_sq8(v: &[i8]) -> Vec<f32> {
    const INV: f32 = 1.0 / 127.0;
    v.iter().map(|&x| (x as f32) * INV).collect()
}

/// Raw `i32` dot product between two `i8` slices of length `n = a.len().min(b.len())`.
#[inline]
fn dot_sq8_raw(a: &[i8], b: &[i8]) -> i32 {
    let n = a.len().min(b.len());
    if n == 0 {
        return 0;
    }
    #[cfg(target_arch = "aarch64")]
    {
        unsafe { dot_sq8_neon(a, b, n) }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        dot_sq8_scalar(a, b, n)
    }
}

/// Dot product / cosine similarity between two SQ8-quantized vectors.
///
/// Uses ARM NEON integer widening multiply-accumulate on aarch64 and an 8-way
/// unrolled integer accumulator elsewhere. Scaled by `(127.0 * 127.0)^-1`.
#[inline]
pub fn dot_sq8(a: &[i8], b: &[i8]) -> f64 {
    let total = dot_sq8_raw(a, b);
    if total == 0 {
        return 0.0;
    }

    const SCALE: f64 = 1.0 / (127.0 * 127.0);
    let sim = (total as f64) * SCALE;
    sim.clamp(-1.0, 1.0)
}

#[cfg(all(target_arch = "aarch64", target_feature = "dotprod"))]
#[inline]
unsafe fn dot_sq8_neon(a: &[i8], b: &[i8], n: usize) -> i32 {
    use std::arch::aarch64::*;
    // Rust 1.88 lacks the stable intrinsic for SDOT. This function is
    // compiled only for targets with dotprod enabled.
    #[inline(always)]
    fn dot_accumulate(mut sum: int32x4_t, lhs: int8x16_t, rhs: int8x16_t) -> int32x4_t {
        unsafe {
            std::arch::asm!(
                "sdot {sum:v}.4s, {lhs:v}.16b, {rhs:v}.16b",
                sum = inout(vreg) sum,
                lhs = in(vreg) lhs,
                rhs = in(vreg) rhs,
                options(pure, nomem, nostack, preserves_flags),
            );
        }
        sum
    }
    let ap = a.as_ptr();
    let bp = b.as_ptr();
    let chunks64 = n / 64;
    let mut total = unsafe {
        let mut acc0 = vdupq_n_s32(0);
        let mut acc1 = vdupq_n_s32(0);
        let mut acc2 = vdupq_n_s32(0);
        let mut acc3 = vdupq_n_s32(0);
        for c in 0..chunks64 {
            let off = c * 64;
            acc0 = dot_accumulate(acc0, vld1q_s8(ap.add(off)), vld1q_s8(bp.add(off)));
            acc1 = dot_accumulate(acc1, vld1q_s8(ap.add(off + 16)), vld1q_s8(bp.add(off + 16)));
            acc2 = dot_accumulate(acc2, vld1q_s8(ap.add(off + 32)), vld1q_s8(bp.add(off + 32)));
            acc3 = dot_accumulate(acc3, vld1q_s8(ap.add(off + 48)), vld1q_s8(bp.add(off + 48)));
        }
        let mut acc = vaddq_s32(vaddq_s32(acc0, acc1), vaddq_s32(acc2, acc3));
        let mut off = chunks64 * 64;
        while off + 16 <= n {
            acc = dot_accumulate(acc, vld1q_s8(ap.add(off)), vld1q_s8(bp.add(off)));
            off += 16;
        }
        (vaddvq_s32(acc), off)
    };
    for i in total.1..n {
        total.0 += (a[i] as i32) * (b[i] as i32);
    }
    total.0
}

#[cfg(all(target_arch = "aarch64", not(target_feature = "dotprod")))]
#[inline]
unsafe fn dot_sq8_neon(a: &[i8], b: &[i8], n: usize) -> i32 {
    use std::arch::aarch64::*;
    let chunks = n / 16;
    let ap = a.as_ptr();
    let bp = b.as_ptr();
    let mut total = unsafe {
        let mut acc0 = vdupq_n_s32(0);
        let mut acc1 = vdupq_n_s32(0);
        for c in 0..chunks {
            let off = c * 16;
            let va = vld1q_s8(ap.add(off));
            let vb = vld1q_s8(bp.add(off));
            let prod_lo = vmull_s8(vget_low_s8(va), vget_low_s8(vb));
            let prod_hi = vmull_s8(vget_high_s8(va), vget_high_s8(vb));
            acc0 = vpadalq_s16(acc0, prod_lo);
            acc1 = vpadalq_s16(acc1, prod_hi);
        }
        vaddvq_s32(vaddq_s32(acc0, acc1))
    };
    for i in (chunks * 16)..n {
        total += (a[i] as i32) * (b[i] as i32);
    }
    total
}

#[cfg(not(target_arch = "aarch64"))]
#[inline]
fn dot_sq8_scalar(a: &[i8], b: &[i8], n: usize) -> i32 {
    let (a, b) = (&a[..n], &b[..n]);
    let mut a_chunks = a.chunks_exact(8);
    let mut b_chunks = b.chunks_exact(8);
    let mut sum0 = 0i32;
    let mut sum1 = 0i32;
    let mut sum2 = 0i32;
    let mut sum3 = 0i32;

    for (ac, bc) in (&mut a_chunks).zip(&mut b_chunks) {
        sum0 += (ac[0] as i32) * (bc[0] as i32) + (ac[1] as i32) * (bc[1] as i32);
        sum1 += (ac[2] as i32) * (bc[2] as i32) + (ac[3] as i32) * (bc[3] as i32);
        sum2 += (ac[4] as i32) * (bc[4] as i32) + (ac[5] as i32) * (bc[5] as i32);
        sum3 += (ac[6] as i32) * (bc[6] as i32) + (ac[7] as i32) * (bc[7] as i32);
    }

    let mut total = (sum0 + sum1) + (sum2 + sum3);
    for (&x, &y) in a_chunks.remainder().iter().zip(b_chunks.remainder()) {
        total += (x as i32) * (y as i32);
    }
    total
}

impl HnswGraph<i8> {
    pub fn build_f32(items: impl IntoIterator<Item = (usize, Arc<[f32]>)>) -> Self {
        let mut index = Self::default();
        for (id, vec) in items {
            index.insert_f32(id, &vec);
        }
        index
    }

    pub fn insert_f32(&mut self, id: usize, vector: &[f32]) {
        self.insert(id, quantize_sq8(vector));
    }

    /// Search for `k` approximate nearest neighbors with a raw `f32` query vector.
    ///
    /// The query vector is quantized once to SQ8 on the stack (for `dim <= 1024`) before traversing.
    pub fn search(&self, query: &[f32], k: usize, ef_search: usize) -> Vec<(f64, usize)> {
        let mut q_sq8: smallvec::SmallVec<[i8; 1024]> =
            smallvec::SmallVec::with_capacity(query.len());
        q_sq8.resize(query.len(), 0);
        quantize_sq8_into(query, &mut q_sq8);
        self.search_sq8(&q_sq8, k, ef_search)
    }

    /// Search for `k` approximate nearest neighbors with an already quantized `i8` query vector.
    pub fn search_sq8(&self, query: &[i8], k: usize, ef_search: usize) -> Vec<(f64, usize)> {
        self.search_raw(query, k, ef_search)
    }
}

/// Unified vector index supporting standard uncompressed `f32` (HnswIndex)
/// or memory-optimized 8-bit scalar quantization (HnswIndexSq8).
#[derive(Clone, Debug)]
pub enum VectorIndex {
    F32(HnswIndex),
    Sq8(HnswIndexSq8),
}

impl Default for VectorIndex {
    fn default() -> Self {
        Self::F32(HnswIndex::default())
    }
}

impl VectorIndex {
    pub fn new_f32(m: usize, ef: usize) -> Self {
        Self::F32(HnswIndex::new(m, ef))
    }

    pub fn new_sq8(m: usize, ef: usize) -> Self {
        Self::Sq8(HnswIndexSq8::new(m, ef))
    }

    pub fn is_sq8(&self) -> bool {
        matches!(self, Self::Sq8(_))
    }

    pub fn to_sq8(&self) -> Self {
        match self {
            Self::F32(idx) => Self::Sq8(idx.to_sq8()),
            Self::Sq8(idx) => Self::Sq8(idx.clone()),
        }
    }

    pub fn into_sq8(self) -> Self {
        match self {
            Self::F32(idx) => Self::Sq8(idx.into_sq8()),
            Self::Sq8(idx) => Self::Sq8(idx),
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        match self {
            Self::F32(idx) => idx.len(),
            Self::Sq8(idx) => idx.len(),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        match self {
            Self::F32(idx) => idx.is_empty(),
            Self::Sq8(idx) => idx.is_empty(),
        }
    }

    pub fn resident_memory(&self) -> usize {
        match self {
            Self::F32(idx) => idx.resident_memory(),
            Self::Sq8(idx) => idx.resident_memory(),
        }
    }

    pub fn insert(&mut self, id: usize, vector: Arc<[f32]>) {
        match self {
            Self::F32(idx) => idx.insert(id, vector),
            Self::Sq8(idx) => idx.insert_f32(id, &vector),
        }
    }

    pub fn remove(&mut self, id: usize) {
        match self {
            Self::F32(idx) => idx.remove(id),
            Self::Sq8(idx) => idx.remove(id),
        }
    }

    pub fn move_id(&mut self, from: usize, to: usize) {
        match self {
            Self::F32(idx) => idx.move_id(from, to),
            Self::Sq8(idx) => idx.move_id(from, to),
        }
    }

    pub fn clear(&mut self) {
        match self {
            Self::F32(idx) => idx.clear(),
            Self::Sq8(idx) => idx.clear(),
        }
    }

    pub fn search(&self, query: &[f32], k: usize, ef_search: usize) -> Vec<(f64, usize)> {
        match self {
            Self::F32(idx) => idx.search(query, k, ef_search),
            Self::Sq8(idx) => idx.search(query, k, ef_search),
        }
    }
}

thread_local! {
    /// Reused approximate-score scratch for [`FlatVecMatrix::search_top_k`]: one `f32` per row
    /// and the surviving candidate indices, so a scan neither allocates nor grows per query.
    static APPROX_SCAN: std::cell::RefCell<(Vec<f32>, Vec<u32>)> =
        std::cell::RefCell::new((Vec::new(), Vec::new()));
}

#[allow(dead_code)]
#[inline]
fn encode_vec_sq8(vec_opt: Option<&[f32]>, out_sq8: &mut [i8]) -> (u8, f32) {
    let dim = out_sq8.len();
    let Some(v) = vec_opt.filter(|v| dim > 0 && v.len() == dim) else {
        out_sq8.fill(0);
        return (0, 0.0);
    };

    let mut s0 = 0.0f64;
    let mut s1 = 0.0f64;
    let mut s2 = 0.0f64;
    let mut s3 = 0.0f64;
    let mut max_abs = 0.0f32;
    let mut chunks = v.chunks_exact(4);
    for c in &mut chunks {
        let (x0, x1, x2, x3) = (c[0], c[1], c[2], c[3]);
        s0 += (x0 as f64) * (x0 as f64);
        s1 += (x1 as f64) * (x1 as f64);
        s2 += (x2 as f64) * (x2 as f64);
        s3 += (x3 as f64) * (x3 as f64);
        let m01 = x0.abs().max(x1.abs());
        let m23 = x2.abs().max(x3.abs());
        max_abs = max_abs.max(m01.max(m23));
    }
    let mut s = (s0 + s1) + (s2 + s3);
    for &x in chunks.remainder() {
        s += (x as f64) * (x as f64);
        max_abs = max_abs.max(x.abs());
    }
    if !s.is_finite() || s <= 1e-18 || !max_abs.is_finite() || max_abs == 0.0 {
        out_sq8.fill(0);
        return (0, 0.0);
    }

    let norm = s.sqrt();
    // Unit-normalized per-row SQ8 scale: `max_j |v[j] / norm| / 127.0`.
    // Notice `norm` cancels in quantization: `(v[j] / norm) / unit_scale == v[j] * 127.0 / max_abs`.
    let unit_scale = ((max_abs as f64) / (norm * 127.0)) as f32;
    if !unit_scale.is_finite() || unit_scale == 0.0 {
        out_sq8.fill(0);
        return (0, 0.0);
    }
    let quant_mul = 127.0f64 / (max_abs as f64);
    if quant_mul <= (f32::MAX as f64) * 0.5 {
        let qm = quant_mul as f32;
        for (dst, &x) in out_sq8.iter_mut().zip(v.iter()) {
            *dst = (x * qm).round().clamp(-127.0, 127.0) as i8;
        }
    } else {
        for (dst, &x) in out_sq8.iter_mut().zip(v.iter()) {
            *dst = ((x as f64) * quant_mul).round().clamp(-127.0, 127.0) as i8;
        }
    }
    (1, unit_scale)
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default)]
struct FlatVecInner {
    valid_count: usize,
    valid: Vec<u8>,
    sq8: Vec<i8>,
    unit_scales: Vec<f32>,
}

/// Contiguous collection-aligned SQ8 matrix for fast two-stage exact top-K
/// cosine search (`search vec` / `search hybrid`) without pointer-chasing `Row`s.
///
/// Backed by `Arc<FlatVecInner>` so `FlatVecMatrix::clone()` in `Store::clone_mem()` is `O(1)`.
#[allow(dead_code)]
#[derive(Debug, Clone, Default)]
pub struct FlatVecMatrix {
    dim: usize,
    len: usize,
    inner: Arc<FlatVecInner>,
}

#[allow(dead_code)]
impl FlatVecMatrix {
    #[inline]
    pub fn new(dim: usize) -> Self {
        Self {
            dim,
            len: 0,
            inner: Arc::new(FlatVecInner::default()),
        }
    }

    #[inline]
    pub fn with_capacity(dim: usize, capacity: usize) -> Self {
        Self {
            dim,
            len: 0,
            inner: Arc::new(FlatVecInner {
                valid_count: 0,
                valid: Vec::with_capacity(capacity),
                sq8: Vec::with_capacity(capacity.saturating_mul(dim)),
                unit_scales: Vec::with_capacity(capacity),
            }),
        }
    }

    #[inline]
    pub fn dim(&self) -> usize {
        self.dim
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn valid_count(&self) -> usize {
        self.inner.valid_count
    }

    pub fn clear(&mut self) {
        if self.len == 0 {
            return;
        }
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.valid_count = 0;
            inner.valid.clear();
            inner.sq8.clear();
            inner.unit_scales.clear();
        } else {
            self.inner = Arc::new(FlatVecInner::default());
        }
        self.len = 0;
    }

    pub fn truncate(&mut self, new_len: usize) {
        if new_len >= self.len {
            return;
        }
        let inner = Arc::make_mut(&mut self.inner);
        let dropped_valid: usize = inner.valid[new_len..].iter().map(|&v| v as usize).sum();
        inner.valid_count = inner.valid_count.saturating_sub(dropped_valid);
        inner.valid.truncate(new_len);
        inner.unit_scales.truncate(new_len);
        inner.sq8.truncate(new_len * self.dim);
        self.len = new_len;
    }

    pub fn build<'a>(len: usize, dim: usize, get_vec: impl Fn(usize) -> Option<&'a [f32]>) -> Self {
        if len == 0 {
            return Self::new(dim);
        }
        let mut valid = vec![0u8; len];
        let mut sq8 = vec![0i8; len.checked_mul(dim).expect("FlatVecMatrix size overflow")];
        let mut unit_scales = vec![0.0f32; len];
        let mut valid_count = 0usize;

        if dim > 0 {
            for i in 0..len {
                let row_sq8 = &mut sq8[i * dim..(i + 1) * dim];
                let (v_flag, u_scale) = encode_vec_sq8(get_vec(i), row_sq8);
                valid[i] = v_flag;
                unit_scales[i] = u_scale;
                valid_count += v_flag as usize;
            }
        }

        Self {
            dim,
            len,
            inner: Arc::new(FlatVecInner {
                valid_count,
                valid,
                sq8,
                unit_scales,
            }),
        }
    }

    pub fn append(&mut self, vec_opt: Option<&[f32]>) {
        let dim = self.dim;
        let inner = Arc::make_mut(&mut self.inner);
        if dim == 0 {
            inner.valid.push(0);
            inner.unit_scales.push(0.0);
            self.len += 1;
            return;
        }
        let start = self.len * dim;
        inner.sq8.resize(start + dim, 0);
        let (v_flag, u_scale) = encode_vec_sq8(vec_opt, &mut inner.sq8[start..start + dim]);
        inner.valid.push(v_flag);
        inner.unit_scales.push(u_scale);
        inner.valid_count += v_flag as usize;
        self.len += 1;
    }

    pub fn set(&mut self, idx: usize, vec_opt: Option<&[f32]>) {
        if idx >= self.len {
            while self.len < idx {
                self.append(None);
            }
            self.append(vec_opt);
            return;
        }
        let dim = self.dim;
        let inner = Arc::make_mut(&mut self.inner);
        inner.valid_count -= inner.valid[idx] as usize;
        if dim == 0 {
            inner.valid[idx] = 0;
            inner.unit_scales[idx] = 0.0;
            return;
        }
        let start = idx * dim;
        let (v_flag, u_scale) = encode_vec_sq8(vec_opt, &mut inner.sq8[start..start + dim]);
        inner.valid[idx] = v_flag;
        inner.unit_scales[idx] = u_scale;
        inner.valid_count += v_flag as usize;
    }

    pub fn swap_remove(&mut self, idx: usize) {
        if idx >= self.len {
            return;
        }
        let last = self.len - 1;
        let dim = self.dim;
        let inner = Arc::make_mut(&mut self.inner);
        inner.valid_count -= inner.valid[idx] as usize;
        if idx != last {
            inner.valid[idx] = inner.valid[last];
            inner.unit_scales[idx] = inner.unit_scales[last];
            if dim > 0 {
                inner
                    .sq8
                    .copy_within(last * dim..(last + 1) * dim, idx * dim);
            }
        }
        inner.valid.pop();
        inner.unit_scales.pop();
        if dim > 0 {
            inner.sq8.truncate(last * dim);
        }
        self.len = last;
    }

    pub fn search_top_k<'a>(
        &self,
        query: &[f32],
        k: usize,
        get_exact: impl Fn(usize) -> Option<&'a [f32]>,
    ) -> Vec<(f64, usize)> {
        let dim = self.dim;
        let inner = &*self.inner;
        if k == 0 || self.len == 0 || dim == 0 || query.len() != dim || inner.valid_count == 0 {
            return Vec::new();
        }
        let q_norm = l2_norm_f64(query);
        if q_norm == 0.0 {
            return Vec::new();
        }

        let cmp_vec = |a: &(f64, usize), b: &(f64, usize)| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(Ordering::Equal)
                .then_with(|| a.1.cmp(&b.1))
        };

        let cand_k = if k <= 128 {
            (k * 4).clamp(64, 512)
        } else {
            k.saturating_mul(2).max(512)
        };

        // Direct exact pass when k covers at least half the collection or valid rows fit in cand_k.
        if k >= self.len / 2 || inner.valid_count <= cand_k {
            let mut scored = Vec::with_capacity(inner.valid_count);
            for i in 0..self.len {
                if inner.valid[i] != 0
                    && let Some(exact_vec) = get_exact(i)
                {
                    let score = cosine_with_q_norm(query, q_norm, exact_vec);
                    if score > 0.01 {
                        scored.push((score, i));
                    }
                }
            }
            if scored.len() > k {
                scored.select_nth_unstable_by(k - 1, cmp_vec);
                scored.truncate(k);
            }
            scored.sort_unstable_by(cmp_vec);
            return scored;
        }

        // Normalize and quantize `query` on the stack (`SmallVec<[i8; 1024]>`).
        let mut q_sq8: smallvec::SmallVec<[i8; 1024]> = smallvec::SmallVec::with_capacity(dim);
        q_sq8.resize(dim, 0);
        let (q_valid, q_scale) = encode_vec_sq8(Some(query), &mut q_sq8);
        if q_valid == 0 {
            return Vec::new();
        }

        let valid = &inner.valid[..self.len];
        let scales = &inner.unit_scales[..self.len];
        let sq8 = &inner.sq8[..self.len * dim];

        // Score every row in one branch-free pass, then keep the best `cand_k` by a single
        // selection. A bounded heap inside the scan put a data-dependent branch and a sift
        // into the dot-product loop; the retained set is identical because both keep the top
        // `cand_k` by (higher `approx`, then lower row index), and both drop `approx <= -0.02`.
        let (mut scores, mut cand_idxs) = APPROX_SCAN.with(|cell| {
            let (s, i) = &mut *cell.borrow_mut();
            (std::mem::take(s), std::mem::take(i))
        });
        scores.clear();
        scores.resize(self.len, f32::NEG_INFINITY);
        for i in 0..self.len {
            if valid[i] == 0 {
                continue;
            }
            let row_sq8 = &sq8[i * dim..(i + 1) * dim];
            let dot = dot_sq8_raw(&q_sq8, row_sq8);
            scores[i] = (dot as f32) * (q_scale * scales[i]);
        }
        cand_idxs.clear();
        cand_idxs.extend(
            (0..self.len)
                .filter(|&i| scores[i] > -0.02)
                .map(|i| i as u32),
        );
        if cand_idxs.len() > cand_k {
            cand_idxs.select_nth_unstable_by(cand_k - 1, |&a, &b| {
                scores[b as usize]
                    .total_cmp(&scores[a as usize])
                    .then_with(|| a.cmp(&b))
            });
            cand_idxs.truncate(cand_k);
        }
        // Ascending order so exact `get_exact(idx)` reads stream forward in memory.
        cand_idxs.sort_unstable();
        APPROX_SCAN.with(|cell| {
            let (s, _) = &mut *cell.borrow_mut();
            *s = scores;
        });

        let mut refined = Vec::with_capacity(cand_idxs.len());
        for &idx in &cand_idxs {
            if let Some(exact_vec) = get_exact(idx as usize) {
                let score = cosine_with_q_norm(query, q_norm, exact_vec);
                if score > 0.01 {
                    refined.push((score, idx as usize));
                }
            }
        }
        APPROX_SCAN.with(|cell| {
            let (_, i) = &mut *cell.borrow_mut();
            *i = cand_idxs;
        });
        if refined.len() > k {
            refined.select_nth_unstable_by(k - 1, cmp_vec);
            refined.truncate(k);
        }
        refined.sort_unstable_by(cmp_vec);
        refined
    }
}

pub(crate) enum RowEmbedText<'a> {
    Empty,
    Borrowed(&'a str),
    Appended,
}

#[inline]
fn prepare_embed_texts<'a>(texts: [Option<&'a str>; 3], buf: &mut String) -> RowEmbedText<'a> {
    let bytes = texts.iter().flatten().map(|t| t.len()).sum::<usize>();
    if bytes == 0 {
        return RowEmbedText::Empty;
    }
    if let Some(first) = texts.iter().position(|t| t.is_some_and(|s| !s.is_empty()))
        && texts[first + 1..].iter().all(Option::is_none)
    {
        return RowEmbedText::Borrowed(texts[first].unwrap());
    }
    buf.clear();
    buf.reserve(bytes + 2);
    for text in texts.into_iter().flatten() {
        if !buf.is_empty() {
            buf.push(' ');
        }
        buf.push_str(text);
    }
    RowEmbedText::Appended
}

#[inline]
fn prepare_row_embed_text_slots<'a>(
    row: &'a crate::store::Row,
    slots: &mut [crate::store::row::FieldSlot<'_>; 3],
    buf: &mut String,
) -> RowEmbedText<'a> {
    let [s0, s1, s2] = slots;
    let texts = [
        s0.get(row).and_then(crate::store::Cell::text),
        s1.get(row).and_then(crate::store::Cell::text),
        s2.get(row).and_then(crate::store::Cell::text),
    ];
    prepare_embed_texts(texts, buf)
}

/// Append or extract the text blob used for embedding a row (title / body / snippet).
/// Reuses `buf` if multiple fields are present.
pub(crate) fn prepare_row_embed_text<'a>(
    row: &'a crate::store::Row,
    buf: &mut String,
) -> RowEmbedText<'a> {
    let texts = ["title", "body", "snippet"].map(|k| crate::store::row_text(row, k));
    prepare_embed_texts(texts, buf)
}

/// Text blob used for embedding a row (title / body / snippet).
pub(crate) fn row_embed_text(row: &crate::store::Row) -> std::borrow::Cow<'_, str> {
    let mut buf = String::new();
    match prepare_row_embed_text(row, &mut buf) {
        RowEmbedText::Empty => std::borrow::Cow::Borrowed(""),
        RowEmbedText::Borrowed(s) => std::borrow::Cow::Borrowed(s),
        RowEmbedText::Appended => std::borrow::Cow::Owned(buf),
    }
}

/// Assembled document text and token statistics inspected prior to embedding (`LIN-1033`, `LIN-1035`).
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct EmbedTextInspection {
    pub assembled_text: String,
    pub byte_len: usize,
    pub token_count: usize,
}

/// Inspect the exact assembled embedding text, UTF-8 byte length, and word count for `row`
/// (`LIN-1033`, `LIN-1035`).
pub fn inspect_row_embed_text(row: &crate::store::Row) -> EmbedTextInspection {
    let assembled_text = row_embed_text(row).into_owned();
    let byte_len = assembled_text.len();
    let mut scratch = String::new();
    let lowered = crate::fts::lowercased(&assembled_text, &mut scratch);
    let mut token_count = 0usize;
    crate::fts::for_each_word(lowered, |_| {
        token_count += 1;
    });
    EmbedTextInspection {
        assembled_text,
        byte_len,
        token_count,
    }
}

fn panic_payload_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic payload".to_owned()
    }
}

/// Bounded permit limiter for neural/remote [`Embedder`] calls (`D28`: `LIN-1115`, `LIN-1116`).
#[derive(Debug)]
pub struct EmbedConcurrencyLimiter {
    limit: usize,
    in_flight: std::sync::Mutex<usize>,
    cv: std::sync::Condvar,
    active_atomic: std::sync::atomic::AtomicUsize,
    peak_atomic: std::sync::atomic::AtomicUsize,
}

impl EmbedConcurrencyLimiter {
    pub fn new(limit: usize) -> Arc<Self> {
        let clamped = limit.max(1);
        Arc::new(Self {
            limit: clamped,
            in_flight: std::sync::Mutex::new(0),
            cv: std::sync::Condvar::new(),
            active_atomic: std::sync::atomic::AtomicUsize::new(0),
            peak_atomic: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    pub fn limit(&self) -> usize {
        self.limit
    }

    pub fn active_in_flight(&self) -> usize {
        self.active_atomic
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn peak_in_flight(&self) -> usize {
        self.peak_atomic.load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn acquire<'a>(
        &'a self,
        timeout: Option<std::time::Duration>,
    ) -> Result<EmbedPermitGuard<'a>, crate::error::Error> {
        let mut g = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        if *g >= self.limit {
            if let Some(dur) = timeout {
                let deadline = std::time::Instant::now() + dur;
                while *g >= self.limit {
                    let now = std::time::Instant::now();
                    if now >= deadline {
                        return Err(crate::error::Error::deadline_exceeded(format!(
                            "embedder concurrency queue timed out after {dur:?} (limit={})",
                            self.limit
                        )));
                    }
                    let (next_g, _) = self
                        .cv
                        .wait_timeout(g, deadline - now)
                        .unwrap_or_else(|e| e.into_inner());
                    g = next_g;
                }
            } else {
                while *g >= self.limit {
                    g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner());
                }
            }
        }
        *g += 1;
        let cur = *g;
        self.active_atomic
            .store(cur, std::sync::atomic::Ordering::Release);
        self.peak_atomic
            .fetch_max(cur, std::sync::atomic::Ordering::AcqRel);
        Ok(EmbedPermitGuard { limiter: self })
    }
}

pub struct EmbedPermitGuard<'a> {
    limiter: &'a EmbedConcurrencyLimiter,
}

impl Drop for EmbedPermitGuard<'_> {
    fn drop(&mut self) {
        let mut g = self
            .limiter
            .in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *g = g.saturating_sub(1);
        self.limiter
            .active_atomic
            .store(*g, std::sync::atomic::Ordering::Release);
        self.limiter.cv.notify_one();
    }
}

/// Panic-isolating, resource-bounded, dimension-validating wrapper around an [`Embedder`]
/// (`LIN-1029`..`LIN-1032`, `LIN-1037`, `LIN-1038`, `LIN-1111`, `LIN-1113`, `LIN-1115`, `LIN-1116`).
#[derive(Debug, Clone)]
pub struct SafeEmbedderWrapper<E> {
    pub inner: E,
    pub max_text_bytes: usize,
    pub max_batch_output_bytes: usize,
    limiter: Option<Arc<EmbedConcurrencyLimiter>>,
    timeout: Option<std::time::Duration>,
    strict_mode: bool,
}

impl<E> SafeEmbedderWrapper<E> {
    pub fn new(inner: E, max_text_bytes: usize, max_batch_output_bytes: usize) -> Self {
        Self {
            inner,
            max_text_bytes,
            max_batch_output_bytes,
            limiter: None,
            timeout: None,
            strict_mode: false,
        }
    }

    pub fn with_defaults(inner: E) -> Self {
        Self::new(inner, 1024 * 1024, 64 * 1024 * 1024)
    }

    /// Bound concurrent in-flight embedding calls across threads (`D28`: `LIN-1115`).
    pub fn with_max_concurrency(mut self, max_in_flight: usize) -> Self {
        self.limiter = Some(EmbedConcurrencyLimiter::new(max_in_flight));
        self
    }

    /// Enforce an execution/queue wall-clock timeout on embedding calls (`D28`: `LIN-1116`).
    pub fn with_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Enable strict remote failure propagation during DML/transactions (`D28`: `LIN-1111`).
    pub fn with_strict_mode(mut self, strict: bool) -> Self {
        self.strict_mode = strict;
        self
    }

    /// Current number of active in-flight calls holding a concurrency permit (`LIN-1115`).
    pub fn active_in_flight(&self) -> usize {
        self.limiter.as_ref().map_or(0, |l| l.active_in_flight())
    }

    /// Peak concurrent in-flight calls observed on this wrapper (`LIN-1115`).
    pub fn peak_in_flight(&self) -> usize {
        self.limiter.as_ref().map_or(0, |l| l.peak_in_flight())
    }

    pub fn inner(&self) -> &E {
        &self.inner
    }
}

impl<E: Embedder> SafeEmbedderWrapper<E> {
    fn validate_vec(&self, vec: &[f32]) -> Result<usize, crate::error::Error> {
        let expected_dim = self.inner.dim();
        if vec.len() != expected_dim {
            return Err(crate::error::Error::incompatible_model(format!(
                "embedder '{}' dimension mismatch: expected {}, got {}",
                self.inner.id(),
                expected_dim,
                vec.len()
            )));
        }
        if !vec.iter().all(|x| x.is_finite()) {
            return Err(crate::error::Error::corrupt(format!(
                "embedder '{}' produced non-finite float values",
                self.inner.id()
            )));
        }
        Ok(vec.len().saturating_mul(std::mem::size_of::<f32>()))
    }

    fn check_single_budget(&self, text: &str) -> Result<(), crate::error::Error> {
        if text.len() > self.max_text_bytes {
            return Err(crate::error::Error::resource_limit(format!(
                "embed input length {} exceeds max_text_bytes {}",
                text.len(),
                self.max_text_bytes
            )));
        }
        let nominal_bytes = self.inner.dim().saturating_mul(std::mem::size_of::<f32>());
        if nominal_bytes > self.max_batch_output_bytes {
            return Err(crate::error::Error::resource_limit(format!(
                "embed output bytes {nominal_bytes} exceeds max_batch_output_bytes {}",
                self.max_batch_output_bytes
            )));
        }
        Ok(())
    }

    fn check_batch_budget(&self, texts: &[&str]) -> Result<(), crate::error::Error> {
        for (i, text) in texts.iter().enumerate() {
            if text.len() > self.max_text_bytes {
                return Err(crate::error::Error::resource_limit(format!(
                    "embed batch item {i} length {} exceeds max_text_bytes {}",
                    text.len(),
                    self.max_text_bytes
                )));
            }
        }
        let nominal_total = texts
            .len()
            .saturating_mul(self.inner.dim())
            .saturating_mul(std::mem::size_of::<f32>());
        if nominal_total > self.max_batch_output_bytes {
            return Err(crate::error::Error::resource_limit(format!(
                "embed batch output {nominal_total} bytes exceeds max_batch_output_bytes {}",
                self.max_batch_output_bytes
            )));
        }
        Ok(())
    }

    /// Embed a single text with byte-limit enforcement, concurrency bound, timeout, panic isolation, and output validation.
    pub fn try_embed(&self, text: &str) -> Result<Arc<[f32]>, crate::error::Error> {
        self.check_single_budget(text)?;
        let start = std::time::Instant::now();
        let _permit = match &self.limiter {
            Some(lim) => Some(lim.acquire(self.timeout)?),
            None => None,
        };
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.inner.embed(text)));
        let vec = match res {
            Ok(v) => v,
            Err(payload) => {
                let msg = panic_payload_message(payload);
                return Err(crate::error::Error::runtime(format!(
                    "embedder '{}' panicked: {msg}",
                    self.inner.id()
                )));
            }
        };
        if let Some(dur) = self.timeout
            && start.elapsed() > dur
        {
            return Err(crate::error::Error::deadline_exceeded(format!(
                "embedder '{}' exceeded timeout {dur:?}",
                self.inner.id()
            )));
        }
        let actual_bytes = self.validate_vec(&vec)?;
        if actual_bytes > self.max_batch_output_bytes {
            return Err(crate::error::Error::resource_limit(format!(
                "embed output bytes {actual_bytes} exceeds max_batch_output_bytes {}",
                self.max_batch_output_bytes
            )));
        }
        Ok(vec)
    }

    /// Strictly embed a single text, propagating transport/HTTP errors (`D28`: `LIN-1111`, `LIN-1116`).
    pub fn try_embed_strict(&self, text: &str) -> Result<Arc<[f32]>, crate::error::Error> {
        self.check_single_budget(text)?;
        let start = std::time::Instant::now();
        let _permit = match &self.limiter {
            Some(lim) => Some(lim.acquire(self.timeout)?),
            None => None,
        };
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.inner.try_embed_strict(text)
        }));
        let vec = match res {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => return Err(e),
            Err(payload) => {
                let msg = panic_payload_message(payload);
                return Err(crate::error::Error::runtime(format!(
                    "embedder '{}' panicked: {msg}",
                    self.inner.id()
                )));
            }
        };
        if let Some(dur) = self.timeout
            && start.elapsed() > dur
        {
            return Err(crate::error::Error::deadline_exceeded(format!(
                "embedder '{}' exceeded timeout {dur:?}",
                self.inner.id()
            )));
        }
        let actual_bytes = self.validate_vec(&vec)?;
        if actual_bytes > self.max_batch_output_bytes {
            return Err(crate::error::Error::resource_limit(format!(
                "embed output bytes {actual_bytes} exceeds max_batch_output_bytes {}",
                self.max_batch_output_bytes
            )));
        }
        Ok(vec)
    }

    /// Strictly embed a batch of texts, aborting immediately on transport/HTTP error, timeout,
    /// panic, or dimension mismatch without retaining partial outputs (`D28`: `LIN-1111`, `LIN-1115`, `LIN-1116`).
    pub fn try_embed_batch_strict(
        &self,
        texts: &[&str],
    ) -> Result<Vec<Arc<[f32]>>, crate::error::Error> {
        self.check_batch_budget(texts)?;
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let start = std::time::Instant::now();
        let _permit = match &self.limiter {
            Some(lim) => Some(lim.acquire(self.timeout)?),
            None => None,
        };
        if let Some(dur) = self.timeout
            && start.elapsed() > dur
        {
            return Err(crate::error::Error::deadline_exceeded(format!(
                "embedder '{}' batch exceeded timeout {dur:?}",
                self.inner.id()
            )));
        }
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.inner.try_embed_batch_strict(texts)
        }));
        let vecs = match res {
            Ok(Ok(vs)) => vs,
            Ok(Err(e)) => return Err(e),
            Err(payload) => {
                let msg = panic_payload_message(payload);
                return Err(crate::error::Error::runtime(format!(
                    "embedder '{}' panicked in strict batch: {msg}",
                    self.inner.id()
                )));
            }
        };
        if let Some(dur) = self.timeout
            && start.elapsed() > dur
        {
            return Err(crate::error::Error::deadline_exceeded(format!(
                "embedder '{}' batch exceeded timeout {dur:?}",
                self.inner.id()
            )));
        }
        if vecs.len() != texts.len() {
            return Err(crate::error::Error::runtime(format!(
                "embedder '{}' returned {} vectors for {} inputs",
                self.inner.id(),
                vecs.len(),
                texts.len()
            )));
        }
        let mut total_bytes = 0usize;
        for vec in &vecs {
            total_bytes = total_bytes.saturating_add(self.validate_vec(vec)?);
            if total_bytes > self.max_batch_output_bytes {
                return Err(crate::error::Error::resource_limit(format!(
                    "embed batch output {total_bytes} bytes exceeds max_batch_output_bytes {}",
                    self.max_batch_output_bytes
                )));
            }
        }
        Ok(vecs)
    }

    /// Embed a batch of texts, enforcing input/output budgets, concurrency bound, timeout, catching panics,
    /// and verifying `output.len() == texts.len()` and exact per-vector dimensions.
    pub fn try_embed_batch(&self, texts: &[&str]) -> Result<Vec<Arc<[f32]>>, crate::error::Error> {
        self.check_batch_budget(texts)?;
        let start = std::time::Instant::now();
        let _permit = match &self.limiter {
            Some(lim) => Some(lim.acquire(self.timeout)?),
            None => None,
        };
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.inner.embed_batch(texts)
        }));
        let out = match res {
            Ok(v) => v,
            Err(payload) => {
                let msg = panic_payload_message(payload);
                return Err(crate::error::Error::runtime(format!(
                    "embedder '{}' panicked in batch: {msg}",
                    self.inner.id()
                )));
            }
        };
        if let Some(dur) = self.timeout
            && start.elapsed() > dur
        {
            return Err(crate::error::Error::deadline_exceeded(format!(
                "embedder '{}' batch exceeded timeout {dur:?}",
                self.inner.id()
            )));
        }
        if out.len() != texts.len() {
            return Err(crate::error::Error::runtime(format!(
                "embedder '{}' batch length mismatch: expected {}, got {}",
                self.inner.id(),
                texts.len(),
                out.len()
            )));
        }
        let mut total_bytes = 0usize;
        for vec in &out {
            total_bytes = total_bytes.saturating_add(self.validate_vec(vec)?);
            if total_bytes > self.max_batch_output_bytes {
                return Err(crate::error::Error::resource_limit(format!(
                    "embed batch output {total_bytes} bytes exceeds max_batch_output_bytes {}",
                    self.max_batch_output_bytes
                )));
            }
        }
        Ok(out)
    }

    /// Embed a batch of rows safely via [`Self::try_embed_batch`].
    pub fn try_embed_rows(
        &self,
        rows: &[&crate::store::Row],
    ) -> Result<Vec<Arc<[f32]>>, crate::error::Error> {
        let texts: Vec<_> = rows.iter().map(|r| row_embed_text(r)).collect();
        let refs: Vec<&str> = texts.iter().map(|t| t.as_ref()).collect();
        self.try_embed_batch(&refs)
    }
}

impl<E: Embedder> Embedder for SafeEmbedderWrapper<E> {
    fn id(&self) -> &str {
        self.inner.id()
    }

    fn dim(&self) -> usize {
        self.inner.dim()
    }

    fn embed(&self, text: &str) -> Arc<[f32]> {
        self.try_embed(text)
            .unwrap_or_else(|_| Arc::from(vec![0.0f32; self.inner.dim()]))
    }

    fn embed_batch(&self, texts: &[&str]) -> Vec<Arc<[f32]>> {
        match self.try_embed_batch(texts) {
            Ok(v) => v,
            Err(_) => {
                let fallback: Arc<[f32]> = Arc::from(vec![0.0f32; self.inner.dim()]);
                texts
                    .iter()
                    .map(|t| self.try_embed(t).unwrap_or_else(|_| Arc::clone(&fallback)))
                    .collect()
            }
        }
    }

    fn try_embed_strict(&self, text: &str) -> Result<Arc<[f32]>, crate::error::Error> {
        SafeEmbedderWrapper::try_embed_strict(self, text)
    }

    fn try_embed_batch_strict(
        &self,
        texts: &[&str],
    ) -> Result<Vec<Arc<[f32]>>, crate::error::Error> {
        SafeEmbedderWrapper::try_embed_batch_strict(self, texts)
    }

    fn is_strict_remote(&self) -> bool {
        self.strict_mode || self.inner.is_strict_remote()
    }

    fn hashing_dim(&self) -> Option<usize> {
        self.inner.hashing_dim()
    }
}

/// Per-query vector similarity breakdown (`LIN-1104`).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct VectorSearchExplanation {
    pub metric: DistanceMetric,
    pub score: f32,
    pub query_norm: f32,
    pub doc_norm: f32,
    pub top_contributing_dims: Vec<(usize, f32)>,
}

/// Explain similarity score, L2 norms, and top contributing dimensions between `query` and `doc`
/// (`LIN-1104`).
pub fn explain_vector_similarity(
    query: &[f32],
    doc: &[f32],
    metric: DistanceMetric,
) -> VectorSearchExplanation {
    let query_norm = l2_norm_f64(query) as f32;
    let doc_norm = l2_norm_f64(doc) as f32;
    let score = metric.score(query, doc);

    let mut top_contributing_dims = Vec::new();
    if query.len() == doc.len()
        && !query.is_empty()
        && query.iter().all(|x| x.is_finite())
        && doc.iter().all(|x| x.is_finite())
    {
        let denom = (query_norm as f64) * (doc_norm as f64);
        for i in 0..query.len() {
            let q = query[i] as f64;
            let d = doc[i] as f64;
            let contrib = match metric {
                DistanceMetric::Cosine => {
                    if denom > 1e-18 {
                        ((q * d) / denom) as f32
                    } else {
                        0.0
                    }
                }
                DistanceMetric::DotProduct => (q * d) as f32,
                DistanceMetric::EuclideanL2 => {
                    if q == 0.0 && d == 0.0 {
                        continue;
                    }
                    let diff = q - d;
                    (-(diff * diff)) as f32
                }
            };
            if matches!(metric, DistanceMetric::EuclideanL2) || contrib > 0.0 {
                top_contributing_dims.push((i, contrib));
            }
        }
        top_contributing_dims
            .sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        top_contributing_dims.truncate(8);
    }

    VectorSearchExplanation {
        metric,
        score,
        query_norm,
        doc_norm,
        top_contributing_dims,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_embedding_field_borrows_the_row_text() {
        use crate::store::{Cell, Row};
        for field in ["title", "body", "snippet"] {
            let row = Row::from([(field, Cell::text_arc("Ёж wal"))]);
            let text = row_embed_text(&row);
            assert!(matches!(text, std::borrow::Cow::Borrowed(_)));
            assert_eq!(text, "Ёж wal");
            let embedder = HashingEmbedder::new("test", 768);
            assert_eq!(embedder.embed(&text), embedder.embed("Ёж wal"));
        }
    }

    #[test]
    fn embedding_text_preserves_empty_fields_and_separators() {
        use crate::store::{Cell, Row};
        for (parts, expected) in [
            ([None, None, None], ""),
            ([Some(""), Some(""), Some("")], ""),
            ([Some(""), Some("body"), None], "body"),
            ([Some("title"), Some(""), Some("")], "title  "),
            ([Some("title"), None, Some("snippet")], "title snippet"),
            ([Some("Ёж 🦔"), Some("тело"), None], "Ёж 🦔 тело"),
        ] {
            let row = ["title", "body", "snippet"]
                .into_iter()
                .zip(parts)
                .map(|(k, v)| (k.to_owned(), v.map(Cell::text_arc).unwrap_or(Cell::Null)))
                .collect::<Row>();
            assert_eq!(row_embed_text(&row), expected);
        }
    }

    #[test]
    fn sparse_normalization_preserves_dense_bits_at_exact_sum_boundary() {
        let mut state = 0x1b203571u64;
        let mut cases = vec![
            vec![4095u32, 90, 9, 3], // 16 * norm2 = 2^24 - 1
            vec![4095, 90, 9, 3, 1], // exact threshold: ordered fallback
            vec![4095, 90, 9, 3, 1, 1],
            vec![4096, 1, 2, 3],
            vec![40000, 3, 50000, 11],
            vec![1, 2, 3, 4, 5],
        ];
        for case in 0..1000 {
            let mut values = Vec::new();
            for _ in 0..12 {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                let bound = if case % 2 == 0 { 100 } else { 80000 };
                values.push((state % bound) as u32);
            }
            cases.push(values);
        }
        for quarters in cases {
            let mut scratch = Scratch::new(768);
            for (k, q) in quarters.iter().enumerate() {
                let i = (k * 37 + 19) % 768;
                scratch.v[i] = *q as f32 / 4.0;
                scratch.touched.push(i as u32);
            }
            scratch.touched.reverse();
            let mut expected = scratch.v.clone();
            l2_normalize(&mut expected);
            let got = scratch.finish();
            assert_eq!(
                got.iter().map(|x| x.to_bits()).collect::<Vec<_>>(),
                expected.iter().map(|x| x.to_bits()).collect::<Vec<_>>(),
                "quarters={quarters:?}"
            );
            assert!(scratch.v.iter().all(|x| *x == 0.0));
            assert!(scratch.touched.is_empty());
        }
    }

    #[test]
    fn bigram_table_matches_slice_hash_for_every_byte_pair() {
        for (key, slot) in bigram_slots().iter().enumerate() {
            let bytes = [(key / 256) as u8, key as u8];
            let mut h = FxHasher::default();
            bytes.as_slice().hash(&mut h);
            assert_eq!(*slot as usize, (h.finish() as usize) % 768);
        }
    }

    #[test]
    fn hashing_embedding_matches_original_dense_modulo_bits() {
        fn bump(expected: &mut [f32], key: impl Hash, weight: f32) {
            let mut h = FxHasher::default();
            key.hash(&mut h);
            let i = (h.finish() as usize) % expected.len();
            expected[i] += weight;
        }
        for dim in [8, 9, 32, 384, 768, 1024, 1536] {
            let embedder = HashingEmbedder::new("test", dim);
            let mut texts = [
                "",
                "WAL tuning",
                "aa aa wal",
                "СМЕШАННЫЙ Регистр 🦔",
                "longer text with several tokens and repeated repeated words",
            ]
            .map(String::from)
            .to_vec();
            texts.extend((0u8..=127).map(|c| format!("ab{}cd", char::from(c))));
            texts.extend(
                [
                    '\u{85}', '\u{a0}', '\u{1680}', '\u{2000}', '\u{200a}', '\u{2028}', '\u{2029}',
                    '\u{202f}', '\u{205f}', '\u{3000}',
                ]
                .map(|c| format!("ab{c}cd")),
            );
            for text in texts {
                let lower = text.to_lowercase();
                let mut expected = vec![0f32; dim];
                for token in lower.split_whitespace() {
                    bump(&mut expected, token, 1.0);
                    if token.len() >= 3 {
                        for w in token.as_bytes().windows(3) {
                            bump(&mut expected, w, 0.5);
                        }
                    } else {
                        bump(&mut expected, token.as_bytes(), 0.5);
                    }
                }
                for w in lower.as_bytes().windows(2) {
                    bump(&mut expected, w, 0.25);
                }
                l2_normalize(&mut expected);
                let got = embedder.embed(&text);
                assert_eq!(
                    got.iter().map(|x| x.to_bits()).collect::<Vec<_>>(),
                    expected.iter().map(|x| x.to_bits()).collect::<Vec<_>>(),
                    "dim={dim}, text={text:?}"
                );
            }
        }
    }

    #[test]
    fn hashing_batch_matches_single_embedding() {
        let embedder = HashingEmbedder::new("test/32", 32);
        let texts = ["WAL tuning", "short", "СМЕШАННЫЙ Регистр", ""];
        let batch = embedder.embed_batch(&texts);
        assert_eq!(batch.len(), texts.len());
        for (text, got) in texts.iter().zip(batch) {
            assert_eq!(got.as_ref(), embedder.embed(text).as_ref());
        }
    }

    #[test]
    fn test_hnsw_empty_and_single() {
        let index = HnswIndex::default();
        assert!(index.is_empty());
        assert_eq!(index.len(), 0);
        assert!(index.search(&[1.0, 0.0, 0.0], 5, 16).is_empty());

        let mut index = HnswIndex::default();
        let v: Arc<[f32]> = Arc::from([1.0, 0.0, 0.0]);
        index.insert(42, Arc::clone(&v));
        assert_eq!(index.len(), 1);
        assert!(!index.is_empty());
        let res = index.search(&[1.0, 0.0, 0.0], 5, 16);
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].1, 42);
        assert!((res[0].0 - 1.0).abs() < 1e-5);
    }

    #[test]
    fn test_hnsw_recall_against_exhaustive() {
        let dim = 32;
        let embedder = HashingEmbedder::new("test/32", dim);
        let items: Vec<(usize, Arc<[f32]>)> = (0..120)
            .map(|i| {
                (
                    i,
                    embedder.embed(&format!("document item {i} with some words and features")),
                )
            })
            .collect();

        let index = HnswIndex::build(items.clone());
        assert_eq!(index.len(), 120);

        for query_id in [0, 15, 42, 99] {
            let q_vec = embedder.embed(&format!("document item {query_id} with query tokens"));
            let k = 5;
            let hnsw_res = index.search(&q_vec, k, 32);

            let mut exhaustive: Vec<(f64, usize)> = items
                .iter()
                .map(|(id, v)| (cosine(&q_vec, v), *id))
                .filter(|(s, _)| *s > 0.0)
                .collect();
            exhaustive.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap().then_with(|| a.1.cmp(&b.1)));
            exhaustive.truncate(k);

            assert!(!hnsw_res.is_empty());
            assert_eq!(hnsw_res[0].1, exhaustive[0].1);
        }
    }

    #[test]
    fn test_sq8_quantization_and_dot_product() {
        let v1 = vec![0.5, -0.5, 0.7071, 0.0, -0.05, 0.8];
        let q1 = quantize_sq8(&v1);
        assert_eq!(q1.len(), v1.len());

        let deq1 = dequantize_sq8(&q1);
        for (&orig, &deq) in v1.iter().zip(&deq1) {
            assert!(
                (orig - deq).abs() < 0.015,
                "Quantization error too large: {orig} vs {deq}"
            );
        }

        // Test dot product accuracy
        let v2 = vec![0.6, -0.4, 0.5, 0.1, -0.1, 0.7];
        let q2 = quantize_sq8(&v2);

        let cos_sim = cosine(&v1, &v2);
        let sq8_sim = dot_sq8(&q1, &q2);
        assert!(
            (cos_sim - sq8_sim).abs() < 0.05,
            "Dot product difference too large: {cos_sim} vs {sq8_sim}"
        );
    }

    #[test]
    fn test_hnsw_sq8_recall_and_conversion() {
        let dim = 32;
        let embedder = HashingEmbedder::new("test/32", dim);
        let items: Vec<(usize, Arc<[f32]>)> = (0..120)
            .map(|i| {
                (
                    i,
                    embedder.embed(&format!("document item {i} with some words and features")),
                )
            })
            .collect();

        // 1. Build HnswIndexSq8 directly
        let sq8_index = HnswIndexSq8::build_f32(items.clone());
        assert_eq!(sq8_index.len(), 120);

        // 2. Convert from f32 HnswIndex
        let f32_index = HnswIndex::build(items.clone());
        let converted_sq8 = f32_index.to_sq8();
        assert_eq!(converted_sq8.len(), 120);

        for query_id in [0, 15, 42, 99] {
            let q_vec = embedder.embed(&format!("document item {query_id} with query tokens"));
            let k = 5;

            let res_sq8 = sq8_index.search(&q_vec, k, 32);
            let res_conv = converted_sq8.search(&q_vec, k, 32);

            let mut exhaustive: Vec<(f64, usize)> = items
                .iter()
                .map(|(id, v)| (cosine(&q_vec, v), *id))
                .filter(|(s, _)| *s > 0.0)
                .collect();
            exhaustive.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap().then_with(|| a.1.cmp(&b.1)));
            exhaustive.truncate(k);

            assert!(!res_sq8.is_empty());
            assert!(!res_conv.is_empty());
            assert_eq!(res_sq8[0].1, exhaustive[0].1);
            assert_eq!(res_conv[0].1, exhaustive[0].1);
        }
    }

    #[test]
    fn test_hnsw_remove_and_move_id() {
        let dim = 16;
        let embedder = HashingEmbedder::new("test/16", dim);
        let items: Vec<(usize, Arc<[f32]>)> = (0..50)
            .map(|i| (i, embedder.embed(&format!("sample document number {i}"))))
            .collect();

        let mut index = HnswIndex::build(items.clone());
        assert_eq!(index.len(), 50);

        // Remove node 10
        index.remove(10);
        assert_eq!(index.len(), 49);

        // Search should not yield node 10
        let q_vec = items[10].1.clone();
        let res = index.search(&q_vec, 10, 32);
        for (_, id) in &res {
            assert_ne!(*id, 10, "removed node 10 should not be returned");
        }

        // Move node 49 to 10 (simulating swap_remove)
        index.move_id(49, 10);
        assert_eq!(index.len(), 49);

        // Search for node 49's vector should now return id 10
        let q_vec_49 = items[49].1.clone();
        let res_49 = index.search(&q_vec_49, 5, 32);
        assert!(!res_49.is_empty());
        assert_eq!(
            res_49[0].1, 10,
            "moved node should be found under its new id"
        );

        // SQ8 index removal and move
        let mut sq8_index = HnswIndexSq8::build_f32(items.clone());
        sq8_index.remove(20);
        assert_eq!(sq8_index.len(), 49);
        let res_sq8 = sq8_index.search(&items[20].1, 5, 32);
        for (_, id) in &res_sq8 {
            assert_ne!(*id, 20);
        }
        sq8_index.move_id(49, 20);
        let res_sq8_49 = sq8_index.search(&items[49].1, 5, 32);
        assert_eq!(res_sq8_49[0].1, 20);
    }

    #[test]
    fn flat_vec_matrix_top_k_and_mutations_match_exact_cosine() {
        let dim = 768;
        let embedder = HashingEmbedder::new("nomic-embed-text/768", dim);
        let mut docs: Vec<Option<Vec<f32>>> = (0..1_500)
            .map(|i| {
                if i % 17 == 0 {
                    None
                } else if i % 29 == 0 {
                    // Wrong-dimension or all-zero vectors should be marked invalid and skipped cleanly.
                    Some(if i % 58 == 0 {
                        vec![0.0; dim]
                    } else {
                        vec![1.0, 2.0, 3.0]
                    })
                } else {
                    // Scale by arbitrary positive factors (0.05 .. 500.0) to test scale invariance.
                    let scale = 0.05 + ((i % 97) as f32) * 5.1;
                    let v = embedder.embed(&format!(
                        "topic_{} document_{i} wal index hybrid vector search",
                        i % 23
                    ));
                    Some(v.iter().map(|&x| x * scale).collect())
                }
            })
            .collect();

        let mut mat = FlatVecMatrix::build(docs.len(), dim, |i| docs[i].as_deref());
        assert_eq!(mat.len(), docs.len());
        assert_eq!(mat.dim(), dim);

        // CoW snapshot stays isolated across append / set / swap_remove.
        let snap = mat.clone();
        assert!(Arc::ptr_eq(&mat.inner, &snap.inner));

        // Append 2 rows
        let extra0: Vec<f32> = embedder
            .embed("special needle alpha omega query")
            .iter()
            .copied()
            .collect();
        docs.push(Some(extra0.clone()));
        mat.append(Some(&extra0));
        docs.push(None);
        mat.append(None);

        // Overwrite row 10 and swap_remove row 5
        let updated10: Vec<f32> = embedder
            .embed("updated row ten with alpha omega")
            .iter()
            .map(|&x| x * 12.5)
            .collect();
        docs[10] = Some(updated10.clone());
        mat.set(10, Some(&updated10));

        docs.swap_remove(5);
        mat.swap_remove(5);

        assert_eq!(mat.len(), docs.len());
        assert!(!Arc::ptr_eq(&mat.inner, &snap.inner));

        for q_text in [
            "special needle alpha omega query",
            "topic_7 wal index",
            "updated row ten alpha",
            "completely unrelated token zzz_nonexistent",
        ] {
            let qv: Vec<f32> = embedder.embed(q_text).iter().map(|&x| x * 3.7).collect();
            let q_norm = l2_norm_f64(&qv);
            for k in [1, 10, 25, 128, 800] {
                let got = mat.search_top_k(&qv, k, |i| docs[i].as_deref());
                let mut exact: Vec<(f64, usize)> = docs
                    .iter()
                    .enumerate()
                    .filter_map(|(i, v_opt)| {
                        let v = v_opt.as_deref()?;
                        let s = cosine_with_q_norm(&qv, q_norm, v);
                        (s > 0.01).then_some((s, i))
                    })
                    .collect();
                exact.sort_by(|a, b| {
                    b.0.partial_cmp(&a.0)
                        .unwrap_or(Ordering::Equal)
                        .then_with(|| a.1.cmp(&b.1))
                });
                exact.truncate(k);
                assert_eq!(got.len(), exact.len(), "q={q_text:?} k={k}");
                for ((gs, gi), (es, ei)) in got.iter().zip(exact.iter()) {
                    assert_eq!(gi, ei, "q={q_text:?} k={k}");
                    assert!((gs - es).abs() < 1e-12);
                }
            }
        }
    }

    #[test]
    fn flat_vec_approx_selection_breaks_equal_scores_by_row_index() {
        let mut doc = vec![0.0; 8];
        doc[0] = 1.0;
        let docs = vec![Some(doc.clone()); 600];
        let mat = FlatVecMatrix::build(docs.len(), 8, |i| docs[i].as_deref());

        let got = mat.search_top_k(&doc, 10, |i| docs[i].as_deref());
        assert_eq!(got.len(), 10);
        for (expected_idx, (score, idx)) in got.into_iter().enumerate() {
            assert_eq!(idx, expected_idx);
            assert_eq!(score, 1.0);
        }

        let mut opposite = vec![0.0; 8];
        opposite[0] = -1.0;
        assert!(
            mat.search_top_k(&opposite, 10, |i| docs[i].as_deref())
                .is_empty()
        );
    }
}
