//! A real ONNX model (All-MiniLM-L6-v2, fetched by fastembed on first use) outputs vectors
//! of exactly the dimension it declares, for empty, short, long and non-ASCII input, in
//! single and batch calls, and batch output is in input order. A declared dimension that
//! disagrees with the model is refused at construction. Set `LIN_ONNX_LIVE=1` to run;
//! without it the test reports itself skipped, since it downloads the model.

#![cfg(feature = "embed-onnx")]

use lin::{Embedder, EmbeddingModel, OnnxEmbedder};

#[test]
fn onnx_output_dimensions_and_order() {
    if std::env::var("LIN_ONNX_LIVE").ok().as_deref() != Some("1") {
        eprintln!("LIN_ONNX_LIVE not set: skipped (downloads the model)");
        return;
    }
    assert!(OnnxEmbedder::try_new(EmbeddingModel::AllMiniLML6V2, "all-minilm-l6-v2/768").is_err(), "wrong declared dimension accepted");
    let e = OnnxEmbedder::all_minilm_l6_v2().unwrap();
    assert_eq!(e.dim(), 384);
    let long = "token ".repeat(2000);
    let texts = ["", "a", "herons nest by the river", "ёжик в тумане", "漢字テキスト 🦀", long.as_str()];
    for t in texts {
        let v = e.try_embed_strict(t).unwrap_or_else(|err| panic!("{:?}: {err}", &t[..t.len().min(20)]));
        assert_eq!(v.len(), 384, "single {:?}", &t[..t.len().min(20)]);
        assert!(v.iter().all(|x| x.is_finite()));
    }
    let batch = e.try_embed_batch_strict(&texts).unwrap();
    assert_eq!(batch.len(), texts.len());
    for (i, t) in texts.iter().enumerate() {
        assert_eq!(batch[i].len(), 384);
        let single = e.try_embed_strict(t).unwrap();
        let close = batch[i].iter().zip(single.iter()).all(|(a, b)| (a - b).abs() < 1e-4);
        assert!(close, "batch position {i} is not its own text's vector");
    }
}
