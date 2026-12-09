//! One-off attribution probe (not part of the bench suite).
//! Drop into `tests/zz_flush_probe.rs`, run:
//!   cargo test --release --test zz_flush_probe -- --nocapture
//! It times `LsmFtsIndex::flush_run` (1 doc) next to its own building blocks.
use std::time::Instant;

use lin::{Cell, FtsEngineV3, LsmFtsIndex, MmapFtsSegment, Row, write_fts_v3_redundant};

#[test]
fn flush_probe() {
    let dir = std::env::temp_dir().join(format!("lin-flush-probe-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let idx = LsmFtsIndex::open(&dir, "docs", vec!["title".into(), "body".into()])
        .unwrap()
        .with_max_runs_per_level(4096);
    let row = |i: usize| {
        let mut r = Row::new();
        r.insert("title", Cell::from(format!("doc {i}")));
        r.insert("body", Cell::from("quorum durable manifest token storage engine"));
        r
    };
    let fields = vec!["title".to_string(), "body".to_string()];

    for i in 0..8 {
        let rows = vec![row(i)];
        let t = Instant::now();
        let engine = FtsEngineV3::build(&rows, &fields);
        let build = t.elapsed().as_secs_f64() * 1e3;

        let t = Instant::now();
        let stem = format!("probe{i:02}");
        write_fts_v3_redundant(&dir, &stem, 1000 + i as u64, &engine).unwrap();
        let write = t.elapsed().as_secs_f64() * 1e3;

        let t = Instant::now();
        let seg = MmapFtsSegment::open_redundant(&dir, &stem).unwrap();
        let open = t.elapsed().as_secs_f64() * 1e3;
        drop(seg);

        let t = Instant::now();
        idx.flush_run(&rows).unwrap();
        let flush = t.elapsed().as_secs_f64() * 1e3;
        println!(
            "#{i}: build {build:.3} | write_redundant {write:.3} | open_redundant {open:.3} | flush_run {flush:.3} ms"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
