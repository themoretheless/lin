//! Against a running Ollama with `nomic-embed-text` (skipped, with a message, when none
//! answers on 127.0.0.1:11434): a batch of distinct texts embedded concurrently comes
//! back in input order, each vector equal to embedding that text alone, of the declared
//! dimension; and rows inserted in bulk carry the vector of their own text.

#![cfg(feature = "embed-ollama")]

use std::sync::Arc;

use lin::{Cell, Db, Embedder, OllamaEmbedder};

const URL: &str = "http://127.0.0.1:11434";

fn live() -> Option<OllamaEmbedder> {
    if std::net::TcpStream::connect("127.0.0.1:11434").is_err() {
        eprintln!("no Ollama on {URL}: skipped");
        return None;
    }
    Some(OllamaEmbedder::new(URL, "nomic-embed-text/768").unwrap().with_strict_mode(true).with_max_concurrency(8))
}

fn close(a: &[f32], b: &[f32]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| (x - y).abs() <= 1e-4 * x.abs().max(1.0))
}

#[test]
fn batch_order_matches_single_embeddings() {
    let Some(e) = live() else { return };
    let texts: Vec<String> = (0..24).map(|i| format!("document {i} about {}", ["herons", "databases", "pizza", "rivers"][i % 4])).collect();
    let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
    let batch = e.try_embed_batch_strict(&refs).unwrap();
    assert_eq!(batch.len(), texts.len());
    for (i, t) in texts.iter().enumerate() {
        let single = e.try_embed_strict(t).unwrap();
        assert_eq!(single.len(), e.dim(), "declared dimension");
        assert!(close(&batch[i], &single), "batch position {i} is not the vector of its own text");
    }
    // Distinct texts give distinct vectors, so a shuffled batch could not pass above.
    assert!(!close(&batch[0], &batch[1]));
}

#[test]
fn bulk_insert_rows_carry_their_own_vectors() {
    let Some(e) = live() else { return };
    let e = Arc::new(e);
    let mut db = Db::empty().with_embedder(e.clone());
    let rows = (0..70).map(|i| format!(r#"{{ uri: "raw://ol/{i:02}", title: "note {i} on {}", layer: "raw" }}"#, ["tea", "sql", "maps"][i % 3])).collect::<Vec<_>>().join(",");
    db.run(&format!("insert docs [{rows}]")).unwrap();
    for r in db.run("docs | { title, embedding } | take all").unwrap().rows.iter() {
        let title = r.get("title").and_then(|c| c.text()).unwrap();
        let Some(Cell::Vec(v)) = r.get("embedding") else { panic!("{title}: no vector") };
        assert!(close(v, &e.try_embed_strict(title).unwrap()), "{title}: vector of another row");
    }
}
