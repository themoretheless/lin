#![cfg(all(feature = "derive", feature = "async"))]

use futures_util::StreamExt;
use lin::query::pred;
use lin::{AsyncDb, Cell, Db, DurUnit, Duration, LinRow, MatchPath, Queryable, RowExt, Value};

#[derive(Debug, LinRow)]
#[lin(collection = "docs")]
struct DocTitle {
    id: String,
    title: String,
}

#[derive(Debug, LinRow)]
struct Stamp {
    hash: String,
    ts: i64,
}

#[derive(Debug, LinRow)]
#[lin(collection = "docs")]
struct DocStamp {
    id: String,
    title: String,
    #[lin(owned)]
    stamp: Stamp,
}

#[derive(Debug, LinRow)]
struct OrderLine {
    id: String,
    total: f64,
    #[lin(rename = "users.email")]
    email: String,
}

#[test]
fn fluent_filter_select_take() {
    let mut db = Db::fixture();
    let rows = db
        .from("docs")
        .filter(pred::eq("wing", "rag"))
        .select(["id", "title"])
        .take(5)
        .to_vec()
        .unwrap();
    assert!(!rows.is_empty());
    assert!(rows.len() <= 5);
    assert!(rows[0].contains_key("id"));
    assert!(rows[0].contains_key("title"));
    assert!(!rows[0].contains_key("body"));
}

