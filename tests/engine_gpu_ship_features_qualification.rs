//! Qualification suite verifying all 29 Wave 3B `FEATURE` items across `D10`, `D16`, `D18`,
//! `D19`, `D27`, `D29` (Apple Silicon Metal GPU), `D31`, `D35`, and `D36`!

use std::io::Cursor;
use std::ops::Bound;
use std::sync::Arc;
use std::time::Duration;

use lin::ast::{CmpOp, Field, Pred, Value};
use lin::embed::{HnswConfig, VectorIndex};
use lin::embed_ann_mgr::{
    AnnGenerationManager, AnnRebuildBudget, BackgroundAnnRebuilder,
};
use lin::error::ErrorCode;
use lin::exec::graph_stream::{
    GraphSnapshotCursor, StreamingPathIter, TraversalContinuationToken,
};
use lin::exec::pipeline_ops::{
    BatchFilterOp, BatchLimitOp, BatchProjectOp, BatchScanOp, FairQueryScheduler,
    PhysicalOperator, QueryAdmissionController, SortedKeyAggregator, StreamAggKind, StreamAggSpec,
    StreamingAggregator, collect_operator_batches, merge_partial_groups,
};
use lin::index_ext::{
    CoveringIndex, ExprKeySpec, ExpressionIndex, IndexVisibility, IndexVisibilityGen,
    PlannerIndexVisibilityOpts,
};
use lin::ship_ext::{
    FollowerChaosScenario, LoopbackReplicationBench, MutualPeerAuthenticator, NegotiatedWireFrame,
    PeerIdentity, ReplayNonceGuard, ReplicationScope, ReplicationVerb, ScopedTokenAuth,
    StreamedBackupTransfer, TokenMatchSlot, TokenRotationRing, TransportCompressionCodec,
    TransportCompressionNegotiator, sha256_digest,
};
use lin::{
    BinaryColumn, BinaryRecordBatchExt, Cell, Column, Db, RecordBatch, Row, TlsClient, TlsServer,
};

fn make_row(pairs: &[(&str, Cell)]) -> Row {
    let mut r = Row::new();
    for (k, v) in pairs {
        r.insert((*k).to_string(), v.clone());
    }
    r
}

#[test]
fn cell_size_24_byte_invariant_holds() {
    assert_eq!(std::mem::size_of::<Cell>(), 24);
}

// ============================================================================
// 1. D10 — CoveringIndex (LIN-0385), ExpressionIndex (LIN-0387), IndexVisibilityGen (LIN-0388)
// ============================================================================

#[test]
fn lin_0385_covering_index_only_point_and_range_scans_and_maintenance() {
    let mut base_rows: Vec<Option<Row>> = vec![
        Some(make_row(&[
            ("dept", Cell::from_text("eng")),
            ("rank", Cell::Int(10)),
            ("name", Cell::from_text("Alice")),
            ("salary", Cell::Int(180)),
            ("bio", Cell::from_text("large-untouched-base-column")),
        ])),
        Some(make_row(&[
            ("dept", Cell::from_text("eng")),
            ("rank", Cell::Int(20)),
            ("name", Cell::from_text("Bob")),
            ("salary", Cell::Int(210)),
            ("bio", Cell::from_text("large-untouched-base-column-2")),
        ])),
        Some(make_row(&[
            ("dept", Cell::from_text("ops")),
            ("rank", Cell::Int(5)),
            ("name", Cell::from_text("Cara")),
            ("salary", Cell::Int(160)),
            ("bio", Cell::from_text("large-untouched-base-column-3")),
        ])),
    ];

    let mut idx = CoveringIndex::new(
        "idx_emp_cover",
        "emp",
        vec!["dept".into(), "rank".into()],
        vec!["name".into(), "salary".into()],
        true,
    )
    .unwrap();

    for (rid, r_opt) in base_rows.iter().enumerate() {
        idx.insert(rid, r_opt.as_ref().unwrap()).unwrap();
    }
    assert!(idx.covers_projection(&["dept", "name", "salary"]));
    assert!(!idx.covers_projection(&["dept", "bio"]));

    // Uncovered projection must be rejected cleanly without base table access.
    assert!(
        idx.point_scan_only(&[Cell::from_text("eng"), Cell::Int(10)], &["name", "bio"])
            .is_err()
    );

    // Index-only point scan without base table!
    let pt = idx
        .point_scan_only(
            &[Cell::from_text("eng"), Cell::Int(20)],
            &["name", "salary", "rank"],
        )
        .unwrap();
    assert_eq!(pt.len(), 1);
    assert_eq!(pt[0].get("name").and_then(Cell::text), Some("Bob"));
    assert_eq!(pt[0].get("salary"), Some(&Cell::Int(210)));
    assert_eq!(pt[0].get("rank"), Some(&Cell::Int(20)));

    // Unique key violation check.
    let dup = make_row(&[
        ("dept", Cell::from_text("eng")),
        ("rank", Cell::Int(20)),
        ("name", Cell::from_text("Dup")),
        ("salary", Cell::Int(1)),
    ]);
    assert_eq!(
        idx.insert(99, &dup).unwrap_err().code(),
        ErrorCode::UniqueViolation
    );

    // CoW snapshot stays immutable while writer updates payload & deletes row!
    let snap = idx.clone_snapshot();

    // Update included payload cell (`salary`) and key cell (`rank`) on row 1, delete row 2.
    let updated_bob = make_row(&[
        ("dept", Cell::from_text("eng")),
        ("rank", Cell::Int(30)),
        ("name", Cell::from_text("Bob-Promoted")),
        ("salary", Cell::Int(260)),
        ("bio", Cell::from_text("updated")),
    ]);
    idx.update(1, &updated_bob).unwrap();
    base_rows[1] = Some(updated_bob);

    assert!(idx.delete(2));
    base_rows[2] = None;

    let rng = idx
        .range_scan_only(
            Bound::Included(&[Cell::from_text("eng"), Cell::Int(1)]),
            Bound::Included(&[Cell::from_text("eng"), Cell::Int(50)]),
            true, // descending
            None,
            &["name", "salary"],
        )
        .unwrap();
    assert_eq!(rng.len(), 2);
    assert_eq!(
        rng[0].get("name").and_then(Cell::text),
        Some("Bob-Promoted")
    );
    assert_eq!(rng[0].get("salary"), Some(&Cell::Int(260)));
    assert_eq!(rng[1].get("name").and_then(Cell::text), Some("Alice"));

    // Consistency report against live base table must be 100% valid.
    let rep = idx.check_consistency(Some(&base_rows));
    assert!(rep.valid, "consistency report failed: {rep:?}");
    assert_eq!(rep.forward_entries, 2);

    // Snapshot still sees pre-mutation state!
    assert_eq!(snap.len(), 3);
}

