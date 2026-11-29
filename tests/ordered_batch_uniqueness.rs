use lin::{Cell, Db, RecordBatch};

#[test]
fn late_duplicate_rolls_back_an_ordered_prefix() {
    for duplicate in ["id", "uri"] {
        let mut db = Db::empty();
        let mut batch = RecordBatch::with_capacity(vec!["id".into(), "uri".into()], 1000);
        for i in 0..1000 {
            let id = if duplicate == "id" && i == 999 { 5 } else { i };
            let uri = if duplicate == "uri" && i == 999 { 5 } else { i };
            batch.push_cells([Cell::from_text(format!("id-{id}")), Cell::from_text(format!("doc://{uri}"))]);
        }
        let error = db.insert_batch("docs", &batch).unwrap_err();
        assert!(error.to_string().contains(&format!("duplicate {duplicate}")), "{error}");
        assert!(db.store.collection("docs").is_empty());
    }
}
