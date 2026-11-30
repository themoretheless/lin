//! `LINB\x01` wire decode rejects batches whose declared `row_count` is implausible:
//! a `Column::Nulls` consumes zero payload bytes, so without an absolute cap a ~30-byte
//! frame claiming billions of rows would make the receiver materialize them downstream
//! (`Db::insert_batch`). Moderate all-null batches and dense batches must still decode.

use std::sync::Arc;

use lin::batch::MAX_WIRE_BATCH_ROWS;
use lin::crc::hardware_crc32c;
use lin::{Column, RecordBatch};

/// Hand-craft a well-formed `LINB\x01` frame (valid magic + LCRC trailer) holding a single
/// all-null column named `a` with a caller-chosen declared row count.
fn craft_nulls_frame(row_count: u64) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"LINB\x01");
    out.extend_from_slice(&1u32.to_le_bytes()); // column count
    out.extend_from_slice(&row_count.to_le_bytes()); // declared row count
    out.extend_from_slice(&1u32.to_le_bytes()); // name length
    out.extend_from_slice(b"a");
    out.push(0); // Nulls column tag: consumes no payload bytes
    let crc = hardware_crc32c(&out);
    out.extend_from_slice(b"LCRC");
    out.extend_from_slice(&crc.to_le_bytes());
    out
}

#[test]
fn wire_batch_with_implausible_row_count_is_rejected() {
    // The pre-production audit case: ~30-byte frame, row_count = u32::MAX. Decoding must
    // fail fast instead of letting `Db::insert_batch` materialize tens of GB of nulls.
    let frame = craft_nulls_frame(u32::MAX as u64);
    assert_eq!(frame.len(), 31);
    let err = RecordBatch::from_wire_bytes(&frame).unwrap_err();
    assert!(
        err.to_string().contains("exceeds max"),
        "expected row-count cap error, got {err}"
    );

    // One past the cap is rejected; the cap itself still decodes (cheap: Nulls holds no data).
    let over = craft_nulls_frame(MAX_WIRE_BATCH_ROWS as u64 + 1);
    assert!(RecordBatch::from_wire_bytes(&over).is_err());
    let at_cap = craft_nulls_frame(MAX_WIRE_BATCH_ROWS as u64);
    let batch = RecordBatch::from_wire_bytes(&at_cap).unwrap();
    assert_eq!(batch.n(), MAX_WIRE_BATCH_ROWS);
}

#[test]
fn moderate_nulls_batch_roundtrips() {
    let batch = RecordBatch {
        names: Arc::from(vec!["a".to_string()]),
        cols: vec![Column::Nulls {
            n: 100_000,
            cap: 100_000,
        }],
    };
    let wire = batch.to_wire_bytes();
    let back = RecordBatch::from_wire_bytes(&wire).unwrap();
    assert_eq!(back.n(), 100_000);
    assert!(back.cols[0].is_null(99_999));
}

#[test]
fn dense_batch_roundtrip_unaffected_by_cap() {
    let batch = RecordBatch {
        names: Arc::from(vec!["k".to_string(), "s".to_string()]),
        cols: vec![
            Column::from((0..10_000).map(lin::Cell::Int).collect::<Vec<_>>()),
            Column::from_strs((0..10_000).map(|i| (i % 3 == 0).then_some("x"))),
        ],
    };
    let wire = batch.to_wire_bytes();
    let back = RecordBatch::from_wire_bytes(&wire).unwrap();
    assert_eq!(back, batch);
}