#[test]
fn lin_0387_expression_index_all_five_specs_and_mutations() {
    let rows = vec![
        make_row(&[
            ("email", Cell::from_text("  Alice@Example.COM ")),
            ("sku", Cell::from_text("PRD-9001-XL")),
            ("ts", Cell::Int(3_655)),
            ("first", Cell::from_text("Ada")),
            ("last", Cell::from_text("Lovelace")),
        ]),
        make_row(&[
            ("email", Cell::from_text("bob@example.com")),
            ("sku", Cell::from_text("PRD-9002-SM")),
            ("ts", Cell::Int(3_799)),
            ("first", Cell::from_text("Alan")),
            ("last", Cell::from_text("Turing")),
        ]),
        make_row(&[
            ("email", Cell::from_text("   CAROL@EXAMPLE.COM")),
            ("sku", Cell::from_text("SVC-1000-01")),
            ("ts", Cell::Int(7_210)),
            ("first", Cell::from_text("Grace")),
            ("last", Cell::from_text("Hopper")),
        ]),
    ];

    // 1. LowerField + 2. TrimField
    let mut lower_idx =
        ExpressionIndex::new("idx_lower", "users", "email", ExprKeySpec::LowerField, true).unwrap();
    let mut trim_idx =
        ExpressionIndex::new("idx_trim", "users", "email", ExprKeySpec::TrimField, false).unwrap();
    // 3. PrefixChars(usize)
    let mut pfx_idx = ExpressionIndex::new(
        "idx_pfx",
        "users",
        "sku",
        ExprKeySpec::PrefixChars(3),
        false,
    )
    .unwrap();
    // 4. IntBucket(i64)
    let mut bkt_idx = ExpressionIndex::new(
        "idx_bkt",
        "users",
        "ts",
        ExprKeySpec::IntBucket(3600),
        false,
    )
    .unwrap();
    // 5. ConcatFields(Vec<String>)
    let mut cat_idx = ExpressionIndex::new(
        "idx_cat",
        "users",
        "",
        ExprKeySpec::ConcatFields(vec!["first".into(), "last".into()]),
        true,
    )
    .unwrap();

    for idx in [
        &mut lower_idx,
        &mut trim_idx,
        &mut pfx_idx,
        &mut bkt_idx,
        &mut cat_idx,
    ] {
        idx.build(&rows).unwrap();
    }

    assert_eq!(
        lower_idx.lookup_matching_input(&Cell::from_text("BOB@EXAMPLE.COM")),
        vec![1]
    );
    assert_eq!(
        trim_idx.lookup_derived_eq(&Cell::from_text("Alice@Example.COM")),
        vec![0]
    );
    assert_eq!(
        pfx_idx.lookup_derived_eq(&Cell::from_text("PRD")),
        vec![0, 1]
    );
    // Both 3655 and 3799 fall in hour bucket 3600!
    assert_eq!(bkt_idx.lookup_matching_input(&Cell::Int(3_999)), vec![0, 1]);
    assert_eq!(
        cat_idx.lookup_concat_eq(&[Cell::from_text("Grace"), Cell::from_text("Hopper")]),
        vec![2]
    );

    // Mutate row 1 -> moves out of PRD prefix and 3600 bucket into SVC and 7200 bucket!
    let mutated = make_row(&[
        ("email", Cell::from_text("bob_new@example.com")),
        ("sku", Cell::from_text("SVC-2002")),
        ("ts", Cell::Int(7_500)),
        ("first", Cell::from_text("Alan")),
        ("last", Cell::from_text("Kay")),
    ]);
    pfx_idx.update(1, &mutated).unwrap();
    bkt_idx.update(1, &mutated).unwrap();
    cat_idx.update(1, &mutated).unwrap();

    assert_eq!(pfx_idx.lookup_derived_eq(&Cell::from_text("PRD")), vec![0]);
    assert_eq!(
        pfx_idx.lookup_derived_eq(&Cell::from_text("SVC")),
        vec![1, 2]
    );
    assert_eq!(bkt_idx.lookup_derived_eq(&Cell::Int(7200)), vec![1, 2]);
    assert_eq!(
        cat_idx.lookup_concat_eq(&[Cell::from_text("Alan"), Cell::from_text("Kay")]),
        vec![1]
    );

    assert!(cat_idx.delete(1));
    assert!(
        cat_idx
            .lookup_concat_eq(&[Cell::from_text("Alan"), Cell::from_text("Kay")])
            .is_empty()
    );
}

#[test]
fn lin_0388_index_visibility_generations_zero_downtime_state_machine() {
    let mut vis = IndexVisibilityGen::new();
    vis.register_invisible("idx_orders_user");
    assert_eq!(
        vis.state("idx_orders_user"),
        Some(IndexVisibility::Invisible)
    );
    assert!(vis.should_maintain_on_write("idx_orders_user"));

    // Hidden by default, selectable only when planner opts in (`allow_invisible_opt_in: true`).
    assert!(!vis.is_planner_visible(
        "idx_orders_user",
        PlannerIndexVisibilityOpts {
            query_gen: 10,
            allow_invisible_opt_in: false,
        }
    ));
    assert!(vis.is_planner_visible(
        "idx_orders_user",
        PlannerIndexVisibilityOpts {
            query_gen: 10,
            allow_invisible_opt_in: true,
        }
    ));

    // Begin online build at gen 12 -> never planner-visible even with opt-in, still write-maintained.
    assert_eq!(
        vis.begin_build("idx_orders_user", 12).unwrap(),
        IndexVisibility::Building { start_gen: 12 }
    );
    assert!(vis.should_maintain_on_write("idx_orders_user"));
    assert!(!vis.is_planner_visible(
        "idx_orders_user",
        PlannerIndexVisibilityOpts {
            query_gen: 15,
            allow_invisible_opt_in: true,
        }
    ));

    // Cannot activate at gen < start_gen (11 < 12).
    assert!(vis.activate_visible("idx_orders_user", 11).is_err());

    // Activate at gen 20: older snapshot readers at gen 19 do NOT see it; gen 20+ readers DO!
    assert_eq!(
        vis.activate_visible("idx_orders_user", 20).unwrap(),
        IndexVisibility::Visible { since_gen: 20 }
    );
    assert!(!vis.is_planner_visible(
        "idx_orders_user",
        PlannerIndexVisibilityOpts {
            query_gen: 19,
            allow_invisible_opt_in: false,
        }
    ));
    assert!(vis.is_planner_visible(
        "idx_orders_user",
        PlannerIndexVisibilityOpts {
            query_gen: 20,
            allow_invisible_opt_in: false,
        }
    ));

    // Zero-downtime instant rollback to Invisible -> Deprecate -> Drop!
    vis.set_invisible("idx_orders_user").unwrap();
    vis.deprecate("idx_orders_user").unwrap();
    assert!(!vis.should_maintain_on_write("idx_orders_user"));
    assert!(!vis.is_planner_visible(
        "idx_orders_user",
        PlannerIndexVisibilityOpts {
            query_gen: 100,
            allow_invisible_opt_in: true,
        }
    ));
    vis.drop_if_drained("idx_orders_user").unwrap();
    assert!(vis.is_empty());
}

