//! Bitmap posting lists are a performance claim, so this suite proves the claim instead of
//! restating it: a real `index` DDL over a low-cardinality column must (1) actually produce
//! `PostingList::Bitmap` in the live index, (2) answer queries identically to a brute-force
//! scan, and (3) keep reflecting inserts, updates and deletes through the bitmap.

use lin::Db;
use lin::index::PostingList;

fn low_card_db(rows: usize) -> Db {
    let mut db = Db::empty();
    db.run("col tasks { id: text, done: bool, region: text, done_scan: bool, region_scan: text, n: i64 }")
        .unwrap();
    let chunk = 500;
    for base in (0..rows).step_by(chunk) {
        let body: Vec<String> = (base..(base + chunk).min(rows))
            .map(|i| {
                let done = i % 2 == 0;
                format!(
                    r#"{{ id: "r{i}", done: {done}, region: "reg{}", done_scan: {done}, region_scan: "reg{}", n: {i} }}"#,
                    i % 4,
                    i % 4
                )
            })
            .collect();
        db.run(&format!("insert tasks [{}]", body.join(",")))
            .unwrap();
    }
    db.run("index tasks [done]").unwrap();
    db.run("index tasks [region]").unwrap();
    db
}

/// How many posting lists in the live index are bitmap-encoded, and how many are not.
fn bitmap_census(db: &Db, label: &str) -> (usize, usize) {
    let idx = db
        .store
        .indexes
        .get(label)
        .unwrap_or_else(|| panic!("index {label} missing"));
    let mut bitmaps = 0;
    let mut standard = 0;
    for list in idx.forward.values() {
        match list {
            PostingList::Bitmap(_) => bitmaps += 1,
            PostingList::Standard(_) => standard += 1,
        }
    }
    (bitmaps, standard)
}

fn count(db: &mut Db, q: &str) -> i64 {
    db.run(q)
        .unwrap()
        .rows
        .first()
        .and_then(|r| r.get("hits"))
        .and_then(|c| c.as_f64())
        .unwrap_or(0.0) as i64
}

#[test]
fn low_cardinality_index_really_switches_to_bitmaps() {
    let db = low_card_db(5_000);
    let (done_bitmaps, done_standard) = bitmap_census(&db, "tasks[done]");
    let (region_bitmaps, region_standard) = bitmap_census(&db, "tasks[region]");

    assert_eq!(done_bitmaps, 2, "bool column must have 2 bitmap keys");
    assert_eq!(done_standard, 0);
    assert_eq!(region_bitmaps, 4, "4 regions must all be bitmap keys");
    assert_eq!(region_standard, 0);
}

