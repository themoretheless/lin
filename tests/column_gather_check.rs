use lin::Db;

#[test]
fn projection_keeps_every_selected_value_in_order_across_worker_boundaries() {
    let mut db = Db::empty();
    for start in (0..70_000).step_by(500) {
        let docs: Vec<_> = (start..start + 500).map(|i| {
            let wing = if i % 2 == 0 { "even" } else { "odd" };
            format!(r#"{{ uri: "raw://threshold/{i}", title: "Document {i}", wing: "{wing}", layer: "raw" }}"#)
        }).collect();
        db.run(&format!("insert docs [{}]", docs.join(","))).unwrap();
    }
    db.run("index docs [wing]").unwrap();
    for limit in [4095, 4096, 4097, 35000] {
        for skip in [0, 3] {
            let q = format!(r#"docs | wing == "even" | {{ title, uri, wing }} | skip {skip} | take {limit}"#);
            let batch = db.run_batch(&q).unwrap();
            assert_eq!(batch.n(), limit.min(35000 - skip));
            for i in 0..batch.n() {
                let source = 2 * (i + skip);
                assert_eq!(batch.cols[0].get(i).text(), Some(format!("Document {source}").as_str()));
                assert_eq!(batch.cols[1].get(i).text(), Some(format!("raw://threshold/{source}").as_str()));
                assert_eq!(batch.cols[2].get(i).text(), Some("even"));
            }
        }
    }
}