// ============================================================================
// 2. D16, D18, D19 — Operators, Admission, Fairness, BinaryColumn, Aggregators
// ============================================================================

#[test]
fn lin_0613_pull_based_vectorized_physical_operator_pipeline() {
    let rows: Vec<Row> = (0..50i64)
        .map(|i| {
            make_row(&[
                ("id", Cell::from_text(format!("u-{i:02}"))),
                ("score", Cell::Int(i * 10)),
                ("noise", Cell::from_text("drop-me")),
            ])
        })
        .collect();

    let scan = BatchScanOp::from_rows(&rows);
    let filter = BatchFilterOp::new(
        scan,
        Pred::Cmp {
            field: Field::name("score"),
            op: CmpOp::Ge,
            value: Value::Int(100),
        },
    );
    let project = BatchProjectOp::new(filter, vec!["id".to_string(), "score".to_string()]);
    let mut limit = BatchLimitOp::new(project, 3, 11);

    let out_batches = collect_operator_batches(&mut limit, 4).unwrap();
    let m = limit.metrics();
    assert!(m.opened && m.closed);
    assert_eq!(m.rows_out, 11);

    let flat: Vec<Row> = out_batches.into_iter().flat_map(|b| b.into_rows()).collect();
    assert_eq!(flat.len(), 11);
    // `score >= 100` starts at i=10; `skip=3` starts at i=13 (`score=130`) through i=23 (`score=230`).
    assert_eq!(flat[0].get("score"), Some(&Cell::Int(130)));
    assert_eq!(flat[10].get("score"), Some(&Cell::Int(230)));
    assert!(!flat[0].contains_key("noise"));
}

#[test]
fn lin_0631_query_admission_controller_timeout_and_panic_safe_raii_lease() {
    let ctl = QueryAdmissionController::new(2, 1024, Duration::from_millis(35));

    // Oversized single query rejected immediately with ResourceLimit.
    assert_eq!(
        ctl.try_admit(2048).unwrap_err().code(),
        ErrorCode::ResourceLimit
    );

    let mut l1 = ctl.admit(400).unwrap();
    l1.try_reserve_additional(200).unwrap(); // 600 B
    let l2 = ctl.admit(300).unwrap(); // 900 B, 2 in-flight
    assert_eq!(ctl.stats().in_flight, 2);
    assert_eq!(ctl.stats().reserved_bytes, 900);

    // 3rd caller times out cleanly with DeadlineExceeded!
    assert_eq!(
        ctl.admit(100).unwrap_err().code(),
        ErrorCode::DeadlineExceeded
    );
    drop(l2);

    // Verify RAII lease releases bytes and permit even when worker panics!
    let ctl_panic = ctl.clone();
    let panic_res = std::panic::catch_unwind(move || {
        let _lease = ctl_panic.admit(350).unwrap();
        panic!("simulated operator panic");
    });
    assert!(panic_res.is_err());
    assert_eq!(ctl.stats().in_flight, 1);
    assert_eq!(ctl.stats().reserved_bytes, 600);

    drop(l1);
    assert_eq!(ctl.stats().in_flight, 0);
    assert_eq!(ctl.stats().reserved_bytes, 0);
}

#[test]
fn lin_0632_fair_query_scheduler_weighted_drr_prevents_interactive_starvation() {
    let mut sched = FairQueryScheduler::new(100);
    sched.set_tenant_weight("analytics", 1);
    sched.set_tenant_weight("interactive", 2);

    // Tenant `analytics` floods the queue with five heavy 1,000-cost analytical scans.
    for i in 0..5 {
        sched.enqueue("analytics", 1_000, format!("olap-{i}"));
    }
    // Tenant `interactive` arrives later with three tiny 20-cost point lookups!
    for i in 0..3 {
        sched.enqueue("interactive", 20, format!("point-{i}"));
    }

    let mut order = Vec::new();
    while let Some(q) = sched.pop_next() {
        order.push((q.tenant_id, q.payload));
    }
    assert_eq!(order.len(), 8);
    // All 3 interactive point queries complete right at the front without waiting behind 5,000 cost of OLAP scans!
    let last_interactive_pos = order
        .iter()
        .rposition(|(t, _)| t == "interactive")
        .unwrap();
    assert!(
        last_interactive_pos <= 3,
        "interactive queries were starved behind heavy scans: {order:?}"
    );
}

#[test]
fn lin_0691_offset_based_binary_column_zero_copy_slice_wire_and_batch_ext() {
    let col = BinaryColumn::from_opt_slices([
        Some(b"\x00\xffhello".as_slice()),
        None,
        Some(b"".as_slice()),
        Some(b"\xde\xad\xbe\xef".as_slice()),
        Some(b"tail-payload".as_slice()),
    ])
    .unwrap();

    assert_eq!(col.len(), 5);
    assert_eq!(col.null_count(), 1);
    assert_eq!(col.get(0), Some(b"\x00\xffhello".as_slice()));
    assert_eq!(col.get(1), None);
    assert_eq!(col.get(2), Some(b"".as_slice()));
    assert_eq!(col.get(3), Some(b"\xde\xad\xbe\xef".as_slice()));

    // Zero-copy slice shares the exact underlying `Arc<[u8]>` buffer!
    let sliced = col.slice(1..4);
    assert!(Arc::ptr_eq(col.data_arc(), sliced.data_arc()));
    assert_eq!(sliced.len(), 3);
    assert_eq!(sliced.get(0), None);
    assert_eq!(sliced.get(1), Some(b"".as_slice()));
    assert_eq!(sliced.get(2), Some(b"\xde\xad\xbe\xef".as_slice()));

    // Compact rebases offsets[0] == 0 and shrinks backing data.
    let compacted = sliced.compact();
    assert_eq!(compacted.offsets()[0], 0);
    assert_eq!(compacted, sliced);

    // Concat + Gather + Wire round-trip + CRC tamper check.
    let joined = BinaryColumn::concat(&[&sliced, &col.slice(4..5)]).unwrap();
    assert_eq!(joined.len(), 4);
    assert_eq!(joined.get(3), Some(b"tail-payload".as_slice()));

    let gathered = col.gather(&[3, 0, 1]).unwrap();
    assert_eq!(gathered.get(0), Some(b"\xde\xad\xbe\xef".as_slice()));
    assert_eq!(gathered.get(1), Some(b"\x00\xffhello".as_slice()));
    assert_eq!(gathered.get(2), None);

    let mut wire = col.to_wire_bytes();
    let decoded = BinaryColumn::from_wire_bytes(&wire).unwrap();
    assert_eq!(decoded, col);
    *wire.last_mut().unwrap() ^= 0x01;
    assert_eq!(
        BinaryColumn::from_wire_bytes(&wire).unwrap_err().code(),
        ErrorCode::CorruptData
    );

    // Integration with `RecordBatch` (`BinaryRecordBatchExt`).
    let base = RecordBatch {
        names: vec!["id".to_string()].into(),
        cols: vec![Column::from(vec![
            Cell::Int(1),
            Cell::Int(2),
            Cell::Int(3),
            Cell::Int(4),
            Cell::Int(5),
        ])],
    };
    let with_bin = base.with_binary_column("raw_blob", &col).unwrap();
    assert_eq!(with_bin.binary_column("raw_blob").unwrap(), col);
    let b1 = with_bin.slice_rows(0..2);
    let b2 = with_bin.slice_rows(2..5);
    let reunited = RecordBatch::concat_batches(&[&b1, &b2]).unwrap();
    assert_eq!(reunited.binary_column("raw_blob").unwrap(), col);
}

