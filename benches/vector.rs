//! Reproducible hot-path benchmark for the flat SQ8 vector matrix.
//!
//! Exact and approximate execution are separate cases. Data generation, matrix construction,
//! and the exhaustive correctness oracle all run outside the timed region.
//!
//! Run: `AIRBUG_DASHBOARD=0 cargo bench --bench vector -- --profile quick`

use std::hint::black_box;

use airbug_bench::{DropPolicy, Suite};
use lin::embed::{Embedder, FlatVecMatrix, HashingEmbedder, cosine_with_q_norm};

const DIM: usize = 768;

struct Case {
    matrix: FlatVecMatrix,
    docs: Vec<Option<Vec<f32>>>,
    query: Vec<f32>,
}

fn norm(v: &[f32]) -> f64 {
    let mut chunks = v.chunks_exact(4);
    let (mut s0, mut s1, mut s2, mut s3) = (0.0, 0.0, 0.0, 0.0);
    for c in &mut chunks {
        let (x0, x1, x2, x3) = (c[0] as f64, c[1] as f64, c[2] as f64, c[3] as f64);
        s0 += x0 * x0;
        s1 += x1 * x1;
        s2 += x2 * x2;
        s3 += x3 * x3;
    }
    let mut sum = (s0 + s1) + (s2 + s3);
    for &x in chunks.remainder() {
        let x = x as f64;
        sum += x * x;
    }
    sum.sqrt()
}

fn seed(n: usize) -> Case {
    let embedder = HashingEmbedder::new("nomic-embed-text/768", DIM);
    let docs: Vec<Option<Vec<f32>>> = (0..n)
        .map(|i| {
            if i % 17 == 0 {
                return None;
            }
            let scale = 0.05 + (i % 97) as f32 * 5.1;
            let vector = embedder.embed(&format!(
                "topic_{} document_{i} wal index hybrid vector search",
                i % 23
            ));
            Some(vector.iter().map(|&x| x * scale).collect())
        })
        .collect();
    let matrix = FlatVecMatrix::build(n, DIM, |i| docs[i].as_deref());
    let query = embedder
        .embed("topic_7 wal index hybrid vector search")
        .iter()
        .map(|&x| x * 3.7)
        .collect();
    Case {
        matrix,
        docs,
        query,
    }
}

fn search(case: &Case, k: usize) -> usize {
    black_box(
        case.matrix
            .search_top_k(black_box(&case.query), k, |i| case.docs[i].as_deref()),
    )
    .len()
}

fn prove(case: &Case, label: &str, k: usize) {
    let reads = std::cell::Cell::new(0usize);
    let got = case.matrix.search_top_k(&case.query, k, |i| {
        reads.set(reads.get() + 1);
        case.docs[i].as_deref()
    });
    assert_eq!(
        reads.get() == case.matrix.valid_count(),
        label == "exact",
        "{label} k={k}: {} exact reads for {} valid rows",
        reads.get(),
        case.matrix.valid_count()
    );
    let q_norm = norm(&case.query);
    let mut expected: Vec<(f64, usize)> = case
        .docs
        .iter()
        .enumerate()
        .filter_map(|(i, doc)| {
            let score = cosine_with_q_norm(&case.query, q_norm, doc.as_deref()?);
            (score > 0.01).then_some((score, i))
        })
        .collect();
    expected.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.1.cmp(&b.1))
    });
    expected.truncate(k);
    assert_eq!(got.len(), expected.len(), "{label}: result length");
    for ((got_score, got_i), (expected_score, expected_i)) in got.iter().zip(expected.iter()) {
        assert_eq!(got_i, expected_i, "{label}: ranking");
        assert!(
            (got_score - expected_score).abs() < 1e-12,
            "{label}: score differs: {got_score} vs {expected_score}"
        );
    }
}

fn main() -> airbug_bench::Result<()> {
    // For k=10 the exact path accepts up to 64 valid rows. For k=500
    // the SQ8 path needs >1000 valid rows, with every 17th row missing.
    let exact_n = 64;
    let approx_n = match std::env::var("LIN_VEC_BENCH_N") {
        Ok(value) => value.parse::<usize>()?,
        Err(std::env::VarError::NotPresent) => 10_000,
        Err(err) => return Err(airbug_bench::error(format!("LIN_VEC_BENCH_N: {err}"))),
    };
    if approx_n < 1064 {
        return Err(airbug_bench::error(
            "LIN_VEC_BENCH_N must be at least 1064 for approximate top-500",
        ));
    }
    let size = if approx_n == 10_000 {
        "10k".to_owned()
    } else {
        approx_n.to_string()
    };
    let exact = seed(exact_n);
    let approx = seed(approx_n);
    prove(&exact, "exact", 10);
    prove(&approx, "approximate", 10);
    prove(&approx, "approximate", 500);

    let mut suite = Suite::new("vector");
    suite.cargo_harness();
    suite
        .bench(&format!("flat_search_top10/exact_{exact_n}"), || {
            search(&exact, 10)
        })
        .tag("vector")
        .tag("exact")
        .work_units("rows", exact_n as u64);
    for k in [10, 500] {
        let case = &approx;
        suite
            .bench(&format!("flat_search_top{k}/approx_{size}"), move || {
                search(case, k)
            })
            .tag("vector")
            .tag("approximate")
            .work_units("rows", approx_n as u64);
    }
    suite
        .bench_with_input(
            &format!("flat_build/approx_{size}"),
            || &approx.docs,
            |docs| FlatVecMatrix::build(docs.len(), DIM, |i| docs[i].as_deref()),
            DropPolicy::OutsideTiming,
        )
        .tag("vector")
        .tag("build")
        .work_units("rows", approx_n as u64);
    suite.main()
}
