//! Qualification suite for Wave 1 FTS v3 (`LFTS`) & Redundant Self-Healing WAL (`LIN\x07`):
//! - `LIN\x07` rolling hash chain + dual `CRC32C + XXH32` splice/drop/swap detection;
//! - Reed-Solomon `RS(K, 2)` XOR + GF(2^8) single-frame & simultaneous dual-frame total wipe self-healing;
//! - Double-buffered sealed `head` + `head.bak` corruption & tampering recovery;
//! - Synchronous Dual-WAL directory mirroring & catastrophic primary wipe failover;
//! - `BM25F` + `Block-Max WAND` ranking, field boosts, live DML cache invalidation, `O(log V)` prefix & 3-gram index;
//! - Positional exact phrase (`"..."`) & bounded `NEAR/k` proximity search;
//! - UTF-8 contextual snippet highlighting;
//! - Zero-copy Cold `mmap` FTS v3 (`fts/<col>.seg` + `.seg.bak`) per-block `CRC32C` live failover & surgical `scrub_and_heal`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use lin::persist::{
    HEAD_NAME, LOG_MAGIC_CHAINED, LOG_NAME, SNAPSHOT_NAME, WAL_FEC_NAME, WalRedundancyConfig,
    heal_wal_dir, read_fec_file, read_head_redundant, verify_wal_chain,
};
use lin::{Bm25fConfig, Db, fts_seg_bak_path, fts_seg_path, highlight_snippet};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn tmp_dir(tag: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("lin-ftswal2-{tag}-{}-{ts}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn copy_crash_image(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for ent in fs::read_dir(src).unwrap() {
        let ent = ent.unwrap();
        let name = ent.file_name();
        let s = name.to_string_lossy();
        if s == "LOCK" || s == "FENCE" {
            continue;
        }
        let target = dst.join(&name);
        if ent.file_type().unwrap().is_dir() {
            copy_crash_image(&ent.path(), &target);
        } else {
            fs::copy(ent.path(), &target).unwrap();
        }
    }
}

fn split_raw_frames(bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 8 <= bytes.len() {
        if bytes[pos..].iter().all(|&b| b == 0) {
            break;
        }
        let len = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        if len == 0 || pos + 8 + len > bytes.len() {
            break;
        }
        out.push(bytes[pos..pos + 8 + len].to_vec());
        pos += 8 + len;
    }
    out
}

#[test]
fn wal_v7_hash_chain_detects_dropped_or_reordered_frames() {
    let dir = tmp_dir("chain");
    let cfg = WalRedundancyConfig {
        chained_v7: true,
        fec_stripe_frames: 0,
        double_head: true,
        mirror_dir: None,
    };

    let crash_dir = tmp_dir("chain-crash");
    {
        let mut db = Db::open_with_redundancy(&dir, cfg.clone()).unwrap();
        for i in 0..8 {
            db.run(&format!(
                r#"insert docs {{ uri: "raw://c/{i}", title: "Chain doc {i}", layer: "raw", body: "entry {i}" }}"#
            ))
            .unwrap();
        }
        let audit = db.verify_wal_chain().unwrap();
        assert!(audit.valid, "{audit:?}");
        assert_eq!(audit.v7_chained_frames, 8);
        assert_eq!(audit.first_lsn, Some(1));
        assert_eq!(audit.last_lsn, Some(8));
        copy_crash_image(&dir, &crash_dir);
    }

    let raw_log = fs::read(crash_dir.join(LOG_NAME)).unwrap();
    let frames = split_raw_frames(&raw_log);
    assert_eq!(frames.len(), 8);
    assert!(frames.iter().all(|f| f[..4] == LOG_MAGIC_CHAINED));

    // 1. Splice out middle frame #3 (every remaining frame still has valid CRC32C + XXH32!):
    let spliced_dir = tmp_dir("chain-spliced");
    copy_crash_image(&crash_dir, &spliced_dir);
    let mut spliced = Vec::new();
    for (idx, f) in frames.iter().enumerate() {
        if idx != 3 {
            spliced.extend_from_slice(f);
        }
    }
    fs::write(spliced_dir.join(LOG_NAME), &spliced).unwrap();
    let audit_spliced = verify_wal_chain(&spliced_dir).unwrap();
    assert!(!audit_spliced.valid);
    assert!(Db::open_with_redundancy(&spliced_dir, cfg.clone()).is_err());

    // 2. Swap frames #2 and #3:
    let swapped_dir = tmp_dir("chain-swapped");
    copy_crash_image(&crash_dir, &swapped_dir);
    let mut swapped_frames = frames.clone();
    swapped_frames.swap(2, 3);
    let swapped_bytes: Vec<u8> = swapped_frames.into_iter().flatten().collect();
    fs::write(swapped_dir.join(LOG_NAME), &swapped_bytes).unwrap();
    let audit_swapped = verify_wal_chain(&swapped_dir).unwrap();
    assert!(!audit_swapped.valid);
    assert!(Db::open_with_redundancy(&swapped_dir, cfg).is_err());

    let _ = fs::remove_dir_all(dir);
    let _ = fs::remove_dir_all(crash_dir);
    let _ = fs::remove_dir_all(spliced_dir);
    let _ = fs::remove_dir_all(swapped_dir);
}