#[test]
fn lin_0741_and_0743_streaming_and_sorted_key_aggregators_exact_sum() {
    // 1. LIN-0741: Bounded-memory StreamingAggregator with watermark partial flushes + Neumaier ExactSum.
    let flushed_partials = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = Arc::clone(&flushed_partials);
    let specs = vec![
        StreamAggSpec::count_all("cnt"),
        StreamAggSpec::new("total", StreamAggKind::Sum, "val"),
        StreamAggSpec::new("lo", StreamAggKind::Min, "val"),
        StreamAggSpec::new("hi", StreamAggKind::Max, "val"),
    ];
    let mut stream_agg = StreamingAggregator::new(
        vec!["grp".into()],
        specs.clone(),
        512, // tight watermark forcing multiple partial flushes
        move |partials| {
            sink.lock().unwrap().extend(partials);
            Ok(())
        },
    );

    let chunk1 = RecordBatch::from_rows(&[
        make_row(&[("grp", Cell::from_text("g1")), ("val", Cell::Float(1e16))]),
        make_row(&[("grp", Cell::from_text("g2")), ("val", Cell::Int(10))]),
        make_row(&[("grp", Cell::from_text("g3")), ("val", Cell::Int(20))]),
        make_row(&[("grp", Cell::from_text("g4")), ("val", Cell::Int(30))]),
    ]);
    let chunk2 = RecordBatch::from_rows(&[
        make_row(&[("grp", Cell::from_text("g1")), ("val", Cell::Float(1.0))]),
        make_row(&[("grp", Cell::from_text("g5")), ("val", Cell::Int(40))]),
        make_row(&[("grp", Cell::from_text("g1")), ("val", Cell::Float(-1e16))]),
    ]);
    stream_agg.feed_batch(&chunk1).unwrap();
    stream_agg.feed_batch(&chunk2).unwrap();
    stream_agg.finish().unwrap();
    assert!(
        stream_agg.flush_count() >= 2,
        "expected multiple watermark spills"
    );

    let merged = merge_partial_groups(
        &["grp".to_string()],
        &specs,
        flushed_partials.lock().unwrap().drain(..),
    );
    let g1 = merged
        .iter()
        .find(|r| r.get("grp").and_then(Cell::text) == Some("g1"))
        .unwrap();
    assert_eq!(g1.get("cnt"), Some(&Cell::Int(3)));
    assert_eq!(g1.get("total"), Some(&Cell::Float(1.0)));

    // 2. LIN-0743: O(1) working-memory SortedKeyAggregator emitting immediately on key change!
    let sorted_specs = vec![
        StreamAggSpec::count_all("n"),
        StreamAggSpec::new("s", StreamAggKind::Sum, "v"),
        StreamAggSpec::new("mn", StreamAggKind::Min, "v"),
        StreamAggSpec::new("mx", StreamAggKind::Max, "v"),
        StreamAggSpec::new("av", StreamAggKind::Avg, "v"),
    ];
    let mut sorted_agg = SortedKeyAggregator::new(vec!["k".into()], sorted_specs);

    let b1 = RecordBatch::from_rows(&[
        make_row(&[("k", Cell::from_text("a")), ("v", Cell::Int(i64::MAX))]),
        make_row(&[("k", Cell::from_text("a")), ("v", Cell::Int(i64::MIN))]),
        make_row(&[("k", Cell::from_text("a")), ("v", Cell::Int(7))]),
        make_row(&[("k", Cell::from_text("b")), ("v", Cell::Int(10))]),
    ]);
    // Key changed from "a" -> "b" inside `b1`, so group "a" MUST be emitted immediately!
    let emitted_b1 = sorted_agg.feed_batch(&b1).unwrap();
    assert_eq!(sorted_agg.buffered_group_count(), 1); // O(1) memory: only "b" buffered!
    assert_eq!(emitted_b1.len(), 1);
    assert_eq!(emitted_b1[0].get("k").and_then(Cell::text), Some("a"));
    // i64::MAX + i64::MIN + 7 == -1 + 7 == 6 (exact i128 sum!)
    assert_eq!(emitted_b1[0].get("s"), Some(&Cell::Int(6)));
    assert_eq!(emitted_b1[0].get("av"), Some(&Cell::Float(2.0)));

    let b2 = RecordBatch::from_rows(&[make_row(&[
        ("k", Cell::from_text("b")),
        ("v", Cell::Int(30)),
    ])]);
    assert!(sorted_agg.feed_batch(&b2).unwrap().is_empty());
    let final_b = sorted_agg.finish().unwrap();
    assert_eq!(final_b.get("s"), Some(&Cell::Int(40)));
    assert_eq!(final_b.get("av"), Some(&Cell::Float(20.0)));
    assert_eq!(sorted_agg.buffered_group_count(), 0);

    // Out-of-order key is rejected deterministically.
    let mut strict = SortedKeyAggregator::new(vec!["k".into()], Vec::new());
    strict
        .feed_batch(&RecordBatch::from_rows(&[
            make_row(&[("k", Cell::Int(5))]),
            make_row(&[("k", Cell::Int(2))]),
        ]))
        .unwrap_err();
}

// ============================================================================
// 3. D27 — BackgroundAnnRebuilder (LIN-1065), AnnRebuildBudget (LIN-1066), AnnGenerationManager (LIN-1067)
// ============================================================================

