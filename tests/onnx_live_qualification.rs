//! ONNX embedder dimensions against the models' own metadata, and a live run of
//! All-MiniLM-L6-v2 (first run downloads ONNX Runtime and the weights): every vector
//! has the model's real dimension, and a declared `embed_id` dimension that differs
//! from the model is refused instead of silently padded or truncated.

#![cfg(feature = "embed-onnx")]

use lin::{EmbeddingModel, Embedder, OnnxEmbedder};

/// Without a `/dim` suffix the embedder takes the model's own dimension.
#[test]
fn implied_dimension_is_the_models() {
    assert_eq!(OnnxEmbedder::model_dim(&EmbeddingModel::GTEBaseENV15).unwrap(), 768);
    assert_eq!(OnnxEmbedder::model_dim(&EmbeddingModel::AllMiniLML6V2).unwrap(), 384);
    assert_eq!(OnnxEmbedder::model_dim(&EmbeddingModel::BGELargeENV15).unwrap(), 1024);
}

#[test]
fn live_minilm_vectors_have_the_model_dimension() {
    let e = OnnxEmbedder::all_minilm_l6_v2().unwrap();
    assert_eq!(e.dim(), 384);
    let texts = ["herons wade in rivers", "databases keep rows", "pizza with basil"];
    let batch = e.embed_batch(&texts);
    assert_eq!(batch.len(), texts.len());
    for (t, v) in texts.iter().zip(&batch) {
        assert_eq!(v.len(), 384, "{t}");
        assert!(v.iter().any(|x| *x != 0.0), "{t}: zero vector");
        let single = e.embed(t);
        assert!(v.iter().zip(single.iter()).all(|(a, b)| (a - b).abs() < 1e-4), "{t}: batch differs from single");
    }
    // A declared dimension that differs from the model is an error, not padding.
    let err = OnnxEmbedder::try_new(EmbeddingModel::AllMiniLML6V2, "all-minilm-l6-v2/768").unwrap_err();
    assert!(err.to_string().contains("384"), "{err}");
}
