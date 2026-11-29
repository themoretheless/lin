use lin::{Cell, Db, RecordBatch};

#[test]
fn insert_preserves_rows_at_prefix_boundary() {
    for n in [255, 256, 257, 999, 1000, 1023, 1024, 1025, 10001] {
        let mut db = Db::empty();
        let names = vec!["id".into(), "uri".into(), "title".into(), "body".into()];
        let mut batch = RecordBatch::with_capacity(names, n);
        for i in 0..n {
            batch.push_cells(["id", "uri", "title", "body"].map(|k| Cell::from_text(format!("{k}-{i}"))));
        }
        db.insert_batch("docs", &batch).unwrap();
        let rows = db.store.collection("docs");
        assert_eq!(rows.len(), n);
        for (i, row) in rows.iter().enumerate() {
            for k in ["id", "uri", "title", "body"] {
                assert_eq!(row.get(k).and_then(Cell::text), Some(format!("{k}-{i}").as_str()));
            }
        }
    }
}
