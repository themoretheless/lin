//! Local ONNX embedder via [`fastembed`] (`feature = "embed-onnx"`).
//!
//! First construction may download ORT binaries / HF model weights. Not the Db
//! default — hashing remains default; wire with [`crate::Db::with_embedder`].

use std::sync::{Arc, Mutex};

use fastembed::{InitOptions, TextEmbedding};

pub use fastembed::EmbeddingModel;

use crate::embed::Embedder;
use crate::error::Error;

/// Neural embeddings via ONNX Runtime (fastembed models).
pub struct OnnxEmbedder {
    id: String,
    dim: usize,
    inner: Mutex<TextEmbedding>,
    zero_vec: Arc<[f32]>,
}

impl std::fmt::Debug for OnnxEmbedder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OnnxEmbedder")
            .field("id", &self.id)
            .field("dim", &self.dim)
            .finish_non_exhaustive()
    }
}

impl OnnxEmbedder {
    /// Load a named fastembed model. `embed_id` is `name/dim` as in the catalog; the
    /// `/dim` suffix may be left out, and when present it must equal the model's own
    /// output dimension.
    pub fn try_new(model: EmbeddingModel, embed_id: impl Into<String>) -> Result<Self, Error> {
        let id = embed_id.into();
        let dim = Self::model_dim(&model)?;
        if let Some(declared) = id.rsplit_once('/').and_then(|(_, d)| d.parse::<usize>().ok())
            && declared != dim
        {
            return Err(Error::runtime(format!(
                "onnx embedder: embed_id `{id}` declares {declared} dimensions, the model outputs {dim}"
            )));
        }
        let inner =
            TextEmbedding::try_new(InitOptions::new(model).with_show_download_progress(false))
                .map_err(|e| Error::runtime(format!("onnx embedder: {e}")))?;
        let zero_vec: Arc<[f32]> = Arc::from(vec![0f32; dim]);
        Ok(Self {
            id,
            dim,
            inner: Mutex::new(inner),
            zero_vec,
        })
    }

    /// Output dimension of `model`, from fastembed's model metadata.
    pub fn model_dim(model: &EmbeddingModel) -> Result<usize, Error> {
        TextEmbedding::get_model_info(model)
            .map(|info| info.dim)
            .map_err(|e| Error::runtime(format!("onnx embedder: {e}")))
    }

    /// Convenience: All-MiniLM-L6-v2 (384-d) under embed_id `all-minilm-l6-v2/384`.
    pub fn all_minilm_l6_v2() -> Result<Self, Error> {
        Self::try_new(EmbeddingModel::AllMiniLML6V2, "all-minilm-l6-v2/384")
    }
    /// Strictly embed `text`, returning `Err` on runtime failure, empty output, or dimension mismatch (`A-14`).
    pub fn try_embed_strict(&self, text: &str) -> Result<Arc<[f32]>, Error> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| Error::runtime("onnx embed: model mutex poisoned"))?;
        let mut batches = guard
            .embed(std::slice::from_ref(&text), None)
            .map_err(|e| Error::runtime(format!("onnx embed: runtime error: {e}")))?;
        let Some(v) = batches.pop() else {
            return Err(Error::corrupt("onnx embed: no embedding vector returned"));
        };
        if v.is_empty() {
            return Err(Error::corrupt("onnx embed: empty embedding vector returned"));
        }
        if v.len() != self.dim {
            return Err(Error::corrupt(format!(
                "onnx embed: dimension mismatch (expected {}, got {})",
                self.dim,
                v.len()
            )));
        }
        Ok(Arc::from(v))
    }

    /// Strictly embed a batch of texts, failing fast on runtime or dimension errors (`A-14`).
    pub fn try_embed_batch_strict(&self, texts: &[&str]) -> Result<Vec<Arc<[f32]>>, Error> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| Error::runtime("onnx embed: model mutex poisoned"))?;
        let batches = guard
            .embed(texts, None)
            .map_err(|e| Error::runtime(format!("onnx embed: runtime error: {e}")))?;
        if batches.len() != texts.len() {
            return Err(Error::corrupt(format!(
                "onnx embed: batch output count mismatch (expected {}, got {})",
                texts.len(),
                batches.len()
            )));
        }
        let mut out = Vec::with_capacity(batches.len());
        for v in batches {
            if v.is_empty() {
                return Err(Error::corrupt("onnx embed: empty embedding vector returned"));
            }
            if v.len() != self.dim {
                return Err(Error::corrupt(format!(
                    "onnx embed: dimension mismatch (expected {}, got {})",
                    self.dim,
                    v.len()
                )));
            }
            out.push(Arc::from(v));
        }
        Ok(out)
    }
}

impl Embedder for OnnxEmbedder {
    fn id(&self) -> &str {
        &self.id
    }

    fn dim(&self) -> usize {
        self.dim
    }

    fn try_embed_strict(&self, text: &str) -> Result<Arc<[f32]>, Error> {
        OnnxEmbedder::try_embed_strict(self, text)
    }

    fn try_embed_batch_strict(&self, texts: &[&str]) -> Result<Vec<Arc<[f32]>>, Error> {
        OnnxEmbedder::try_embed_batch_strict(self, texts)
    }

    fn is_strict_remote(&self) -> bool {
        true
    }

    fn embed(&self, text: &str) -> Arc<[f32]> {
        self.try_embed_strict(text)
            .unwrap_or_else(|_| Arc::clone(&self.zero_vec))
    }

    fn embed_batch(&self, texts: &[&str]) -> Vec<Arc<[f32]>> {
        if texts.is_empty() {
            return Vec::new();
        }
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(_) => return vec![Arc::clone(&self.zero_vec); texts.len()],
        };
        match guard.embed(texts, None) {
            Ok(batches) => batches
                .into_iter()
                .map(|v| {
                    if v.is_empty() {
                        Arc::clone(&self.zero_vec)
                    } else {
                        normalize_onnx_dim(v, self.dim)
                    }
                })
                .collect(),
            Err(_) => vec![Arc::clone(&self.zero_vec); texts.len()],
        }
    }

    fn embed_batch_owned(&self, texts: &[&str]) -> Vec<Vec<f32>> {
        if texts.is_empty() {
            return Vec::new();
        }
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(_) => return (0..texts.len()).map(|_| vec![0f32; self.dim]).collect(),
        };
        match guard.embed(texts, None) {
            Ok(mut batches) => {
                for v in &mut batches {
                    if v.len() != self.dim {
                        v.resize(self.dim, 0.0);
                    }
                }
                batches
            }
            Err(_) => (0..texts.len()).map(|_| vec![0f32; self.dim]).collect(),
        }
    }
}

#[inline]
fn normalize_onnx_dim(v: Vec<f32>, dim: usize) -> Arc<[f32]> {
    if v.len() == dim {
        Arc::from(v)
    } else {
        let mut out = vec![0f32; dim];
        let n = v.len().min(dim);
        out[..n].copy_from_slice(&v[..n]);
        Arc::from(out)
    }
}