#[test]
fn lin_1065_1066_1067_background_bounded_generational_hnsw_rebuild_with_delta_catchup() {
    let dim = 16;
    let make_vec = move |seed: usize| -> Arc<[f32]> {
        let mut v = vec![0.0f32; dim];
        v[seed % dim] = 1.0;
        v[(seed + 1) % dim] = 0.25;
        v.into()
    };

    // 1. LIN-1066: Strict memory cap aborts early with `ErrorCode::ResourceLimitExceeded`!
    let snapshot: Arc<[(usize, Arc<[f32]>)]> = (0..64).map(|i| (i, make_vec(i))).collect();
    let tight_budget = AnnRebuildBudget::new(1_024, 8);
    let err = tight_budget
        .build_f32(dim, HnswConfig::default(), &snapshot, None)
        .unwrap_err();
    assert_eq!(err.code(), ErrorCode::ResourceLimitExceeded);

    // 2. LIN-1065 & LIN-1067: Background compaction + concurrent reader epoch pinning + delta catch-up!
    let mut initial = VectorIndex::new_f32(8, 32);
    for i in 0..40 {
        initial.insert(i, make_vec(i));
    }
    // Delete 10 items to create tombstones needing background compaction.
    for dead in 30..40 {
        initial.remove(dead);
    }

    let mgr = Arc::new(AnnGenerationManager::new(initial));
    assert_eq!(mgr.active_generation(), 1);
    let pinned_gen1 = mgr.pin_reader();
    assert_eq!(pinned_gen1.generation(), 1);

    let snap_seq = mgr.begin_rebuild_snapshot();
    let live_snapshot: Arc<[(usize, Arc<[f32]>)]> = (0..30).map(|i| (i, make_vec(i))).collect();

    let rebuilder = BackgroundAnnRebuilder::new(
        dim,
        HnswConfig::default(),
        true, // compact into SQ8!
        AnnRebuildBudget::new(8 * 1024 * 1024, 16),
    );
    let job = rebuilder.spawn_rebuild(snap_seq, live_snapshot).unwrap();

    // Concurrent readers keep querying gen 1 uninterrupted while foreground writer mutates!
    let mgr_reader = Arc::clone(&mgr);
    let reader_thread = std::thread::spawn(move || {
        let q = make_vec(5);
        for _ in 0..50 {
            let hits = mgr_reader.search(&q, 3, 32);
            assert!(!hits.is_empty());
        }
    });

    // Concurrent mutations arriving DURING background rebuild:
    // - Insert new ID 100
    // - Remove ID 2
    let special_vec: Arc<[f32]> = {
        let mut v = vec![0.0f32; dim];
        v[15] = 0.99;
        v[14] = 0.14;
        v.into()
    };
    mgr.upsert(100, Arc::clone(&special_vec));
    mgr.remove(2);
    assert_eq!(mgr.pending_delta_len(), 2);

    let artifact = job.wait().unwrap();
    assert_eq!(artifact.telemetry.vectors_ingested, 30);
    assert!(artifact.telemetry.peak_bytes >= artifact.telemetry.final_bytes);
    assert!(artifact.index.is_sq8());

    reader_thread.join().unwrap();

    let (new_gen, replayed) = mgr.publish_rebuilt(artifact).unwrap();
    assert_eq!(new_gen, 2);
    assert_eq!(replayed, 2);
    assert_eq!(mgr.active_generation(), 2);
    assert_eq!(mgr.pending_delta_len(), 0);

    // Gen 2 has caught up with BOTH concurrent upsert(100) and remove(2)!
    let hits_special = mgr.search(&special_vec, 1, 32);
    assert_eq!(hits_special[0].1, 100);
    let pinned_gen2 = mgr.pin_reader();
    assert_eq!(pinned_gen2.len(), 30); // 30 base - 1 removed (id=2) + 1 inserted (id=100)

    // Meanwhile `pinned_gen1` from before the swap still safely pins generation 1!
    assert_eq!(pinned_gen1.generation(), 1);
}

// ============================================================================
// 4. D29 — Physical Apple Silicon Metal GPU Residency, Admission, Queue & Fences
// ============================================================================