#[test]
fn wal_fec_rs_single_and_dual_frame_wipe_self_heals_without_data_loss() {
    let dir = tmp_dir("fec");
    let cfg = WalRedundancyConfig::local_max().with_stripe_frames(4);
    let crash_base = tmp_dir("fec-crash");

    {
        let mut db = Db::open_with_redundancy(&dir, cfg.clone()).unwrap();
        for i in 0..10 {
            let edge = if i > 0 {
                format!(r#" with edge wikilink -> page "raw://f/{}""#, i - 1)
            } else {
                String::new()
            };
            db.run(&format!(
                r#"insert docs {{ uri: "raw://f/{i}", title: "FEC Doc {i}", layer: "raw", body: "reed solomon payload {i}" }}{edge}"#
            ))
            .unwrap();
        }
        copy_crash_image(&dir, &crash_base);
    }

    let (_, stripes) = read_fec_file(&crash_base)
        .unwrap()
        .expect("log.fec present");
    assert_eq!(stripes.len(), 3); // 10 frames across K=4 => stripes of 4, 4, 2 frames!

    // Case A: Completely destroy frame #1 in stripe #0 (magic + length + payload + CRCs overwritten with 0xFF)
    let single_wipe = tmp_dir("fec-single");
    copy_crash_image(&crash_base, &single_wipe);
    {
        let meta = stripes[0].frames[1];
        let mut log_b = fs::read(single_wipe.join(LOG_NAME)).unwrap();
        for b in &mut log_b[meta.offset as usize..(meta.offset + meta.len as u64) as usize] {
            *b = 0xFF;
        }
        fs::write(single_wipe.join(LOG_NAME), &log_b).unwrap();

        let heal = heal_wal_dir(&single_wipe, &cfg).unwrap();
        assert_eq!(heal.frames_healed_via_fec, 1);
        assert!(verify_wal_chain(&single_wipe).unwrap().valid);

        let mut db = Db::open_with_redundancy(&single_wipe, cfg.clone()).unwrap();
        let cnt = db.run("docs | { uri } | take all").unwrap().rows.len();
        assert_eq!(cnt, 10);
    }

    // Case B: Simultaneously destroy TWO frames (#0 and #3 in stripe #1 -> RAID-6 GF(2^8) dual-erasure!)
    let dual_wipe = tmp_dir("fec-dual");
    copy_crash_image(&crash_base, &dual_wipe);
    {
        let m_a = stripes[1].frames[0];
        let m_b = stripes[1].frames[3];
        let mut log_b = fs::read(dual_wipe.join(LOG_NAME)).unwrap();
        for b in &mut log_b[m_a.offset as usize..(m_a.offset + m_a.len as u64) as usize] {
            *b = 0xAA;
        }
        for b in &mut log_b[m_b.offset as usize..(m_b.offset + m_b.len as u64) as usize] {
            *b = 0x55;
        }
        fs::write(dual_wipe.join(LOG_NAME), &log_b).unwrap();

        // Direct `Db::open_with_redundancy` must heal BOTH wiped frames automatically on open!
        let mut db = Db::open_with_redundancy(&dual_wipe, cfg.clone()).unwrap();
        assert!(db.verify_wal_chain().unwrap().valid);
        let cnt = db.run("docs | { uri } | take all").unwrap().rows.len();
        assert_eq!(cnt, 10);
        let hops = db
            .run(r#"docs | uri == "raw://f/9" | hop wikilink depth=3 | { uri } | take all"#)
            .unwrap()
            .rows
            .len();
        assert_eq!(hops, 3);
    }

    // Case C: Corrupted `log.fec` never breaks a healthy `log`, and regenerates cleanly!
    let bad_fec = tmp_dir("fec-corrupt-sidecar");
    copy_crash_image(&crash_base, &bad_fec);
    {
        fs::write(bad_fec.join(WAL_FEC_NAME), b"LFECcorrupted_garbage_payload").unwrap();
        let heal = heal_wal_dir(&bad_fec, &cfg).unwrap();
        assert!(heal.fec_rebuilt_from_log);
        let mut db = Db::open_with_redundancy(&bad_fec, cfg).unwrap();
        let cnt = db.run("docs | { uri } | take all").unwrap().rows.len();
        assert_eq!(cnt, 10);
    }

    let _ = fs::remove_dir_all(dir);
    let _ = fs::remove_dir_all(crash_base);
    let _ = fs::remove_dir_all(single_wipe);
    let _ = fs::remove_dir_all(dual_wipe);
    let _ = fs::remove_dir_all(bad_fec);
}

#[test]
fn double_head_and_dual_wal_mirror_survive_catastrophic_primary_loss() {
    let primary = tmp_dir("primary");
    let mirror = tmp_dir("mirror");

    {
        let mut db = Db::open_redundant(&primary, &mirror).unwrap();
        db.run("col ledger { id: text, amount: i64 }").unwrap();
        db.run(r#"insert ledger [{ id: "tx1", amount: 100 }, { id: "tx2", amount: 250 }]"#)
            .unwrap();
        db.checkpoint().unwrap();
        db.run(r#"insert ledger { id: "tx3", amount: 500 }"#)
            .unwrap();
        db.run(r#"update ledger[id == "tx1"] cas each { amount: 150 }"#)
            .unwrap();
    }

    // 1. Corrupt `primary/head` -> healed from `primary/head.bak`:
    let head_test = tmp_dir("head-corrupt");
    copy_crash_image(&primary, &head_test);
    fs::write(head_test.join(HEAD_NAME), b"{broken_json!!!").unwrap();
    let (recovered_head, healed, _) = read_head_redundant(&head_test).unwrap();
    assert!(healed);
    assert!(recovered_head.is_some());

    // 2. Catastrophic primary disk failure: wipe `log`, `log.fec`, `snapshot`, and `head` in `primary`!
    let p_crash = tmp_dir("primary-wiped");
    let m_crash = tmp_dir("mirror-intact");
    copy_crash_image(&primary, &p_crash);
    copy_crash_image(&mirror, &m_crash);

    fs::write(p_crash.join(LOG_NAME), b"destroyed_log_bytes").unwrap();
    let _ = fs::remove_file(p_crash.join(WAL_FEC_NAME));
    let _ = fs::remove_file(p_crash.join(SNAPSHOT_NAME));
    fs::write(p_crash.join(HEAD_NAME), b"destroyed_head").unwrap();

    let heal = heal_wal_dir(&p_crash, &WalRedundancyConfig::mirrored(&m_crash)).unwrap();
    assert!(heal.primary_restored_from_mirror);

    let mut db = Db::open_redundant(&p_crash, &m_crash).unwrap();
    let handle = db
        .run("ledger | sort id asc | { id, amount } | take all")
        .unwrap();
    let rows = &handle.rows;
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].get("amount").and_then(|c| c.as_f64()), Some(150.0));
    assert_eq!(rows[1].get("amount").and_then(|c| c.as_f64()), Some(250.0));
    assert_eq!(rows[2].get("amount").and_then(|c| c.as_f64()), Some(500.0));

    let _ = fs::remove_dir_all(primary);
    let _ = fs::remove_dir_all(mirror);
    let _ = fs::remove_dir_all(head_test);
    let _ = fs::remove_dir_all(p_crash);
    let _ = fs::remove_dir_all(m_crash);
}

#[test]
fn fts_v3_bm25f_wand_phrase_proximity_trigram_and_snippet_highlighting() {
    let mut db = Db::empty();
    db.run(
        r#"insert docs [
            { uri: "raw://d/0", title: "Write Ahead Log Architecture", layer: "wiki", body: "sequential durability frames with group commit" },
            { uri: "raw://d/1", title: "General Notes", layer: "raw", body: "write ahead log write ahead log mentioned in body alongside lots of filler padding words one two three four five six seven eight nine ten" },
            { uri: "raw://d/2", title: "Scrambled Order", layer: "raw", body: "the log stays ahead of every write operation during recovery" },
            { uri: "raw://d/3", title: "Slop Window", layer: "raw", body: "write fast checksummed ahead durable log segment" }
        ]"#,
    )
    .unwrap();

    let cfg = Bm25fConfig::default();

    // 1. BM25F field boost (`title = 3.0`) + length normalization puts concise title match #0 first:
    let bm25_hits = db
        .search_bm25f("docs", "write ahead log", &cfg, 10)
        .unwrap();
    assert!(bm25_hits.len() >= 3);
    assert_eq!(
        bm25_hits[0].1.get("uri").and_then(|c| c.text()),
        Some("raw://d/0")
    );

    // 2. Exact positional phrase `"write ahead log"` matches ONLY d/0 and d/1 (rejects d/2 scrambled & d/3 gapped!):
    let phrase_hits = db
        .search_phrase("docs", "write ahead log", None, &cfg, 10)
        .unwrap();
    let phrase_uris: Vec<&str> = phrase_hits
        .iter()
        .filter_map(|(_, r)| r.get("uri").and_then(|c| c.text()))
        .collect();
    assert_eq!(phrase_uris.len(), 2);
    assert!(phrase_uris.contains(&"raw://d/0"));
    assert!(phrase_uris.contains(&"raw://d/1"));

    // Field-scoped phrase `field_filter = Some("title")` matches ONLY d/0!
    let title_phrase = db
        .search_phrase("docs", "write ahead log", Some("title"), &cfg, 10)
        .unwrap();
    assert_eq!(title_phrase.len(), 1);
    assert_eq!(
        title_phrase[0].1.get("uri").and_then(|c| c.text()),
        Some("raw://d/0")
    );

    // 3. Ordered `NEAR/3` proximity captures d/3 (`write [fast checksummed] ahead [durable] log` -> 3 intervening words => slop 3):
    let near_ordered = db
        .search_proximity("docs", "write ahead log", 3, true, None, &cfg, 10)
        .unwrap();
    let near_ord_uris: Vec<&str> = near_ordered
        .iter()
        .filter_map(|(_, r)| r.get("uri").and_then(|c| c.text()))
        .collect();
    assert!(near_ord_uris.contains(&"raw://d/3"));
    assert!(!near_ord_uris.contains(&"raw://d/2")); // d/2 is reversed order!

    // Unordered `NEAR/6` captures d/2 (`log stays ahead of every write`) as well!
    let near_unord = db
        .search_proximity("docs", "write ahead log", 6, false, None, &cfg, 10)
        .unwrap();
    let near_unord_uris: Vec<&str> = near_unord
        .iter()
        .filter_map(|(_, r)| r.get("uri").and_then(|c| c.text()))
        .collect();
    assert!(near_unord_uris.contains(&"raw://d/2"));

    // 4. Trigram substring expansion + O(log V) prefix expansion + DML invalidation:
    {
        let fts = db.store.fts_index("docs").unwrap();
        let eng = fts.engine_v3(db.store.collection("docs"));
        let sub_ids = eng.expand_substring_term_ids("ecksum");
        assert_eq!(sub_ids.len(), 1);
        assert_eq!(
            eng.sorted_terms[sub_ids[0] as usize].as_ref(),
            "checksummed"
        );
    }
    db.run(r#"delete docs[uri == "raw://d/0"] cas each"#)
        .unwrap();
    let after_del = db
        .search_phrase("docs", "write ahead log", None, &cfg, 10)
        .unwrap();
    assert_eq!(after_del.len(), 1);
    assert_eq!(
        after_del[0].1.get("uri").and_then(|c| c.text()),
        Some("raw://d/1")
    );

    // 5. UTF-8 contextual snippet highlighter (Cyrillic + ASCII + prefix):
    let sample = "Введение в систему хранения. Журнал предзаписи WAL обеспечивает fsync надёжность и быстрый реплей транзакций после сбоя питания.";
    let snip = highlight_snippet(sample, "предзаписи wal транз*", 160, "<mark>", "</mark>");
    assert!(snip.contains("<mark>предзаписи</mark>"), "{snip}");
    assert!(snip.contains("<mark>WAL</mark>"), "{snip}");
    assert!(snip.contains("<mark>транзакций</mark>"), "{snip}");
}

#[test]
fn cold_mmap_fts_v3_per_block_crc_failover_and_surgical_self_heal() {
    let dir = tmp_dir("fts-mmap");
    let mut db = Db::open(&dir).unwrap();

    // Insert 420 documents (> 3 WAND blocks of 128 docs)
    let mut batch = String::from("insert docs [");
    for i in 0..420 {
        if i > 0 {
            batch.push(',');
        }
        let special = if i == 17 || i == 290 {
            "write ahead log quorum"
        } else {
            "common corpus token"
        };
        batch.push_str(&format!(
            r#"{{ uri: "raw://m/{i}", title: "Doc {i}", layer: "raw", body: "alpha {special} doc_{i}" }}"#
        ));
    }
    batch.push(']');
    db.run(&batch).unwrap();
    db.spill_fts_to_cold_mmap("docs").unwrap();

    let cfg = Bm25fConfig::default();
    let mem_hits = db
        .search_bm25f_hits("docs", "alpha quorum*", &cfg, 25)
        .unwrap();
    let mmap_seg = db.open_cold_fts_mmap("docs").unwrap();
    let mmap_hits = mmap_seg.search_bm25f_wand("alpha quorum*", 25).unwrap();
    assert_eq!(mem_hits.len(), mmap_hits.len());
    for (a, b) in mem_hits.iter().zip(mmap_hits.iter()) {
        assert_eq!(a.doc_id, b.doc_id);
        assert!((a.score - b.score).abs() < 1e-5);
    }

    let mmap_phrase = mmap_seg.search_phrase("write ahead log", 10).unwrap();
    assert_eq!(mmap_phrase.len(), 2);
    drop(mmap_seg);

    // 1. Corrupt a posting block near the end of `.seg` while `.seg.bak` stays intact:
    let seg_file = fts_seg_path(&dir, "docs");
    let bak_file = fts_seg_bak_path(&dir, "docs");
    let orig_seg = fs::read(&seg_file).unwrap();
    let mut damaged_seg = orig_seg.clone();
    let flip_pos = damaged_seg.len() - 12;
    damaged_seg[flip_pos] ^= 0x7F;
    fs::write(&seg_file, &damaged_seg).unwrap();

    // Live query over `MmapFtsSegment` MUST transparently fail over that damaged block to `.seg.bak`!
    let live_seg = db.open_cold_fts_mmap("docs").unwrap();
    let failover_hits = live_seg.search_bm25f_wand("alpha quorum*", 25).unwrap();
    assert_eq!(failover_hits.len(), mem_hits.len());
    for (a, b) in mem_hits.iter().zip(failover_hits.iter()) {
        assert_eq!(a.doc_id, b.doc_id);
    }
    drop(live_seg);

    // Surgical `scrub_and_heal_fts` repairs the corrupted block in `.seg` from `.seg.bak`!
    let heal_rep = db.scrub_and_heal_fts("docs").unwrap();
    assert!(heal_rep.healthy);
    assert!(heal_rep.blocks_healed_from_bak >= 1);
    assert_eq!(fs::read(&seg_file).unwrap(), orig_seg);

    // 2. Corrupt BOTH `.seg` AND `.seg.bak` -> `scrub_and_heal_fts` hot-rebuilds both from live `Store` rows!
    fs::write(&seg_file, b"LFTSbroken_primary").unwrap();
    fs::write(&bak_file, b"LFTSbroken_backup").unwrap();
    let rebuild_rep = db.scrub_and_heal_fts("docs").unwrap();
    assert!(rebuild_rep.healthy);
    assert!(rebuild_rep.rebuilt_from_rows);
    let healed_seg = db.open_cold_fts_mmap("docs").unwrap();
    assert_eq!(
        healed_seg
            .search_phrase("write ahead log", 10)
            .unwrap()
            .len(),
        2
    );

    drop(healed_seg);
    db.close().unwrap();
    let _ = fs::remove_dir_all(dir);
}
