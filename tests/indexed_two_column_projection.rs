use lin::Db;

#[test]
fn projection_keeps_every_selected_value_in_order_across_worker_boundaries() {
    let mut db = Db::empty();
    for start in (0..70_000).step_by(500) {
        let docs: Vec<_> = (start..start + 500).map(|i| {
            let wing = if i % 2 == 0 { "even" } else { "odd" };
            format!(r#"{{ uri: "raw://threshold/{i}", title: "Document {i}", wing: "{wing}", layer: "raw" }}"#)
        }).collect();
        db.run(&format!("insert docs [{}]", docs.join(",")))
            .unwrap();
    }
    db.run("index docs [wing]").unwrap();
    for limit in [4095, 4096, 4097, 35000] {
        for skip in [0, 3] {
            let q =
                format!(r#"docs | wing == "even" | {{ title, uri }} | skip {skip} | take {limit}"#);
            let batch = db.run_batch(&q).unwrap();
            assert_eq!(batch.n(), limit.min(35000 - skip));
            for i in 0..batch.n() {
                let source = 2 * (i + skip);
                // Short titles inserted in docs are Arc-backed Text. Its serde
                // tag must also survive parallel projection and chunk merging.
                assert!(matches!(batch.cols[0].get(i), lin::Cell::Text(_)));
                assert_eq!(
                    batch.cols[0].get(i).text(),
                    Some(format!("Document {source}").as_str())
                );
                assert_eq!(
                    batch.cols[1].get(i).text(),
                    Some(format!("raw://threshold/{source}").as_str())
                );
            }
        }
    }
}

#[test]
fn two_columns_preserve_schema_and_missing_values_at_limits() {
    let mut db = Db::empty();
    for i in 0..120 {
        let body = match i % 3 {
            0 => "",
            1 => ", body: \"\"",
            _ => ", body: \"present\"",
        };
        let wing = if i % 2 == 0 { "even" } else { "odd" };
        db.run(&format!(
            r#"insert docs [{{uri:"doc/{i}", title:"row{i}", wing:"{wing}", layer:"raw"{body}}}]"#
        ))
        .unwrap();
    }
    db.run("index docs [wing]").unwrap();
    for wing in ["even", "absent"] {
        for skip in [0usize, 1, 59, 60, 61, 200] {
            for (take, limit) in [
                ("", 50),
                (" | take 0", 0),
                (" | take 1", 1),
                (" | take all", usize::MAX),
            ] {
                let q = format!(r#"docs | wing == "{wing}" | {{ uri, body }} | skip {skip}{take}"#);
                let rows = db.run(&q).unwrap().rows.clone();
                let batch = db.run_batch(&q).unwrap();
                assert_eq!(batch.names.as_ref(), &["uri", "body"]);
                assert_eq!(
                    batch.n(),
                    if wing == "even" {
                        60usize.saturating_sub(skip).min(limit)
                    } else {
                        0
                    }
                );
                assert_eq!(rows.len(), batch.n());
                for (i, row) in rows.iter().enumerate() {
                    for (name, col) in batch.names.iter().zip(&batch.cols) {
                        assert_eq!(
                            &col.get(i),
                            row.get(name.as_str()).unwrap_or(&lin::Cell::Null)
                        );
                    }
                }
            }
        }
    }
}