#[cfg(feature = "gpu")]
#[test]
fn lin_1142_1143_1144_1157_1158_1159_metal_gpu_residency_batch_admission_queue_and_fences() {
    use lin::GpuCompute;
    use lin::gpu_residency::{
        FairGpuQueue, GpuAdmissionController, GpuCancellationFence, GpuCmpOp, GpuPipelineStage,
        GpuResidentBatch, GpuResidentTable, ResidentColKey,
    };

    let gpu = Arc::new(GpuCompute::new().expect("physical Apple Silicon Metal GPU required"));
    let report = gpu.adapter_report();
    assert!(!report.name.is_empty());

    // --- LIN-1142 & LIN-1144: Shared Resident Columns + LRU Eviction + Explicit Pinning ---
    // Each 256-row i32 column is 1,024 bytes. Budget = 2,048 bytes (fits at most 2 columns).
    let cache = GpuResidentTable::new(Arc::clone(&gpu), 2_048);
    let col_a_vals: Vec<i32> = (0..256).collect();
    let col_b_vals: Vec<i32> = (0..256).map(|i| i * 10).collect();
    let col_c_vals: Vec<i32> = (0..256).map(|i| 500 - i).collect();

    let key_a = ResidentColKey::new("events", "id", 1);
    let key_b = ResidentColKey::new("events", "score", 1);
    let key_c = ResidentColKey::new("events", "latency", 1);

    let c_a1 = cache.get_or_upload_i32(key_a.clone(), &col_a_vals, None).unwrap();
    let uploaded_after_a = gpu.bytes_uploaded();
    // Repeated query on `(events, id, 1)` MUST hit device-resident cache with ZERO host->GPU upload!
    let c_a2 = cache.get_or_upload_i32(key_a.clone(), &col_a_vals, None).unwrap();
    assert!(Arc::ptr_eq(&c_a1, &c_a2));
    assert_eq!(gpu.bytes_uploaded(), uploaded_after_a);
    assert_eq!(cache.stats().cache_hits, 1);

    // Pin `key_a` (`LIN-1144`), upload `key_b` (fills 2,048 B), then upload `key_c` ->
    // `key_a` is older if untouched, EXCEPT `key_a` is PINNED, so `key_b` MUST be evicted!
    let pin_a = cache.pin(&key_a).expect("pin key_a");
    assert_eq!(pin_a.byte_len(), 1_024);
    assert_eq!(pin_a.pin_count(), 1);
    let pin_a_clone = pin_a.pin();
    assert_eq!(pin_a.pin_count(), 2);
    pin_a_clone.unpin();
    assert_eq!(pin_a.pin_count(), 1);

    let _c_b = cache.get_or_upload_i32(key_b.clone(), &col_b_vals, None).unwrap();
    let c_c = cache.get_or_upload_i32(key_c.clone(), &col_c_vals, None).unwrap();
    assert_eq!(cache.stats().evicted_columns, 1);
    assert!(cache.pin(&key_b).is_none(), "unpinned key_b must be LRU-evicted");
    assert!(cache.pin(&key_a).is_some(), "pinned key_a must survive LRU eviction");

    // Pinning `key_c` as well fills all 2,048 B with pinned buffers -> uploading `key_b` must fail cleanly!
    let pin_c = cache.pin(&key_c).unwrap();
    assert_eq!(
        cache
            .get_or_upload_i32(key_b.clone(), &col_b_vals, None)
            .unwrap_err()
            .code(),
        ErrorCode::ResourceLimit
    );
    pin_c.unpin();
    pin_a.unpin();

    // --- LIN-1143: GpuResidentBatch Multi-Step GPU Filtering & Projection Without CPU Round-Trip ---
    let readback_before_pipeline = gpu.bytes_readback();
    let batch = GpuResidentBatch::from_columns(
        Arc::clone(&gpu),
        vec![
            ("id".to_string(), Arc::clone(&c_a1)),
            ("latency".to_string(), Arc::clone(&c_c)),
        ],
    )
    .unwrap();

    // Chain 3 GPU predicates + 1 GPU projection:
    // id >= 50 && id < 120 && latency > 400 (since latency = 500 - id, latency > 400 => id < 100 -> ids 50..100 => 50 rows!)
    let step1 = batch.filter_i32("id", GpuCmpOp::Ge, 50, None).unwrap();
    let step2 = step1.filter_i32("id", GpuCmpOp::Lt, 120, None).unwrap();
    let step3 = step2.filter_i32("latency", GpuCmpOp::Gt, 400, None).unwrap();
    let projected = step3.project(&["id"]).unwrap();

    // ZERO bytes read back to CPU across all 3 chained GPU filter dispatches + projection!
    assert_eq!(
        gpu.bytes_readback(),
        readback_before_pipeline,
        "intermediate GPU predicates must stay resident on Metal without CPU readback"
    );
    assert_eq!(projected.chained_dispatches(), 3);

    let gpu_count = projected.count_selected(None).unwrap();
    assert_eq!(gpu_count, 50);
    // `count_selected` read back ONLY a 4-byte u32 scalar!
    assert_eq!(gpu.bytes_readback() - readback_before_pipeline, 4);

    let materialized = projected.materialize_i32("id", None).unwrap();
    let expected: Vec<i32> = (50..100).collect();
    assert_eq!(materialized, expected);

    // --- LIN-1159: GpuCancellationFence at BeforeUpload, BetweenDispatches, and BeforeReadback ---
    let fence = GpuCancellationFence::new();
    fence.cancel();
    assert_eq!(
        cache
            .get_or_upload_i32(ResidentColKey::new("t", "x", 9), &col_a_vals, Some(&fence))
            .unwrap_err()
            .code(),
        ErrorCode::Canceled
    );
    assert_eq!(fence.last_aborted_stage(), GpuPipelineStage::BeforeUpload);

    fence.reset();
    fence.cancel();
    assert_eq!(
        step1
            .filter_i32("id", GpuCmpOp::Eq, 55, Some(&fence))
            .unwrap_err()
            .code(),
        ErrorCode::Canceled
    );
    assert_eq!(
        fence.last_aborted_stage(),
        GpuPipelineStage::BetweenDispatches
    );

    // Cancel right before host readback (`materialize_i32` checks `BeforeReadback`).
    let rb_before_cancel = gpu.bytes_readback();
    assert_eq!(
        projected
            .materialize_i32("id", Some(&fence))
            .unwrap_err()
            .code(),
        ErrorCode::Canceled
    );
    assert_eq!(fence.last_aborted_stage(), GpuPipelineStage::BeforeReadback);
    assert_eq!(gpu.bytes_readback(), rb_before_cancel);

    // --- LIN-1157: GpuAdmissionController ---
    let adm = GpuAdmissionController::for_device(
        &gpu,
        16 * 1024 * 1024, // 16 MiB VRAM cap
        2,
        Duration::from_millis(25),
    );
    assert_eq!(
        adm.try_admit(64 * 1024 * 1024, [1, 1, 1])
            .unwrap_err()
            .code(),
        ErrorCode::ResourceLimit
    );
    assert_eq!(
        adm.try_admit(1024, [u32::MAX, 1, 1]).unwrap_err().code(),
        ErrorCode::ResourceLimit
    );
    let g_lease1 = adm.admit(10 * 1024 * 1024, [16, 1, 1]).unwrap();
    let g_lease2 = adm.admit(4 * 1024 * 1024, [16, 1, 1]).unwrap();
    assert_eq!(
        adm.admit(4 * 1024 * 1024, [16, 1, 1]).unwrap_err().code(),
        ErrorCode::DeadlineExceeded
    );
    drop(g_lease1);
    drop(g_lease2);
    assert_eq!(adm.stats().reserved_vram_bytes, 0);

    // --- LIN-1158: FairGpuQueue (Fast-Lane Interleaving + Starvation Protection) ---
    let mut gq = FairGpuQueue::new(4_096, 4 * 1024 * 1024, 2);
    gq.enqueue("batch_client", 16 * 1024 * 1024, "huge-batch-1");
    gq.enqueue("latency_client_1", 512, "tiny-1");
    gq.enqueue("latency_client_2", 512, "tiny-2");
    gq.enqueue("latency_client_3", 512, "tiny-3");

    let d1 = gq.pop_next().unwrap();
    let d2 = gq.pop_next().unwrap();
    let d3 = gq.pop_next().unwrap();
    let d4 = gq.pop_next().unwrap();
    // First two tiny dispatches overtake `huge-batch-1`, then `max_starvation_bypasses == 2`
    // promotes `huge-batch-1` ahead of `tiny-3` so heavy batches NEVER starve!
    assert_eq!(d1.payload, "tiny-1");
    assert_eq!(d2.payload, "tiny-2");
    assert_eq!(d3.payload, "huge-batch-1");
    assert_eq!(d4.payload, "tiny-3");
}

// ============================================================================
// 5. D31 — GraphSnapshotCursor (LIN-1229), StreamingPathIter (LIN-1230), ContinuationToken (LIN-1232)
// ============================================================================