#[test]
fn bitmap_backed_answers_match_a_brute_force_scan() {
    let mut db = low_card_db(5_000);

    // Independent oracle: `region_scan`/`done_scan` carry identical values but no index, so
    // those predicates are answered by a plain column scan rather than a bitmap seek.
    for region in 0..4 {
        let indexed = count(
            &mut db,
            &format!(r#"tasks | region == "reg{region}" | count"#),
        );
        let scanned = count(
            &mut db,
            &format!(r#"tasks | region_scan == "reg{region}" | count"#),
        );
        assert_eq!(indexed, scanned, "region {region} disagrees with scan");
        assert_eq!(indexed, 1_250);
    }
    assert_eq!(count(&mut db, "tasks | done == true | count"), 2_500);
    assert_eq!(count(&mut db, "tasks | done == false | count"), 2_500);
    assert_eq!(
        count(&mut db, "tasks | done_scan == true | count"),
        count(&mut db, "tasks | done == true | count")
    );

    // Two bitmap lists intersected: still the scan answer.
    let both = count(
        &mut db,
        r#"tasks | done == true and region == "reg0" | count"#,
    );
    let both_scan = count(
        &mut db,
        r#"tasks | done_scan == true and region_scan == "reg0" | count"#,
    );
    assert_eq!(both, both_scan);
    assert_eq!(both, 1_250);

    // `in [...]` over bitmap keys unions whole words.
    let multi = count(&mut db, r#"tasks | region in ["reg0", "reg2"] | count"#);
    assert_eq!(multi, 2_500);
    assert_eq!(
        multi,
        count(
            &mut db,
            r#"tasks | region_scan in ["reg0", "reg2"] | count"#
        )
    );
}

#[test]
fn mutations_stay_visible_through_bitmap_postings() {
    let mut db = low_card_db(2_000);
    assert_eq!(count(&mut db, "tasks | done == true | count"), 1_000);
    assert_eq!(count(&mut db, r#"tasks | region == "reg0" | count"#), 500);

    // Update flips a key from one bitmap to another.
    db.run(r#"update tasks[id == "r0"] cas each { done: false }"#)
        .unwrap();
    assert_eq!(
        count(&mut db, "tasks | done == true | count"),
        999,
        "bitmap must lose the flipped position"
    );
    assert_eq!(count(&mut db, "tasks | done == false | count"), 1_001);
    let flipped = db.run(r#"tasks | id == "r0" | { done } | take 1"#).unwrap();
    assert_eq!(
        flipped.rows.first().and_then(|r| r.get("done").cloned()),
        Some(lin::Cell::Bool(false)),
        "the flipped row must still be reachable and carry the new value"
    );

    // A brand-new low-cardinality value grows a fresh bitmap list.
    db.run(r#"update tasks[id == "r1"] cas each { region: "reg9" }"#)
        .unwrap();
    assert_eq!(count(&mut db, r#"tasks | region == "reg9" | count"#), 1);
    assert_eq!(count(&mut db, r#"tasks | region == "reg1" | count"#), 499);

    // Delete removes the position from every bitmap that held it.
    db.run(r#"delete tasks[id == "r2"] cas each"#).unwrap();
    assert_eq!(count(&mut db, r#"tasks | region == "reg2" | count"#), 499);
    assert_eq!(count(&mut db, "tasks | done == true | count"), 998);
    assert_eq!(count(&mut db, "tasks | count"), 1_999);

    // Insert extends the bitmap domain; the new row is immediately searchable.
    db.run(r#"insert tasks [{ id: "rnew", done: true, region: "reg9", n: 9000 }]"#)
        .unwrap();
    assert_eq!(count(&mut db, r#"tasks | region == "reg9" | count"#), 2);
    assert_eq!(count(&mut db, "tasks | done == true | count"), 999);
    assert_eq!(count(&mut db, "tasks | count"), 2_000);
}

/// Same predicate against the unindexed mirror columns, so the answer comes from a scan.
fn scan_count(db: &mut Db, query: &str) -> i64 {
    count(
        db,
        &query
            .replace("region", "region_scan")
            .replace("done ", "done_scan "),
    )
}

#[test]
fn multi_key_union_counts_match_a_brute_force_scan() {
    // A rare value keeps a `Standard` posting next to the dense bitmap lists, so the union path has
    // to be right for mixed representations too.
    let mut db = low_card_db(2_000);
    db.run(
        r#"insert tasks [{ id: "x1", done: true, region: "rare", done_scan: true, region_scan: "rare", n: 9001 },
             { id: "x2", done: false, region: "rare", done_scan: false, region_scan: "rare", n: 9002 },
             { id: "x3", done: true, region: "rare", done_scan: true, region_scan: "rare", n: 9003 }]"#,
    )
    .unwrap();
    let (bitmaps, standard) = bitmap_census(&db, "tasks[region]");
    assert_eq!(
        (bitmaps, standard),
        (4, 1),
        "rare value must stay un-bitmapped"
    );

    for query in [
        r#"tasks | region in ["rare", "reg0"] | count"#,
        r#"tasks | region in ["reg0", "reg0"] | count"#,
        r#"tasks | region in ["nope", "reg1"] | count"#,
        r#"tasks | region in ["rare", "reg0", "reg2", "zzz"] | count"#,
        r#"tasks | region == "reg0" or region == "reg1" | count"#,
        r#"tasks | region == "rare" or region == "rare" | count"#,
    ] {
        let indexed = count(&mut db, query);
        assert_eq!(
            indexed,
            scan_count(&mut db, query),
            "union count disagrees with scan: {query}"
        );
    }
    assert_eq!(
        count(&mut db, r#"tasks | region in ["rare", "reg0"] | count"#),
        503
    );

    // Branches on *different* indexes do overlap and must not be summed: `reg0` is a subset of
    // `done == true` here, so a naive union would over-count.
    let overlap = r#"tasks | region == "reg0" or done == true | count"#;
    assert_eq!(count(&mut db, overlap), 1_002);
    assert_eq!(count(&mut db, overlap), scan_count(&mut db, overlap));

    // Mutation visibility through the union path.
    db.run(r#"update tasks[id == "x1"] cas each { region: "reg0", region_scan: "reg0" }"#)
        .unwrap();
    let two = r#"tasks | region in ["rare", "reg0"] | count"#;
    assert_eq!(count(&mut db, two), 503);
    assert_eq!(count(&mut db, two), scan_count(&mut db, two));
    db.run(r#"delete tasks[id == "r0"] cas each"#).unwrap();
    assert_eq!(count(&mut db, two), 502);

    // Materialization must agree with the same union count.
    assert_eq!(
        db.run(r#"tasks | region in ["rare", "reg0"] | { id } | take all"#)
            .unwrap()
            .rows
            .len(),
        502
    );
}

#[test]
fn planner_uses_the_bitmap_index_for_the_filter() {
    let mut db = low_card_db(5_000);
    let plan = db
        .explain_as(r#"tasks | region == "reg1" | count"#, None)
        .unwrap();
    assert!(
        plan.contains("tasks[region]"),
        "expected the region index in the plan, got:\n{plan}"
    );
}

#[test]
fn bitmap_survives_reopen_and_still_answers() {
    let dir = std::env::temp_dir().join(format!(
        "lin-bitmap-reopen-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    {
        let db = Db::open(&dir).unwrap();
        let mut db = db;
        db.run("col tasks { id: text, region: text }").unwrap();
        let body: Vec<String> = (0..1_200)
            .map(|i| format!(r#"{{ id: "r{i}", region: "reg{}" }}"#, i % 3))
            .collect();
        db.run(&format!("insert tasks [{}]", body.join(",")))
            .unwrap();
        db.run("index tasks [region]").unwrap();
        assert_eq!(bitmap_census(&db, "tasks[region]").0, 3);
    }
    let mut db = Db::open(&dir).unwrap();
    assert_eq!(count(&mut db, r#"tasks | region == "reg0" | count"#), 400);
    assert_eq!(count(&mut db, r#"tasks | region == "reg2" | count"#), 400);
    db.run("index tasks [region]").ok();
    let (bitmaps, _) = bitmap_census(&db, "tasks[region]");
    assert!(
        bitmaps > 0,
        "reindexed postings must promote back to bitmaps"
    );
    std::fs::remove_dir_all(&dir).ok();
}
