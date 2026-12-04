use std::sync::Arc;

use crate::ast::{Record, Stmt, Value};
use crate::store::{Cell, Row, content_hash_arc, now_ms, row_text};

use super::Db;
use super::dml::{
    PREENCODE_TEST_ATTEMPTS, PREENCODE_TEST_MODE, append_batch_shape_rows, record_row,
};
use super::eval::{LexQuery, lex_score_prepared};

fn append_bulk_worker_rows(
    rows: &mut Vec<Row>,
    records: &[Record],
    now: i64,
    worker: std::io::Result<std::thread::ScopedJoinHandle<'_, Vec<Row>>>,
) {
    match worker {
        Ok(worker) => rows.extend(worker.join().expect("row construction worker panicked")),
        Err(_) => {
            rows.extend(records.iter().map(|record| record_row(record, now)));
        }
    }
}

mod record_tests {
    use super::*;

    #[test]
    fn bulk_short_body_hash_preserves_values_at_batch_and_byte_boundaries() {
        for n in [127, 128, 4095, 4096, 8192] {
            let records = (0..n)
                .map(|i| {
                    let body = match i % 4 {
                        0 => format!("body-{i}"),
                        1 => "repeated body".to_owned(),
                        2 => "λ".repeat(32),
                        _ => "λ".repeat(33),
                    };
                    let mut fields = vec![
                        ("id".into(), Value::String(format!("d-{i}").into())),
                        ("uri".into(), Value::String(format!("bench://{i}").into())),
                        ("title".into(), Value::String("title".into())),
                        ("body".into(), Value::String(body.into())),
                    ];
                    if i % 257 == 0 {
                        fields.push(("hash".into(), Value::String("caller-hash".into())));
                    }
                    Record { fields }
                })
                .collect::<Vec<_>>();
            let mut db = Db::empty();
            db.insert_bulk("docs", &records, &[], false).unwrap();
            let rows = db.store.collection("docs");
            assert_eq!(rows.len(), n);
            for (i, row) in rows.iter().enumerate() {
                let expected = if i % 257 == 0 {
                    Arc::<str>::from("caller-hash")
                } else {
                    content_hash_arc(row["body"].text().unwrap())
                };
                assert_eq!(row["hash"].text(), Some(expected.as_ref()));
            }
        }
    }

    #[test]
    fn batch_shape_matches_reference_and_keeps_source_records() {
        for n in [0, 1, 127, 128, 129, 4095, 4096] {
            let mut records = (0..n)
                .map(|i| Record {
                    fields: vec![
                        ("z".into(), Value::String(format!("v-{i}").into())),
                        ("a".into(), Value::Int(1)),
                        ("t".into(), Value::Now),
                        ("a".into(), Value::Int(i as i64)),
                    ],
                })
                .collect::<Vec<_>>();
            if n > 2 {
                records[n / 2].fields.swap(0, 1);
                records[n - 1]
                    .fields
                    .push(("extra".into(), Value::Bool(true)));
            }
            let before = records.clone();
            for now in [123, 456] {
                let mut actual = vec![Row::from([("prefix", Cell::Int(9))])];
                append_batch_shape_rows(&mut actual, &records, now, false);
                assert_eq!(actual.len(), n + 1);
                assert_eq!(actual[0]["prefix"], Cell::Int(9));
                let expected = records
                    .iter()
                    .map(|r| record_row(r, now))
                    .collect::<Vec<_>>();
                assert_eq!(&actual[1..], expected);
                assert_eq!(records, before);
            }
        }
    }

    #[test]
    fn wide_and_empty_shape_batches_use_reference_semantics() {
        for width in [0, 32, 33, 80] {
            let record = Record {
                fields: (0..width)
                    .map(|i| (format!("f{i}"), Value::Int(i)))
                    .collect(),
            };
            let records = vec![record; 129];
            let mut actual = Vec::new();
            append_batch_shape_rows(&mut actual, &records, 55, false);
            assert_eq!(
                actual,
                records
                    .iter()
                    .map(|r| record_row(r, 55))
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn bulk_worker_spawn_failure_preserves_tail_and_timestamp() {
        let left = Record {
            fields: vec![("id".into(), Value::String("left".into()))],
        };
        let right = (0..2053)
            .map(|i| Record {
                fields: vec![
                    ("id".into(), Value::String(format!("right-{i}").into())),
                    ("title".into(), Value::String("old".into())),
                    ("title".into(), Value::String(format!("ЁЖ {i}").into())),
                    ("ts".into(), Value::Now),
                ],
            })
            .collect::<Vec<_>>();
        let mut rows = vec![record_row(&left, 123)];
        append_bulk_worker_rows(
            &mut rows,
            &right,
            123,
            Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "worker unavailable",
            )),
        );
        assert_eq!(rows.len(), 2054);
        assert_eq!(row_text(&rows[0], "id"), Some("left"));
        for (i, row) in rows[1..].iter().enumerate() {
            assert_eq!(row_text(row, "id"), Some(format!("right-{i}").as_str()));
            assert_eq!(row_text(row, "title"), Some(format!("ЁЖ {i}").as_str()));
            assert_eq!(row.get("ts"), Some(&Cell::Time(123)));
        }
    }

    #[test]
    fn parallel_bulk_rows_preserve_order_generated_ids_and_shared_now() {
        for n in [4095, 4096, 4101] {
            let records = (0..n)
                .map(|i| Record {
                    fields: vec![
                        (
                            "uri".into(),
                            Value::String(format!("parallel://{i}").into()),
                        ),
                        ("title".into(), Value::String("old".into())),
                        ("title".into(), Value::String(format!("ЁЖ {i}").into())),
                        ("body".into(), Value::String(format!("body {i}").into())),
                        ("ts".into(), Value::Now),
                    ],
                })
                .collect::<Vec<_>>();
            let mut db = Db::empty().without_embedder();
            let mut reference = Db::empty().without_embedder();
            let expected_ids = (0..n)
                .map(|_| reference.store.alloc_id())
                .collect::<Vec<_>>();
            let before = now_ms();
            let (returned, edges, _) = db.insert_bulk("docs", &records, &[], false).unwrap();
            let after = now_ms();
            assert!(returned.is_empty());
            assert!(edges.is_empty());
            let rows = db.store.collection("docs");
            assert_eq!(rows.len(), n);
            let ts = rows[0].get("ts").unwrap();
            assert!(matches!(ts, Cell::Time(t) if (before..=after).contains(t)));
            for (i, row) in rows.iter().enumerate() {
                assert_eq!(row_text(row, "id"), Some(expected_ids[i].as_str()));
                assert_eq!(row_text(row, "title"), Some(format!("ЁЖ {i}").as_str()));
                assert_eq!(row.get("ts"), Some(ts));
                assert_eq!(
                    row.get("hash"),
                    Some(&Cell::Text(content_hash_arc(&format!("body {i}"))))
                );
                assert!(db.store.get_by_uri(&format!("parallel://{i}")).is_some());
            }
        }
    }

    #[test]
    fn parallel_bulk_checks_duplicate_keys_across_worker_boundary() {
        for field in ["id", "uri"] {
            let mut records = (0..4096)
                .map(|i| Record {
                    fields: vec![
                        ("id".into(), Value::String(format!("id-{i}").into())),
                        (
                            "uri".into(),
                            Value::String(format!("parallel://{i}").into()),
                        ),
                    ],
                })
                .collect::<Vec<_>>();
            let value = records[0]
                .fields
                .iter()
                .find(|(k, _)| k == field)
                .unwrap()
                .1
                .clone();
            records[2048].fields.push((field.into(), value));
            let mut db = Db::empty().without_embedder();
            let error = db.insert_bulk("docs", &records, &[], false).err().unwrap();
            assert!(error.to_string().contains(&format!("duplicate {field}")));
            assert!(db.store.collection("docs").is_empty());
        }
    }

    #[test]
    fn prepared_insert_keeps_last_duplicate_and_dynamic_time() {
        let source = r#"insert docs {title:"old",ts:now,title:"middle",uri:"prepared://duplicate",title:"new",id:"prepared-id"}"#;
        let mut db = Db::empty();
        let prepared = db.prepare(source).unwrap();
        let Stmt::Insert { records, .. } = &prepared.stmts[0] else {
            panic!("insert")
        };
        for now in [123, 456] {
            let row = record_row(&records[0], now);
            assert_eq!(row_text(&row, "title"), Some("new"));
            assert_eq!(row.get("ts"), Some(&Cell::Time(now)));
        }
        let before = now_ms();
        let handle = prepared.run(&mut db).unwrap();
        let after = now_ms();
        assert_eq!(handle.done.n, 1);
        let row = db.store.get_by_id("docs", "prepared-id").unwrap();
        assert_eq!(row_text(row, "title"), Some("new"));
        let Cell::Time(timestamp) = row["ts"] else {
            panic!("time")
        };
        assert!((before..=after).contains(&timestamp));
    }

    #[test]
    fn prepared_literal_storage_is_shared_and_outlives_source_and_plan() {
        let mut db = Db::empty();
        let source = String::from(
            r#"insert docs {id:"shared",uri:"shared://doc",title:"Shared ЁЖ 🦔",body:"body"}"#,
        );
        let prepared = db.prepare(&source).unwrap();
        drop(source);
        let Stmt::Insert { records, .. } = &prepared.stmts[0] else {
            panic!("insert")
        };
        let Value::String(literal) = &records[0]
            .fields
            .iter()
            .find(|(name, _)| name == "title")
            .unwrap()
            .1
        else {
            panic!("literal")
        };
        let literal = std::sync::Arc::clone(literal);
        assert_eq!(prepared.run(&mut db).unwrap().done.n, 1);
        let Cell::Text(stored) = &db.store.get_by_id("docs", "shared").unwrap()["title"] else {
            panic!("text")
        };
        assert!(std::sync::Arc::ptr_eq(stored, &literal));
        drop(prepared);
        drop(literal);
        assert_eq!(
            row_text(db.store.get_by_uri("shared://doc").unwrap(), "title"),
            Some("Shared ЁЖ 🦔")
        );
    }

    #[test]
    fn lexical_lowercase_preserves_ascii_unicode_context_and_field_phrases() {
        for (title, body, query, expected) in [
            ("wal note", "body", "wal", 6),
            ("WAL NOTE", "BODY", "wal", 6),
            ("ΟΣ", "BODY", "ος", 6),
            ("ΟΣ", "BODY", "οσ", 0),
            ("one", "two", "one two", 9),
        ] {
            let row = Row::from([
                ("title", Cell::text_arc(title)),
                ("body".into(), Cell::text_arc(body)),
            ]);
            assert_eq!(
                lex_score_prepared(&row, &LexQuery::new(query)),
                expected,
                "{title}/{query}"
            );
        }
    }

    #[test]
    fn row_build_preserves_last_duplicate_and_execution_time() {
        let record = Record {
            fields: vec![
                ("z".into(), Value::String("old".into())),
                ("a".into(), Value::Now),
                ("z".into(), Value::String("new".into())),
                ("m".into(), Value::Int(42)),
            ],
        };
        let row = record_row(&record, 123);
        assert_eq!(row.len(), 3);
        assert_eq!(row_text(&row, "z"), Some("new"));
        assert_eq!(row.get("a"), Some(&Cell::Time(123)));
        assert_eq!(record_row(&record, 456).get("a"), Some(&Cell::Time(456)));
    }

    #[test]
    fn prepared_param_binding_executes_queries_and_dml_without_reparse() {
        let mut db = Db::empty();
        db.run("col accounts { balance: i64 }").unwrap();
        let ins = db
            .prepare("insert accounts { id: $id, balance: $bal }")
            .unwrap();
        assert!(ins.has_params);
        ins.execute_with(
            &mut db,
            &[("id", Cell::text_arc("a1")), ("bal", Cell::Int(100))],
        )
        .unwrap();
        ins.execute_with(
            &mut db,
            &[("id", Cell::text_arc("a2")), ("bal", Cell::Int(250))],
        )
        .unwrap();

        let sel = db.prepare("accounts | id == $id | { balance }").unwrap();
        assert_eq!(
            sel.scalar_with(&mut db, &[("id", Cell::text_arc("a2"))])
                .unwrap(),
            Cell::Int(250)
        );

        let upd = db
            .prepare("update accounts[id == $id] cas each { balance: $bal }")
            .unwrap();
        {
            let mut tx = db.transaction().unwrap();
            tx.execute_with(
                &upd,
                &[("id", Cell::text_arc("a1")), ("bal", Cell::Int(999))],
            )
            .unwrap();
            tx.commit().unwrap();
        }
        assert_eq!(
            sel.scalar_with(&mut db, &[("id", Cell::text_arc("a1"))])
                .unwrap(),
            Cell::Int(999)
        );
    }
}

mod grouping_tests {
    use crate::Db;
    use crate::store::Cell;