#[test]
fn lin_1229_1230_1232_graph_snapshot_cursor_streaming_paths_and_stateless_tokens() {
    let mut db = Db::empty();
    for id in ["n0", "n1", "n2", "n3", "n4", "n5"] {
        db.execute(&format!(
            r#"insert docs {{ id: "{id}", uri: "raw://{id}", title: "Node {id}", layer: "wiki" }}"#
        ))
        .unwrap();
    }
    for (from, to) in [
        ("n0", "n1"),
        ("n0", "n2"),
        ("n1", "n3"),
        ("n2", "n4"),
        ("n4", "n5"),
    ] {
        db.store.append_edge_parts("link", from, to);
    }

    // Pin immutable snapshot cursor at current generation (`LIN-1229`).
    let cursor = GraphSnapshotCursor::from_db(&db);
    let pinned_gen = cursor.snapshot_gen();

    // Mutate writer `db` concurrently (add & delete edges) — `cursor` MUST stay 100% isolated!
    db.execute(r#"insert docs { id: "n99", uri: "raw://n99", title: "Node 99", layer: "wiki" }"#)
        .unwrap();
    db.store.append_edge_parts("link", "n0", "n99");
    db.store.remove_edge("link", "n0", "n1");
    assert_ne!(db.store.r#gen, pinned_gen);

    let mut seek_cursor = cursor.clone();
    seek_cursor.seek("link", "n0", false);
    assert_eq!(seek_cursor.next_neighbor(), Some("n1"));
    assert_eq!(seek_cursor.next_neighbor(), Some("n2"));
    assert_eq!(seek_cursor.next_neighbor(), None);

    // Full streaming walk (`LIN-1230`) + frontier resource-limit check.
    let full_paths: Vec<_> = cursor
        .streaming_paths(&["n0"], "link", false, 4, 64)
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(full_paths.len(), 5); // n1, n2, n3, n4, n5

    let tight_err = cursor
        .streaming_paths(&["n0"], "link", false, 4, 1)
        .collect::<Result<Vec<_>, _>>()
        .unwrap_err();
    assert_eq!(tight_err.code(), ErrorCode::ResourceLimit);

    // Stateless paginated traversal across 3 requests via `TraversalContinuationToken` (`LIN-1232`).
    let secret = b"lin-graph-cursor-hmac-key";
    let mut paginated = Vec::new();
    let mut iter = cursor.streaming_paths(&["n0"], "link", false, 4, 64);
    let (p1, tok1) = iter.next_page(2, secret).unwrap();
    paginated.extend(p1);
    let tok1_hex = tok1.expect("expected continuation token after page 1");

    // Wrong secret or tampered hex must be rejected!
    assert_eq!(
        TraversalContinuationToken::decode_hex(&tok1_hex, b"wrong-key")
            .unwrap_err()
            .code(),
        ErrorCode::PermissionDenied
    );
    // Resuming against the newer mutated `db` snapshot generation must fail with CasMismatch!
    let newer_cursor = GraphSnapshotCursor::from_db(&db);
    assert_eq!(
        StreamingPathIter::resume_from_hex(&newer_cursor, &tok1_hex, secret)
            .unwrap_err()
            .code(),
        ErrorCode::CasMismatch
    );

    let mut resumed1 = StreamingPathIter::resume_from_hex(&cursor, &tok1_hex, secret).unwrap();
    let (p2, tok2) = resumed1.next_page(2, secret).unwrap();
    paginated.extend(p2);
    let tok2_hex = tok2.expect("expected continuation token after page 2");

    let mut resumed2 = StreamingPathIter::resume_from_hex(&cursor, &tok2_hex, secret).unwrap();
    let (p3, tok3) = resumed2.next_page(2, secret).unwrap();
    paginated.extend(p3);
    assert!(tok3.is_none(), "traversal must finish cleanly on page 3");
    assert_eq!(paginated, full_paths);
}

// ============================================================================
// 6. D35 & D36 — Replication Auth, Mutual Identity, Nonce, Compression, Backup, Bench & Chaos
// ============================================================================

#[test]
fn lin_1373_1374_1375_1376_replication_auth_scopes_mutual_peer_and_replay_guard() {
    // NIST SHA-256 sanity vector ("abc").
    let abc = sha256_digest(b"abc");
    assert_eq!(
        abc[..4],
        [0xba, 0x78, 0x16, 0xbf],
        "RFC 6234 SHA-256 vector mismatch"
    );

    // LIN-1373 & LIN-1374: TokenRotationRing + ScopedTokenAuth
    let mut ring = TokenRotationRing::new(b"secret-v1").unwrap();
    ring.rotate(b"secret-v2", 1_000, 500).unwrap();
    assert_eq!(
        ring.verify_at(b"secret-v2", 1_200).unwrap(),
        TokenMatchSlot::Active
    );
    assert_eq!(
        ring.verify_at(b"secret-v1", 1_500).unwrap(),
        TokenMatchSlot::PreviousGrace
    );
    assert_eq!(
        ring.verify_at(b"secret-v1", 1_501).unwrap_err().code(),
        ErrorCode::PermissionDenied
    );
    assert_eq!(ring.audit().expired_previous_rejects, 1);

    let mut scoped = ScopedTokenAuth::new();
    scoped.register_principal(
        "wal-reader",
        TokenRotationRing::new(b"wal-only-tok").unwrap(),
        ReplicationScope::PULL_WAL | ReplicationScope::STATUS,
    );
    assert!(
        scoped
            .authorize(b"wal-only-tok", ReplicationVerb::PullWal, 2_000)
            .is_ok()
    );
    assert_eq!(
        scoped
            .authorize(b"wal-only-tok", ReplicationVerb::StreamBackup, 2_000)
            .unwrap_err()
            .code(),
        ErrorCode::PermissionDenied
    );

    // LIN-1375: MutualPeerAuthenticator with real X.509 DER certs (`rcgen`)
    let primary_cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let follower_cert = rcgen::generate_simple_self_signed(vec!["follower.local".into()]).unwrap();
    let rogue_cert = rcgen::generate_simple_self_signed(vec!["follower.local".into()]).unwrap();

    let primary_id = PeerIdentity::from_cert_der("node-primary", primary_cert.cert.der());
    let follower_id = PeerIdentity::from_cert_der("node-follower-1", follower_cert.cert.der());
    assert_eq!(primary_id.fingerprint_hex().len(), 64);

    let mut primary_auth = MutualPeerAuthenticator::new(primary_id.clone(), b"cluster-shared-key");
    let mut follower_auth =
        MutualPeerAuthenticator::new(follower_id.clone(), b"cluster-shared-key");
    primary_auth.pin_peer(follower_id.clone());
    follower_auth.pin_peer(primary_id.clone());

    let c1 = primary_auth.issue_challenge([0x11u8; 32]);
    let p1 = follower_auth.respond_to_challenge(&c1);
    assert_eq!(
        primary_auth
            .verify_peer(follower_cert.cert.der(), &c1, &p1)
            .unwrap(),
        follower_id
    );
    // Rogue certificate with same node_id MUST fail SHA-256 pinning!
    assert_eq!(
        primary_auth
            .verify_peer(rogue_cert.cert.der(), &c1, &p1)
            .unwrap_err()
            .code(),
        ErrorCode::PermissionDenied
    );

    // LIN-1376: ReplayNonceGuard
    let mut guard = ReplayNonceGuard::new(5_000, 64);
    guard
        .check_and_record("peer-a", 10_000, 10, [1u8; 16], 10_100)
        .unwrap();
    // Out-of-order seq 8 inside 64-frame window succeeds once, then duplicate seq 8 fails!
    guard
        .check_and_record("peer-a", 10_000, 8, [2u8; 16], 10_100)
        .unwrap();
    assert_eq!(
        guard
            .check_and_record("peer-a", 10_000, 8, [3u8; 16], 10_100)
            .unwrap_err()
            .code(),
        ErrorCode::PermissionDenied
    );
    // Replayed nonce with fresh seq fails!
    assert_eq!(
        guard
            .check_and_record("peer-a", 10_000, 11, [1u8; 16], 10_100)
            .unwrap_err()
            .code(),
        ErrorCode::PermissionDenied
    );
    // Clock skew outside 5_000 ms fails!
    assert_eq!(
        guard
            .check_and_record("peer-a", 2_000, 12, [9u8; 16], 10_100)
            .unwrap_err()
            .code(),
        ErrorCode::PermissionDenied
    );
}

#[test]
fn lin_1389_1390_1400_1437_compression_streamed_backup_loopback_bench_and_follower_chaos() {
    // LIN-1389: TransportCompressionNegotiator + incompressible bypass
    let neg = TransportCompressionNegotiator::new(16);
    let local = TransportCompressionCodec::compiled_capabilities();
    let chosen = TransportCompressionNegotiator::negotiate(
        &local,
        &[TransportCompressionCodec::Lz4, TransportCompressionCodec::Raw],
    );
    if cfg!(feature = "compress-lz4") {
        assert_eq!(chosen, TransportCompressionCodec::Lz4);
    }

    let repetitive = b"replication-wal-frame-segment-00001-".repeat(64);
    for &codec in &local {
        let frame = neg.encode_frame(codec, &repetitive).unwrap();
        if codec != TransportCompressionCodec::Raw {
            assert!(!frame.bypassed_incompressible);
            assert!(frame.payload.len() < repetitive.len());
        }
        let wire = frame.to_bytes();
        let parsed = NegotiatedWireFrame::from_bytes(&wire).unwrap();
        assert_eq!(neg.decode_frame(&parsed).unwrap(), repetitive);
    }

    // High-entropy pseudo-random 48-byte buffer triggers incompressible bypass -> sent Raw!
    let mut high_entropy = [0u8; 48];
    let mut s = 0xdead_beef_cafe_babeu64;
    for b in &mut high_entropy {
        s = s.wrapping_mul(6364136223846793005).wrapping_add(1);
        *b = (s >> 56) as u8;
    }
    if let Some(&comp_codec) = local.iter().find(|&&c| c != TransportCompressionCodec::Raw) {
        let bypassed = neg.encode_frame(comp_codec, &high_entropy).unwrap();
        assert!(bypassed.bypassed_incompressible);
        assert_eq!(bypassed.codec_used, TransportCompressionCodec::Raw);
        assert_eq!(neg.decode_frame(&bypassed).unwrap(), high_entropy);
    }

    // LIN-1390: StreamedBackupTransfer with mid-stream interrupt + resume + manifest check
    let backup_payload: Vec<u8> = (0..10_000usize)
        .map(|i| ((i * 73 + 19) & 0xff) as u8)
        .collect();
    let streamer = StreamedBackupTransfer::new(1_024);
    let mut wire_first = Vec::new();
    let expected_manifest = streamer
        .send_from_offset(&mut Cursor::new(&backup_payload), 0, &mut wire_first)
        .unwrap();
    assert_eq!(expected_manifest.total_bytes, 10_000);

    // Truncate stream after ~3.5 chunks -> receiver writes 3 verified chunks (3,072 B) then errors.
    let mut assembled = Cursor::new(Vec::<u8>::new());
    assert!(
        streamer
            .receive_and_verify(&mut Cursor::new(&wire_first[..3_700]), &mut assembled, 0)
            .is_err()
    );
    let resume_at = assembled.get_ref().len() as u64;
    assert_eq!(resume_at, 3_072);

    let mut wire_resumed = Vec::new();
    streamer
        .send_from_offset(
            &mut Cursor::new(&backup_payload),
            resume_at,
            &mut wire_resumed,
        )
        .unwrap();
    let verified = streamer
        .receive_and_verify(&mut Cursor::new(&wire_resumed), &mut assembled, resume_at)
        .unwrap();
    assert_eq!(verified, expected_manifest);
    assert_eq!(assembled.into_inner(), backup_payload);

    // LIN-1400: LoopbackReplicationBench (both TCP and TLS 1.3!)
    let bench = LoopbackReplicationBench::new(25, 4_096);
    let tcp_rep = bench.run_tcp().unwrap();
    assert_eq!(tcp_rep.iterations, 25);
    assert!(!tcp_rep.tls_enabled);
    assert!(tcp_rep.p50_us > 0.0 && tcp_rep.p99_us >= tcp_rep.p50_us);
    assert!(tcp_rep.bytes_per_sec > 0.0);

    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let cert_pem = cert.cert.pem().into_bytes();
    let key_pem = cert.key_pair.serialize_pem().into_bytes();
    let tls_rep = bench
        .run_tls(
            Arc::new(TlsServer {
                cert_pem: cert_pem.clone(),
                key_pem,
            }),
            Arc::new(TlsClient::CaPem(cert_pem)),
        )
        .unwrap();
    assert!(tls_rep.tls_enabled);
    assert!(tls_rep.p99_us >= tls_rep.p50_us && tls_rep.bytes_per_sec > 0.0);

    // LIN-1437: FollowerChaosScenario deterministic convergence
    let chaos_dir = std::env::temp_dir().join(format!(
        "lin_1437_chaos_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let chaos = FollowerChaosScenario::new(0x5eed_cafe_1437, 22);
    let chaos_rep = chaos.run(&chaos_dir).unwrap();
    let _ = std::fs::remove_dir_all(&chaos_dir);

    assert!(
        chaos_rep.exact_converged,
        "follower failed to converge under multi-fault chaos: {chaos_rep:?}"
    );
    assert!(chaos_rep.token_rotations_survived >= 4);
    assert!(chaos_rep.grace_token_accepts >= 1);
    assert!(chaos_rep.dropped_frames_recovered >= 4);
    assert!(chaos_rep.backup_resumes_completed >= 2);
    assert!(chaos_rep.replay_frames_rejected >= 4);
    assert!(chaos_rep.primary_checkpoints_recovered >= 2);
}
