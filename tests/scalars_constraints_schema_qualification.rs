//! End-to-end qualification suite for Wave 3B (`D08`, `D11`, `D12`, `D13`):
//! - `D08`: `LIN-0305` (`Decimal128`), `LIN-0306` (`BinaryPayload`), `LIN-0307` (`DurationVal`),
//!   `LIN-0308` (`UuidVal`), `LIN-0309` (`FieldInterner`), `LIN-0311` (`FieldId` & `TypedFieldTable`),
//!   `LIN-0312` (`RowVersionMeta` & `RowVersionTable`)
//! - `D11`: `LIN-0421` (`NamedConstraint`), `LIN-0422` (`NullDistinctness`),
//!   `LIN-0423` (`CheckConstraint`), `LIN-0429` (`ConstraintValidationMode`),
//!   `LIN-0430` (`StagedConstraintMigration`), `LIN-0432` (`ValidationProgressReceipt`)
//! - `D12`: `LIN-0458` (`PreparedNamed`), `LIN-0459` (`parse_statement_batch` & `Db::execute_batch`)
//! - `D13`: `LIN-0493` (`FieldNullability`), `LIN-0494` (`UnionType`), `LIN-0495` (`SchemaMode`)

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use lin::error::ErrorCode;
use lin::{
    BinaryPayload, Cell, CheckConstraint, ColType, ConstraintValidationMode, Db, Decimal128,
    DurationVal, FieldId, FieldInterner, FieldNullability, FromCell, InternPolicy, InternResult,
    NamedConstraint, NullDistinctness, Row, RowVersionMeta, RowVersionTable, ScalarKind,
    SchemaMode, StagedConstraintMigration, StagedConstraintPhase, ToCell, TypedFieldTable,
    UnionType, UuidVal, Value, cas_version, cell_get, parse_statement_batch,
};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!("lin-w3b-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

#[test]
fn cell_size_invariant_remains_24_bytes() {
    assert_eq!(std::mem::size_of::<Cell>(), 24);
}

// ============================================================================
// 1. D08 — Extended Scalars, Interning Boundary, Field IDs & Row Versions
// ============================================================================

#[test]
fn lin_0305_decimal128_parse_math_sortable_key_and_cell_roundtrip() {
    let a = Decimal128::parse("1234.56").unwrap();
    assert_eq!(a.mantissa(), 123_456);
    assert_eq!(a.scale(), 2);
    assert_eq!(a.to_string(), "1234.56");

    let b = Decimal128::parse("-0.0050").unwrap();
    assert_eq!(b.mantissa(), -50);
    assert_eq!(b.scale(), 4);
    assert_eq!(b.to_string(), "-0.0050");
    assert_eq!(b.normalize().mantissa(), -5);
    assert_eq!(b.normalize().scale(), 3);

    // Mathematical equality across scales, exact_eq distinguishes scale
    let c1 = Decimal128::parse("42.10").unwrap();
    let c2 = Decimal128::parse("42.1000").unwrap();
    assert_eq!(c1, c2);
    assert!(!c1.exact_eq(&c2));

    // Checked arithmetic & rescaling
    let sum = a.add(b).unwrap();
    assert_eq!(sum.to_string(), "1234.5550");
    let diff = a.sub(Decimal128::parse("0.56").unwrap()).unwrap();
    assert_eq!(diff.to_string(), "1234.00");
    assert_eq!(diff.rescale(0).unwrap().to_string(), "1234");
    assert!(a.checked_rescale(1).is_none(), "inexact downscale must fail");

    let prod = Decimal128::parse("12.5")
        .unwrap()
        .mul(Decimal128::parse("-0.25").unwrap())
        .unwrap();
    assert_eq!(prod.to_string(), "-3.125");

    // Validation & bounds
    assert!(Decimal128::new(1, 39).is_err());
    assert!(Decimal128::parse(&format!("0.{}", "1".repeat(39))).is_err());
    assert!(Decimal128::parse("12.3.4").is_err());
    assert!(Decimal128::parse("abc").is_err());
    assert!(Decimal128::new(i128::MAX, 0).unwrap().checked_add(Decimal128::from_i64(1)).is_none());

    // Canonical order-preserving 32-byte key encoding across negative, zero, and positive values
    let samples = [
        Decimal128::new(i128::MIN, 0).unwrap(),
        Decimal128::parse("-999999999999999999.999999").unwrap(),
        Decimal128::parse("-1234.56").unwrap(),
        Decimal128::parse("-0.000000000000000001").unwrap(),
        Decimal128::parse("-0.00").unwrap(),
        Decimal128::ZERO,
        Decimal128::parse("0.000000000000000001").unwrap(),
        Decimal128::parse("12.3").unwrap(),
        Decimal128::parse("12.30").unwrap(),
        Decimal128::parse("1234.56").unwrap(),
        Decimal128::new(i128::MAX, 0).unwrap(),
    ];
    for i in 0..samples.len() {
        let ki = samples[i].encode_sortable_key();
        let decoded = Decimal128::decode_sortable_key(&ki).unwrap();
        assert_eq!(decoded, samples[i]);
        for j in 0..samples.len() {
            let kj = samples[j].encode_sortable_key();
            assert_eq!(
                samples[i].cmp(&samples[j]),
                ki.cmp(&kj),
                "sortable key mismatch for {} vs {}",
                samples[i],
                samples[j]
            );
        }
    }

    // Zero-heap SmallText & full Cell roundtrip (preserving both mantissa and scale)
    let small_cell = c2.to_cell();
    assert!(matches!(small_cell, Cell::SmallText(_)));
    let round = Decimal128::from_cell(&small_cell).unwrap();
    assert!(round.exact_eq(&c2));

    let big_dec = Decimal128::parse("-123456789012345678901234567890.123456").unwrap();
    let big_cell = big_dec.to_cell();
    assert!(Decimal128::from_cell(&big_cell).unwrap().exact_eq(&big_dec));
}

#[test]
fn lin_0306_binary_payload_codecs_ordering_bounds_and_cell_roundtrip() {
    let raw = [0x00u8, 0x01, 0x7F, 0x80, 0xFE, 0xFF];
    let p = BinaryPayload::from_slice(&raw).unwrap();
    assert_eq!(p.len(), 6);
    assert_eq!(p.as_slice(), &raw);

    let hex = p.to_hex();
    assert_eq!(hex, "00017f80feff");
    assert_eq!(BinaryPayload::from_hex(&hex).unwrap(), p);
    assert_eq!(BinaryPayload::from_hex("0X00017F80FEFF").unwrap(), p);

    let b64 = p.to_base64();
    assert_eq!(b64, "AAF/gP7/");
    assert_eq!(BinaryPayload::from_base64(&b64).unwrap(), p);

    // Byte-slice comparisons
    let p_lo = BinaryPayload::from_slice(&[0x01, 0xFF]).unwrap();
    let p_hi = BinaryPayload::from_slice(&[0x02, 0x00]).unwrap();
    assert!(p_lo < p_hi);

    // Bounded size validation
    let err = BinaryPayload::from_bytes_bounded([0u8; 64], 32).unwrap_err();
    assert_eq!(err.code(), ErrorCode::ResourceLimit);
    assert!(BinaryPayload::from_hex("abc").is_err());
    assert!(BinaryPayload::from_base64("not!valid!b64").is_err());

    // Lossless ToCell / FromCell roundtrip (<= 12 bytes fits in SmallText!)
    let cell = p.to_cell();
    assert!(matches!(cell, Cell::SmallText(_)));
    assert_eq!(BinaryPayload::from_cell(&cell).unwrap(), p);

    let large: Vec<u8> = (0..=255u8).cycle().take(512).collect();
    let p_large = BinaryPayload::new(large.clone()).unwrap();
    let cell_large = p_large.to_cell();
    assert!(matches!(cell_large, Cell::Text(_)));
    assert_eq!(BinaryPayload::from_cell(&cell_large).unwrap().as_slice(), large.as_slice());

    // Untagged arbitrary text is rejected
    assert!(BinaryPayload::from_cell(&Cell::from_text("plain-string")).is_err());
}

#[test]
fn lin_0307_duration_val_iso_dialect_timestamp_math_and_cell_roundtrip() {
    let d_ms = DurationVal::parse("500ms").unwrap();
    assert_eq!(d_ms, DurationVal::new(0, 500_000_000));
    assert_eq!(d_ms.to_string(), "PT0.5S");
    assert_eq!(DurationVal::parse(&d_ms.to_string()).unwrap(), d_ms);

    let d_hm = DurationVal::parse("2h30m").unwrap();
    assert_eq!(d_hm, DurationVal::new(0, (2 * 3600 + 1800) * 1_000_000_000));
    assert_eq!(d_hm.to_string(), "PT2H30M");

    let d_days = DurationVal::parse("7d").unwrap();
    assert_eq!(d_days, DurationVal::from_days(7).unwrap());

    let d_iso = DurationVal::parse("P1Y2MT3H4M5.125S").unwrap();
    assert_eq!(d_iso.months, 14);
    assert_eq!(
        d_iso.nanos,
        (3 * 3600 + 4 * 60 + 5) * 1_000_000_000 + 125_000_000
    );
    assert_eq!(DurationVal::parse(&d_iso.to_string()).unwrap(), d_iso);

    let d_neg = DurationVal::parse("-250us").unwrap();
    assert_eq!(d_neg, DurationVal::new(0, -250_000));
    assert_eq!(DurationVal::parse(&d_neg.to_string()).unwrap(), d_neg);

    // Mixed sign (1 month minus 500ms) roundtrips losslessly
    let d_mixed = DurationVal::new(1, -500_000_000);
    let cell_mixed = d_mixed.to_cell();
    assert!(matches!(cell_mixed, Cell::SmallText(_)));
    assert_eq!(DurationVal::from_cell(&cell_mixed).unwrap(), d_mixed);

    // Calendar month arithmetic on Cell::Time across leap years:
    // 2024-01-31T00:00:00Z = 19753 days * 86_400_000 = 1_706_659_200_000 ms
    let jan_31_2024 = Cell::Time(1_706_659_200_000);
    let one_month = DurationVal::from_months(1);
    let feb_29_2024 = one_month.add_to_time_cell(&jan_31_2024).unwrap();
    // 2024 is a leap year -> 29 days later (2024-02-29)
    assert_eq!(
        feb_29_2024.as_time().unwrap(),
        1_706_659_200_000 + 29 * 86_400_000
    );

    // + 12 months from 2024-02-29 -> clamps to 2025-02-28 (365 days later)
    let feb_28_2025 = DurationVal::from_months(12)
        .add_to_time_cell(&feb_29_2024)
        .unwrap();
    assert_eq!(
        feb_28_2025.as_time().unwrap(),
        feb_29_2024.as_time().unwrap() + 365 * 86_400_000
    );
}

#[test]
fn lin_0308_uuid_val_v4_v7_ordering_and_zero_heap_smalltext_roundtrip() {
    let u4 = UuidVal::new_v4();
    assert_eq!(u4.version(), 4);
    assert_eq!(u4.timestamp_ms_v7(), None);
    let s4 = u4.to_string();
    assert_eq!(s4.len(), 36);
    assert_eq!(UuidVal::parse(&s4).unwrap(), u4);

    let ts = 1_732_831_393_123u64;
    let u7_a = UuidVal::new_v7(ts);
    let u7_b = UuidVal::new_v7(ts);
    let u7_c = UuidVal::new_v7(ts + 1);
    assert_eq!(u7_a.version(), 7);
    assert_eq!(u7_a.timestamp_ms_v7(), Some(ts));
    assert!(u7_a < u7_b);
    assert!(u7_b < u7_c);
    assert_eq!(
        u7_a.to_canonical_key().cmp(&u7_c.to_canonical_key()),
        u7_a.cmp(&u7_c)
    );

    // Zero-heap 22-byte InlineStr (`Cell::SmallText`) integration & order preservation
    let candidates = [UuidVal::NIL, u7_a, u7_b, u7_c, u4, UuidVal::MAX];
    for &u in &candidates {
        let cell = u.to_cell();
        assert!(
            matches!(cell, Cell::SmallText(_)),
            "expected Cell::SmallText for zero-heap UUID, got {cell:?}"
        );
        assert_eq!(UuidVal::from_cell(&cell).unwrap(), u);
        let hyph_cell = u.to_hyphenated_cell();
        assert!(matches!(hyph_cell, Cell::Text(_)));
        assert_eq!(UuidVal::from_cell(&hyph_cell).unwrap(), u);
    }
    for i in 0..candidates.len() {
        for j in 0..candidates.len() {
            assert_eq!(
                candidates[i].cmp(&candidates[j]),
                candidates[i]
                    .to_inline_compact()
                    .cmp(&candidates[j].to_inline_compact())
            );
        }
    }
}

#[test]
fn lin_0309_field_interner_boundary_budget_and_generational_eviction() {
    let interner = Arc::new(FieldInterner::with_budget(
        8,
        512,
        InternPolicy::InternUpToBudget,
    ));
    let db = Db::empty();
    let pinned_n = interner.pin_catalog(&db.catalog);
    assert!(pinned_n >= 10);

    // Declared schema fields are always pinned
    let r_title = interner.intern("title");
    assert!(r_title.is_pinned());
    let sym_title = r_title.symbol().unwrap();

    // Fill dynamic budget with 8 untrusted keys, then verify keys 9..50 stay un-interned!
    let mut first_dyn_sym = None;
    for i in 0..50 {
        let key = format!("ad_hoc_json_key_{i}");
        let res = interner.intern(&key);
        assert_eq!(res.as_str(), key);
        if i == 0 {
            assert!(matches!(res, InternResult::Interned(_, _)));
            first_dyn_sym = res.symbol();
        }
    }
    let stats = interner.stats();
    assert_eq!(stats.dynamic_entries, 8);
    assert!(stats.bypassed_untrusted >= 42);

    // Pinned schema fields STILL resolve as Pinned even when dynamic budget is 100% full!
    assert!(interner.intern("email").is_pinned());
    let (_, late_arc) = interner.pin_schema_field("new_schema_col");
    assert_eq!(late_arc.as_ref(), "new_schema_col");

    // Multi-threaded concurrent stress on interning boundary
    std::thread::scope(|s| {
        for t in 0..4 {
            let h = Arc::clone(&interner);
            s.spawn(move || {
                for j in 0..100 {
                    let _ = h.intern("title");
                    let _ = h.intern(&format!("untrusted_{t}_{j}"));
                }
            });
        }
    });
    assert!(interner.stats().dynamic_entries <= 12); // bounded across shard races

    // Generational eviction invalidates old dynamic symbols while preserving pinned symbols!
    let old_sym = first_dyn_sym.unwrap();
    assert!(interner.resolve(old_sym).is_some());
    let gen2 = interner.evict_dynamic();
    assert!(gen2 >= 2);
    assert_eq!(interner.stats().dynamic_entries, 0);
    assert_eq!(interner.resolve(old_sym), None);
    assert_eq!(
        interner.resolve(sym_title).as_deref(),
        Some("title")
    );

    // RejectOverBudget policy returns explicit ResourceLimit error
    let strict_interner = FieldInterner::with_budget(1, 64, InternPolicy::RejectOverBudget);
    assert!(strict_interner.try_intern("k1").is_ok());
    let err = strict_interner.try_intern("k2").unwrap_err();
    assert_eq!(err.code(), ErrorCode::ResourceLimit);
}

#[test]
fn lin_0311_field_id_and_typed_field_table_o1_lookup_and_generation_guard() {
    let mut db = Db::empty();
    db.run("col metrics { id: text!, host: text!, cpu: f64!, ok: bool! }")
        .unwrap();
    db.run(r#"insert metrics { id: "m1", host: "node-a", cpu: 0.75, ok: true }"#)
        .unwrap();

    let table = TypedFieldTable::from_catalog(&db.catalog);
    let schema_gen = db.catalog.hash_u64();

    let id_fid: FieldId = table.field_id("metrics", "id").unwrap();
    let cpu_fid: FieldId = table.field_id("metrics", "cpu").unwrap();
    let ok_fid: FieldId = table.field_id("metrics", "ok").unwrap();

    let cpu_desc = table.descriptor_checked(cpu_fid, schema_gen).unwrap();
    assert_eq!(cpu_desc.col_type, ColType::F64);
    assert_eq!(cpu_desc.collection_name.as_ref(), "metrics");

    let h = db.run(r#"metrics | id == "m1""#).unwrap();
    let row = &h.rows[0];
    assert_eq!(
        table
            .get_cell(row, cpu_fid, schema_gen)
            .unwrap()
            .and_then(Cell::as_f64),
        Some(0.75)
    );
    let projected = table
        .project_by_ids(row, &[id_fid, cpu_fid, ok_fid], schema_gen)
        .unwrap();
    assert_eq!(projected[0].and_then(Cell::text), Some("m1"));
    assert_eq!(projected[2].and_then(Cell::as_bool), Some(true));

    // Sparse projected row fallback
    let partial = db.run(r#"metrics | id == "m1" | { id, cpu }"#).unwrap();
    assert_eq!(
        table
            .get_cell(&partial.rows[0], cpu_fid, schema_gen)
            .unwrap()
            .and_then(Cell::as_f64),
        Some(0.75)
    );
    assert_eq!(
        table
            .get_cell(&partial.rows[0], ok_fid, schema_gen)
            .unwrap(),
        None
    );

    // Schema evolution bumps catalog hash and invalidates stale TypedFieldTable
    db.run("col extra_col { id: text }").unwrap();
    let stale_err = table
        .get_cell(row, cpu_fid, db.catalog.hash_u64())
        .unwrap_err();
    assert_eq!(stale_err.code(), ErrorCode::StalePrepared);
}

#[test]
fn lin_0312_row_version_meta_crc_and_optimistic_cas_version() {
    let mut table = RowVersionTable::new();
    let mut r1 = Row::new();
    r1.insert("id", Cell::from_text("acct-1"));
    r1.insert("balance", Decimal128::parse("100.00").unwrap().to_cell());

    // Insert-if-absent check (expected_version = 0)
    cas_version(table.get("accounts", "acct-1").as_ref(), 0).unwrap();
    let m1: RowVersionMeta = table.record_insert("accounts", "acct-1", 10, 1_700_000_000, &r1);
    assert_eq!(m1.row_version, 1);
    assert_eq!(m1.tx_id, 10);
    assert!(table.verify_row("accounts", "acct-1", &r1).unwrap());

    // Optimistic CAS update 1 -> 2 succeeds; stale version 1 now fails with CasMismatch!
    let mut r2 = r1.clone();
    r2.insert("balance", Decimal128::parse("250.50").unwrap().to_cell());
    let m2 = table
        .cas_update("accounts", "acct-1", 1, 11, 1_700_000_500, &r2)
        .unwrap();
    assert_eq!(m2.row_version, 2);
    assert_ne!(m1.payload_crc32, m2.payload_crc32);

    let conflict = table
        .cas_update("accounts", "acct-1", 1, 12, 1_700_000_900, &r2)
        .unwrap_err();
    assert_eq!(conflict.code(), ErrorCode::CasMismatch);

    // Payload corruption is caught by CRC32 verification
    let corrupt_err = table.verify_row("accounts", "acct-1", &r1).unwrap_err();
    assert_eq!(corrupt_err.code(), ErrorCode::CorruptData);
}

// ============================================================================
// 2. D11 — Named Constraints, NULL Distinctness, CHECK & Staged Validation
// ============================================================================

#[test]
fn lin_0421_0422_0423_named_constraints_null_distinctness_and_check() {
    let mut db = Db::empty();
    db.run(
        "col orgs { id: text, slug: text }\n\
         col members { id: text, org_id: text, email: text, badge: text, age: i64 }",
    )
    .unwrap();
    db.run(r#"insert orgs { id: "org1", slug: "core" }"#).unwrap();

    // 1. UNIQUE with NullDistinctness::Distinct (multiple NULL emails allowed, duplicate non-null rejected)
    db.add_constraint(NamedConstraint::unique(
        "uq_members_email_distinct",
        "members",
        vec!["email".into()],
        NullDistinctness::Distinct,
    ))
    .unwrap();

    // 2. UNIQUE with NullDistinctness::NotDistinct via DDL (at most one NULL badge allowed)
    db.run("constraint uq_members_badge_not_distinct on members unique [badge] nulls not distinct")
        .unwrap();

    // 3. CHECK constraint compiled via parse_pred
    db.add_constraint(
        NamedConstraint::check("chk_members_age", "members", "age >= 18 and age <= 130").unwrap(),
    )
    .unwrap();

    // 4. NOT NULL & FOREIGN KEY named constraints
    db.add_constraint(NamedConstraint::not_null(
        "nn_members_org",
        "members",
        "org_id",
    ))
    .unwrap();
    db.add_constraint(NamedConstraint::foreign_key(
        "fk_members_org",
        "members",
        "org_id",
        "orgs",
        "id",
    ))
    .unwrap();

    // First row: email omitted (NULL), badge omitted (NULL) -> allowed!
    db.run(r#"insert members { id: "m1", org_id: "org1", age: 25 }"#)
        .unwrap();

    // Second row: email omitted again (Distinct allows multiple NULLs!), distinct badge -> allowed!
    db.run(r#"insert members { id: "m2", org_id: "org1", badge: "gold", age: 30 }"#)
        .unwrap();

    // Third row: badge omitted again -> violates uq_members_badge_not_distinct!
    let err_nd = db
        .run(r#"insert members { id: "m3", org_id: "org1", email: "a@x.io", age: 22 }"#)
        .unwrap_err();
    assert_eq!(err_nd.code(), ErrorCode::UniqueViolation);
    assert_eq!(err_nd.constraint(), Some("uq_members_badge_not_distinct"));
    assert_eq!(err_nd.collection(), Some("members"));

    // Duplicate non-null email -> violates uq_members_email_distinct!
    db.run(r#"insert members { id: "m3", org_id: "org1", email: "a@x.io", badge: "silver", age: 22 }"#)
        .unwrap();
    let err_uq = db
        .run(r#"insert members { id: "m4", org_id: "org1", email: "a@x.io", badge: "bronze", age: 22 }"#)
        .unwrap_err();
    assert_eq!(err_uq.code(), ErrorCode::UniqueViolation);
    assert_eq!(err_uq.constraint(), Some("uq_members_email_distinct"));

    // CHECK violation on insert and on update
    let err_chk = db
        .run(r#"insert members { id: "m4", org_id: "org1", email: "b@x.io", badge: "b1", age: 12 }"#)
        .unwrap_err();
    assert_eq!(err_chk.constraint(), Some("chk_members_age"));
    assert_eq!(err_chk.code(), ErrorCode::CheckSchema);

    let err_upd_chk = db
        .run(r#"update members[id == "m3"] cas each { age: 200 }"#)
        .unwrap_err();
    assert_eq!(err_upd_chk.constraint(), Some("chk_members_age"));

    // NOT NULL violation
    let err_nn = db
        .run(r#"insert members { id: "m4", badge: "b2", age: 25 }"#)
        .unwrap_err();
    assert_eq!(err_nn.constraint(), Some("nn_members_org"));

    // FOREIGN KEY violation on insert & on parent delete
    let err_fk = db
        .run(r#"insert members { id: "m4", org_id: "missing_org", badge: "b3", age: 25 }"#)
        .unwrap_err();
    assert_eq!(err_fk.code(), ErrorCode::FkViolation);
    assert_eq!(err_fk.constraint(), Some("fk_members_org"));

    let err_del_parent = db.run(r#"delete orgs[id == "org1"] cas each"#).unwrap_err();
    assert_eq!(err_del_parent.code(), ErrorCode::FkViolation);
    assert_eq!(err_del_parent.constraint(), Some("fk_members_org"));
}

#[test]
fn lin_0429_constraint_validation_modes_immediate_deferred_and_novalidate() {
    let mut db = Db::empty();
    db.run(
        "col parents { id: text, name: text }\n\
         col children { id: text, parent_id: text, score: i64 }",
    )
    .unwrap();

    // Deferred FK and Deferred CHECK
    db.add_constraint(
        NamedConstraint::foreign_key(
            "fk_child_parent_def",
            "children",
            "parent_id",
            "parents",
            "id",
        )
        .with_mode(ConstraintValidationMode::Deferred),
    )
    .unwrap();
    db.add_constraint(
        NamedConstraint::check("chk_child_score_def", "children", "score >= 0")
            .unwrap()
            .with_mode(ConstraintValidationMode::Deferred),
    )
    .unwrap();

    // Transaction 1: insert child BEFORE parent, and temporarily negative score fixed before commit -> SUCCEEDS!
    {
        let mut tx = db.transaction().unwrap();
        tx.run(r#"insert children { id: "c1", parent_id: "p1", score: -10 }"#)
            .unwrap();
        tx.run(r#"insert parents { id: "p1", name: "Alpha" }"#)
            .unwrap();
        tx.run(r#"update children[id == "c1"] cas each { score: 95 }"#)
            .unwrap();
        tx.commit().unwrap();
    }
    assert_eq!(
        db.run("children | count").unwrap().rows[0]["hits"].as_i64(),
        Some(1)
    );

    // Transaction 2: leave deferred FK unresolved at commit -> commit fails & rolls back everything!
    {
        let mut tx = db.transaction().unwrap();
        tx.run(r#"insert children { id: "c2", parent_id: "never_created", score: 50 }"#)
            .unwrap();
        let err = tx.commit().unwrap_err();
        assert_eq!(err.code(), ErrorCode::FkViolation);
        assert_eq!(err.constraint(), Some("fk_child_parent_def"));
    }
    assert_eq!(
        db.run("children | count").unwrap().rows[0]["hits"].as_i64(),
        Some(1)
    );
}

#[test]
fn lin_0430_0432_staged_constraint_migration_and_progress_receipts() {
    let mut db = Db::empty();
    db.run("col invoices { id: text, amount: i64 }").unwrap();
    db.run(
        r#"insert invoices [
            { id: "inv1", amount: 100 },
            { id: "inv2", amount: -5 },
            { id: "inv3", amount: 250 },
            { id: "inv4", amount: 0 },
            { id: "inv5", amount: 400 }
        ]"#,
    )
    .unwrap();

    // Immediate constraint addition must fail because inv2 and inv4 violate `amount > 0`
    let imm_err = db
        .add_constraint(
            NamedConstraint::check("chk_positive_amount", "invoices", "amount > 0").unwrap(),
        )
        .unwrap_err();
    assert_eq!(imm_err.constraint(), Some("chk_positive_amount"));

    // Phase 1: Stage as AddNotValid (`Novalidate`, `validated == false`)
    let mut migration: StagedConstraintMigration = db
        .stage_constraint_not_valid(
            NamedConstraint::check("chk_positive_amount", "invoices", "amount > 0").unwrap(),
        )
        .unwrap();
    assert_eq!(migration.phase(), StagedConstraintPhase::AddedNotValid);
    assert!(!db.constraint("chk_positive_amount").unwrap().validated);

    // New invalid writes are ALREADY blocked immediately while historical rows remain!
    let new_bad = db
        .run(r#"insert invoices { id: "inv6", amount: -1 }"#)
        .unwrap_err();
    assert_eq!(new_bad.constraint(), Some("chk_positive_amount"));
    db.run(r#"insert invoices { id: "inv6", amount: 600 }"#)
        .unwrap();

    // Phase 2: Chunked validation (chunk_size = 2 over 6 rows -> 3 receipts)
    let r1 = migration.validate_chunk(&db, 2).unwrap();
    assert_eq!(r1.scanned_rows, 2);
    assert_eq!(r1.valid_rows, 1);
    assert_eq!(r1.violation_count, 1);
    assert!(!r1.completed);
    assert_eq!(r1.first_violations[0].row_id.as_deref(), Some("inv2"));

    let r2 = migration.validate_chunk(&db, 2).unwrap();
    assert_eq!(r2.scanned_rows, 4);
    assert_eq!(r2.valid_rows, 2);
    assert_eq!(r2.violation_count, 2);
    assert!(!r2.completed);

    let r3 = migration.validate_chunk(&db, 2).unwrap();
    assert_eq!(r3.scanned_rows, 6);
    assert_eq!(r3.valid_rows, 4);
    assert_eq!(r3.violation_count, 2);
    assert!(r3.completed);
    assert_eq!(
        migration.phase(),
        StagedConstraintPhase::FailedValidation { violations: 2 }
    );

    // Cannot promote to Validated while violations > 0
    assert!(
        migration
            .mark_validated(&mut db, ConstraintValidationMode::Immediate)
            .is_err()
    );

    // Backfill offending historical rows, re-scan in chunks, and promote (`MarkValidated`)!
    db.run(r#"update invoices[id == "inv2"] cas each { amount: 50 }"#)
        .unwrap();
    db.run(r#"update invoices[id == "inv4"] cas each { amount: 75 }"#)
        .unwrap();

    migration.reset_validation();
    let receipts = migration.validate_all_batched(&db, 4).unwrap();
    assert_eq!(receipts.len(), 2);
    assert!(!receipts[0].completed);
    assert!(receipts[1].completed);
    assert_eq!(receipts[1].violation_count, 0);
    assert_eq!(receipts[1].valid_rows, 6);

    let final_receipt = migration
        .mark_validated(&mut db, ConstraintValidationMode::Immediate)
        .unwrap();
    assert!(final_receipt.completed);
    assert_eq!(final_receipt.violation_count, 0);
    assert_eq!(migration.phase(), StagedConstraintPhase::Validated);
    let live_c = db.constraint("chk_positive_amount").unwrap();
    assert!(live_c.validated);
    assert_eq!(live_c.mode, ConstraintValidationMode::Immediate);
    let _ = CheckConstraint::compile("amount > 0").unwrap();
}

// ============================================================================
// 3. D12 — Named Parameter Binding & Multi-Statement Batch Separators
// ============================================================================

#[test]
fn lin_0458_named_parameter_binding_validation_and_injection_safety() {
    let mut db = Db::empty();
    db.run("col accounts { id: text!, owner: text!, tier: text?, balance: i64! }")
        .unwrap();

    // Prepare with `:param` and `$param` syntax
    let prep_ins = db
        .prepare_named("insert accounts { id: :id, owner: :owner, tier: $tier, balance: :bal }")
        .unwrap();
    assert_eq!(
        prep_ins.parameter_names(),
        &["id", "owner", "tier", "bal"]
    );

    // Missing parameter rejected cleanly
    let miss_err = prep_ins
        .bind(&[
            ("id", Value::String("a1".into())),
            ("owner", Value::String("Ada".into())),
            ("bal", Value::Int(500)),
        ])
        .unwrap_err();
    assert_eq!(miss_err.code(), ErrorCode::CheckSchema);
    assert!(miss_err.to_string().contains("missing named parameter `tier`"));

    // Unused parameter rejected cleanly
    let unused_err = prep_ins
        .bind(&[
            ("id", Value::String("a1".into())),
            ("owner", Value::String("Ada".into())),
            ("tier", Value::String("pro".into())),
            ("bal", Value::Int(500)),
            ("extra_unused", Value::Int(1)),
        ])
        .unwrap_err();
    assert_eq!(unused_err.code(), ErrorCode::CheckSchema);
    assert!(unused_err.to_string().contains("unused named parameter"));

    // Type mismatch (`balance` expects `i64`, given `String`) rejected cleanly
    let type_err = prep_ins
        .bind(&[
            ("id", Value::String("a1".into())),
            ("owner", Value::String("Ada".into())),
            ("tier", Value::String("pro".into())),
            ("bal", Value::String("not_an_int".into())),
        ])
        .unwrap_err();
    assert_eq!(type_err.code(), ErrorCode::CheckType);

    // Injection attempt via malicious string payload stays a literal AST Value::String!
    let injection_payload = r#"Ada"; delete accounts[id != ""] cas each; --"#;
    let done = prep_ins
        .execute(
            &mut db,
            &[
                ("id", Value::String("a1".into())),
                ("owner", Value::String(injection_payload.into())),
                ("tier", Value::Name("null".into())),
                ("bal", Value::Int(1000)),
            ],
        )
        .unwrap();
    assert_eq!(done.n, 1);

    db.execute_named(
        "insert accounts { id: :id, owner: :owner, tier: :tier, balance: :bal }",
        &[
            ("id", Value::String("a2".into())),
            ("owner", Value::String("Grace".into())),
            ("tier", Value::String("enterprise".into())),
            ("bal", Value::Int(2500)),
        ],
    )
    .unwrap();

    // Query with `:min_bal` and read-only snapshot execution
    let hits = db
        .query_named(
            "accounts | balance >= :min_bal | sort balance asc",
            &[("min_bal", Value::Int(900))],
        )
        .unwrap();
    assert_eq!(hits.rows.len(), 2);
    assert_eq!(
        cell_get::<String>(&hits.rows[0], "owner").unwrap(),
        injection_payload
    );

    let rdb = db.reader();
    let prep_q = db
        .prepare_named("accounts | owner == :target | { id, balance }")
        .unwrap();
    let snap_hits = prep_q
        .query_read(&rdb, &[("target", Value::String(injection_payload.into()))])
        .unwrap();
    assert_eq!(snap_hits.rows.len(), 1);
}

#[test]
fn lin_0459_batch_statement_separators_and_atomic_execution() {
    // Semicolons inside strings, escaped quotes, `--` comments, and `/regex/` literals are NOT split!
    let batch_src = r#"
        -- Leading comment with ; semicolons ; inside
        col logs { id: text!, msg: text!, tag: text? };
        insert logs { id: "l1", msg: "hello; world; \"quoted;semi\"", tag: "a;b" }; -- trailing ; comment
        insert logs { id: "l2", msg: "alpha;beta", tag: "c" };
        logs | msg ~ /hello; world/i | { id, msg };
    "#;
    let parsed = parse_statement_batch(batch_src).unwrap();
    assert_eq!(parsed.len(), 4);

    let mut db = Db::empty();
    let receipt = db.execute_batch(batch_src).unwrap();
    assert_eq!(receipt.statement_count, 4);
    assert_eq!(receipt.total_rows_affected, 2); // 2 inserts; DDL=0, final query is read-only
    assert_eq!(receipt.last_rows.len(), 1);
    assert_eq!(receipt.last_rows[0]["id"].text(), Some("l1"));
    assert!(receipt.committed_generation > receipt.base_generation);

    // Atomic all-or-nothing rollback when a later statement in the batch fails!
    let gen_before = db.r#gen();
    let failing_batch = r#"
        col temp_tbl { id: text! };
        insert logs { id: "l3", msg: "will be rolled back" };
        insert logs { id: "l1", msg: "duplicate id triggers rollback!" };
    "#;
    let err = db.execute_batch(failing_batch).unwrap_err();
    assert_eq!(err.code(), ErrorCode::UniqueViolation);
    assert_eq!(db.r#gen(), gen_before);
    assert!(
        db.catalog.collection("temp_tbl").is_none(),
        "DDL inside aborted batch must roll back"
    );
    assert_eq!(
        db.run("logs | count").unwrap().rows[0]["hits"].as_i64(),
        Some(2)
    );
}

// ============================================================================
// 4. D13 — Nullable Schema Fields, Union Scalar Types & Strict Schema Mode
// ============================================================================

#[test]
fn lin_0493_nullable_and_non_null_schema_fields_and_durable_reopen() {
    let dir = temp_dir("d13-nullability");
    {
        let mut db = Db::open(&dir).unwrap();
        // Plain `legacy_tag: text` stays nullable for backwards compatibility alongside `!` and `?`
        db.run("col profiles { id: text!, handle: text!, bio: text?, legacy_tag: text }")
            .unwrap();

        let col = db.catalog.collection("profiles").unwrap();
        assert_eq!(col.field("id").unwrap().nullability, FieldNullability::NonNull);
        assert_eq!(
            col.field("handle").unwrap().nullability,
            FieldNullability::NonNull
        );
        assert_eq!(
            col.field("bio").unwrap().nullability,
            FieldNullability::Nullable
        );
        assert_eq!(
            col.field("legacy_tag").unwrap().nullability,
            FieldNullability::Nullable
        );

        // Omitting `bio` and `legacy_tag` succeeds
        db.run(r#"insert profiles { id: "u1", handle: "ada" }"#)
            .unwrap();
        // Explicit `bio: null` succeeds
        db.run(r#"insert profiles { id: "u2", handle: "grace", bio: null }"#)
            .unwrap();

        // Missing `handle: text!` fails with CheckSchema
        let err_missing = db.run(r#"insert profiles { id: "u3", bio: "hi" }"#).unwrap_err();
        assert_eq!(err_missing.code(), ErrorCode::CheckSchema);
        assert_eq!(err_missing.field(), Some("handle"));

        // Explicit `handle: null` on insert & update fails with CheckSchema
        let err_null_ins = db
            .run(r#"insert profiles { id: "u3", handle: null }"#)
            .unwrap_err();
        assert_eq!(err_null_ins.code(), ErrorCode::CheckSchema);

        let err_null_upd = db
            .run(r#"update profiles[id == "u1"] cas each { handle: null }"#)
            .unwrap_err();
        assert_eq!(err_null_upd.code(), ErrorCode::CheckSchema);

        db.checkpoint().unwrap();
    }

    // Reopen from durable snapshot and verify FieldNullability survived!
    let mut reopened = Db::open(&dir).unwrap();
    let col = reopened.catalog.collection("profiles").unwrap();
    assert_eq!(
        col.field("handle").unwrap().nullability,
        FieldNullability::NonNull
    );
    assert!(reopened.run(r#"insert profiles { id: "u4" }"#).is_err());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn lin_0494_union_scalar_types_ddl_typechecker_and_row_validator() {
    let dir = temp_dir("d13-unions");
    {
        let mut db = Db::open(&dir).unwrap();
        db.run("col events { id: text!, payload: i64 | text | bool!, note: (i64 | f64)? }")
            .unwrap();

        let col = db.catalog.collection("events").unwrap();
        let payload_info = col.field("payload").unwrap();
        assert_eq!(payload_info.nullability, FieldNullability::NonNull);
        let u: &UnionType = payload_info.union.as_ref().unwrap();
        assert_eq!(
            u.as_slice(),
            &[ScalarKind::I64, ScalarKind::Text, ScalarKind::Bool]
        );

        // Insert each allowed union variant
        db.run(r#"insert events { id: "e1", payload: 42, note: 10 }"#)
            .unwrap();
        db.run(r#"insert events { id: "e2", payload: "clicked", note: 2.5 }"#)
            .unwrap();
        db.run(r#"insert events { id: "e3", payload: true }"#)
            .unwrap();

        // Disallowed float (`3.14`) and timestamp (`now`) on `i64 | text | bool` rejected with CheckType!
        let err_float = db
            .run(r#"insert events { id: "e4", payload: 3.14 }"#)
            .unwrap_err();
        assert_eq!(err_float.code(), ErrorCode::CheckType);

        let err_time = db
            .run(r#"insert events { id: "e5", payload: now }"#)
            .unwrap_err();
        assert_eq!(err_time.code(), ErrorCode::CheckType);

        // Query predicates type-checked against union members
        assert_eq!(
            db.run("events | payload == 42 | count").unwrap().rows[0]["hits"].as_i64(),
            Some(1)
        );
        assert_eq!(
            db.run(r#"events | payload == "clicked" | count"#)
                .unwrap()
                .rows[0]["hits"]
                .as_i64(),
            Some(1)
        );
        assert_eq!(
            db.run("events | payload == true | count").unwrap().rows[0]["hits"].as_i64(),
            Some(1)
        );
        let bad_pred = db.run("events | payload == 3.14 | count").unwrap_err();
        assert_eq!(bad_pred.code(), ErrorCode::CheckType);

        // Row validator also enforces UnionType on programmatic `Row`
        let mut bad_row = Row::new();
        bad_row.insert("id", Cell::from_text("e_prog"));
        bad_row.insert("payload", Cell::Float(9.99));
        let row_err = db.validate_row("events", &bad_row).unwrap_err();
        assert_eq!(row_err.code(), ErrorCode::CheckType);

        db.checkpoint().unwrap();
    }

    // Reopen durable DB and verify UnionType persisted cleanly!
    let mut reopened = Db::open(&dir).unwrap();
    assert!(
        reopened
            .run(r#"insert events { id: "e_bad", payload: 1.25 }"#)
            .is_err()
    );
    assert_eq!(
        reopened.run("events | count").unwrap().rows[0]["hits"].as_i64(),
        Some(3)
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn lin_0495_strict_and_permissive_schema_modes() {
    let mut db = Db::empty();
    assert_eq!(db.schema_mode(), SchemaMode::Permissive);

    // 1. Per-collection `col strict` vs normal permissive collection
    db.run("col flex { id: text, name: text }").unwrap();
    db.run("col strict locked { id: text!, qty: i64!, memo: text? }")
        .unwrap();

    // In Permissive mode on `flex`, dynamic extra fields in programmatic `Row` are allowed
    let mut dyn_row = Row::new();
    dyn_row.insert("id", Cell::from_text("f1"));
    dyn_row.insert("name", Cell::from_text("alpha"));
    dyn_row.insert("ad_hoc_extra", Cell::Int(99));
    db.validate_row("flex", &dyn_row).unwrap();
    db.insert_rows_checked("flex", vec![dyn_row.clone()]).unwrap();

    // On `col strict locked`, undeclared extra fields AND missing/Null NonNull fields are rejected!
    let mut extra_locked = Row::new();
    extra_locked.insert("id", Cell::from_text("k1"));
    extra_locked.insert("qty", Cell::Int(5));
    extra_locked.insert("undeclared", Cell::Bool(true));
    let err_extra = db
        .insert_rows_checked("locked", vec![extra_locked])
        .unwrap_err();
    assert_eq!(err_extra.code(), ErrorCode::CheckSchema);
    assert_eq!(err_extra.collection(), Some("locked"));
    assert_eq!(err_extra.field(), Some("undeclared"));

    let err_dsl_extra = db
        .run(r#"insert locked { id: "k1", qty: 5, bogus: 1 }"#)
        .unwrap_err();
    assert_eq!(err_dsl_extra.code(), ErrorCode::CheckSchema);

    let err_missing_nn = db.run(r#"insert locked { id: "k1" }"#).unwrap_err();
    assert_eq!(err_missing_nn.code(), ErrorCode::CheckSchema);
    assert_eq!(err_missing_nn.field(), Some("qty"));

    db.run(r#"insert locked { id: "k1", qty: 10 }"#).unwrap();

    // 2. Enabling database-wide `SchemaMode::Strict` rejects undeclared extra fields on `flex` too!
    db.set_schema_mode(SchemaMode::Strict);
    assert_eq!(db.schema_mode(), SchemaMode::Strict);
    let mut dyn_row2 = dyn_row;
    dyn_row2.insert("id", Cell::from_text("f2"));
    let strict_flex_err = db
        .insert_rows_checked("flex", vec![dyn_row2.clone()])
        .unwrap_err();
    assert_eq!(strict_flex_err.code(), ErrorCode::CheckSchema);
    assert_eq!(strict_flex_err.field(), Some("ad_hoc_extra"));

    // Switching back to Permissive restores dynamic row acceptance on `flex` while `locked` stays Strict
    db.set_schema_mode(SchemaMode::Permissive);
    db.insert_rows_checked("flex", vec![dyn_row2]).unwrap();
    assert!(
        db.run(r#"insert locked { id: "k2", memo: "missing qty" }"#)
            .is_err()
    );
}
