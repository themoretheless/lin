//! Multi-operator pipeline resource stress & budget qualification suite
//! (`LIN-0349`, `LIN-0350`, `LIN-0465`, `LIN-0639`).

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use lin::error::ErrorCode;
use lin::stats::{
    PlanMemoryEstimate, StatsCatalog, estimate_plan_retained_bytes, parse_inspect,
};
use lin::{Cell, Db, Quotas, compile, parse};

struct CountingAlloc;

static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static THREAD_ALLOC_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            let _ = THREAD_ALLOC_COUNT.try_with(|c| c.set(c.get().saturating_add(1)));
            LIVE_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() {
            let _ = THREAD_ALLOC_COUNT.try_with(|c| c.set(c.get().saturating_add(1)));
            if new_size >= layout.size() {
                LIVE_BYTES.fetch_add(new_size - layout.size(), Ordering::Relaxed);
            } else {
                LIVE_BYTES.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
            }
        }
        new_ptr
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

#[test]
fn cell_layout_invariant_stays_24_bytes() {
    assert_eq!(std::mem::size_of::<Cell>(), 24);
}

fn seed_skewed_wide_relational_fixture(rows_n: usize) -> Db {
    let mut db = Db::empty();
    let mut col_fields = vec![
        "id: text".to_string(),
        "acct_id: text".to_string(),
        "region: text".to_string(),
        "tier: text".to_string(),
        "amount: i64".to_string(),
        "ts: i64".to_string(),
    ];
    for c in 0..18 {
        col_fields.push(format!("c{c}: text"));
    }
    db.run(&format!(
        "col accounts {{ id: text, name: text, segment: text }}\n\
         col events {{ {} }}\n\
         fk events.acct_id -> accounts.id\n\
         index events [region, ts]",
        col_fields.join(", ")
    ))
    .unwrap();

    let accts: Vec<String> = (0..32)
        .map(|i| {
            let seg = if i == 0 {
                "whale"
            } else if i % 2 == 0 {
                "enterprise"
            } else {
                "smb"
            };
            format!(r#"{{ id: "a-{i}", name: "Account {i}", segment: "{seg}" }}"#)
        })
        .collect();
    db.run(&format!("insert accounts [{}]", accts.join(",")))
        .unwrap();

    for chunk_start in (0..rows_n).step_by(200) {
        let chunk_end = (chunk_start + 200).min(rows_n);
        let mut recs = Vec::with_capacity(chunk_end - chunk_start);
        for i in chunk_start..chunk_end {
            // Zipf/hot-key skew: 85% hit `a-0` in `us-east`, remaining 15% fan out across `a-1..a-31`.
            let acct_idx = if i % 20 < 17 { 0 } else { 1 + (i % 31) };
            let region = if i % 10 < 8 {
                "us-east"
            } else if i % 2 == 0 {
                "eu-west"
            } else {
                "ap-south"
            };
            let tier = if i % 5 == 0 { "gold" } else { "std" };
            let amount = ((i * 37) % 1_000) as i64;
            let ts = 1_700_000_000_000i64 + (i as i64) * 100;
            let mut extra = String::new();
            for c in 0..18 {
                extra.push_str(&format!(r#", c{c}: "wide_val_{c}_{}""#, i % 16));
            }
            recs.push(format!(
                r#"{{ id: "e-{i}", acct_id: "a-{acct_idx}", region: "{region}", tier: "{tier}", amount: {amount}, ts: {ts}{extra} }}"#
            ));
        }
        db.run(&format!("insert events [{}]", recs.join(",")))
            .unwrap();
    }
    db
}

#[test]
fn lin_0349_per_query_allocation_budget_enforced_across_query_batch_and_topk() {
    assert_eq!(Quotas::default().max_query_alloc_bytes, None);
    let q_with = Quotas::default().with_max_query_alloc_bytes(4_096);
    assert_eq!(q_with.max_query_alloc_bytes, Some(4_096));

    let base_db = seed_skewed_wide_relational_fixture(600);

    // 1. Streaming filter+count (`O(1)` working set) & Top-5 sort (`O(K)` retained heap) succeed
    // under a tight 8 KiB per-query allocation budget while full materialization & full sort fail!
    let mut tight_db = base_db.clone_for_test_or_reseed();
    tight_db = tight_db.with_quotas(Quotas::default().with_max_query_alloc_bytes(8 * 1024));

    let count_cell = tight_db
        .scalar(r#"events | region == "us-east" | count"#)
        .unwrap();
    assert_eq!(count_cell, Cell::Int(480));

    let top5 = tight_db
        .run(r#"events | region == "us-east" | sort amount desc | { id, amount } | take 5"#)
        .unwrap();
    assert_eq!(top5.rows.len(), 5);

    // Full wide-row materialization (`take all`) exceeds 8 KiB -> deterministic `ErrorCode::ResourceLimit`!
    let err_mat = tight_db.run("events | take all").unwrap_err();
    assert_eq!(err_mat.code(), ErrorCode::ResourceLimit, "got: {err_mat:?}");

    // Unbounded sort (`sort amount desc | take all`) exceeds 8 KiB -> `ErrorCode::ResourceLimit`!
    let err_sort = tight_db
        .run("events | sort amount desc | { id, amount } | take all")
        .unwrap_err();
    assert_eq!(
        err_sort.code(),
        ErrorCode::ResourceLimit,
        "got: {err_sort:?}"
    );

    // `run_batch` columnar materialization also enforces `max_query_alloc_bytes`!
    let err_batch = tight_db.run_batch("events | take all").unwrap_err();
    assert_eq!(
        err_batch.code(),
        ErrorCode::ResourceLimit,
        "got: {err_batch:?}"
    );

    // ReadDb snapshot inherits and enforces the exact same per-query allocation budget!
    let reader = tight_db.reader();
    let err_reader = reader.run("events | take all").unwrap_err();
    assert_eq!(err_reader.code(), ErrorCode::ResourceLimit);
    let err_reader_batch = reader.run_batch("events | take all").unwrap_err();
    assert_eq!(err_reader_batch.code(), ErrorCode::ResourceLimit);

    // High-cardinality grouped aggregation (`count by id` -> 600 groups) exceeds 8 KiB!
    let err_agg = tight_db
        .run("events | count by id | take all")
        .unwrap_err();
    assert_eq!(err_agg.code(), ErrorCode::ResourceLimit);

    // Low-cardinality grouped aggregation (`count by region` -> 3 groups) fits comfortably!
    let ok_agg = tight_db.run("events | count by region | take all").unwrap();
    assert_eq!(ok_agg.rows.len(), 3);
}

trait CloneDbHelper {
    fn clone_for_test_or_reseed(&self) -> Db;
}

impl CloneDbHelper for Db {
    fn clone_for_test_or_reseed(&self) -> Db {
        seed_skewed_wide_relational_fixture(self.store.collection("events").len())
    }
}

#[test]
fn lin_0350_plan_retained_memory_estimates_distinguish_bounded_and_breaking_plans() {
    let mut db = Db::fixture();
    for i in 0..500 {
        let wing = if i % 2 == 0 { "rag" } else { "sys" };
        db.run(&format!(
            r#"insert docs {{ id: "doc-{i}", uri: "lin://doc-{i}", wing: "{wing}", title: "note {i}", body: "vector search body payload {i}" }}"#
        ))
        .unwrap();
    }
    let users_recs: Vec<String> = (0..50)
        .map(|i| format!(r#"{{ id: "u-{i}", email: "u{i}@lin.local" }}"#))
        .collect();
    db.run(&format!("insert users [{}]", users_recs.join(",")))
        .unwrap();
    let orders_recs: Vec<String> = (0..500)
        .map(|i| {
            format!(
                r#"{{ id: "o-{i}", user_id: "u-{}", total: {} }}"#,
                i % 50,
                i * 10
            )
        })
        .collect();
    db.run(&format!("insert orders [{}]", orders_recs.join(",")))
        .unwrap();

    let mut stats = StatsCatalog::new();
    stats.analyze_db_collection(&db, "docs", None).unwrap();
    stats.analyze_db_collection(&db, "users", None).unwrap();
    stats.analyze_db_collection(&db, "orders", None).unwrap();

    // 1. Streaming Scan + Filter + Project + Take
    let p_stream = compile(r#"docs | wing == "rag" | { id, title } | take 20"#).unwrap();
    let e_stream: PlanMemoryEstimate = estimate_plan_retained_bytes(&p_stream, Some(&stats));
    assert_eq!(e_stream.pipeline_breaker_bytes, 0);
    assert!(e_stream.streaming_working_bytes > 0);
    assert_eq!(e_stream.peak_retained_bytes, e_stream.streaming_working_bytes);
    assert!(e_stream.is_pipeline_bounded);

    // 2. Top-K Sort (`take 10`) vs Unbounded Sort (`take all`)
    let p_topk = compile("orders | sort total desc | take 10").unwrap();
    let p_full_sort = compile("orders | sort total desc | take all").unwrap();
    let e_topk = estimate_plan_retained_bytes(&p_topk, Some(&stats));
    let e_full_sort = estimate_plan_retained_bytes(&p_full_sort, Some(&stats));
    assert!(e_topk.is_pipeline_bounded);
    assert!(!e_full_sort.is_pipeline_bounded);
    assert!(e_topk.pipeline_breaker_bytes > 0);
    assert!(
        e_topk.pipeline_breaker_bytes * 10 < e_full_sort.pipeline_breaker_bytes,
        "Top-K ({:?}) should retain far less memory than full sort ({:?})",
        e_topk,
        e_full_sort
    );

    // 3. Ungrouped scalar Agg (`count`) vs low-NDV Hash-Agg (`wing`) vs high-NDV Hash-Agg (`id`)
    let p_count_all = compile("docs | count").unwrap();
    let p_agg_low = compile("docs | count by wing").unwrap();
    let p_agg_high = compile("docs | count by id").unwrap();
    let e_count_all = estimate_plan_retained_bytes(&p_count_all, Some(&stats));
    let e_agg_low = estimate_plan_retained_bytes(&p_agg_low, Some(&stats));
    let e_agg_high = estimate_plan_retained_bytes(&p_agg_high, Some(&stats));
    assert!(e_count_all.is_pipeline_bounded);
    assert!(!e_agg_low.is_pipeline_bounded);
    assert!(!e_agg_high.is_pipeline_bounded);
    assert!(e_agg_low.pipeline_breaker_bytes < e_agg_high.pipeline_breaker_bytes);

    // 4. Join & Window & Vector Search
    let p_join = compile("orders | join users on user_id | { id, users.email, total } | take all").unwrap();
    let e_join = estimate_plan_retained_bytes(&p_join, Some(&stats));
    assert!(e_join.pipeline_breaker_bytes > 0);
    assert!(!e_join.is_pipeline_bounded);

    let p_win = compile("orders | window row_number by user_id sort total desc as rn | take 20").unwrap();
    let e_win = estimate_plan_retained_bytes(&p_win, Some(&stats));
    assert!(e_win.pipeline_breaker_bytes > 0);
    assert!(!e_win.is_pipeline_bounded);

    let p_vec5 = compile(r#"docs | search vec "vector payload" | take 5"#).unwrap();
    let p_vec100 = compile(r#"docs | search vec "vector payload" | take 100"#).unwrap();
    let e_vec5 = estimate_plan_retained_bytes(&p_vec5, Some(&stats));
    let e_vec100 = estimate_plan_retained_bytes(&p_vec100, Some(&stats));
    assert!(e_vec5.is_pipeline_bounded);
    assert!(e_vec5.pipeline_breaker_bytes < e_vec100.pipeline_breaker_bytes);

    // Fallback without stats (`None`) also produces valid bounded/unbounded estimates
    let e_nostats = estimate_plan_retained_bytes(&p_full_sort, None);
    assert!(!e_nostats.is_pipeline_bounded);
    assert!(e_nostats.peak_retained_bytes >= e_nostats.pipeline_breaker_bytes);
}

#[test]
fn lin_0465_lexer_avoids_redundant_temporary_string_allocations() {
    // Parse complex query with regex literal, hyphenated model id, repeated `$param`s, and summarize aliases.
    let q = r#"orders | total >= $min_total and total <= $max_total and user_id != $min_total and user_id ~ /^u-[0-9]+$/i | summarize { cnt: count, max_t: max(total) } by [uid: user_id] | sort max_t desc | take 10"#;
    let stmt = parse(q).unwrap();
    let formatted = lin::stats::format_stmt_canonical(&stmt);
    let reparsed = parse(&formatted).unwrap();
    assert_eq!(stmt, reparsed);

    let reembed_stmt = parse("reembed docs to nomic-ai/nomic-embed-text-v1/768").unwrap();
    assert_eq!(
        lin::stats::format_stmt_canonical(&reembed_stmt),
        "reembed docs to nomic-ai/nomic-embed-text-v1/768"
    );

    // Repeated `$p1` parameter 50 times in `parse_inspect` deduplicates `&str` slices before owning.
    let repeated_params = (0..50)
        .map(|i| format!("total != $shared_param or total == {}", i))
        .collect::<Vec<_>>()
        .join(" or ");
    let big_src = format!("orders | {repeated_params} | count");

    let before_allocs = THREAD_ALLOC_COUNT.with(|c| c.get());
    let info = parse_inspect(&big_src).unwrap();
    let delta_allocs = THREAD_ALLOC_COUNT
        .with(|c| c.get())
        .saturating_sub(before_allocs);

    assert_eq!(info.parameter_names, vec!["shared_param".to_string()]);
    assert_eq!(info.referenced_collections, vec!["orders".to_string()]);
    assert!(info.is_read_only);
    // Bound thread-local allocations tightly (AST nodes + 1 owned param string + 1 owned col string).
    assert!(
        delta_allocs < 600,
        "unexpectedly high thread-local allocation count during lex/inspect: {delta_allocs}"
    );
}

#[test]
fn lin_0639_multi_operator_pipeline_stress_skew_wide_rows_and_concurrent_readers() {
    let mut db = seed_skewed_wide_relational_fixture(1_200);

    // Full 6-stage pipeline: filter -> join -> summarize (group) -> window -> sort -> limit
    let multi_stage_query = r#"
        events
        | region == "us-east" and amount >= 100
        | join accounts on acct_id
        | summarize { tx_count: count, total_amt: sum(amount), max_amt: max(amount) } by [acct_id, seg: accounts.segment]
        | window rank by seg sort total_amt desc as seg_rank
        | sort total_amt desc
        | take 8
    "#;

    let baseline_live = LIVE_BYTES.load(Ordering::Relaxed);
    let baseline = db.run(multi_stage_query).unwrap();
    assert!(!baseline.rows.is_empty());
    assert!(baseline.rows.len() <= 8);

    // Verify sort descending order and window `seg_rank >= 1`
    let mut prev_total = f64::INFINITY;
    for row in &baseline.rows {
        let tot = row.get("total_amt").and_then(Cell::as_f64).unwrap();
        let rnk = row.get("seg_rank").and_then(Cell::as_i64).unwrap();
        assert!(tot <= prev_total, "{tot} > {prev_total}");
        assert!(rnk >= 1);
        prev_total = tot;
    }
    // Skew check: `a-0` ("whale") carries ~85% of traffic so it must be top #1!
    assert_eq!(
        baseline.rows[0].get("acct_id").and_then(Cell::text),
        Some("a-0")
    );
    assert_eq!(
        baseline.rows[0].get("seg").and_then(Cell::text),
        Some("whale")
    );
    assert_eq!(baseline.rows[0].get("seg_rank"), Some(&Cell::Int(1)));

    // Repeat the full multi-operator pipeline 20 times and verify zero unbounded retained memory leak!
    let after_first_live = LIVE_BYTES.load(Ordering::Relaxed);
    for _ in 0..20 {
        let h = db.run(multi_stage_query).unwrap();
        assert_eq!(h.rows, baseline.rows);
    }
    let after_loop_live = LIVE_BYTES.load(Ordering::Relaxed);
    let retained_drift = after_loop_live.saturating_sub(after_first_live.max(baseline_live));
    assert!(
        retained_drift < 256 * 1024,
        "retained heap grew unexpectedly across 20 multi-operator executions: +{retained_drift} bytes"
    );

    // Concurrent `ReadDb` snapshots running multi-operator pipelines while writer mutates under `max_rows` quota!
    let snap1 = db.reader();
    let mut writer_db = db.with_quotas(Quotas {
        max_rows: 1_250, // 32 accounts + 1200 events = 1232 rows -> allows +18 rows, rejects +30 rows!
        ..Quotas::default()
    });
    let snap_threads: Vec<_> = (0..4)
        .map(|t| {
            let reader = snap1.clone();
            let expected_rows = baseline.rows.clone();
            thread::spawn(move || {
                for iter in 0..10 {
                    let res = reader.run(multi_stage_query).unwrap();
                    assert_eq!(
                        res.rows, expected_rows,
                        "reader thread {t} iter {iter} saw non-deterministic snapshot result"
                    );
                }
            })
        })
        .collect();

    // Writer inserts 10 rows (within `max_rows = 1250`), then tries 20 more rows (exceeds `1250` -> `ResourceLimit`)!
    let ok_batch: Vec<String> = (0..10)
        .map(|i| {
            format!(
                r#"{{ id: "e-extra-{i}", acct_id: "a-0", region: "us-east", tier: "gold", amount: 999, ts: 1700999000000 }}"#
            )
        })
        .collect();
    writer_db
        .run(&format!("insert events [{}]", ok_batch.join(",")))
        .unwrap();

    let over_batch: Vec<String> = (10..30)
        .map(|i| {
            format!(
                r#"{{ id: "e-extra-{i}", acct_id: "a-0", region: "us-east", tier: "gold", amount: 999, ts: 1700999000000 }}"#
            )
        })
        .collect();
    let row_quota_err = writer_db
        .run(&format!("insert events [{}]", over_batch.join(",")))
        .unwrap_err();
    assert_eq!(row_quota_err.code(), ErrorCode::ResourceLimit);
    // Atomic rollback: event count remains 1,210!
    assert_eq!(writer_db.store.collection("events").len(), 1_210);

    for th in snap_threads {
        th.join().unwrap();
    }

    // Tight `max_query_alloc_bytes` on the 6-stage pipeline rejects intermediate join/window expansion
    // deterministically without corrupting subsequent queries once budget is raised!
    let mut capped_db = writer_db.with_quotas(Quotas::default().with_max_query_alloc_bytes(2_048));
    let pipe_err = capped_db.run(multi_stage_query).unwrap_err();
    assert_eq!(pipe_err.code(), ErrorCode::ResourceLimit);

    let mut generous_db =
        capped_db.with_quotas(Quotas::default().with_max_query_alloc_bytes(16 * 1024 * 1024));
    let updated_res = generous_db.run(multi_stage_query).unwrap();
    assert_eq!(updated_res.rows.len(), baseline.rows.len());
    // `a-0` received +10 events of `amount: 999` in `us-east`, so its `tx_count` increased by 10!
    let before_cnt = baseline.rows[0].get("tx_count").and_then(Cell::as_i64).unwrap();
    let after_cnt = updated_res.rows[0]
        .get("tx_count")
        .and_then(Cell::as_i64)
        .unwrap();
    assert_eq!(after_cnt, before_cnt + 10);
}