#[test]
fn run_stmt_matches_string() {
    let mut db = Db::fixture();
    let via_str = db
        .run(r#"docs | wing == "rag" | { id, title } | take 3"#)
        .unwrap();
    let q = Queryable::from("docs")
        .filter(pred::eq("wing", "rag"))
        .select(["id", "title"])
        .take(3);
    let via_stmt = db.run_stmt(q.stmt()).unwrap();
    assert_eq!(via_str.done.n, via_stmt.done.n);
    assert_eq!(via_str.rows.len(), via_stmt.rows.len());
}

#[test]
fn typed_from_row() {
    let mut db = Db::fixture();
    let docs: Vec<DocTitle> = db
        .from("docs")
        .filter(pred::eq("wing", "rag"))
        .select_row::<DocTitle>()
        .take(10)
        .to_vec_typed()
        .unwrap();
    assert!(!docs.is_empty());
    assert!(!docs[0].id.is_empty());
    assert!(!docs[0].title.is_empty());
}

#[test]
fn from_typed_uses_collection() {
    let mut db = Db::fixture();
    let docs: Vec<DocTitle> = db
        .from_typed::<DocTitle>()
        .unwrap()
        .take(3)
        .to_vec_typed()
        .unwrap();
    assert!(!docs.is_empty());
}

#[test]
fn pred_and_with_ago() {
    let mut db = Db::fixture();
    let rows = db
        .from("docs")
        .filter(pred::eq("wing", "rag").and(pred::gt(
            "ts",
            Value::NowMinus(Duration {
                n: 3650,
                unit: DurUnit::Day,
            }),
        )))
        .select(["id", "title"])
        .take(5)
        .to_vec()
        .unwrap();
    assert!(!rows.is_empty());
}

#[test]
fn cell_match_via_row_ext() {
    let mut db = Db::fixture();
    let rows = db
        .from("docs")
        .filter(pred::eq("wing", "rag"))
        .select(["id", "title"])
        .take(1)
        .to_vec()
        .unwrap();
    let row = &rows[0];
    match row.cell("title") {
        Cell::Text(s) => assert!(!s.is_empty()),
        other => panic!("expected Text, got {other:?}"),
    }
    assert!(matches!(row.cell("missing_col"), Cell::Null));
    assert!(row.cell("missing_col").is_null());
}

#[test]
fn first_not_implicit_take() {
    let mut db = Db::fixture();
    let row = db.from("docs").select(["id"]).first().unwrap();
    assert!(row.contains_key("id"));

    let missing = db
        .from("docs")
        .filter(pred::eq("id", "__no_such_doc__"))
        .first_or()
        .unwrap();
    assert!(missing.is_none());

    let err = db
        .from("docs")
        .filter(pred::eq("id", "__no_such_doc__"))
        .first()
        .unwrap_err();
    assert!(err.to_string().contains("no rows"));

    let extra = db.from("docs").select(["id"]).single().unwrap_err();
    assert!(extra.to_string().contains("expected one row"));
}

#[test]
fn scalar_and_execute() {
    let mut db = Db::fixture();
    let hits: i64 = db.from("docs").count().scalar_as().unwrap();
    assert!(hits > 0);
    assert_eq!(db.scalar("docs | count").unwrap(), Cell::Int(hits));

    let done = db
        .execute(r#"insert docs { uri: "raw://n/ado", title: "ado", layer: "raw", body: "x" }"#)
        .unwrap();
    assert_eq!(done.n, 1);
    assert!(done.r#gen >= 1);
}

#[test]
fn typed_cursor_join_and_first_or() {
    let mut db = Db::fixture();
    let doc: DocTitle = db.from_typed::<DocTitle>().unwrap().first_typed().unwrap();
    assert!(!doc.id.is_empty());

    let none = db
        .from_typed::<DocTitle>()
        .unwrap()
        .filter(|d| d.id.eq("__no_such_doc__"))
        .first_or_typed::<DocTitle>()
        .unwrap();
    assert!(none.is_none());

    let mut cur = db
        .from_typed::<DocTitle>()
        .unwrap()
        .take(3)
        .cursor()
        .unwrap();
    let row = cur.next_typed::<DocTitle>().unwrap().unwrap();
    assert!(!row.title.is_empty() || !row.id.is_empty());

    let lines: Vec<OrderLine> = db
        .from("orders")
        .join("users", "user_id")
        .select_row::<OrderLine>()
        .take(5)
        .to_vec_typed()
        .unwrap();
    assert!(!lines.is_empty());
    assert!(lines[0].email.contains('@'));
    assert!(!lines[0].id.is_empty());
    assert!(lines[0].total > 0.0);
}

#[test]
fn filter_by_closure_is_pred() {
    let mut db = Db::fixture();
    let via_pred = db
        .from_typed::<DocTitle>()
        .unwrap()
        .filter(|d| d.title.has("WAL"))
        .take(5)
        .to_vec_typed::<DocTitle>()
        .unwrap();
    let via_fn = db
        .from_typed::<DocTitle>()
        .unwrap()
        .filter_by::<DocTitle>(|d| d.title.has("WAL"))
        .take(5)
        .to_vec_typed::<DocTitle>()
        .unwrap();
    assert_eq!(via_pred.len(), via_fn.len());

    let owned = db
        .from("docs")
        .select(["id", "title", "hash", "ts"])
        .take(3)
        .to_vec_typed::<DocStamp>()
        .unwrap();
    assert!(!owned.is_empty());
}

#[test]
fn filter_dialect_gt() {
    let mut db = Db::fixture();
    let via_pred = db
        .from("orders")
        .filter(pred::gt("total", 100.0))
        .take_all()
        .to_vec()
        .unwrap();
    let via_src = db
        .from("orders")
        .filter("total > 100")
        .take_all()
        .to_vec()
        .unwrap();
    let via_macro = db
        .from("orders")
        .filter(lin::p!(total > 100.0))
        .take_all()
        .to_vec()
        .unwrap();
    assert_eq!(via_pred.len(), via_src.len());
    assert_eq!(via_pred.len(), via_macro.len());
}

#[test]
fn filter_typed_lambda() {
    let mut db = Db::fixture();
    let via_fn = db
        .from_typed::<DocTitle>()
        .unwrap()
        .filter(|d| d.title.has("WAL"))
        .take(5)
        .to_vec_typed::<DocTitle>()
        .unwrap();
    let via_src = db
        .from("docs")
        .select_row::<DocTitle>()
        .filter("title has \"WAL\"")
        .take(5)
        .to_vec_typed::<DocTitle>()
        .unwrap();
    assert_eq!(via_src.len(), via_fn.len());
}

#[test]
fn skip_offset_paging() {
    let mut db = Db::fixture();
    let all = db
        .from("docs")
        .filter(pred::eq("wing", "rag"))
        .select(["id", "title"])
        .take(10)
        .to_vec()
        .unwrap();
    assert!(all.len() >= 2);

    let page = db
        .from("docs")
        .filter(pred::eq("wing", "rag"))
        .select(["id", "title"])
        .skip(1)
        .take(1)
        .to_vec()
        .unwrap();
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].get("id"), all[1].get("id"));

    let via_offset = db
        .run(r#"docs | wing == "rag" | { id, title } | offset 1 | take 1"#)
        .unwrap();
    assert_eq!(via_offset.rows.len(), 1);
    assert_eq!(via_offset.rows[0].get("id"), page[0].get("id"));
}

#[test]
fn lazy_cursor_matches_to_vec() {
    let mut db = Db::fixture();
    let q = Queryable::from("docs")
        .filter(pred::eq("wing", "rag"))
        .select(["id", "title"])
        .take(5);
    let via_vec = q.to_vec(&mut db).unwrap();
    let cur = q.cursor(&db).unwrap();
    assert!(cur.is_lazy());
    let via_cur: Vec<_> = cur.map(|r| r.unwrap()).collect();
    assert_eq!(via_cur, via_vec);

    let mut projected = q.cursor(&db).unwrap();
    let via_projected: Vec<_> = std::iter::from_fn(|| projected.next_projected())
        .map(|row| row.unwrap())
        .collect();
    assert_eq!(via_projected[0].fields(), ["id", "title"]);
    assert!(via_projected[0].get("id").is_some());
    assert_eq!(
        via_projected
            .into_iter()
            .map(lin::ProjectedRow::into_row)
            .collect::<Vec<_>>(),
        via_vec
    );
}

#[test]
fn explain_and_after_keyset() {
    let mut db = Db::fixture();
    let q = Queryable::from("docs")
        .filter(pred::eq("wing", "rag"))
        .select(["id", "title"])
        .skip(1)
        .take(2);
    let plan = q.explain(&mut db).unwrap();
    assert!(
        plan.contains("Take") || plan.contains("Skip") || plan.contains("Filter"),
        "{plan}"
    );

    // Keyset on numeric field (text/id columns disallow `>` in check).
    let page1 = db
        .from("orders")
        .select(["id", "total"])
        .sort("total", false)
        .take(1)
        .to_vec()
        .unwrap();
    assert_eq!(page1.len(), 1);
    let total = page1[0].get("total").and_then(|c| c.as_f64()).unwrap();
    let page2 = db
        .from("orders")
        .after("total", total)
        .select(["id", "total"])
        .sort("total", false)
        .take(1)
        .to_vec()
        .unwrap();
    assert_eq!(page2.len(), 1);
    let total2 = page2[0].get("total").and_then(|c| c.as_f64()).unwrap();
    assert!(total2 > total);
}

#[test]
fn lazy_join_cursor() {
    let mut db = Db::fixture();
    let q = Queryable::from("orders")
        .filter(pred::gt("total", 100))
        .join("users", "user_id")
        .select(["id", "users.email", "total"])
        .take(10);
    let via_vec = q.to_vec(&mut db).unwrap();
    assert_eq!(via_vec.len(), 1);
    let cur = q.cursor(&db).unwrap();
    assert!(cur.is_lazy(), "FK join should be lazy");
    let via_cur: Vec<_> = cur.map(|r| r.unwrap()).collect();
    assert_eq!(via_cur, via_vec);

    let mut projected = q.cursor(&db).unwrap();
    let via_projected: Vec<_> = std::iter::from_fn(|| projected.next_projected())
        .map(|row| row.unwrap().into_row())
        .collect();
    assert_eq!(via_projected, via_vec);
}

#[test]
fn join_run_batch_matches_rows() {
    let mut db = Db::fixture();
    let src =
        r#"orders | total > 100 | join users on user_id | { id, users.email, total } | take all"#;
    let rows = db.run(src).unwrap();
    let batch = db.run_batch(src).unwrap();
    assert_eq!(batch.n(), rows.done.n);
    assert_eq!(batch.to_rows(), rows.rows);
}

#[test]
fn filter_project_run_batch_matches_rows() {
    let mut db = Db::fixture();
    let src = r#"docs | wing == "rag" | { id, title, wing } | take 10"#;
    let rows = db.run(src).unwrap();
    let batch = db.run_batch(src).unwrap();
    assert_eq!(batch.n(), rows.done.n);
    assert_eq!(batch.to_rows(), rows.rows);
    assert!(batch.n() > 0);
    assert_eq!(
        batch.names.as_ref(),
        &["id".to_string(), "title".to_string(), "wing".to_string()][..]
    );
}

#[test]
fn fluent_hop_and_match() {
    let mut db = Db::fixture();
    let ins = db
        .run(
            r#"insert docs { uri: "raw://n/fluent-hop", title: "fluent hop", layer: "raw" } with edge wikilink -> page "wiki://rag-overview""#,
        )
        .unwrap();
    let id = ins.rows[0].get("id").and_then(|c| c.text()).unwrap();

    let via_str = db
        .run(&format!(
            r#"docs | id == "{id}" | hop wikilink | {{ id, title }}"#
        ))
        .unwrap();
    let via_fluent = Queryable::from("docs")
        .filter(pred::eq("id", id))
        .hop("wikilink")
        .select(["id", "title"])
        .to_vec(&mut db)
        .unwrap();
    assert_eq!(via_fluent.len(), via_str.rows.len());

    let via_match_str = db
        .run(&format!(
            r#"docs | id == "{id}" | match -wikilink-> b | {{ id, b.title }}"#
        ))
        .unwrap();
    let via_match = Queryable::from("docs")
        .filter(pred::eq("id", id))
        .match_path(MatchPath::fwd("wikilink", "b"))
        .select(["id", "b.title"])
        .to_vec(&mut db)
        .unwrap();
    assert_eq!(via_match.len(), via_match_str.rows.len());

    let cur = Queryable::from("docs")
        .filter(pred::eq("id", id))
        .hop("wikilink")
        .select(["id", "title"])
        .cursor(&db)
        .unwrap();
    assert!(cur.is_lazy(), "hop depth=1 should be lazy");
    let via_cur: Vec<_> = cur.filter_map(Result::ok).collect();
    assert_eq!(via_cur.len(), via_fluent.len());
}

#[test]
fn lazy_search_lex_cursor() {
    let mut db = Db::fixture();
    let via_vec = Queryable::from("docs")
        .search_lex("wal")
        .take(5)
        .to_vec(&mut db)
        .unwrap();
    let cur = Queryable::from("docs")
        .search_lex("wal")
        .take(5)
        .cursor(&db)
        .unwrap();
    assert!(cur.is_lazy(), "search lex|take should be lazy");
    let via_cur: Vec<_> = cur.filter_map(Result::ok).collect();
    assert_eq!(via_cur.len(), via_vec.len());
}

#[test]
fn lazy_search_vec_cursor() {
    let mut db = Db::fixture();
    let via_vec = Queryable::from("docs")
        .search_vec("wal shipping")
        .take(5)
        .to_vec(&mut db)
        .unwrap();
    let mut cur = Queryable::from("docs")
        .search_vec("wal shipping")
        .take(5)
        .cursor(&db)
        .unwrap();
    assert!(cur.is_lazy(), "search vec|take should be lazy");
    let via_cur: Vec<_> = cur.by_ref().filter_map(Result::ok).collect();
    assert_eq!(via_cur.len(), via_vec.len());

    // Test next_projected on lazy vector cursor
    let mut cur_proj = Queryable::from("docs")
        .search_vec("wal shipping")
        .select(["id", "title"])
        .take(3)
        .cursor(&db)
        .unwrap();
    assert!(
        cur_proj.is_lazy(),
        "search vec with projection should be lazy"
    );
    let p1 = cur_proj.next_projected().unwrap().unwrap();
    assert_eq!(p1.fields(), &["id", "title"]);
    assert!(p1.get("title").is_some());
}

#[test]
fn fluent_search_vec() {
    let mut db = Db::fixture();
    let via_dsl = db
        .run(r#"docs | search vec "wal shipping" | take 5"#)
        .unwrap();
    let via_fluent = Queryable::from("docs")
        .search_vec("wal shipping")
        .take(5)
        .to_vec(&mut db)
        .unwrap();
    assert_eq!(via_fluent.len(), via_dsl.rows.len());
    assert!(!via_fluent.is_empty());
}

#[tokio::test]
async fn async_offload_to_vec() {
    let db = AsyncDb::new(Db::fixture());
    let q = Queryable::from("docs")
        .filter(pred::eq("wing", "rag"))
        .select(["id", "title"])
        .take(5);
    let rows = q.clone().to_vec_async(&db).await.unwrap();
    assert!(!rows.is_empty());
    assert!(rows.len() <= 5);

    let typed: Vec<DocTitle> = Queryable::from("docs")
        .filter(pred::eq("wing", "rag"))
        .select_row::<DocTitle>()
        .take(5)
        .to_vec_typed_async(&db)
        .await
        .unwrap();
    assert_eq!(typed.len(), rows.len());
}

#[tokio::test]
async fn async_stream_matches_to_vec() {
    let db = AsyncDb::new(Db::fixture());
    let q = Queryable::from("docs")
        .filter(pred::eq("wing", "rag"))
        .select(["id", "title"])
        .take(5);
    let via_vec = q.clone().to_vec_async(&db).await.unwrap();
    let mut stream = q.to_stream_async(&db).await;
    let mut via_stream = Vec::new();
    while let Some(item) = stream.next().await {
        via_stream.push(item.unwrap());
    }
    assert_eq!(via_stream.len(), via_vec.len());
    assert_eq!(via_stream, via_vec);

    let mut typed_stream = Queryable::from("docs")
        .filter(pred::eq("wing", "rag"))
        .select_row::<DocTitle>()
        .take(5)
        .to_stream_typed_async::<DocTitle>(&db)
        .await;
    let mut typed = Vec::new();
    while let Some(item) = typed_stream.next().await {
        typed.push(item.unwrap());
    }
    assert_eq!(typed.len(), via_vec.len());
}

#[test]
fn fluent_prepare_and_ignore_filters() {
    let mut db = Db::empty();
    db.run(
        r#"insert docs [
      { uri: "raw://a", title: "A", layer: "wiki", wing: "rag" },
      { uri: "raw://b", title: "B", layer: "raw", wing: "sys" }
    ]"#,
    )
    .unwrap();
    db.run(r#"filter docs wing == "rag""#).unwrap();
    let prep = Queryable::from("docs").take_all().prepare(&mut db).unwrap();
    assert_eq!(prep.run(&mut db).unwrap().done.n, 1);
    let all = Queryable::from("docs")
        .ignore_filters()
        .take_all()
        .to_vec(&mut db)
        .unwrap();
    assert_eq!(all.len(), 2);
}

#[test]
fn prepare_query_cache_hits() {
    let mut db = Db::empty();
    let q = Queryable::from("docs").take(3);
    let a = q.prepare(&mut db).unwrap();
    let b = q.prepare(&mut db).unwrap();
    assert!(std::sync::Arc::ptr_eq(&a.plan, &b.plan));
}

#[test]
fn owned_linrow_and_to_cell() {
    use lin::ToCell;
    let mut db = Db::fixture();
    let rows: Vec<DocStamp> = Queryable::from("docs")
        .select(["id", "title", "hash", "ts"])
        .take(3)
        .to_vec_typed(&mut db)
        .unwrap();
    assert!(!rows[0].id.is_empty());
    assert!(!rows[0].title.is_empty() || !rows[0].stamp.hash.is_empty() || rows[0].stamp.ts >= 0);
    let _ = "x".to_cell();
}

#[test]
fn fallback_batch_preserves_projection_schema_and_order_even_when_empty() {
    let mut db = Db::fixture();
    for q in [
        "docs | title ~ \"no-such-token-batch\" | sort ts | { title, id } | take all",
        "docs | title ~ \"wal\" | sort ts | { title, id } | take all",
    ] {
        let rows = db.run(q).unwrap().into_rows();
        let batch = db.run_batch(q).unwrap();
        assert_eq!(batch.names.as_ref(), &["title", "id"]);
        assert_eq!(batch.to_rows(), rows);
        assert_eq!(db.reader().run_batch(q).unwrap(), batch);
    }
}

#[test]
fn lazy_hop_resolves_before_result_cap_and_preserves_take_skip_order() {
    let mut db = Db::fixture();
    db.store.edges.clear();
    db.run("insert docs { uri: \"cursor://root\", title: \"Root\", layer: \"wiki\" }")
        .unwrap();
    for i in (0..305).rev() {
        db.run(&format!(
            "insert docs {{ uri: \"cursor://n{i:03}\", title: \"N{i}\", layer: \"wiki\" }}"
        ))
        .unwrap();
    }
    for i in 0..10 {
        db.run(&format!(
            "append edge wikilink \"cursor://root\" -> \"aa-missing{i}\""
        ))
        .unwrap();
    }
    for i in (0..305).rev() {
        db.run(&format!(
            "append edge wikilink \"cursor://root\" -> \"cursor://n{i:03}\""
        ))
        .unwrap();
    }
    let base = Queryable::from("docs")
        .filter("uri == \"cursor://root\"")
        .hop("wikilink")
        .select(["uri"]);
    let q = base.clone().take_all();
    let expected = q.to_vec(&mut db).unwrap();
    assert_eq!(expected.len(), 300);
    let mut cursor = q.cursor(&db).unwrap();
    assert!(cursor.is_lazy());
    assert_eq!(
        cursor.by_ref().collect::<Result<Vec<_>, _>>().unwrap(),
        expected
    );
    let q = base.take(5).skip(2).take_all();
    let expected = q.to_vec(&mut db).unwrap();
    assert_eq!(expected.len(), 3);
    assert_eq!(
        q.cursor(&db)
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap(),
        expected
    );
}

#[test]
fn hop_cursor_preserves_mixed_primary_and_doc_rows() {
    let mut db = Db::fixture();
    let mut edge = db.store.edges[0].clone();
    edge.rel = "wikilink".into();
    edge.from = "u1".into();
    edge.to = "u2".into();
    db.store.edges = vec![edge.clone()].into();
    edge.to = db.store.collection("docs")[0]["id"]
        .text()
        .unwrap()
        .to_owned();
    db.store.edges.push(edge);
    let query = Queryable::from("users")
        .filter("id == \"u1\"")
        .hop("wikilink")
        .take_all();
    let expected = query.to_vec(&mut db).unwrap();
    assert_eq!(expected.len(), 2);
    assert_eq!(
        query
            .cursor(&db)
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap(),
        expected
    );
}

#[test]
fn search_shortcuts_preserve_take_then_skip_and_projection_before_search() {
    let mut db = Db::fixture();
    for i in 0..8 {
        db.run(&format!("insert docs {{ uri: \"search-order://{i}\", title: \"uniquestageword\", layer: \"wiki\" }}")).unwrap();
    }
    let q = Queryable::from("docs")
        .search_lex("uniquestageword")
        .take(5)
        .skip(2)
        .select(["uri"]);
    let expected = q.to_vec(&mut db).unwrap();
    assert_eq!(expected.len(), 3);
    assert_eq!(
        q.cursor(&db)
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap(),
        expected
    );
    let q = Queryable::from("docs")
        .select(["id"])
        .search_lex("uniquestageword")
        .take_all();
    assert!(q.to_vec(&mut db).unwrap().is_empty());
    assert!(q.cursor(&db).unwrap().next().is_none());
}

#[test]
fn cursor_preserves_unindexed_conjunct_and_or_branches_when_using_index() {
    let mut db = Db::empty();
    db.run(
        r#"insert docs [
            { id: "m1", uri: "m://1", title: "keep", layer: "wiki", wing: "rag" },
            { id: "m2", uri: "m://2", title: "drop", layer: "raw", wing: "rag" },
            { id: "m3", uri: "m://3", title: "sys-keep", layer: "wiki", wing: "sys" }
        ]
        index docs [wing]"#,
    )
    .unwrap();

    // Indexed on `wing`, unindexed conjunct `layer == "wiki"` must still be evaluated in cursor
    let q = Queryable::from("docs")
        .filter(r#"wing == "rag" and layer == "wiki""#)
        .take_all();
    let cur_rows: Vec<_> = q
        .cursor(&db)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(cur_rows.len(), 1);
    assert_eq!(cur_rows[0]["id"].text(), Some("m1"));

    // Indexed OR (`in [...]`) must return all branches in cursor
    let q_in = Queryable::from("docs")
        .filter(pred::in_list("wing", ["rag", "sys"]))
        .take_all();
    let in_rows: Vec<_> = q_in
        .cursor(&db)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(in_rows.len(), 3);
}

#[test]
fn fluent_aggregations_and_extended_numeric_conversions() {
    use lin::{FromCell, ToCell};
    let mut db = Db::fixture();

    let sum_total: f64 = db.from("orders").sum("total").scalar_as().unwrap();
    let min_total: f64 = db.from("orders").min("total").scalar_as().unwrap();
    let max_total: f64 = db.from("orders").max("total").scalar_as().unwrap();
    let avg_total: f64 = db.from("orders").avg("total").scalar_as().unwrap();
    assert!(sum_total >= max_total && max_total >= avg_total && avg_total >= min_total);

    // Numeric FromCell / ToCell roundtrip for i32, u32, usize, f32
    let c_i32 = 42i32.to_cell();
    assert_eq!(i32::from_cell(&c_i32).unwrap(), 42i32);
    assert_eq!(u32::from_cell(&c_i32).unwrap(), 42u32);
    assert_eq!(usize::from_cell(&c_i32).unwrap(), 42usize);

    let c_f32 = 3.5f32.to_cell();
    assert!((f32::from_cell(&c_f32).unwrap() - 3.5f32).abs() < 1e-6);
}

#[test]
fn test_predicate_simplification_and_scan_projection() {
    let mut db = Db::fixture();

    // 1. Direct point-get via simplified in-list: `id in ["d-wal"]` simplifies to `id == "d-wal"`
    let rows = db
        .run(r#"docs | id in ["d-wal"] | { id, title } | take 1"#)
        .unwrap()
        .into_rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"].text(), Some("d-wal"));

    // 2. Simplified inverted comparison: `not (total > 50.0)` -> `total <= 50.0`
    let rows_not = db
        .run(r#"orders | not (total > 50.0) | { id } | take all"#)
        .unwrap()
        .into_rows();
    let rows_le = db
        .run(r#"orders | total <= 50.0 | { id } | take all"#)
        .unwrap()
        .into_rows();
    assert_eq!(rows_not, rows_le);

    // 3. Fast scan limit + scan_projected: without filter, scanning projected columns with limit
    let rows_proj = db.run(r#"docs | { id, title } | take 2"#).unwrap().into_rows();
    assert_eq!(rows_proj.len(), 2);
    assert!(rows_proj[0].get("id").is_some());
    assert!(rows_proj[0].get("title").is_some());
    assert!(rows_proj[0].get("body").is_none());

    // 4. Pred::simplify unit tests
    let p_double_not = lin::Pred::Not(Box::new(lin::Pred::Not(Box::new(lin::Pred::IsNull {
        field: lin::Field::name("x"),
        negated: false,
    }))))
    .simplify();
    assert_eq!(
        p_double_not,
        lin::Pred::IsNull {
            field: lin::Field::name("x"),
            negated: false,
        }
    );

    let p_not_null = lin::Pred::Not(Box::new(lin::Pred::IsNull {
        field: lin::Field::name("x"),
        negated: false,
    }))
    .simplify();
    assert_eq!(
        p_not_null,
        lin::Pred::IsNull {
            field: lin::Field::name("x"),
            negated: true,
        }
    );
}

#[tokio::test]
async fn async_concurrent_readers_and_transactions() {
    let db = AsyncDb::new(Db::fixture());

    // 1. Run multiple read queries concurrently via `run_many_read`
    let results = db
        .run_many_read([
            r#"docs | wing == "rag" | count"#,
            r#"users | count"#,
            r#"orders | total > 100.0 | { id, total } | take all"#,
        ])
        .await
        .unwrap();
    assert_eq!(results.len(), 3);
    assert_eq!(results[0].scalar().unwrap().as_i64(), Some(2));
    assert_eq!(results[1].scalar().unwrap().as_i64(), Some(2));
    assert_eq!(results[2].rows.len(), 1);

    // 2. Concurrent `tokio::join!` across multiple `run_read`, `run_batch`, and `prepare` calls
    let prep = db
        .prepare(r#"docs | wing == $w | { id, title } | take all"#)
        .await
        .unwrap();
    let (h1, h2, batch) = tokio::join!(
        db.run_with(prep.clone(), vec![("w".to_string(), Cell::text_arc("rag"))]),
        db.run_read(r#"docs | wing == "sys" | { id } | take all"#),
        db.run_batch(r#"orders | { id, total } | take all"#),
    );
    assert_eq!(h1.unwrap().rows.len(), 2);
    assert_eq!(h2.unwrap().rows.len(), 1);
    assert_eq!(batch.unwrap().n(), 2);

    // 3. Async transaction commit updates write_epoch and invalidates reader snapshot cache
    let inserted = db
        .transaction(|tx| {
            tx.execute(r#"insert users [{ id: "u3", email: "carol@lin.dev" }]"#)?;
            tx.execute(r#"insert orders [{ id: "o3", user_id: "u3", total: 250.0 }]"#)?;
            Ok(2usize)
        })
        .await
        .unwrap();
    assert_eq!(inserted, 2);

    // Snapshot reader immediately sees committed changes
    let reader = db.reader().await;
    let many = reader
        .run_many([r#"users | count"#, r#"orders | count"#])
        .await
        .unwrap();
    assert_eq!(many[0].scalar().unwrap().as_i64(), Some(3));
    assert_eq!(many[1].scalar().unwrap().as_i64(), Some(3));

    // Synchronous parallel execution on ReadDb
    let sync_many = reader
        .inner()
        .run_parallel([
            r#"users | id == "u3" | { email } | take 1"#,
            r#"orders | id == "o3" | { total } | take 1"#,
        ])
        .unwrap();
    assert_eq!(sync_many[0].rows[0]["email"].text(), Some("carol@lin.dev"));
    assert_eq!(sync_many[1].rows[0]["total"].as_f64(), Some(250.0));
}

#[test]
fn test_bulk_insert_reordered_fields_catches_duplicate_pk() {
    let mut db = Db::empty();
    db.run("col items { id: text, name: text }").unwrap();
    let mut rows_lit = String::from("insert items [");
    for i in 0..520 {
        if i > 0 {
            rows_lit.push(',');
        }
        if i < 64 {
            rows_lit.push_str(&format!(r#"{{ id: "k{i}", name: "n{i}" }}"#));
        } else if i == 100 {
            rows_lit.push_str(r#"{ name: "dup", id: "k0" }"#);
        } else {
            rows_lit.push_str(&format!(r#"{{ name: "n{i}", id: "k{i}" }}"#));
        }
    }
    rows_lit.push(']');
    let err = db.run(&rows_lit).unwrap_err();
    assert!(err.to_string().contains("duplicate") || err.to_string().contains("unique"), "{err}");
    assert_eq!(db.run("items | count").unwrap().scalar().unwrap().as_i64(), Some(0));
}

#[test]
fn test_not_inequality_preserves_null_and_indexed_range_excludes_null_and_text() {
    let mut db = Db::empty();
    db.run("col rooms { id: text, score: f64 | text }").unwrap();
    db.run("index rooms [score]").unwrap();
    db.run(
        r#"insert rooms [
            { id: "r1", score: 10.0 },
            { id: "r2", score: 80.0 },
            { id: "r3", score: null },
            { id: "r4" },
            { id: "r5", score: "zebra" }
        ]"#,
    )
    .unwrap();

    let via_run: Vec<String> = db
        .run("rooms | not (score > 50.0) | sort id asc | { id } | take all")
        .unwrap()
        .rows
        .iter()
        .filter_map(|r| r.get("id").and_then(|c| c.text()).map(str::to_string))
        .collect();
    let via_batch: Vec<String> = db
        .run_batch("rooms | not (score > 50.0) | sort id asc | { id } | take all")
        .unwrap()
        .to_rows()
        .iter()
        .filter_map(|r| r.get("id").and_then(|c| c.text()).map(str::to_string))
        .collect();
    assert_eq!(via_run, vec!["r1", "r3", "r4", "r5"]);
    assert_eq!(via_batch, via_run);

    let gt_zero: Vec<String> = db
        .run("rooms | score > 0.0 | sort id asc | { id } | take all")
        .unwrap()
        .rows
        .iter()
        .filter_map(|r| r.get("id").and_then(|c| c.text()).map(str::to_string))
        .collect();
    assert_eq!(gt_zero, vec!["r1", "r2"]);
}

#[test]
fn test_window_lead_negative_offset_rejected() {
    let mut db = Db::empty();
    db.run("col w { id: text, v: i64 }").unwrap();
    db.run(r#"insert w [{ id: "w1", v: 1 }, { id: "w2", v: 2 }]"#)
        .unwrap();
    let err = db
        .run("w | window lead(-1) v sort id asc as nxt")
        .unwrap_err();
    assert!(err.to_string().contains("non-negative"), "{err}");
}
