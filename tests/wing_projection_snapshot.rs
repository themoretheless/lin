use lin::Db;

#[test]
fn indexed_wing_columns_keep_their_tags_and_follow_writes() {
    let mut db = Db::empty();
    for start in (0..66_000).step_by(500) {
        let docs = (start..start + 500).map(|i| {
            let wing = if i % 2 == 0 { "even" } else { "odd" };
            let title = match i % 3 {
                0 => "",
                1 => ", title:\"\"",
                _ => ", title:\"é\"",
            };
            format!(r#"{{id:"d{i}", uri:"raw://{i}", wing:"{wing}", layer:"raw"{title}}}"#)
        }).collect::<Vec<_>>();
        db.run(&format!("insert docs [{}]", docs.join(","))).unwrap();
    }
    db.run("index docs [wing]").unwrap();
    let query = db.prepare(r#"docs | wing == "even" | {id, title} | take all"#).unwrap();
    let old = query.run_batch(&mut db).unwrap();
    assert_eq!(old.n(), 33_000);
    let original = serde_json::to_value(old.cols[1].get(1)).unwrap();
    assert_eq!(original, serde_json::json!({"t":"Text","v":"é"}));

    let odd = db.prepare(r#"docs | wing == "odd" | {id, title} | take all"#).unwrap();
    let mut odd_result = odd.run_batch(&mut db).unwrap();
    assert_eq!(odd_result.n(), 33_000);
    assert_eq!(odd_result.cols[0].text_at(0), Some("d1"));
    odd_result.truncate(1);
    assert_eq!(odd.run_batch(&mut db).unwrap().n(), 33_000);
    let repeated = query.run_batch(&mut db).unwrap();
    assert_eq!(repeated.cols[0].text_at(0), Some("d0"));
    assert_eq!(serde_json::to_value(repeated.cols[1].get(1)).unwrap(), original);

    db.run(r#"update docs[id == "d2"] cas each { title:"new" }"#).unwrap();
    assert_eq!(query.run_batch(&mut db).unwrap().cols[1].get(1).text(), Some("new"));
    assert_eq!(serde_json::to_value(old.cols[1].get(1)).unwrap(), original);
    {
        let mut tx = db.transaction().unwrap();
        tx.run(r#"update docs[id == "d2"] cas each { wing:"odd" }"#).unwrap();
        tx.rollback().unwrap();
    }
    assert_eq!(query.run_batch(&mut db).unwrap().n(), 33_000);
    db.run(r#"delete docs[id == "d2"] cas each"#).unwrap();
    let after = query.run_batch(&mut db).unwrap();
    assert_eq!(after.n(), 32_999);
    assert!((0..after.n()).all(|i| after.cols[0].text_at(i) != Some("d2")));
    assert_eq!(serde_json::to_value(old.cols[1].get(1)).unwrap(), original);
}
