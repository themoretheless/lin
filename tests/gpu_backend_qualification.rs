//! Each native GPU backend the machine offers (Metal, Vulkan, DX12) is selected on its
//! own and must give exactly the CPU's answers on the same query set: text and regex
//! filters, grouped counts and sums, sorting. A backend with no adapter on this machine
//! is reported and skipped; `LIN_REQUIRE_GPU_BACKENDS=dx12,vulkan` turns a skip into a
//! failure. Needs a hardware GPU, like the other GPU tests.

#![cfg(feature = "gpu")]

use std::sync::Arc;

use lin::gpu::native::Backends;
use lin::gpu::{GpuCompute, GpuOptions};
use lin::{Cell, Db};

fn load(db: &mut Db) {
    db.run("col n { id: text, g: i64, v: i64, f: f64, s: text }").unwrap();
    let p = db.prepare("insert n { id: $id, g: $g, v: $v, f: $f, s: $s }").unwrap();
    for i in 0..400i64 {
        let f = match i % 50 { 0 => f64::NAN, 1 => f64::INFINITY, _ => i as f64 * 0.37 };
        let s = ["alpha wal", "Ёжик", "漢字", "beta", "WAL log"][(i % 5) as usize];
        p.execute_with(db, &[("id", Cell::text_arc(format!("n{i:03}"))), ("g", Cell::Int(i % 7)), ("v", Cell::Int(i * 1_000_003 - 7)), ("f", Cell::Float(f)), ("s", Cell::text_arc(s))]).unwrap();
    }
}

fn answer(db: &mut Db, q: &str) -> String {
    match db.run(q) {
        Ok(h) => h.rows.iter().map(|r| {
            let mut f: Vec<String> = r.iter().map(|(k, v)| match v {
                Cell::Float(x) if x.is_nan() => format!("{k}=NaN"),
                other => format!("{k}={other:?}"),
            }).collect();
            f.sort();
            f.join(",")
        }).collect::<Vec<_>>().join(" | "),
        Err(e) => format!("error: {e}"),
    }
}

const QUERIES: &[&str] = &[
    r#"n | s ~ /wal/i | { id } | sort id | take all"#,
    r#"n | s == "Ёжик" | count"#,
    r#"n | s has "log" | count"#,
    "n | count by g",
    "n | sum v by g",
    "n | sum f by g",
    "n | sort f | { id } | take 40",
    "n | sort v desc | { id } | take 40",
    "n | f > 50 | count",
];

#[test]
#[ignore = "requires a hardware GPU"]
fn every_available_backend_matches_cpu() {
    let mut cpu = Db::empty();
    load(&mut cpu);
    let want: Vec<String> = QUERIES.iter().map(|q| answer(&mut cpu, q)).collect();
    let required: Vec<String> = std::env::var("LIN_REQUIRE_GPU_BACKENDS").unwrap_or_default().split(',').map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()).collect();
    let mut ran = Vec::new();
    for (name, backend) in [("metal", Backends::METAL), ("vulkan", Backends::VULKAN), ("dx12", Backends::DX12)] {
        let gpu = match GpuCompute::with_options(GpuOptions { backends: backend, ..GpuOptions::default() }) {
            Ok(g) => Arc::new(g),
            Err(e) => {
                eprintln!("{name}: no adapter ({e}), skipped");
                assert!(!required.contains(&name.to_string()), "{name} is required but has no adapter: {e}");
                continue;
            }
        };
        let info = gpu.adapter_info();
        eprintln!("{name}: {} ({:?}, driver {})", info.name, info.backend, info.driver);
        let mut dev = Db::empty().with_gpu(gpu.clone());
        load(&mut dev);
        for (q, w) in QUERIES.iter().zip(&want) {
            assert_eq!(&answer(&mut dev, q), w, "{name}: {q}");
        }
        ran.push(name);
    }
    eprintln!("backends checked: {ran:?}");
    assert!(!ran.is_empty(), "no GPU backend available");
}