    #[test]
    fn mixed_numeric_and_text_grouping_preserves_cell_identity_across_operators() {
        let mut db = Db::empty();
        db.run("col items { k: f64, v: i64, tag: text }").unwrap();
        db.run(
            r#"insert items [
                { id: "i1", k: 1, v: 10, tag: "active" },
                { id: "i2", k: 1.0, v: 20, tag: "active" },
                { id: "i3", k: 0.0, v: 30, tag: "active" },
                { id: "i4", k: -0.0, v: 40, tag: "active" },
                { id: "i5", v: 50, tag: "active" }
            ]"#,
        )
        .unwrap();

        let unfiltered = db.run("items | count by k").unwrap().into_rows();
        let filtered = db
            .run(r#"items | tag == "active" | count by k"#)
            .unwrap()
            .into_rows();
        assert_eq!(unfiltered, filtered);
        assert_eq!(unfiltered.len(), 5);
        assert_eq!(unfiltered[0]["k"], Cell::Null);

        let sums = db.run("items | sum v by k").unwrap().into_rows();
        assert_eq!(sums.len(), 5);

        let win = db
            .run("items | window row_number by k as rn")
            .unwrap()
            .into_rows();
        assert_eq!(win.len(), 5);
        for row in &win {
            assert_eq!(row["rn"], Cell::Int(1));
        }
    }
}

mod preencoded_insert_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    struct Temp(std::path::PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }
    struct Mode(u8);
    impl Mode {
        fn new(mode: u8) -> Self {
            PREENCODE_TEST_ATTEMPTS.with(|x| x.set(0));
            Self(PREENCODE_TEST_MODE.with(|x| x.replace(mode)))
        }
    }
    impl Drop for Mode {
        fn drop(&mut self) {
            PREENCODE_TEST_MODE.with(|x| x.set(self.0));
        }
    }
    fn open() -> (Temp, Db) {
        let p = std::env::temp_dir().join(format!(
            "lin-preencoded-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let db = Db::open(&p).unwrap();
        (Temp(p), db)
    }
    fn source(n: usize) -> String {
        format!(
            "insert docs [{}]",
            (0..n)
                .map(|i| format!(
                    r#"{{id:"i{i}",uri:"bench://{i}",title:"title {i}",body:"body {i}",wing:"rag",ts:timestamp(1700000000000)}}"#
                ))
                .collect::<Vec<_>>()
                .join(",")
        )
    }
    #[test]
    fn shared_worker_survives_encoder_panic_and_one_database_closing() {
        let (_first, mut first) = open();
        let (_second, mut second) = open();
        first.run("index docs [wing, ts]").unwrap();
        second.run("index docs [wing, ts]").unwrap();
        {
            let _mode = Mode::new(2);
            first.quotas.max_rows = 0;
            assert!(
                first
                    .run(&source(4096))
                    .unwrap_err()
                    .to_string()
                    .contains("quota:")
            );
        }
        second.run(&source(4096)).unwrap();
        assert!(std::sync::Arc::ptr_eq(
            first.persist.as_ref().unwrap().encoder.as_ref().unwrap(),
            second.persist.as_ref().unwrap().encoder.as_ref().unwrap()
        ));
        drop(first);
        let next = source(4096)
            .replace("id:\"i", "id:\"j")
            .replace("bench://", "repeat://");
        second.run(&next).unwrap();
        assert_eq!(second.store.collection("docs").len(), 8192);
        let read = Db::open_read(&_second.0).unwrap();
        assert_eq!(
            read.run("docs | take 9000").unwrap().rows,
            second.run("docs | take 9000").unwrap().rows
        );
        drop(read);
        drop(second);
    }
    #[test]
    fn worker_spawn_fallback_matches_normal_values_and_readonly_replay() {
        for n in [683, 1000, 4096] {
            for mode in [0, 1, 4, 5] {
                let (_dir, mut db) = open();
                db.run("index docs [wing, ts]").unwrap();
                let _mode = Mode::new(mode);
                let src = source(n);
                assert_eq!(db.run(&src).unwrap().done.n, n);
                assert_eq!(PREENCODE_TEST_ATTEMPTS.with(|x| x.get()), 1);
                let mut expected = Db::empty();
                expected.run("index docs [wing, ts]").unwrap();
                expected.run(&src).unwrap();
                let query = "docs | {id, uri, title, body, wing, ts, hash, embedding} | take 5000";
                let a = db.run(query).unwrap().into_rows();
                let b = expected.run(query).unwrap().into_rows();
                assert_eq!(a.len(), n);
                assert_eq!(a, b);
                let read = Db::open_read(&_dir.0).unwrap();
                assert_eq!(read.run(query).unwrap().into_rows(), a);
                drop(read);
                drop(db);
            }
        }
    }
    #[test]
    fn exact_small_float_budget_can_start_at_512_rows() {
        let (_dir, db) = open();
        let mut db = db.with_embedder(std::sync::Arc::new(crate::embed::HashingEmbedder::new(
            "test/1024",
            1024,
        )));
        let _mode = Mode::new(0);
        db.run(&source(512)).unwrap();
        assert_eq!(PREENCODE_TEST_ATTEMPTS.with(|x| x.get()), 1);
        drop(db);
    }
    #[test]
    fn small_work_hint_is_conservative_for_mixed_vector_dimensions() {
        struct SkewEmbedder {
            first: usize,
            rest: usize,
        }
        fn vector(n: usize) -> Arc<[f32]> {
            let mut values = vec![0.0; n];
            values[0] = 1.0;
            values[1] = -0.0;
            values[2] = f32::from_bits(1);
            values.into()
        }
        impl crate::embed::Embedder for SkewEmbedder {
            fn id(&self) -> &str {
                "test/skew"
            }
            fn dim(&self) -> usize {
                self.rest
            }
            fn embed(&self, _: &str) -> Arc<[f32]> {
                vector(self.rest)
            }
            fn embed_batch(&self, texts: &[&str]) -> Vec<Arc<[f32]>> {
                let first = vector(self.first);
                let rest = vector(self.rest);
                (0..texts.len())
                    .map(|i| if i == 0 { first.clone() } else { rest.clone() })
                    .collect()
            }
        }
        for (first, rest, attempts) in [(1024, 8, 0), (8, 1024, 0), (1024, 1024, 1)] {
            let (_dir, db) = open();
            let mut db = db.with_embedder(Arc::new(SkewEmbedder { first, rest }));
            let _mode = Mode::new(0);
            db.run(&source(683)).unwrap();
            assert_eq!(PREENCODE_TEST_ATTEMPTS.with(|x| x.get()), attempts);
            let verify = |rows: &[Row]| {
                assert_eq!(rows.len(), 683);
                for (i, row) in rows.iter().enumerate() {
                    let values = row["embedding"].as_vec().unwrap();
                    assert_eq!(values.len(), if i == 0 { first } else { rest });
                    assert_eq!(values[0].to_bits(), 1.0f32.to_bits());
                    assert_eq!(values[1].to_bits(), (-0.0f32).to_bits());
                    assert_eq!(values[2].to_bits(), 1);
                    assert!(values[3..].iter().all(|v| v.to_bits() == 0));
                }
            };
            verify(db.store.collection("docs"));
            let read = Db::open_read(&_dir.0).unwrap();
            verify(&read.run("docs | take 1000").unwrap().rows);
            drop(read);
            drop(db);
        }
    }
    #[test]
    fn encoded_errors_defer_until_quota_and_index_checks() {
        for mode in [2, 3] {
            let (_dir, mut db) = open();
            db.run("index docs [wing, ts]").unwrap();
            let _mode = Mode::new(mode);
            db.quotas.max_rows = 0;
            let error = db.run(&source(683)).err().unwrap();
            assert!(error.to_string().contains("quota:"), "{error}");
            assert!(db.store.collection("docs").is_empty());
            assert!(db.store.row_index("docs", "i0").is_none());
            drop(db);
            let (_dir, mut db) = open();
            db.run("index docs unique [wing]").unwrap();
            let _mode = Mode::new(mode);
            let error = db.run(&source(683)).err().unwrap();
            assert!(error.to_string().contains("unique index"), "{error}");
            assert!(db.store.collection("docs").is_empty());
            drop(db);
        }
        let (_dir, mut db) = open();
        db.run("index docs [wing, ts]").unwrap();
        let _mode = Mode::new(3);
        let before = std::fs::read(_dir.0.join("log")).unwrap();
        let error = db.run(&source(683)).err().unwrap();
        assert!(error.to_string().contains("injected WAL encoder failure"));
        assert!(db.store.collection("docs").is_empty());
        assert_eq!(std::fs::read(_dir.0.join("log")).unwrap(), before);
        drop(db);
    }
    #[test]
    fn noneligible_native_small_and_explicit_transactions_stay_serial() {
        let _mode = Mode::new(3);
        let mut memory = Db::empty();
        memory.run(&source(4096)).unwrap();
        assert_eq!(PREENCODE_TEST_ATTEMPTS.with(|x| x.get()), 0);
        let (_dir, mut db) = open();
        db.run(&source(127)).unwrap();
        assert_eq!(PREENCODE_TEST_ATTEMPTS.with(|x| x.get()), 0);
        drop(db);
        let (_dir, mut db) = open();
        db.run(&source(511)).unwrap();
        assert_eq!(PREENCODE_TEST_ATTEMPTS.with(|x| x.get()), 0);
        drop(db);
        for n in [512, 682] {
            let (_dir, mut db) = open();
            db.run(&source(n)).unwrap();
            assert_eq!(PREENCODE_TEST_ATTEMPTS.with(|x| x.get()), 0);
            drop(db);
        }
        let (_dir, db) = open();
        let mut db = db.with_embedder(std::sync::Arc::new(crate::embed::HashingEmbedder::new(
            "test/2048",
            2048,
        )));
        db.run(&source(511)).unwrap();
        assert_eq!(PREENCODE_TEST_ATTEMPTS.with(|x| x.get()), 0);
        drop(db);
        let (_dir, db) = open();
        let mut db = db.without_embedder();
        db.run(&source(4096)).unwrap();
        assert_eq!(PREENCODE_TEST_ATTEMPTS.with(|x| x.get()), 0);
        drop(db);
        let (_dir, db) = open();
        let mut db = db.with_embedder(std::sync::Arc::new(crate::embed::HashingEmbedder::new(
            "test/64", 64,
        )));
        db.run(&source(4096)).unwrap();
        assert_eq!(PREENCODE_TEST_ATTEMPTS.with(|x| x.get()), 0);
        drop(db);
        let (_dir, mut db) = open();
        db.run(&source(16385)).unwrap();
        assert_eq!(PREENCODE_TEST_ATTEMPTS.with(|x| x.get()), 0);
        drop(db);
        let (_dir, mut db) = open();
        let prep = db.prepare(&source(4096)).unwrap();
        {
            let mut tx = db.transaction().unwrap();
            tx.run_prepared(&prep).unwrap();
            tx.commit().unwrap();
        }
        assert_eq!(PREENCODE_TEST_ATTEMPTS.with(|x| x.get()), 0);
        drop(db);
        let (_dir, mut db) = open();
        let mut statements = crate::parse::parse_program(&source(4096)).unwrap();
        statements.extend(crate::parse::parse_program("docs | count").unwrap());
        let prepared = db.prepare_stmts(statements).unwrap();
        db.run_prepared(&prepared).unwrap();
        assert_eq!(PREENCODE_TEST_ATTEMPTS.with(|x| x.get()), 0);
        drop(db);
    }

    #[test]
    fn test_point_delete_and_update_extracted() {
        let mut db = Db::empty();
        let prep = db
            .prepare(r#"delete docs[id == "d-20"] cas "h:123""#)
            .unwrap();
        assert!(prep.point_delete.is_some());
        let prep_up = db
            .prepare(r#"update docs[id == "d-20"] cas "h:123" { wing: "sys" }"#)
            .unwrap();
        assert!(prep_up.point_update.is_some());
    }

    #[test]
    fn test_batch_into_rows_and_to_rows_widths() {
        use crate::batch::{Column, RecordBatch};
        for width in [1usize, 2, 3, 4, 5, 8] {
            let names: std::sync::Arc<[String]> = (0..width)
                .rev()
                .map(|c| format!("col_{c}"))
                .collect::<Vec<_>>()
                .into();
            let n = 1100;
            let cols: Vec<Column> = (0..width)
                .map(|c| {
                    if c % 2 == 0 {
                        Column::from_ints((0..n as i64).map(|i| i * 10 + c as i64).collect())
                    } else {
                        Column::Cells(
                            (0..n)
                                .map(|i| Cell::from_text(format!("v-{c}-{i}")))
                                .collect(),
                        )
                    }
                })
                .collect();
            let batch = RecordBatch { names, cols };
            let via_to_rows = batch.to_rows();
            let via_into_rows = batch.clone().into_rows();
            assert_eq!(via_to_rows, via_into_rows);
            crate::store::release_general_rows(via_into_rows);
            let via_reused = batch.into_rows();
            assert_eq!(via_to_rows, via_reused);
        }
    }

    #[test]
    fn test_insert_batch_one_pass_hash_and_embed_matches_stmt_insert() {
        use crate::batch::{Column, RecordBatch};
        let embedder = std::sync::Arc::new(crate::embed::HashingEmbedder::new("test/32", 32));
        let mut db_stmt = Db::empty().with_embedder(embedder);
        let n = 300usize;

        let rows_src: Vec<String> = (0..n)
            .map(|i| {
                format!(
                    r#"{{ id: "doc-{i:04}", uri: "lin://test/doc-{i:04}", title: "Title number {i}", body: "Body payload for document {i} with tokens", wing: "rag", ts: timestamp(1700000000000) }}"#
                )
            })
            .collect();
        db_stmt
            .run(&format!("insert docs [{}]", rows_src.join(",")))
            .unwrap();

        let batch2 = RecordBatch {
            names: vec![
                "id".into(),
                "uri".into(),
                "title".into(),
                "body".into(),
                "wing".into(),
                "ts".into(),
            ]
            .into(),
            cols: vec![
                Column::Cells(
                    (0..n)
                        .map(|i| Cell::from_text(format!("doc-{i:04}")))
                        .collect(),
                ),
                Column::Cells(
                    (0..n)
                        .map(|i| Cell::from_text(format!("lin://test/doc-{i:04}")))
                        .collect(),
                ),
                Column::Cells(
                    (0..n)
                        .map(|i| Cell::from_text(format!("Title number {i}")))
                        .collect(),
                ),
                Column::Cells(
                    (0..n)
                        .map(|i| {
                            Cell::from_text(format!("Body payload for document {i} with tokens"))
                        })
                        .collect(),
                ),
                Column::Cells((0..n).map(|_| Cell::from_text("rag")).collect()),
                (0..n).map(|_| Cell::Time(1_700_000_000_000)).collect(),
            ],
        };
        let mut db_batch2 = Db::empty().with_embedder(std::sync::Arc::new(
            crate::embed::HashingEmbedder::new("test/32", 32),
        ));
        assert_eq!(db_batch2.insert_batch("docs", &batch2).unwrap().n, n);
        assert!(db_batch2.insert_batch("docs", &batch2).is_err());

        let r_batch = db_batch2
            .run("docs | sort id asc | { id, uri, hash, embedding } | take all")
            .unwrap()
            .rows
            .clone();
        let r_stmt = db_stmt
            .run("docs | sort id asc | { id, uri, hash, embedding } | take all")
            .unwrap()
            .rows
            .clone();
        assert_eq!(r_batch, r_stmt);
    }

    #[test]
    fn test_window_without_projection_matches_projected_and_empty() {
        let mut db = Db::empty();
        db.run(
            r#"
            insert users [{ id: "u1", email: "u1@x.io" }, { id: "u2", email: "u2@x.io" }]
            insert orders [
                { id: "o1", user_id: "u1", total: 10.5 },
                { id: "o2", user_id: "u1", total: 20.0 },
                { id: "o3", user_id: "u2", total: 7.25 }
            ]
            col metrics { id: text, grp: text, v: i64 }
            insert metrics [
                { id: "m1", grp: "a", v: 5 },
                { id: "m2", grp: "a", v: 15 },
                { id: "m3", grp: "b", v: 9 }
            ]
            "#,
        )
        .unwrap();

        let unproj = db
            .run("orders | window sum total by user_id sort id asc as running | take all")
            .unwrap()
            .rows
            .clone();
        let proj = db
            .run("orders | window sum total by user_id sort id asc as running | { id, running, total, user_id } | take all")
            .unwrap()
            .rows
            .clone();
        assert_eq!(unproj, proj);

        let batch_unproj = db
            .run_batch("orders | window sum total by user_id sort id asc as running | take all")
            .unwrap();
        assert_eq!(batch_unproj.to_rows(), proj);

        let m_unproj = db
            .run("metrics | v > 0 | window row_number by grp sort id asc as rn | sort id asc | take all")
            .unwrap()
            .rows
            .clone();
        let m_proj = db
            .run("metrics | v > 0 | window row_number by grp sort id asc as rn | sort id asc | { grp, id, rn, v } | take all")
            .unwrap()
            .rows
            .clone();
        assert_eq!(m_unproj, m_proj);

        let empty_batch = db
            .run_batch("metrics | v > 9999 | window row_number by grp sort id asc as rn | take all")
            .unwrap();
        assert_eq!(empty_batch.n(), 0);
        assert!(empty_batch.names.is_empty());
    }

    #[test]
    fn test_parallel_filter_scan_and_counts_above_threshold() {
        use crate::batch::{Column, RecordBatch};
        let mut db = Db::empty();
        db.run("col big { id: text, grp: text, val: i64 }").unwrap();
        let n = 70_000usize;
        let batch = RecordBatch {
            names: vec!["id".into(), "grp".into(), "val".into()].into(),
            cols: vec![
                Column::Cells(
                    (0..n)
                        .map(|i| Cell::from_text(format!("k-{i:06}")))
                        .collect(),
                ),
                Column::Cells(
                    (0..n)
                        .map(|i| Cell::from_text(format!("g-{}", i % 7)))
                        .collect(),
                ),
                Column::from_ints((0..n as i64).collect()),
            ],
        };
        db.insert_batch("big", &batch).unwrap();

        let cnt = db.run("big | val >= 10000 | count").unwrap().rows.clone();
        assert_eq!(cnt[0].get("hits"), Some(&Cell::Int(60_000)));

        let by = db
            .run("big | val < 7000 | count by grp")
            .unwrap()
            .rows
            .clone();
        assert_eq!(by.len(), 7);
        for row in &by {
            assert_eq!(row.get("hits"), Some(&Cell::Int(1000)));
        }

        let scanned = db
            .run("big | val >= 69995 | { id, val } | take all")
            .unwrap()
            .rows
            .clone();
        assert_eq!(scanned.len(), 5);
        assert_eq!(scanned[0].get("val"), Some(&Cell::Int(69_995)));
        assert_eq!(scanned[4].get("val"), Some(&Cell::Int(69_999)));
    }

    #[test]
    fn test_hot_left_cold_right_join_and_get_many_projected_by_id() {
        let dir = Temp(std::env::temp_dir().join(format!(
            "lin-cold-join-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        )));
        let opts = crate::OpenOpts {
            sync: crate::persist::SyncMode::Normal,
            cold: true,
        };
        let mut db = Db::open_with(&dir.0, opts).unwrap();
        let users_src: Vec<String> = (0..80)
            .map(|i| format!(r#"{{ id: "u-{i:03}", email: "u{i}@example.com" }}"#))
            .collect();
        db.run(&format!("insert users [{}]", users_src.join(",")))
            .unwrap();
        let orders_src: Vec<String> = (0..20)
            .map(|i| {
                let uid = format!("u-{:03}", (i * 3) % 80);
                format!(
                    r#"{{ id: "o-{i:02}", user_id: "{uid}", total: {}.5 }}"#,
                    i + 1
                )
            })
            .collect();
        db.run(&format!("insert orders [{}]", orders_src.join(",")))
            .unwrap();
        db.close().unwrap();

        let mut db = Db::open_with(&dir.0, opts).unwrap();
        assert!(db.store.is_disk_backed("users"));
        assert!(!db.store.is_disk_backed("orders"));

        {
            let eng = db.store.disk_engine_read().unwrap();
            let got = eng
                .get_many_projected_by_id(
                    "users",
                    ["u-075", "u-000", "u-999", "u-033", "u-000"],
                    &["email"],
                )
                .unwrap();
            assert_eq!(got.len(), 3);
            assert_eq!(
                got["u-033"].get("email").and_then(Cell::text),
                Some("u33@example.com")
            );
            assert!(got["u-033"].get("id").is_none());
        }

        let joined = db
            .run("orders | join users on user_id | sort id asc | { id, users.email } | take all")
            .unwrap()
            .rows
            .clone();
        assert_eq!(joined.len(), 20);
        assert_eq!(
            joined[0].get("users.email").and_then(Cell::text),
            Some("u0@example.com")
        );
        assert_eq!(
            joined[1].get("users.email").and_then(Cell::text),
            Some("u3@example.com")
        );

        // Verify lazy cursor over hot-left ⋈ cold-right streams without hydrating cold `users`.
        let stmts = crate::parse::parse_program(
            "orders | join users on user_id | { id, users.email } | take 5",
        )
        .unwrap();
        let crate::ast::Stmt::Query(q) = &stmts[0] else {
            panic!("expected query");
        };
        let cur = db.cursor(q).unwrap();
        assert!(cur.is_lazy());
        let cursor_rows: Vec<Row> = cur.map(Result::unwrap).collect();
        assert_eq!(cursor_rows.len(), 5);
        assert!(
            db.store.disk.as_ref().unwrap().tables["users"]
                .materialized
                .get()
                .is_none(),
            "cold right table must stay unmaterialized during lazy cursor join"
        );
    }

    #[test]
    fn test_reembed_collection_wal_durability_and_embed_id_guard() {
        let dir = Temp(std::env::temp_dir().join(format!(
            "lin-reembed-wal-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        )));
        let emb_a = std::sync::Arc::new(crate::embed::HashingEmbedder::new("model-a/16", 16));
        let emb_b = std::sync::Arc::new(crate::embed::HashingEmbedder::new("model-b/32", 32));
        {
            let mut db = Db::open(&dir.0).unwrap().with_embedder(emb_a);
            db.run(
                r#"insert docs [
                    { id: "d1", uri: "lin://re/1", title: "distributed consensus", body: "raft wal" },
                    { id: "d2", uri: "lin://re/2", title: "columnar storage", body: "zstd mmap" }
                ]"#,
            )
            .unwrap();
            db.close().unwrap();
        }
        let expected_d1 = crate::embed::Embedder::embed(&*emb_b, "distributed consensus raft wal");
        {
            // Swap embedder on populated DB without reembedding: vector search must refuse.
            let mut db = Db::open(&dir.0).unwrap().with_embedder(emb_b.clone());
            let err = db
                .run(r#"docs | search vec "raft" | { id } | take 5"#)
                .unwrap_err();
            assert!(err.to_string().contains("embed_id mismatch"), "{err}");

            // Reembed logs to WAL and updates head; drop WITHOUT calling close/checkpoint!
            assert_eq!(db.reembed_collection("docs").unwrap(), 2);
            let hits = db
                .run(r#"docs | search vec "raft" | { id } | take 5"#)
                .unwrap()
                .rows
                .clone();
            assert!(!hits.is_empty());
        }
        // Simulate crash recovery: reopen WITHOUT checkpoint must preserve 32-dim embeddings.
        let mut recovered = Db::open(&dir.0).unwrap().with_embedder(emb_b);
        let rows = recovered
            .run(r#"docs | id == "d1" | { id, embedding }"#)
            .unwrap()
            .rows
            .clone();
        let got_vec = rows[0].get("embedding").and_then(Cell::as_vec).unwrap();
        assert_eq!(got_vec.len(), 32);
        assert_eq!(got_vec, expected_d1.as_ref());
    }

    #[test]
    fn test_cold_index_eq_late_populates_hot_cache() {
        let dir = Temp(std::env::temp_dir().join(format!(
            "lin-late-idx-cache-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        )));
        let opts = crate::OpenOpts {
            sync: crate::persist::SyncMode::Normal,
            cold: true,
        };
        let mut db = Db::open_with(&dir.0, opts).unwrap();
        db.run("col logs { id: text, svc: text, code: i64 }")
            .unwrap();
        db.run("index logs [svc]").unwrap();
        let rows_src: Vec<String> = (0..120)
            .map(|i| {
                format!(
                    r#"{{ id: "l-{i:03}", svc: "{}", code: {} }}"#,
                    if i % 3 == 0 { "auth" } else { "api" },
                    200 + (i % 5) * 100
                )
            })
            .collect();
        db.run(&format!("insert logs [{}]", rows_src.join(",")))
            .unwrap();
        db.checkpoint().unwrap();
        db.close().unwrap();

        let mut db = Db::open_with(&dir.0, opts).unwrap();
        assert!(db.store.is_disk_backed("logs"));
        let r1 = db
            .run(r#"logs | svc == "auth" | code >= 400 | sort id asc | { id, code } | take all"#)
            .unwrap()
            .rows
            .clone();
        let hits_before = db
            .store
            .disk_engine_read()
            .unwrap()
            .hot_cache_stats()
            .sec_query_hits;
        let r2 = db
            .run(r#"logs | svc == "auth" | code >= 400 | sort id asc | { id, code } | take all"#)
            .unwrap()
            .rows
            .clone();
        let hits_after = db
            .store
            .disk_engine_read()
            .unwrap()
            .hot_cache_stats()
            .sec_query_hits;
        assert_eq!(r1, r2);
        assert!(
            hits_after > hits_before,
            "expected HotTierCache sec_query_hits to advance"
        );
    }

    #[test]
    fn cold_chunked_insert_batch_stays_on_disk_and_reopens() {
        let dir = Temp(std::env::temp_dir().join(format!(
            "lin-cold-chunked-batch-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        )));
        let opts = crate::OpenOpts {
            cold: true,
            sync: crate::persist::SyncMode::Normal,
        };
        let mut db = Db::open_with(&dir.0, opts).unwrap();
        db.run("col big { id: text, grp: text, val: i64 }").unwrap();
        let seeds: Vec<String> = (0..40)
            .map(|i| format!(r#"{{ id: "seed-{i:02}", grp: "g0", val: {i} }}"#))
            .collect();
        db.run(&format!("insert big [{}]", seeds.join(",")))
            .unwrap();
        db.checkpoint().unwrap();
        db.close().unwrap();

        let mut db = Db::open_with(&dir.0, opts).unwrap();
        db.quotas.max_rows = 2_000_000;
        assert!(db.store.is_disk_backed("big"));

        // 150_000 rows > COLD_WAL_CHUNK_ROWS (131_072), forcing multi-frame WAL commit
        // without promoting `big` into memory.
        let n = 150_000usize;
        let ids: Vec<Cell> = (0..n)
            .map(|i| Cell::from_text(&format!("b-{i:06}")))
            .collect();
        let grps: Vec<Cell> = (0..n)
            .map(|i| Cell::from_text(if i % 2 == 0 { "even" } else { "odd" }))
            .collect();
        let vals: Vec<i64> = (0..n).map(|i| i as i64).collect();
        let batch = crate::batch::RecordBatch {
            names: std::sync::Arc::from(["id".to_string(), "grp".to_string(), "val".to_string()]),
            cols: vec![
                crate::batch::Column::Cells(ids),
                crate::batch::Column::Cells(grps),
                crate::batch::Column::Int {
                    vals,
                    valid: crate::batch::Validity::all_valid(n),
                },
            ],
        };
        let done = db.insert_batch("big", &batch).unwrap();
        assert_eq!(done.n, n);
        assert!(
            db.store.is_disk_backed("big")
                && !db.store.disk_rows_materialized("big")
                && db.store.collections.get("big").is_none_or(Vec::is_empty),
            "cold table must not promote into RAM on chunked insert_batch"
        );
        assert_eq!(
            db.run("big | count").unwrap().rows[0].get("hits"),
            Some(&Cell::Int((n + 40) as i64))
        );
        db.close().unwrap();

        let mut reopened = Db::open_with(&dir.0, opts).unwrap();
        assert!(reopened.store.is_disk_backed("big"));
        assert_eq!(
            reopened.run("big | count").unwrap().rows[0].get("hits"),
            Some(&Cell::Int((n + 40) as i64))
        );
    }

    #[test]
    fn cold_lazy_search_and_hop_cursors_stay_unhydrated() {
        let dir = Temp(std::env::temp_dir().join(format!(
            "lin-cold-lazy-search-hop-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        )));
        let opts = crate::OpenOpts {
            cold: true,
            sync: crate::persist::SyncMode::Normal,
        };
        let mut db = Db::open_with(&dir.0, opts).unwrap();
        db.run(
            r#"
            insert docs { id: "d1", uri: "lin://a", title: "Alpha Rust", body: "columnar vector engine", layer: "raw" } with edge wikilink -> "d2"
            insert docs { id: "d2", uri: "lin://b", title: "Beta Storage", body: "mmap segment index", layer: "raw" }
            insert docs { id: "d3", uri: "lin://c", title: "Gamma Rust", body: "hybrid lexical vector search", layer: "raw" }
            "#,
        )
        .unwrap();
        let pad: Vec<String> = (4..45)
            .map(|i| format!(r#"{{ id: "d{i}", uri: "lin://p{i}", title: "Pad {i}", body: "filler document {i}", layer: "raw" }}"#))
            .collect();
        db.run(&format!("insert docs [{}]", pad.join(","))).unwrap();
        db.checkpoint().unwrap();
        db.close().unwrap();

        let db = Db::open_with(&dir.0, opts).unwrap();
        assert!(db.store.is_disk_backed("docs"));

        for q_src in [
            r#"docs | search lex "rust" | { id, title } | take 2"#,
            r#"docs | search "vector engine" | { id, title } | take 2"#,
            r#"docs | search vec "mmap segment" | { id, title } | take 2"#,
            r#"docs | id == "d1" | hop wikilink | { id, title } | take 5"#,
        ] {
            let crate::Stmt::Query(q) = crate::parse(q_src).unwrap() else {
                panic!("expected query");
            };
            let cur = crate::QueryCursor::open_db(&db, &q).unwrap();
            assert!(cur.is_lazy(), "expected lazy cursor for `{q_src}`");
            let rows: Vec<_> = cur.collect::<Result<Vec<_>, _>>().unwrap();
            assert!(!rows.is_empty(), "expected rows for `{q_src}`");
            assert!(
                !db.store.disk_rows_materialized("docs"),
                "`docs` materialized during `{q_src}`"
            );
        }
    }

    #[test]
    fn multi_sort_and_cold_unprojected_window_match_row_pipeline() {
        let dir = Temp(std::env::temp_dir().join(format!(
            "lin-cold-win-unproj-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        )));
        let opts = crate::OpenOpts {
            cold: true,
            sync: crate::persist::SyncMode::Normal,
        };
        let mut cold_db = Db::open_with(&dir.0, opts).unwrap();
        let mut hot_db = Db::empty();
        let recs: Vec<String> = (0..40)
            .map(|i| {
                format!(
                    r#"{{ id: "m{i:02}", dept: "{}", score: {} }}"#,
                    if i % 2 == 0 { "eng" } else { "ops" },
                    10 + (i % 5) * 10
                )
            })
            .collect();
        let setup = format!(
            "col metrics {{ id: text, dept: text, score: i64 }}\ninsert metrics [{}]",
            recs.join(",")
        );
        cold_db.run(&setup).unwrap();
        hot_db.run(&setup).unwrap();
        cold_db.checkpoint().unwrap();
        cold_db.close().unwrap();

        let mut cold_db = Db::open_with(&dir.0, opts).unwrap();
        assert!(cold_db.store.is_disk_backed("metrics"));

        let q = "metrics | window rank by dept sort score desc as rnk | sort rnk asc | sort id desc | take all";
        let cold_rows = cold_db.run(q).unwrap().into_rows();
        assert!(
            !cold_db.store.disk_rows_materialized("metrics"),
            "cold unprojected window should run columnar without hydrating `metrics`"
        );
        let hot_rows = hot_db.run(q).unwrap().into_rows();
        assert_eq!(cold_rows, hot_rows);
    }

    #[test]
    fn import_backup_into_checked_refuses_non_empty_without_overwrite() {
        let src_dir = Temp(std::env::temp_dir().join(format!(
            "lin-bkp-src-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        )));
        let dst_dir = Temp(std::env::temp_dir().join(format!(
            "lin-bkp-dst-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        )));
        std::fs::create_dir_all(&dst_dir.0).unwrap();
        let bkp_file = src_dir.0.join("out.backup");

        let mut db = Db::open_with(
            &src_dir.0,
            crate::OpenOpts {
                cold: false,
                sync: crate::persist::SyncMode::Normal,
            },
        )
        .unwrap();
        db.run(r#"insert docs { id: "b1", uri: "lin://b1", title: "Backup" }"#)
            .unwrap();
        db.export_backup(&bkp_file).unwrap();
        db.close().unwrap();

        std::fs::write(dst_dir.0.join("existing.txt"), b"keep").unwrap();
        let err = Db::import_backup_into_checked(&bkp_file, &dst_dir.0, false)
            .err()
            .expect("expected refusal on non-empty target dir");
        assert!(err.to_string().contains("refusing to overwrite"));
        assert!(dst_dir.0.join("existing.txt").exists());

        let mut imported = Db::import_backup_into_checked(&bkp_file, &dst_dir.0, true).unwrap();
        assert_eq!(imported.stats().docs, 1);
        imported.close().unwrap();
    }

    #[test]
    fn cold_zero_promote_docs_without_uri_and_nan_unique_key() {
        let dir = Temp(std::env::temp_dir().join(format!(
            "lin-p10-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        )));
        let opts = crate::OpenOpts {
            cold: true,
            sync: crate::persist::SyncMode::Normal,
        };
        let mut db = Db::open_with(&dir.0, opts).unwrap();
        let docs_seed: Vec<String> = (0..40)
            .map(|i| format!(r#"{{ id: "d{i:02}", uri: "lin://d{i:02}", title: "Doc {i}" }}"#))
            .collect();
        db.run(&format!("insert docs [{}]", docs_seed.join(",")))
            .unwrap();

        db.run("col floats { id: text, v: f64 }\nindex floats unique [v]")
            .unwrap();
        let floats_seed: Vec<String> = (0..40)
            .map(|i| format!(r#"{{ id: "f{i:02}", v: {}.5 }}"#, i))
            .collect();
        db.run(&format!("insert floats [{}]", floats_seed.join(",")))
            .unwrap();
        db.checkpoint().unwrap();
        db.close().unwrap();

        let mut db = Db::open_with(&dir.0, opts).unwrap();
        assert!(db.store.is_disk_backed("docs"));
        assert!(db.store.is_disk_backed("floats"));

        // Multiple docs without `uri` do not conflict and stay on the cold overlay!
        db.run(r#"insert docs { id: "no_uri_1", title: "A" }"#)
            .unwrap();
        db.run(r#"insert docs { id: "no_uri_2", title: "B" }"#)
            .unwrap();
        assert!(
            db.store.is_disk_backed("docs") && !db.store.disk_rows_materialized("docs"),
            "docs without uri must remain cold without promotion"
        );
        assert_eq!(
            db.run("docs | count").unwrap().scalar().unwrap(),
            Cell::Int(42)
        );

        // First NaN in unique float key succeeds on cold overlay; second NaN conflicts!
        let mut nan_batch = crate::batch::RecordBatch::with_capacity(
            std::sync::Arc::from([String::from("id"), String::from("v")]),
            1,
        );
        nan_batch.cols[0].push(Cell::from_text("nan1"));
        nan_batch.cols[1].push(Cell::Float(f64::NAN));
        db.insert_batch("floats", &nan_batch).unwrap();
        assert!(
            db.store.is_disk_backed("floats") && !db.store.disk_rows_materialized("floats"),
            "NaN unique-key insert must remain cold without promotion"
        );

        let mut nan_dup = crate::batch::RecordBatch::with_capacity(
            std::sync::Arc::from([String::from("id"), String::from("v")]),
            1,
        );
        nan_dup.cols[0].push(Cell::from_text("nan2"));
        nan_dup.cols[1].push(Cell::Float(f64::NAN));
        let err = db.insert_batch("floats", &nan_dup).unwrap_err();
        assert!(err.to_string().contains("unique index"));
    }

    #[test]
    fn cold_lazy_cursors_non_id_join_and_multihop_without_hydration() {
        let dir = Temp(std::env::temp_dir().join(format!(
            "lin-p32-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        )));
        let opts = crate::OpenOpts {
            cold: true,
            sync: crate::persist::SyncMode::Normal,
        };
        let mut cold_db = Db::open_with(&dir.0, opts).unwrap();
        let mut hot_db = Db::empty();

        let schema = "col accounts { id: text, code: text, tier: text }\ncol events { id: text, acct_code: text, amt: i64 }\nfk events.acct_code -> accounts.code";
        cold_db.run(schema).unwrap();
        hot_db.run(schema).unwrap();

        let accts: Vec<String> = (0..40)
            .map(|i| {
                format!(
                    r#"{{ id: "a{i:02}", code: "C{i:02}", tier: "t{}" }}"#,
                    i % 3
                )
            })
            .collect();
        let evs: Vec<String> = (0..40)
            .map(|i| {
                format!(
                    r#"{{ id: "e{i:02}", acct_code: "C{:02}", amt: {} }}"#,
                    i % 20,
                    i * 5
                )
            })
            .collect();
        let docs: Vec<String> = (4..40)
            .map(|i| format!(r#"{{ id: "d{i:02}", uri: "lin://d{i:02}", title: "Node {i}" }}"#))
            .collect();
        let data = format!(
            "insert accounts [{}]\ninsert events [{}]\ninsert docs {{ id: \"d00\", uri: \"lin://d00\", title: \"Node 0\" }} with edge wikilink -> \"d01\"\ninsert docs {{ id: \"d01\", uri: \"lin://d01\", title: \"Node 1\" }} with edge wikilink -> \"d02\"\ninsert docs {{ id: \"d02\", uri: \"lin://d02\", title: \"Node 2\" }} with edge wikilink -> \"d03\"\ninsert docs {{ id: \"d03\", uri: \"lin://d03\", title: \"Node 3\" }}\ninsert docs [{}]",
            accts.join(","),
            evs.join(","),
            docs.join(",")
        );
        cold_db.run(&data).unwrap();
        hot_db.run(&data).unwrap();
        cold_db.checkpoint().unwrap();
        cold_db.close().unwrap();

        let mut cold_db = Db::open_with(&dir.0, opts).unwrap();
        cold_db
            .run("fk events.acct_code -> accounts.code\ncol small_ev { id: text, acct_code: text }\nfk small_ev.acct_code -> accounts.code\ninsert small_ev [{ id: \"s1\", acct_code: \"C03\" }, { id: \"s2\", acct_code: \"C07\" }]")
            .unwrap();
        assert!(cold_db.store.is_disk_backed("accounts"));
        assert!(cold_db.store.is_disk_backed("events"));
        assert!(cold_db.store.is_disk_backed("docs"));

        // 1a. Cold DiskJoinCursor on non-`id` FK (`events.acct_code -> accounts.code`).
        let crate::Stmt::Query(q_join) = crate::parse(
            "events | join accounts on acct_code | pick { id, accounts.tier, amt } | take 10",
        )
        .unwrap() else {
            panic!("expected query");
        };
        let cur_join = cold_db.cursor(&q_join).unwrap();
        assert!(
            cur_join.is_lazy(),
            "expected lazy DiskJoinCursor for non-id FK"
        );
        let cur_rows: Vec<_> = cur_join.collect::<Result<Vec<_>, _>>().unwrap();
        let hot_rows = hot_db
            .run("events | join accounts on acct_code | pick { id, accounts.tier, amt } | take 10")
            .unwrap()
            .into_rows();
        assert_eq!(cur_rows, hot_rows);
        assert!(!cold_db.store.disk_rows_materialized("events"));
        assert!(!cold_db.store.disk_rows_materialized("accounts"));

        // 1b. Hot-left -> cold-right LazyJoinCursor on non-`id` FK (`small_ev.acct_code -> accounts.code`).
        let crate::Stmt::Query(q_lazy_join) = crate::parse(
            "small_ev | join accounts on acct_code | pick { id, accounts.tier } | take 10",
        )
        .unwrap() else {
            panic!("expected query");
        };
        let cur_lazy_join = cold_db.cursor(&q_lazy_join).unwrap();
        assert!(
            cur_lazy_join.is_lazy(),
            "expected lazy LazyJoinCursor for hot-left cold-right non-id FK"
        );
        let lazy_rows: Vec<_> = cur_lazy_join.collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(lazy_rows.len(), 2);
        assert!(!cold_db.store.disk_rows_materialized("accounts"));

        // 2. Cold multi-hop cursor (`hop wikilink depth=3`) without hydrating `docs`.
        let crate::Stmt::Query(q_hop) = crate::parse(
            r#"docs | id == "d00" | hop wikilink depth=3 | pick { id, title } | take all"#,
        )
        .unwrap() else {
            panic!("expected query");
        };
        let cur_hop = cold_db.cursor(&q_hop).unwrap();
        assert!(
            cur_hop.is_lazy(),
            "expected lazy DiskIdsCursor for depth-3 hop"
        );
        let hop_rows: Vec<_> = cur_hop.collect::<Result<Vec<_>, _>>().unwrap();
        let hot_hop = hot_db
            .run(r#"docs | id == "d00" | hop wikilink depth=3 | pick { id, title } | take all"#)
            .unwrap()
            .into_rows();
        assert_eq!(hop_rows, hot_hop);
        assert_eq!(hop_rows.len(), 3);
        assert!(!cold_db.store.disk_rows_materialized("docs"));
    }

    #[test]
    fn window_columnar_group_filter_without_and_sparse_rows() {
        let mut db = Db::empty();
        db.run("col items { id: text, grp: text, score: i64, note: text }")
            .unwrap();
        // Mix rows with `note` present and rows with `note` omitted!
        db.run(
            r#"insert items [
                { id: "i1", grp: "a", score: 30, note: "present" },
                { id: "i2", grp: "a", score: 10 },
                { id: "i3", grp: "b", score: 20, note: "also" },
                { id: "i4", grp: "b", score: 40 }
            ]"#,
        )
        .unwrap();

        // 1. Unprojected window over mixed-sparsity rows preserves absent vs present keys!
        let rows = db
            .run("items | window rank by grp sort score desc as rnk | sort id asc | take all")
            .unwrap()
            .into_rows();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].get("note").and_then(Cell::text), Some("present"));
        assert!(
            !rows[1].contains_key("note"),
            "absent field must stay absent"
        );
        assert_eq!(rows[0].get("rnk"), Some(&Cell::Int(1)));
        assert_eq!(rows[1].get("rnk"), Some(&Cell::Int(2)));

        // 2. Post-window filter + group (`count by`) + project via `run_batch` and `run`!
        let q_grp = "items | window rank by grp sort score desc as rnk | rnk <= 1 | count by grp";
        let prep = db.prepare(q_grp).unwrap();
        let batch_rows = prep.run_batch(&mut db).unwrap().to_rows();
        let eager_rows = db.run(q_grp).unwrap().into_rows();
        assert_eq!(batch_rows, eager_rows);
        assert_eq!(batch_rows.len(), 2);

        // 3. `without` after window.
        let q_wo = "items | window row_number by grp sort score desc as rn | without { note } | sort id asc | take all";
        let wo_rows = db.run(q_wo).unwrap().into_rows();
        assert!(
            wo_rows
                .iter()
                .all(|r| !r.contains_key("note") && r.contains_key("rn"))
        );
    }

    #[test]
    fn persisted_insert_batch_registers_direct_segment_and_exports_wal() {
        let primary_dir = Temp(std::env::temp_dir().join(format!(
            "lin-p41-pri-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        )));
        let follower_dir = Temp(std::env::temp_dir().join(format!(
            "lin-p41-fol-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        )));
        let opts = crate::OpenOpts {
            cold: true,
            sync: crate::persist::SyncMode::Normal,
        };
        let mut primary = Db::open_with(&primary_dir.0, opts).unwrap();
        let mut follower = Db::open_follower_with(&follower_dir.0, opts).unwrap();

        primary
            .run("col telemetry { id: text, host: text, latency: i64 }")
            .unwrap();
        let n = 5_000usize;
        let mut batch = crate::batch::RecordBatch::with_capacity(
            std::sync::Arc::from([
                String::from("id"),
                String::from("host"),
                String::from("latency"),
            ]),
            n,
        );
        for i in 0..n {
            batch.cols[0].push(Cell::from_text(format!("t{i:05}")));
            batch.cols[1].push(Cell::from_text(format!("h{}", i % 8)));
            batch.cols[2].push(Cell::Int(i as i64));
        }
        let done = primary.insert_batch("telemetry", &batch).unwrap();
        assert_eq!(done.n, n);
        assert!(
            primary.store.is_disk_backed("telemetry")
                && !primary.store.disk_rows_materialized("telemetry"),
            "5k insert_batch under Persist WAL should write an immutable cold segment directly"
        );
        assert!(
            primary
                .store
                .disk_engine_read()
                .is_some_and(|e| !e.table_has_dirty_overlay("telemetry")),
            "direct segment insert_batch must bypass the memtable overlay"
        );

        // Export WAL to an isolated follower directory (no shared `segments/` folder!).
        let wal = primary.export_wal_since(0).unwrap();
        follower.apply_wal(&wal).unwrap();
        assert_eq!(
            follower.run("telemetry | count").unwrap().scalar().unwrap(),
            Cell::Int(n as i64)
        );

        // Reopen primary without checkpointing to verify `Pack::RegisterSegment` WAL replay!
        drop(primary);
        let mut reopened = Db::open_with(&primary_dir.0, opts).unwrap();
        assert!(reopened.store.is_disk_backed("telemetry"));
        assert_eq!(
            reopened.run("telemetry | count").unwrap().scalar().unwrap(),
            Cell::Int(n as i64)
        );
        reopened.close().unwrap();
        follower.close().unwrap();
    }

    /// Regression: the chunked-commit error path (`durable_commit_batch_or_chunks`) must
    /// truncate the WAL *durably* via `truncate_log_with_sync`. The old code used a bare
    /// `set_len` without fsync, so a crash could lose the rollback itself and resurrect a
    /// torn prefix of a batch the caller was told had failed. The injected partial append
    /// leaves real garbage bytes past the saved length, so the rollback truncate must
    /// actually run (and fsync), which shows up as a successful `SyncData` on the WAL
    /// after the injected failure in the [`FaultFs`] operation log.
    #[test]
    fn durable_commit_batch_or_chunks_rollback_truncates_wal_durably() {
        use crate::persist::{FaultErrorKind, FaultFs, FaultOp, FaultRule};
        let dir = Temp(std::env::temp_dir().join(format!(
            "lin-chunkrb-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        )));
        let fs = FaultFs::new();
        let _guard = FaultFs::attach_dir(&dir.0, &fs);
        let mut db = Db::open(&dir.0).unwrap(); // SyncMode::Full
        db.run(r#"insert docs { id: "base", uri: "s://base", title: "Base", body: "base" }"#)
            .unwrap();
        let base_gen = db.r#gen();

        // One oversized frame (> the 8 MiB single-frame cap) exercises the chunking path;
        // the injected partial append writes 64 real bytes past the saved length and fails.
        let big_body = "x".repeat(9 * 1024 * 1024);
        let record = Record {
            fields: vec![
                ("id".into(), Value::String("big-1".into())),
                ("uri".into(), Value::String("s://big-1".into())),
                ("title".into(), Value::String("Big".into())),
                ("body".into(), Value::String(big_body.into())),
            ],
        };
        let pack = crate::persist::Pack::Insert {
            collection: "docs".to_string(),
            row: record_row(&record, 0),
            edges: Vec::new(),
        };
        fs.clear_operation_log();
        fs.add_rule(FaultRule::once(
            FaultOp::Append,
            FaultErrorKind::PartialWrite(64),
        ));
        let err = db
            .durable_commit_batch_or_chunks(pack, base_gen)
            .expect_err("injected partial WAL append must fail the commit");
        assert!(
            err.message.contains("PartialWrite"),
            "unexpected error: {err}"
        );
        assert_eq!(db.r#gen(), base_gen, "generation must roll back");

        // The regression assertion: the rollback truncate fsyncs the WAL. The old
        // `let _ = p.log.set_len(...)` rollback logged no SyncData at all.
        let ops = fs.operation_log();
        let injected_pos = ops
            .iter()
            .position(|e| e.op == FaultOp::Append && e.injected.is_some())
            .expect("injected Append must appear in the operation log");
        let rollback_synced = ops[injected_pos + 1..].iter().any(|e| {
            e.op == FaultOp::SyncData
                && e.injected.is_none()
                && e.path.file_name().and_then(|n| n.to_str()) == Some(crate::persist::LOG_NAME)
        });
        assert!(
            rollback_synced,
            "rollback truncate must fsync the WAL after a failed chunked commit (ops: {ops:?})"
        );

        // Live state and crash-reopen state contain only the baseline row.
        assert_eq!(
            db.run("docs | count").unwrap().scalar().unwrap(),
            Cell::Int(1)
        );
        drop(db);
        let mut reopened = Db::open(&dir.0).unwrap();
        assert_eq!(
            reopened.run("docs | count").unwrap().scalar().unwrap(),
            Cell::Int(1)
        );
        reopened.close().unwrap();
    }

    /// Regression: `recover_wal_after_sync_failure` must truncate the un-synced WAL tail
    /// *durably*; a bare `set_len` can be lost by the same class of crash that forced the
    /// recovery, resurrecting the un-synced frames on the next replay. Here the durable
    /// watermark is behind the real file length (as after a failed group-commit barrier
    /// on a live filesystem), so the truncate must fsync — visible as a successful
    /// `SyncData` on the WAL in the [`FaultFs`] operation log.
    #[test]
    fn recover_wal_after_sync_failure_truncates_wal_durably() {
        use crate::persist::{FaultFs, FaultOp};
        let dir = Temp(std::env::temp_dir().join(format!(
            "lin-rcvrb-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        )));
        let fs = FaultFs::new();
        let _guard = FaultFs::attach_dir(&dir.0, &fs);
        let mut db = Db::open(&dir.0).unwrap();
        db.run(r#"insert docs { id: "base", uri: "s://base", title: "Base", body: "base" }"#)
            .unwrap();
        let durable_bytes = db.persist.as_ref().unwrap().log_bytes;
        let base_gen = db.r#gen();

        // Simulate a group-commit wave whose barrier sync failed on a live filesystem:
        // un-synced bytes sit at the WAL tail past the durable watermark, and the
        // in-memory length was already advanced.
        {
            use std::io::Write as _;
            let p = db.persist.as_mut().unwrap();
            p.log.write_all(&[0xAB; 256]).unwrap();
            p.log_bytes += 256;
        }

        let sync_group = crate::exec::shared::WalSyncGroup::with_initial_log_bytes(durable_bytes);
        fs.clear_operation_log();
        crate::exec::shared::recover_wal_after_sync_failure(&mut db, &sync_group)
            .expect("recovery must succeed");

        // The old code did `p.log.set_len(durable_bytes)` with no fsync.
        let ops = fs.operation_log();
        assert!(
            ops.iter().any(|e| {
                e.op == FaultOp::SyncData
                    && e.injected.is_none()
                    && e.path.file_name().and_then(|n| n.to_str()) == Some(crate::persist::LOG_NAME)
            }),
            "recovery rollback truncate must fsync the WAL (ops: {ops:?})"
        );
        assert_eq!(db.r#gen(), base_gen);
        assert_eq!(db.persist.as_ref().unwrap().log_bytes, durable_bytes);
        let on_disk = std::fs::metadata(dir.0.join(crate::persist::LOG_NAME))
            .unwrap()
            .len();
        assert_eq!(on_disk, durable_bytes);
        assert_eq!(
            db.run("docs | count").unwrap().scalar().unwrap(),
            Cell::Int(1)
        );

        drop(db);
        let mut reopened = Db::open(&dir.0).unwrap();
        assert_eq!(
            reopened.run("docs | count").unwrap().scalar().unwrap(),
            Cell::Int(1)
        );
        reopened.close().unwrap();
    }

    #[test]
    fn column_text_and_dict_batch_wire_filter_group_and_catalog_soa() {
        use crate::batch::{Column, RecordBatch};

        // 1. Direct Column::Text & Column::Dict wire roundtrip + gather.
        let text_col = Column::from_strs([Some("alpha"), None, Some("gamma"), Some("alpha")]);
        assert!(matches!(text_col, Column::Text { .. }));
        let dict_col = Column::from_strs([Some("eu"), Some("us"), None, Some("eu")])
            .encode_dict()
            .expect("low-cardinality text encodes to Column::Dict");
        assert!(matches!(dict_col, Column::Dict { .. }));
        let batch = RecordBatch {
            names: std::sync::Arc::from(["name".to_string(), "region".to_string()]),
            cols: vec![text_col, dict_col],
        };
        let wire = batch.to_wire_bytes();
        let decoded = RecordBatch::from_wire_bytes(&wire).unwrap();
        assert!(matches!(decoded.cols[0], Column::Text { .. }));
        assert!(matches!(decoded.cols[1], Column::Dict { .. }));
        assert_eq!(decoded.cols[0].text_at(0), Some("alpha"));
        assert_eq!(decoded.cols[0].text_at(1), None);
        assert_eq!(decoded.cols[1].text_at(2), None);
        assert_eq!(decoded.cols[1].text_at(3), Some("eu"));

        // 2. Dynamic Catalog SoA (`enable_catalog_columns`) + `orders.total` Int/Float preservation.
        let mut db = Db::fixture();
        db.enable_catalog_columns(true);
        db.run("col metrics { id: text, region: text, val: i64 }")
            .unwrap();
        db.run(
            r#"insert metrics [
                { id: "m1", region: "eu", val: 10 },
                { id: "m2", region: "us", val: 25 },
                { id: "m3", region: "eu", val: 30 }
            ]"#,
        )
        .unwrap();
        let mb = db
            .run_batch("metrics | val >= 10 | pick { id, region, val } | take all")
            .unwrap();
        assert_eq!(mb.n(), 3);
        assert!(
            matches!(mb.cols[1], Column::Dict { .. }),
            "catalog SoA mirror should project text columns as Column::Dict"
        );
        let grp = db
            .run("metrics | sum val by region | sort region | take all")
            .unwrap()
            .into_rows();
        assert_eq!(grp.len(), 2);
        assert_eq!(grp[0].get("val"), Some(&Cell::Float(40.0)));
        assert_eq!(grp[1].get("val"), Some(&Cell::Float(25.0)));

        // Mixed Int & Float in orders.total reconstructed from orders_total_tag without row hydration.
        db.run(r#"insert users { id: "u1-ord", email: "u1-ord@example.com" }"#)
            .unwrap();
        db.run(
            r#"insert orders [
                { id: "oi1", user_id: "u1-ord", total: 100 },
                { id: "of1", user_id: "u1-ord", total: 42.5 }
            ]"#,
        )
        .unwrap();
        let ob = db
            .run("orders | id == \"oi1\" or id == \"of1\" | sort id | pick { id, total }")
            .unwrap()
            .into_rows();
        assert_eq!(ob[0].get("total"), Some(&Cell::Float(42.5)));
        assert_eq!(ob[1].get("total"), Some(&Cell::Int(100)));
    }

    #[test]
    fn shared_db_interactive_transactions_coalesce_group_commit_syncs() {
        use crate::SharedDb;
        use std::sync::{Arc, Barrier};

        let dir = Temp(std::env::temp_dir().join(format!(
            "lin-shared-tx-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        )));
        let _ = std::fs::create_dir_all(&dir.0);
        let shared = SharedDb::open(&dir.0).unwrap();
        shared
            .execute("col ledger { id: text, owner: text, amount: i64 }")
            .unwrap();

        let setup_syncs = shared.group_sync_count();
        let workers = 12usize;
        let barrier = Arc::new(Barrier::new(workers + 1));
        std::thread::scope(|s| {
            for t in 0..workers {
                let sh = shared.clone();
                let bar = Arc::clone(&barrier);
                s.spawn(move || {
                    bar.wait();
                    let mut tx = sh.transaction().unwrap();
                    tx.execute(&format!(
                        r#"insert ledger {{ id: "tx-{t:02}", owner: "u{t}", amount: {} }}"#,
                        (t as i64 + 1) * 10
                    ))
                    .unwrap();
                    // Read-your-own-writes inside the interactive transaction:
                    let cnt = tx
                        .scalar(&format!(r#"ledger | id == "tx-{t:02}" | count"#))
                        .unwrap();
                    assert_eq!(cnt, Cell::Int(1));
                    tx.commit().unwrap();
                });
            }
            // One explicit rollback participant:
            let sh = shared.clone();
            let bar = Arc::clone(&barrier);
            s.spawn(move || {
                bar.wait();
                let mut tx = sh.transaction().unwrap();
                tx.execute(r#"insert ledger { id: "tx-aborted", owner: "bad", amount: 999 }"#)
                    .unwrap();
                tx.rollback().unwrap();
            });
        });

        let syncs = shared.group_sync_count() - setup_syncs;
        assert!(
            (1..=workers as u64).contains(&syncs),
            "expected positive group sync count <= {workers}, got {syncs}"
        );
        assert_eq!(
            shared.run_read("ledger | count").unwrap().scalar().unwrap(),
            Cell::Int(workers as i64)
        );
        assert_eq!(
            shared
                .run_read(r#"ledger | id == "tx-aborted" | count"#)
                .unwrap()
                .scalar()
                .unwrap(),
            Cell::Int(0)
        );

        // Simulate abrupt power loss (copy files without calling close/checkpoint) and verify durability!
        let crash_dir = Temp(std::env::temp_dir().join(format!(
            "lin-shared-tx-crash-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        )));
        let _ = std::fs::create_dir_all(&crash_dir.0);
        for entry in std::fs::read_dir(&dir.0).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_file() && entry.file_name() != "LOCK" {
                std::fs::copy(entry.path(), crash_dir.0.join(entry.file_name())).unwrap();
            }
        }
        let mut recovered = Db::open(&crash_dir.0).unwrap();
        assert_eq!(
            recovered.run("ledger | count").unwrap().scalar().unwrap(),
            Cell::Int(workers as i64)
        );
        let expected_sum: i64 = (1..=workers as i64).map(|k| k * 10).sum();
        assert_eq!(
            recovered
                .run("ledger | sum amount")
                .unwrap()
                .scalar()
                .unwrap(),
            Cell::Float(expected_sum as f64)
        );
        recovered.close().unwrap();
        shared.close().unwrap();
    }

    #[test]
    fn parallel_and_sequential_exact_sum_chunk_bit_parity() {
        use crate::ast::Field;
        let n = 70_000usize; // > PAR_AGG_MIN_ROWS (65_536) across multiple 16_384-row chunks
        let shape = Row::shape_of(&["grp", "v"]);
        let mut rows = Vec::with_capacity(n);
        for i in 0..n {
            let val = match i % 4 {
                0 => 1.0e16,
                1 => (i as f64) * 1.0e-5 + 0.125,
                2 => -1.0e16,
                _ => -0.0625,
            };
            let grp = if i % 2 == 0 { "even" } else { "odd" };
            rows.push(Row::from_parts(
                Arc::clone(&shape),
                [Cell::text_arc(grp), Cell::Float(val)],
            ));
        }

        // Reference chunked ExactSum at PAR_AGG_CHUNK_ROWS = 16_384:
        let mut ref_total = crate::exact_sum::ExactSum::default();
        for chunk in rows.chunks(crate::exec::agg::PAR_AGG_CHUNK_ROWS) {
            let mut part = crate::exact_sum::ExactSum::default();
            for r in chunk {
                part.add_cell(r.get("v"));
            }
            ref_total.merge(part);
        }

        let got_sum = crate::exec::agg::agg_sum_filtered(
            &rows,
            None,
            0,
            &Field::name("v"),
            None,
            64 * 1024 * 1024,
            false,
        )
        .unwrap();
        let got_bits = got_sum[0].get("v").unwrap().as_f64().unwrap().to_bits();
        assert_eq!(
            got_bits,
            ref_total.value().to_bits(),
            "agg_sum_filtered must match PAR_AGG_CHUNK_ROWS chunked ExactSum bit-for-bit"
        );

        let got_grp = crate::exec::agg::agg_sum_filtered(
            &rows,
            None,
            0,
            &Field::name("v"),
            Some(&Field::name("grp")),
            64 * 1024 * 1024,
            false,
        )
        .unwrap();
        assert_eq!(got_grp.len(), 2);
        let mut ref_even = crate::exact_sum::ExactSum::default();
        for chunk in rows.chunks(crate::exec::agg::PAR_AGG_CHUNK_ROWS) {
            let mut p = crate::exact_sum::ExactSum::default();
            for (idx, r) in chunk.iter().enumerate() {
                if idx % 2 == 0 {
                    p.add_cell(r.get("v"));
                }
            }
            ref_even.merge(p);
        }
        let even_bits = got_grp[0].get("v").unwrap().as_f64().unwrap().to_bits();
        assert_eq!(even_bits, ref_even.value().to_bits());
    }

    #[test]
    fn materialized_summarize_view_incremental_append_and_rebuild_on_update() {
        let mut db = Db::fixture();
        let mut oracle = Db::fixture();
        let ddl = "col sales { id: text, region: text, user_id: text, amount: i64, ts: time }";
        db.run(ddl).unwrap();
        oracle.run(ddl).unwrap();

        let seed = r#"insert sales [
            { id: "s1", region: "eu", user_id: "u1", amount: 100, ts: timestamp(60000) },
            { id: "s2", region: "us", user_id: "u2", amount: 250, ts: timestamp(65000) },
            { id: "s3", region: "eu", user_id: "u1", amount: 50, ts: timestamp(70000) }
        ]"#;
        db.run(seed).unwrap();
        oracle.run(seed).unwrap();

        let q = "sales | summarize { cnt: count(), rev: sum(amount), uniq_u: dcount(user_id) } by region, bin(ts, 1m) | sort region asc | take all";
        db.create_materialized_view("sales_rollup", q).unwrap();
        let s0 = db.materialized_view_stats("sales_rollup").unwrap();
        assert_eq!(s0.full_rebuilds, 1);
        assert_eq!(s0.incremental_refreshes, 0);

        // Repeat query hits cached result without scanning:
        let r_cached = db.run(q).unwrap().into_rows();
        let r_oracle = oracle.run(q).unwrap().into_rows();
        assert_eq!(r_cached, r_oracle);
        let s1 = db.materialized_view_stats("sales_rollup").unwrap();
        assert_eq!(s1.cache_hits, 1);
        assert_eq!(s1.full_rebuilds, 1);

        // Pure append updates view incrementally (`incremental_refreshes == 1`, `full_rebuilds == 1`):
        let delta = r#"insert sales [
            { id: "s4", region: "eu", user_id: "u3", amount: 400, ts: timestamp(80000) },
            { id: "s5", region: "apac", user_id: "u9", amount: 90, ts: timestamp(130000) }
        ]"#;
        db.run(delta).unwrap();
        oracle.run(delta).unwrap();

        let r_inc = db.run(q).unwrap().into_rows();
        assert_eq!(r_inc, oracle.run(q).unwrap().into_rows());
        let s2 = db.materialized_view_stats("sales_rollup").unwrap();
        assert_eq!(s2.incremental_refreshes, 1);
        assert_eq!(s2.full_rebuilds, 1);

        // In-place update bumps rewrite_epoch -> safe full rebuild matching oracle:
        let upd = r#"update sales[id == "s1"] cas each { amount: 900 }"#;
        db.run(upd).unwrap();
        oracle.run(upd).unwrap();
        let r_reb = db.run(q).unwrap().into_rows();
        assert_eq!(r_reb, oracle.run(q).unwrap().into_rows());
        let s3 = db.materialized_view_stats("sales_rollup").unwrap();
        assert_eq!(s3.full_rebuilds, 2);
    }

    #[test]
    fn interval_overlap_index_accelerates_time_range_queries_and_matches_scan() {
        let mut indexed = Db::fixture();
        let mut scan_oracle = Db::fixture();
        let ddl = "col spans { id: text, service: text, start_ts: i64, end_ts: i64 }";
        indexed.run(ddl).unwrap();
        scan_oracle.run(ddl).unwrap();

        let mut bulk = String::from("insert spans [");
        for i in 0..800 {
            if i > 0 {
                bulk.push(',');
            }
            let st = i * 100;
            let en = st + 250 + (i % 7) * 80;
            let svc = if i % 2 == 0 { "auth" } else { "billing" };
            bulk.push_str(&format!(
                r#"{{ id: "sp-{i:04}", service: "{svc}", start_ts: {st}, end_ts: {en} }}"#
            ));
        }
        bulk.push(']');
        indexed.run(&bulk).unwrap();
        scan_oracle.run(&bulk).unwrap();

        indexed
            .create_interval_index("spans", "start_ts", "end_ts")
            .unwrap();
        indexed.enable_catalog_columns(true);

        // Append tail rows after index creation:
        let tail = r#"insert spans [
            { id: "sp-tail1", service: "auth", start_ts: 40050, end_ts: 40900 },
            { id: "sp-tail2", service: "billing", start_ts: 10, end_ts: 99999 }
        ]"#;
        indexed.run(tail).unwrap();
        scan_oracle.run(tail).unwrap();

        for q in [
            "spans | start_ts <= 40500 and end_ts >= 40200 | sort id asc | take all",
            r#"spans | start_ts < 40500 and end_ts > 40200 and service == "auth" | pick { id, start_ts, end_ts } | sort id asc | take all"#,
        ] {
            let got = indexed.run(q).unwrap().into_rows();
            let want = scan_oracle.run(q).unwrap().into_rows();
            assert_eq!(got, want, "mismatch on interval query: {q}");
            assert!(!got.is_empty());
        }

        let direct = indexed
            .query_interval_overlap("spans", "start_ts", "end_ts", 40200, 40500)
            .unwrap();
        let want_direct = scan_oracle
            .run("spans | start_ts <= 40500 and end_ts >= 40200 | take all")
            .unwrap()
            .into_rows();
        assert_eq!(direct, want_direct);
    }

    #[test]
    fn repair_catalog_hash_and_strict_embed_dim_policy() {
        // 1. Db::repair_catalog_hash fixes legacy/mismatched catalog_hash in snapshot & head.
        let dir = Temp(std::env::temp_dir().join(format!(
            "lin-cat-repair-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        )));
        let _ = std::fs::create_dir_all(&dir.0);
        {
            let mut db = Db::open(&dir.0).unwrap();
            db.run("col custom { id: text, v: i64 }").unwrap();
            db.run(r#"insert custom { id: "c1", v: 42 }"#).unwrap();
            db.checkpoint().unwrap();
            db.run(r#"insert custom { id: "c2", v: 99 }"#).unwrap();
        }
        // Overwrite `head` with a simulated pre-2026-11-14 catalog_hash:
        let mut head = crate::persist::read_head(&dir.0).unwrap().unwrap();
        head.catalog_hash = "h:00000000deadbeef".to_string();
        crate::persist::write_head(&dir.0, &head).unwrap();

        let err = Db::open(&dir.0)
            .err()
            .expect("stale catalog_hash must fail open");
        assert!(err.to_string().contains("catalog_hash mismatch"), "{err}");

        let repaired_hash = Db::repair_catalog_hash(&dir.0).unwrap();
        assert!(repaired_hash.starts_with("h:"));
        let mut reopened = Db::open(&dir.0).unwrap();
        assert_eq!(
            reopened.run("custom | sum v").unwrap().scalar().unwrap(),
            Cell::Float(141.0)
        );
        reopened.close().unwrap();

        // 2. Embedder::dim() policy (`LIN-0504`): strict_embed_dim rejects mismatched vectors.
        struct BadDimEmbedder;
        impl crate::embed::Embedder for BadDimEmbedder {
            fn id(&self) -> &str {
                "bad/16"
            }
            fn dim(&self) -> usize {
                16
            }
            fn embed(&self, _: &str) -> Arc<[f32]> {
                Arc::from([1.0f32, 0.0, 0.0, 0.0]) // len 4 != dim 16
            }
        }
        let mut db_relaxed = Db::empty().with_embedder(Arc::new(BadDimEmbedder));
        assert!(!db_relaxed.strict_embed_dim());
        db_relaxed
            .run(r#"insert docs { uri: "raw://ok", title: "Allowed when relaxed", layer: "raw" }"#)
            .unwrap();

        let mut db_strict = Db::empty()
            .with_embedder(Arc::new(BadDimEmbedder))
            .with_strict_embed_dim(true);
        assert!(db_strict.strict_embed_dim());
        let err = db_strict
            .run(r#"insert docs { uri: "raw://bad", title: "Rejected when strict", layer: "raw" }"#)
            .unwrap_err();
        assert!(
            err.to_string().contains("dimension mismatch"),
            "expected dimension mismatch error, got: {err}"
        );

        // 3. Retained `encode_buf` cap (`LIN-0101`): oversized commits shrink back <= 1 MiB.
        let cap_dir = Temp(std::env::temp_dir().join(format!(
            "lin-enc-cap-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        )));
        let _ = std::fs::create_dir_all(&cap_dir.0);
        let mut cap_db = Db::open_with(
            &cap_dir.0,
            crate::OpenOpts {
                sync: crate::SyncMode::Normal,
                cold: false,
            },
        )
        .unwrap();
        let big_body = "x".repeat(2 * 1024 * 1024);
        cap_db
            .run(&format!(
                r#"insert docs {{ uri: "raw://big", title: "Big", layer: "raw", body: "{big_body}" }}"#
            ))
            .unwrap();
        assert!(
            cap_db.persist.as_ref().unwrap().encode_buf.capacity() <= 1024 * 1024,
            "retained encode_buf capacity must be bounded <= 1 MiB after oversized commit"
        );
        cap_db.close().unwrap();
    }
}
