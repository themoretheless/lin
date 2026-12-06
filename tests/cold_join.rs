//! Cold-tier joins on a non-`id` key against the in-memory tier on the same data, for the
//! key sets the `key in [...]` pushdown does not cover: integer keys and more distinct
//! text keys than it accepts.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use lin::Db;

static SEQ: AtomicU64 = AtomicU64::new(0);

fn tmp() -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!("lin-cold-join-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

fn norm(db: &mut Db, q: &str) -> Vec<String> {
    let handle = db.run(q).unwrap();
    let mut out: Vec<String> = handle
        .rows
        .iter()
        .map(|r| {
            r.iter()
                .map(|(k, c)| match (c.text(), c.as_f64()) {
                    (Some(t), _) => format!("{k}={t}"),
                    (None, Some(n)) => format!("{k}={n}"),
                    _ => format!("{k}={c:?}"),
                })
                .collect::<Vec<_>>()
                .join(";")
        })
        .collect();
    out.sort();
    out
}

fn insert_all(db: &mut Db, collection: &str, n: usize, row: impl Fn(usize) -> String) {
    for chunk in 0..n.div_ceil(1000) {
        let mut src = format!("insert {collection} [");
        for i in (chunk * 1000)..((chunk + 1) * 1000).min(n) {
            if i > chunk * 1000 {
                src.push(',');
            }
            src.push_str(&row(i));
        }
        src.push(']');
        db.run(&src).unwrap();
    }
}

const PARENTS: usize = 12_000;
const CHILDREN: usize = 9_000;

/// `num` is an integer key with two parents per value; `code` is a text key that is
/// unique per parent, so it is stored as plain text rather than dictionary codes.
fn seed(db: &mut Db) {
    db.run(
        "col parents { id: text, num: i64, code: text, label: text }\n\
         col kids { id: text, pnum: i64, pcode: text, n: i64 }",
    )
    .unwrap();
    insert_all(db, "parents", PARENTS, |i| {
        let num = if i % 50 == 49 { String::new() } else { format!(", num: {}", i % 6000) };
        format!(r#"{{ id: "p{i}"{num}, code: "code-{i}-{}", label: "L{i}" }}"#, i * 7919)
    });
    insert_all(db, "kids", CHILDREN, |i| {
        // Some children point at keys no parent has, some have no key at all.
        let pnum = if i % 40 == 39 { String::new() } else { format!(", pnum: {}", (i * 3) % 6500) };
        let j = (i * 5) % 13_000;
        format!(r#"{{ id: "c{i}"{pnum}, pcode: "code-{j}-{}", n: {i} }}"#, j * 7919)
    });
    // Declared after the load: the join key comes from the declaration, and an insert
    // under it would refuse the children whose key no parent has.
    db.run("fk kids.pnum -> parents.num\nfk kids.pcode -> parents.code").unwrap();
}

#[test]
fn cold_join_on_integer_and_large_text_key_sets_matches_in_memory() {
    let cold_dir = tmp();
    let opts = || lin::OpenOpts {
        sync: lin::SyncMode::Normal,
        cold: true,
    };
    {
        let mut db = Db::open_with(&cold_dir, opts()).unwrap();
        seed(&mut db);
        db.checkpoint().unwrap();
        db.close().unwrap();
    }
    // `fk` is a session-only declaration: the session declares it again after reopen.
    let mut cold = Db::open_with(&cold_dir, opts()).unwrap();
    cold.run("fk kids.pnum -> parents.num\nfk kids.pcode -> parents.code").unwrap();
    let mut hot = Db::empty();
    seed(&mut hot);
    assert!(cold.store.is_disk_backed("parents"));

    let queries = [
        // Integer key.
        "kids | n < 300 | join parents on pnum | take all",
        "kids | n < 300 | join parents on pnum | { id, parents.label } | take all",
        "kids | n >= 8900 | join left parents on pnum | take all",
        "kids | join parents on pnum | take all",
        // Text key, more distinct values than the `in [...]` pushdown takes.
        "kids | join parents on pcode | take all",
        "kids | n < 6000 | join left parents on pcode | take all",
        // Text key, few values: the pushdown path, for comparison.
        "kids | n < 50 | join parents on pcode | take all",
    ];
    for phase in ["segments only", "with overlay"] {
        if phase == "with overlay" {
            for db in [&mut cold, &mut hot] {
                db.run(
                    r#"insert parents [
                        { id: "px1", num: 6400, code: "code-12500-98987500", label: "late one" },
                        { id: "px2", num: 12, code: "late-code", label: "late two" }
                    ]"#,
                )
                .unwrap();
                db.run(r#"update parents[id == "p30"] cas each { num: 6450, label: "moved" }"#).unwrap();
                // A referenced parent cannot be deleted: remove its kids first.
                let code = db.run(r#"parents | id == "p45" | { code }"#).unwrap().rows[0]
                    .get("code").and_then(|c| c.text()).unwrap().to_string();
                let _ = db.run(&format!(r#"delete kids[pcode == "{code}"] cas each"#));
                db.run(r#"delete parents[id == "p45"] cas each"#).unwrap();
            }
            assert!(cold.store.is_disk_backed("parents"), "overlay DML promoted parents");
        }
        for q in queries {
            let c = norm(&mut cold, q);
            let h = norm(&mut hot, q);
            assert!(!c.is_empty(), "{q} ({phase})");
            assert_eq!(c.len(), h.len(), "row count for {q} ({phase})");
            assert_eq!(c, h, "{q} ({phase})");
        }
    }
    assert!(cold.store.is_disk_backed("parents"), "join promoted parents");
}

const INVOICES: usize = 12_000;
const CUSTOMERS: usize = 1_000;

/// `invoices`/`cust_id` avoids the `docs`/`orders` names whose cold checkpoint adds index fields
/// on its own, so the secondary index here comes only from the declaration.
fn seed_invoices(db: &mut Db, indexed: bool) {
    db.run(
        "col customers { id: text, email: text }\n\
         col invoices { id: text, cust_id: text, total: i64 }",
    )
    .unwrap();
    if indexed {
        db.run("index invoices [cust_id]").unwrap();
    }
    insert_all(db, "customers", CUSTOMERS, |i| {
        format!(r#"{{ id: "c-{i}", email: "c{i}@b.dev" }}"#)
    });
    insert_all(db, "invoices", INVOICES, |i| {
        format!(
            r#"{{ id: "i-{i}", cust_id: "c-{}", total: {} }}"#,
            i % CUSTOMERS,
            (i % 200) + 1
        )
    });
    // Declared after the load, and again after reopen: `fk` is session-only.
    db.run("fk invoices.cust_id -> customers.id").unwrap();
}

fn has_segment_index(dir: &std::path::Path, field: &str) -> bool {
    let want = format!("sec_{field}.ht");
    let Ok(segs) = fs::read_dir(dir.join("segments")) else {
        return false;
    };
    for seg in segs.flatten() {
        let Ok(files) = fs::read_dir(seg.path()) else {
            continue;
        };
        if files
            .flatten()
            .any(|f| f.file_name().to_string_lossy() == want)
        {
            return true;
        }
    }
    false
}

/// The cold equality seek reads the segment's secondary index, so an indexed cold database must
/// answer identically to an unindexed one on the same data, both with segments only and with an
/// overlay on top, where the join dimension cache is keyed by the overlay epoch.
#[test]
fn cold_index_seek_and_join_match_unindexed_cold_tier() {
    let indexed_dir = tmp();
    let plain_dir = tmp();
    let opts = || lin::OpenOpts {
        sync: lin::SyncMode::Normal,
        cold: true,
    };
    for (dir, indexed) in [(&indexed_dir, true), (&plain_dir, false)] {
        let mut db = Db::open_with(dir, opts()).unwrap();
        seed_invoices(&mut db, indexed);
        db.checkpoint().unwrap();
        db.close().unwrap();
    }
    let mut indexed = Db::open_with(&indexed_dir, opts()).unwrap();
    let mut plain = Db::open_with(&plain_dir, opts()).unwrap();
    for db in [&mut indexed, &mut plain] {
        db.run("fk invoices.cust_id -> customers.id").unwrap();
        assert!(db.store.is_disk_backed("invoices"));
        assert!(db.store.is_disk_backed("customers"));
    }
    // Non-vacuity: the databases differ in exactly the declared index, and only the indexed one
    // carries it on disk, which is what the seek route reads.
    assert!(indexed
        .catalog
        .indexes_on("invoices")
        .iter()
        .any(|i| i.fields == ["cust_id"]));
    assert!(plain.catalog.indexes_on("invoices").is_empty());
    assert!(has_segment_index(&indexed_dir, "cust_id"));
    assert!(!has_segment_index(&plain_dir, "cust_id"));

    let queries = [
        r#"invoices | cust_id == "c-42" | { id, cust_id, total } | take all"#,
        r#"invoices | cust_id == "c-zzzz" | { id, cust_id, total } | take all"#,
        r#"invoices | cust_id == "c-42" | join customers on cust_id | { id, customers.email, total } | take all"#,
        r#"invoices | join customers on cust_id | { id, customers.email, total } | take all"#,
        r#"invoices | total > 150 | join customers on cust_id | { id, customers.email, total } | take all"#,
        r#"invoices | cust_id == "c-42" | join left customers on cust_id | { id, customers.email } | take all"#,
    ];
    for phase in ["segments only", "with overlay"] {
        if phase == "with overlay" {
            for db in [&mut indexed, &mut plain] {
                db.run(
                    r#"insert invoices [
                        { id: "ix1", cust_id: "c-42", total: 5 },
                        { id: "ix2", cust_id: "c-7", total: 6 }
                    ]"#,
                )
                .unwrap();
                db.run(r#"update invoices[id == "i-30"] cas each { cust_id: "c-7", total: 999 }"#)
                    .unwrap();
                db.run(r#"delete invoices[id == "i-45"] cas each"#).unwrap();
            }
            for db in [&mut indexed, &mut plain] {
                assert!(
                    db.store.is_disk_backed("invoices"),
                    "overlay DML promoted invoices"
                );
            }
        }
        for q in queries {
            let a = norm(&mut indexed, q);
            let b = norm(&mut plain, q);
            assert_eq!(a.len(), b.len(), "row count for {q} ({phase})");
            assert_eq!(a, b, "{q} ({phase})");
        }
        assert!(
            !norm(&mut indexed, queries[0]).is_empty(),
            "seek answer must not be empty ({phase})"
        );
    }
    for db in [&mut indexed, &mut plain] {
        assert!(db.store.is_disk_backed("invoices"), "join promoted invoices");
    }
}

#[test]
fn cold_preloaded_join_mixed_numeric_equality_matches_unindexed() {
    let indexed_dir = tmp();
    let plain_dir = tmp();
    let opts = || lin::OpenOpts {
        sync: lin::SyncMode::Normal,
        cold: true,
    };
    for (dir, indexed) in [(&indexed_dir, true), (&plain_dir, false)] {
        let mut db = Db::open_with(dir, opts()).unwrap();
        db.run(
            "col devices { id: text, label: text }\n\
             col measurements { id: text, device_id: text, units: i64, amount: f64 }",
        )
        .unwrap();
        if indexed {
            db.run("index measurements [units]\nindex measurements [amount]").unwrap();
        }
        insert_all(&mut db, "devices", 32, |i| {
            format!(r#"{{ id: "d-{i}", label: "D{i}" }}"#)
        });
        insert_all(&mut db, "measurements", 32, |i| {
            format!(r#"{{ id: "m-{i}", device_id: "d-{i}", units: {i}, amount: {i}.0 }}"#)
        });
        db.run("fk measurements.device_id -> devices.id").unwrap();
        db.checkpoint().unwrap();
        db.close().unwrap();
    }
    let mut indexed = Db::open_with(&indexed_dir, opts()).unwrap();
    let mut plain = Db::open_with(&plain_dir, opts()).unwrap();
    for db in [&mut indexed, &mut plain] {
        db.run("fk measurements.device_id -> devices.id").unwrap();
        assert!(db.store.is_disk_backed("measurements"));
        assert!(db.store.is_disk_backed("devices"));
    }
    for field in ["units", "amount"] {
        assert!(has_segment_index(&indexed_dir, field), "{field}");
        assert!(!has_segment_index(&plain_dir, field), "{field}");
    }
    let expected = vec![lin::Row::from([
        ("id", lin::Cell::from("m-5")),
        ("units", lin::Cell::Int(5)),
        ("amount", lin::Cell::Float(5.0)),
        ("devices.label", lin::Cell::from("D5")),
    ])];
    for pred in ["units == 5.0", "amount == 5"] {
        let q = format!(
            "measurements | {pred} | join devices on device_id | \
             {{ id, units, amount, devices.label }} | take all"
        );
        let plain_rows = plain.run_batch(&q).unwrap().into_rows();
        let indexed_rows = indexed.run_batch(&q).unwrap().into_rows();
        assert_eq!(plain_rows, expected, "{q}");
        assert_eq!(indexed_rows, plain_rows, "{q}");
    }
    for db in [&mut indexed, &mut plain] {
        assert!(db.store.is_disk_backed("measurements"));
        assert!(db.store.is_disk_backed("devices"));
    }
}
