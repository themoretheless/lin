//! Before/after benchmark for the bitmap posting-list path in secondary indexes.
//!
//! The comparison is deliberately **configuration-level**: identical data, identical prepared
//! query, the only difference being whether an index exists on the filtered low-cardinality
//! columns. That is the payoff a user actually gets from `index tasks [region]`, and it avoids
//! the trap of measuring an encoding that the query never reads.
//!
//! Effect proofs run **outside** the timer (see `prove_effect`): the plan must name the index,
//! the live index must hold `PostingList::Bitmap` entries, and the indexed answer must equal the
//! scanned answer for every case.
//!
//! Read-only cases use `Fixture` (seeded once, reused across samples). Only `build_index`, which
//! mutates the database, re-seeds per sample through `bench_with_input`.
//!
//! `max_iterations` defaults to 1 so the reported `batch_total` **is** one operation; batch totals
//! with auto-calibrated iteration counts are not comparable across cases.
//!
//! Run: `cargo bench --bench bitmap -- --profile quick`

use std::hint::black_box;
use std::time::Duration;

use airbug_bench::{Config, DropPolicy, Fixture, Selection, Suite};
use lin::index::{LiveIndex, PostingList};

fn bench_n() -> usize {
    std::env::var("LIN_BENCH_N")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(100_000)
}

/// Distinct `region` values: keeps each posting list dense enough to promote to a bitmap.
const REGIONS: usize = 50;

const DDL: &str = "col tasks { id: text, region: text, active: bool, bucket: i64 }";

const Q_EQ: &str = r#"tasks | region == "reg7" | count"#;
const Q_AND: &str = r#"tasks | region == "reg7" and active == true | count"#;
const Q_IN: &str = r#"tasks | region in ["reg1", "reg2", "reg3", "reg4"] | count"#;
const Q_TAKE: &str = r#"tasks | region == "reg7" | { id, bucket } | take all"#;

struct Case {
    db: lin::Db,
    prepared: lin::Prepared,
}

fn insert_rows(db: &mut lin::Db, n: usize) {
    let chunk = 1_000;
    for base in (0..n).step_by(chunk) {
        let body: Vec<String> = (base..(base + chunk).min(n))
            .map(|i| {
                format!(
                    r#"{{ id: "r{i}", region: "reg{}", active: {}, bucket: {} }}"#,
                    i % REGIONS,
                    i % 2 == 0,
                    i % 100
                )
            })
            .collect();
        db.run(&format!("insert tasks [{}]", body.join(",")))
            .expect("seed");
    }
}

/// `indexed` adds secondary indexes on `region`, `active` and `bucket`; the query text is
/// identical either way, so the two arms differ only in whether bitmaps can be used.
fn seed(n: usize, indexed: bool, query: &'static str) -> Case {
    let mut db = lin::Db::empty();
    db.run(DDL).expect("ddl");
    insert_rows(&mut db, n);
    if indexed {
        db.run("index tasks [region]").expect("index region");
        db.run("index tasks [active]").expect("index active");
        db.run("index tasks [bucket]").expect("index bucket");
    }
    let prepared = db.prepare(query).expect("prepare");
    Case { db, prepared }
}

/// `(bitmap lists, standard lists)` for one live index.
fn census(db: &lin::Db, label: &str) -> (usize, usize) {
    let idx: &LiveIndex = db
        .store
        .indexes
        .get(label)
        .unwrap_or_else(|| panic!("index {label} absent"));
    idx.forward
        .values()
        .fold((0usize, 0usize), |mut acc, list| {
            match list {
                PostingList::Bitmap(_) => acc.0 += 1,
                PostingList::Standard(_) => acc.1 += 1,
            }
            acc
        })
}

fn run_count(s: &mut Case) -> usize {
    s.prepared
        .run(&mut s.db)
        .expect("run")
        .rows
        .first()
        .and_then(|r| r.get("hits"))
        .and_then(|c| c.as_f64())
        .unwrap_or(0.0) as usize
}

fn run_rows(s: &mut Case) -> usize {
    let res = s.prepared.run(&mut s.db).expect("run");
    res.rows.len()
}

/// Correctness and reachability checks that must hold before any timing means anything.
fn prove_effect(n: usize) {
    let mut scan = seed(n, false, Q_EQ);
    let mut indexed = seed(n, true, Q_EQ);

    let plan = indexed.db.explain_as(Q_EQ, None).expect("explain indexed");
    assert!(
        plan.contains("tasks[region]"),
        "indexed plan must seek the region index, got:\n{plan}"
    );
    let scan_plan = scan.db.explain_as(Q_EQ, None).expect("explain scan");
    assert!(
        !scan_plan.contains("tasks[region]"),
        "scan fixture must genuinely have no index, got:\n{scan_plan}"
    );

    let (bitmaps, standard) = census(&indexed.db, "tasks[region]");
    assert_eq!(bitmaps, REGIONS, "every dense region list must be a bitmap");
    assert_eq!(standard, 0);

    let expect = n / REGIONS;
    let scanned = run_count(&mut scan);
    let via_index = run_count(&mut indexed);
    assert_eq!(scanned, expect, "scan oracle disagrees with the fixture");
    assert_eq!(
        via_index, scanned,
        "bitmap index must return exactly the scanned row count"
    );

    // Conjunction over two indexed columns, checked against the scan. The plan keeps one index per
    // DNF branch, so the second predicate is applied as a residual filter: this measures whether the
    // bitmap seek pays off at all, not a bitmap AND (`PostingList::and_assign` has no production
    // caller).
    let mut scan_and = seed(n, false, Q_AND);
    let mut idx_and = seed(n, true, Q_AND);
    assert_eq!(
        run_count(&mut scan_and),
        run_count(&mut idx_and),
        "bitmap AND disagrees with the scan"
    );

    // `IN` over bitmap keys.
    let mut scan_in = seed(n, false, Q_IN);
    let mut idx_in = seed(n, true, Q_IN);
    assert_eq!(
        run_count(&mut scan_in),
        run_count(&mut idx_in),
        "bitmap IN union disagrees with the scan"
    );

    // Materialization parity: the same rows, not merely the same count.
    let mut scan_take = seed(n, false, Q_TAKE);
    let mut idx_take = seed(n, true, Q_TAKE);
    assert_eq!(
        run_rows(&mut scan_take),
        run_rows(&mut idx_take),
        "bitmap materialization disagrees with the scan"
    );

    // Mutation visibility: the bitmap must not be a write-only structure.
    indexed
        .db
        .run(r#"update tasks[id == "r7"] cas each { region: "reg8" }"#)
        .expect("update");
    assert_eq!(
        run_count(&mut indexed),
        via_index - 1,
        r#""reg7" must lose exactly one row from its bitmap"#
    );
    indexed
        .db
        .run(r#"delete tasks[id == "r57"] cas each"#)
        .expect("delete");
    assert_eq!(
        run_count(&mut indexed),
        via_index - 2,
        r#"deleted "reg7" row must vanish from the bitmap"#
    );
    indexed
        .db
        .run(r#"insert tasks [{ id: "rnew", region: "reg7", active: true, bucket: 7 }]"#)
        .expect("insert");
    assert_eq!(
        run_count(&mut indexed),
        via_index - 1,
        r#"inserted "reg7" row must appear in the bitmap"#
    );
}

fn build_suite(n: usize) -> Suite<'static> {
    let mut suite = Suite::new("bitmap");

    let arms: [(&str, &str, bool, fn(&mut Case) -> usize); 8] = [
        ("eq_lowcard", Q_EQ, false, run_count),
        ("eq_lowcard", Q_EQ, true, run_count),
        ("and_two_lowcard", Q_AND, false, run_count),
        ("and_two_lowcard", Q_AND, true, run_count),
        ("in_list_lowcard", Q_IN, false, run_count),
        ("in_list_lowcard", Q_IN, true, run_count),
        ("materialize_lowcard", Q_TAKE, false, run_rows),
        ("materialize_lowcard", Q_TAKE, true, run_rows),
    ];

    for (group, query, indexed, op) in arms {
        let label = if indexed {
            "bitmap_index"
        } else {
            "scan_no_index"
        };
        suite
            .bench_fixture(
                &format!("{group}/{label}"),
                Fixture::new(move || seed(n, indexed, query)),
                move |s| black_box(op(s)),
            )
            .tag("bitmap")
            .tag("lin")
            .parameter("rows", n)
            .parameter("indexed", indexed as usize)
            .work_units("rows", n as u64);
    }

    // Index build cost: what the optimization charges up front. Fresh seed per sample, since
    // building an index mutates the fixture.
    suite
        .bench_with_input(
            "build_index/lin",
            move || {
                let mut db = lin::Db::empty();
                db.run(DDL).expect("ddl");
                insert_rows(&mut db, n);
                db
            },
            |db| {
                db.run("index tasks [region]").expect("build region idx");
                black_box(db.store.indexes.len())
            },
            DropPolicy::InsideTiming,
        )
        .tag("bitmap")
        .tag("lin")
        .parameter("rows", n);

    suite
}

fn main() -> airbug_bench::Result<()> {
    let n = bench_n();
    let mut suite = build_suite(n);

    let mut config = Config::default();
    config.max_iterations = 1;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut selection = Selection::default();
    let mut list = false;
    let mut skip_proof = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--bench" => {}
            "--profile" => {
                i += 1;
                config = Config::profile(
                    args.get(i)
                        .ok_or_else(|| airbug_bench::error("--profile requires value"))?,
                )?;
            }
            "--list" => list = true,
            "--skip-effect-proof" => skip_proof = true,
            "--filter" => {
                i += 1;
                selection.pattern = args
                    .get(i)
                    .ok_or_else(|| airbug_bench::error("--filter requires value"))?
                    .clone();
            }
            "--tag" => {
                i += 1;
                selection.tags.push(
                    args.get(i)
                        .ok_or_else(|| airbug_bench::error("--tag requires value"))?
                        .clone(),
                );
            }
            "--max-iterations" => {
                i += 1;
                config.max_iterations = args
                    .get(i)
                    .ok_or_else(|| airbug_bench::error("--max-iterations requires value"))?
                    .parse()?;
            }
            "--samples" => {
                i += 1;
                config.samples = args
                    .get(i)
                    .ok_or_else(|| airbug_bench::error("--samples requires value"))?
                    .parse()?;
            }
            "--sample-ms" => {
                i += 1;
                config.sample_time = Duration::from_millis(
                    args.get(i)
                        .ok_or_else(|| airbug_bench::error("--sample-ms requires value"))?
                        .parse()?,
                );
            }
            "--warmup-ms" => {
                i += 1;
                config.warmup = Duration::from_millis(
                    args.get(i)
                        .ok_or_else(|| airbug_bench::error("--warmup-ms requires value"))?
                        .parse()?,
                );
            }
            other => return Err(airbug_bench::error(format!("unknown argument {other}"))),
        }
        i += 1;
    }

    if !skip_proof {
        eprintln!("bitmap bench: proving the effect before timing (N={n})");
        prove_effect(n);
        eprintln!("bitmap bench: effect proven, bitmap postings are read and answers match scans");
    }

    suite.config(config);
    selection.validate()?;
    if list {
        for id in suite.list_selected(&selection) {
            println!("{id}");
        }
        return Ok(());
    }
    eprintln!(
        "lin bitmap index bench: N={n} | {REGIONS} regions ({} rows per posting list) |\n\
         before = identical query with no index (column scan), after = bitmap posting lists",
        n / REGIONS
    );
    let run = suite.run_selected(&selection)?;
    println!("{}", airbug_bench::report::markdown(&run)?);
    Ok(())
}
