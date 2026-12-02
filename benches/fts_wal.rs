//! Comparative FTS v3 (`BM25F` + `Block-Max WAND` + Positional Phrase/`NEAR` + Cold `mmap` + Trigrams)
//! & Redundant Self-Healing WAL (`LIN\x07` Hash-Chain + `RS(4, 2)` GF(2^8) Dual-Parity FEC) benchmark suite.
//!
//! Compares Lin FTS v3 (in-memory & zero-copy cold `mmap` `.seg`) head-to-head against
//! SQLite FTS5 (`VIRTUAL TABLE ... USING fts5` with `bm25()`, exact phrases, `NEAR()`, prefixes)
//! and DuckDB on a deterministic 10,000-document corpus, plus microbenchmarks of `LIN\x07`
//! dual-CRC framing and `RS(4, 2)` single/dual-sector mathematical self-healing.

use std::fs;
use std::hint::black_box;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use airbug_bench::{Config, Fixture, Selection, Suite};
use lin::persist::{
    FecStripeRecord, WAL_CHAIN_GENESIS, encode_v7_chained_frame, verify_v7_frame_payload,
};
use lin::{Bm25fConfig, Db, MmapFtsSegment, Prepared, highlight_snippet};

const NUM_DOCS: usize = 10_000;

#[derive(Clone)]
struct CorpusDoc {
    uri: String,
    title: String,
    body: String,
}

fn generate_corpus() -> Vec<CorpusDoc> {
    let topics = [
        "durable storage engine sequential commit",
        "columnar vector execution pipeline batch",
        "graph adjacency traversal csr segment",
        "distributed replica consensus cluster state",
    ];
    let extras = [
        "alpha beta gamma delta",
        "checkpoint compaction snapshot recovery",
        "checksummed envelope integrity verification",
        "memory mapped zero copy page cache",
        "inverted posting list compression block",
    ];

    let mut out = Vec::with_capacity(NUM_DOCS);
    for i in 0..NUM_DOCS {
        let t = topics[i % topics.len()];
        let e = extras[(i * 7 + 3) % extras.len()];
        let special = if i % 250 == 7 {
            // 40 docs (~0.4% selective): exact phrase + rare tokens
            "write ahead log quorum barrier fsync"
        } else if i % 125 == 3 {
            // 80 docs: proximity NEAR/3 (`write durable checksummed log`)
            "write durable checksummed log"
        } else {
            "standard transaction record payload"
        };
        let title = if i % 500 == 7 {
            format!("Write Ahead Log Quorum Spec {i:05}")
        } else {
            format!(
                "System Note {i:05} {}",
                if i % 5 == 0 { "checkpoint" } else { "module" }
            )
        };
        let body = format!(
            "doc_{i:05} discusses {t} with {e} and {special} in partition {}",
            i % 32
        );
        out.push(CorpusDoc {
            uri: format!("lin://fts/{i:05}"),
            title,
            body,
        });
    }
    out
}

struct LinFtsBenchFixture {
    _dir: PathBuf,
    db: Db,
    cfg: Bm25fConfig,
    mmap_seg: MmapFtsSegment,
    legacy_common: Prepared,
}

fn seed_lin_fts(corpus: &[CorpusDoc]) -> LinFtsBenchFixture {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("lin-bench-ftswal-{}-{id}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let mut db = Db::open(&dir).unwrap();
    for chunk in corpus.chunks(500) {
        let mut stmt = String::from("insert docs [");
        for (idx, d) in chunk.iter().enumerate() {
            if idx > 0 {
                stmt.push(',');
            }
            stmt.push_str(&format!(
                r#"{{ uri: "{}", title: "{}", layer: "raw", body: "{}" }}"#,
                d.uri, d.title, d.body
            ));
        }
        stmt.push(']');
        db.run(&stmt).unwrap();
    }

    let cfg = Bm25fConfig::default();
    // Warm the lazy `FtsEngineV3` cache and spill redundant `.seg` + `.seg.bak`:
    let _ = db.search_bm25f_hits("docs", "quorum", &cfg, 10).unwrap();
    db.spill_fts_to_cold_mmap("docs").unwrap();
    let mmap_seg = db.open_cold_fts_mmap("docs").unwrap();
    let legacy_common = db
        .prepare(r#"docs | search lex "durable storage engine" | { uri, title } | take 20"#)
        .unwrap();

    LinFtsBenchFixture {
        _dir: dir,
        db,
        cfg,
        mmap_seg,
        legacy_common,
    }
}

struct SqliteFts5Fixture {
    conn: rusqlite::Connection,
}

fn seed_sqlite_fts5(corpus: &[CorpusDoc]) -> SqliteFts5Fixture {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "
        CREATE TABLE docs (uri TEXT PRIMARY KEY, title TEXT NOT NULL, body TEXT NOT NULL);
        CREATE VIRTUAL TABLE docs_fts USING fts5(uri UNINDEXED, title, body, tokenize = 'unicode61');
        ",
    )
    .unwrap();
    {
        let tx = conn.unchecked_transaction().unwrap();
        {
            let mut ins_doc = tx
                .prepare("INSERT INTO docs (uri, title, body) VALUES (?1, ?2, ?3)")
                .unwrap();
            let mut ins_fts = tx
                .prepare("INSERT INTO docs_fts (uri, title, body) VALUES (?1, ?2, ?3)")
                .unwrap();
            for d in corpus {
                ins_doc
                    .execute(rusqlite::params![d.uri, d.title, d.body])
                    .unwrap();
                ins_fts
                    .execute(rusqlite::params![d.uri, d.title, d.body])
                    .unwrap();
            }
        }
        tx.commit().unwrap();
    }
    SqliteFts5Fixture { conn }
}

struct DuckFtsFixture {
    conn: duckdb::Connection,
}

fn seed_duck_fts(corpus: &[CorpusDoc]) -> DuckFtsFixture {
    let conn = duckdb::Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE docs (uri VARCHAR, title VARCHAR, body VARCHAR);")
        .unwrap();
    {
        let mut app = conn.appender("docs").unwrap();
        for d in corpus {
            app.append_row(duckdb::params![
                d.uri.as_str(),
                d.title.as_str(),
                d.body.as_str()
            ])
            .unwrap();
        }
        app.flush().unwrap();
    }
    DuckFtsFixture { conn }
}

fn build_suite() -> Suite<'static> {
    let mut suite = Suite::new("fts_wal");
    let corpus = Arc::new(generate_corpus());

    // Sanity parity verification outside measurement timer:
    {
        let lin_f = seed_lin_fts(&corpus);
        let sql_f = seed_sqlite_fts5(&corpus);
        let phrase_lin = lin_f
            .db
            .search_phrase("docs", "write ahead log", None, &lin_f.cfg, 100)
            .unwrap();
        let phrase_mmap = lin_f
            .mmap_seg
            .search_phrase("write ahead log", 100)
            .unwrap();
        let mut st = sql_f
            .conn
            .prepare("SELECT uri FROM docs_fts WHERE docs_fts MATCH '\"write ahead log\"'")
            .unwrap();
        let sql_cnt = st.query_map([], |r| r.get::<_, String>(0)).unwrap().count();
        assert_eq!(phrase_lin.len(), 40);
        assert_eq!(phrase_mmap.len(), 40);
        assert_eq!(sql_cnt, 40);
    }

    let c1 = Arc::clone(&corpus);
    let lin_fix = Fixture::new(move || seed_lin_fts(&c1));

    let c2 = Arc::clone(&corpus);
    let sql_fix = Fixture::new(move || seed_sqlite_fts5(&c2));

    let c3 = Arc::clone(&corpus);
    let duck_fix = Fixture::new(move || seed_duck_fts(&c3));

    // ------------------------------------------------------------------------
    // 1. Selective Multi-Term BM25F Top-20 (`"quorum barrier"`, 40 hits in 10k)
    // ------------------------------------------------------------------------
    suite
        .bench_fixture("bm25f_selective/lin_fts_v3_wand", lin_fix.clone(), |s| {
            black_box(
                s.db.search_bm25f_hits("docs", "quorum barrier", &s.cfg, 20)
                    .unwrap()
                    .len(),
            )
        })
        .tag("fts")
        .tag("lin");

    suite
        .bench_fixture("bm25f_selective/lin_cold_mmap", lin_fix.clone(), |s| {
            black_box(
                s.mmap_seg
                    .search_bm25f_wand("quorum barrier", 20)
                    .unwrap()
                    .len(),
            )
        })
        .tag("fts")
        .tag("cold")
        .tag("lin");

    suite
        .bench_fixture("bm25f_selective/sqlite_fts5", sql_fix.clone(), |s| {
            let mut st = s
                .conn
                .prepare_cached(
                    "SELECT uri, bm25(docs_fts, 0.0, 3.0, 1.0) AS r
                     FROM docs_fts WHERE docs_fts MATCH 'quorum OR barrier'
                     ORDER BY r LIMIT 20",
                )
                .unwrap();
            let n = st
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?)))
                .unwrap()
                .map(Result::unwrap)
                .count();
            black_box(n)
        })
        .tag("fts")
        .tag("sqlite");

    // ------------------------------------------------------------------------
    // 2. Common Multi-Term BM25F Top-20 (`"durable storage engine"`, ~2.5k+ hits)
    // ------------------------------------------------------------------------
    suite
        .bench_fixture("bm25f_common/lin_fts_v3_wand", lin_fix.clone(), |s| {
            black_box(
                s.db.search_bm25f_hits("docs", "durable storage engine", &s.cfg, 20)
                    .unwrap()
                    .len(),
            )
        })
        .tag("fts")
        .tag("lin");

    suite
        .bench_fixture("bm25f_common/lin_cold_mmap", lin_fix.clone(), |s| {
            black_box(
                s.mmap_seg
                    .search_bm25f_wand("durable storage engine", 20)
                    .unwrap()
                    .len(),
            )
        })
        .tag("fts")
        .tag("cold")
        .tag("lin");

    suite
        .bench_fixture("bm25f_common/lin_legacy_row_scan", lin_fix.clone(), |s| {
            black_box(s.legacy_common.run(&mut s.db).unwrap().rows.len())
        })
        .tag("fts")
        .tag("lin");

    suite
        .bench_fixture("bm25f_common/sqlite_fts5", sql_fix.clone(), |s| {
            let mut st = s
                .conn
                .prepare_cached(
                    "SELECT uri, bm25(docs_fts, 0.0, 3.0, 1.0) AS r
                     FROM docs_fts WHERE docs_fts MATCH 'durable OR storage OR engine'
                     ORDER BY r LIMIT 20",
                )
                .unwrap();
            let n = st
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?)))
                .unwrap()
                .map(Result::unwrap)
                .count();
            black_box(n)
        })
        .tag("fts")
        .tag("sqlite");

    // ------------------------------------------------------------------------
    // 3. Exact Positional Phrase (`"write ahead log"`, top-20)
    // ------------------------------------------------------------------------
    suite
        .bench_fixture("phrase_exact/lin_fts_v3", lin_fix.clone(), |s| {
            black_box(
                s.db.search_phrase("docs", "write ahead log", None, &s.cfg, 20)
                    .unwrap()
                    .len(),
            )
        })
        .tag("fts")
        .tag("phrase")
        .tag("lin");

    suite
        .bench_fixture("phrase_exact/lin_cold_mmap", lin_fix.clone(), |s| {
            black_box(
                s.mmap_seg
                    .search_phrase("write ahead log", 20)
                    .unwrap()
                    .len(),
            )
        })
        .tag("fts")
        .tag("phrase")
        .tag("cold")
        .tag("lin");

    suite
        .bench_fixture("phrase_exact/sqlite_fts5", sql_fix.clone(), |s| {
            let mut st = s
                .conn
                .prepare_cached(
                    "SELECT uri, title FROM docs_fts
                     WHERE docs_fts MATCH '\"write ahead log\"'
                     ORDER BY bm25(docs_fts, 0.0, 3.0, 1.0) LIMIT 20",
                )
                .unwrap();
            let n = st
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .unwrap()
                .map(Result::unwrap)
                .count();
            black_box(n)
        })
        .tag("fts")
        .tag("phrase")
        .tag("sqlite");

    suite
        .bench_fixture("phrase_exact/duckdb_scan", duck_fix.clone(), |s| {
            let mut st = s
                .conn
                .prepare(
                    "SELECT uri, title FROM docs
                     WHERE contains(lower(body), 'write ahead log') OR contains(lower(title), 'write ahead log')
                     LIMIT 20",
                )
                .unwrap();
            let n = st
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .unwrap()
                .map(Result::unwrap)
                .count();
            black_box(n)
        })
        .tag("fts")
        .tag("phrase")
        .tag("duckdb");

    // ------------------------------------------------------------------------
    // 4. Positional Proximity (`NEAR/3`: `"write ... log"` within 3 tokens)
    // ------------------------------------------------------------------------
    suite
        .bench_fixture("proximity_near3/lin_fts_v3", lin_fix.clone(), |s| {
            black_box(
                s.db.search_proximity("docs", "write log", 3, false, None, &s.cfg, 20)
                    .unwrap()
                    .len(),
            )
        })
        .tag("fts")
        .tag("proximity")
        .tag("lin");

    suite
        .bench_fixture("proximity_near3/sqlite_fts5", sql_fix.clone(), |s| {
            let mut st = s
                .conn
                .prepare_cached(
                    "SELECT uri, title FROM docs_fts
                     WHERE docs_fts MATCH 'NEAR(write log, 3)'
                     ORDER BY bm25(docs_fts, 0.0, 3.0, 1.0) LIMIT 20",
                )
                .unwrap();
            let n = st
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .unwrap()
                .map(Result::unwrap)
                .count();
            black_box(n)
        })
        .tag("fts")
        .tag("proximity")
        .tag("sqlite");

    // ------------------------------------------------------------------------
    // 5. Prefix `O(log V)` + Trigram Substring + UTF-8 Snippet Highlighting
    // ------------------------------------------------------------------------
    suite
        .bench_fixture("prefix_bm25f/lin_fts_v3", lin_fix.clone(), |s| {
            black_box(
                s.db.search_bm25f_hits("docs", "checkp*", &s.cfg, 20)
                    .unwrap()
                    .len(),
            )
        })
        .tag("fts")
        .tag("lin");

    suite
        .bench_fixture("prefix_bm25f/sqlite_fts5", sql_fix.clone(), |s| {
            let mut st = s
                .conn
                .prepare_cached(
                    "SELECT uri FROM docs_fts WHERE docs_fts MATCH 'checkp*' ORDER BY rank LIMIT 20",
                )
                .unwrap();
            let n = st
                .query_map([], |r| r.get::<_, String>(0))
                .unwrap()
                .map(Result::unwrap)
                .count();
            black_box(n)
        })
        .tag("fts")
        .tag("sqlite");

    suite
        .bench_fixture("trigram_vocab_lookup/lin_fts_v3", lin_fix.clone(), |s| {
            let fts = s.db.store.fts_index("docs").unwrap();
            let eng = fts.engine_v3(s.db.store.collection("docs"));
            black_box(eng.expand_substring_term_ids("ecksum").len())
        })
        .tag("fts")
        .tag("lin");

    suite
        .bench("snippet_highlight_utf8/lin", || {
            let text = "Distributed storage engine checkpoint: write ahead log quorum barrier fsync ensures zero data loss across redundant segments.";
            black_box(highlight_snippet(
                black_box(text),
                black_box("write quorum fsync"),
                96,
                "<mark>",
                "</mark>",
            ))
        })
        .tag("fts")
        .tag("lin");

    // ------------------------------------------------------------------------
    // 6. Redundant Self-Healing WAL Primitives (`LIN\x07` + `RS(4, 2)` GF(2^8) FEC)
    // ------------------------------------------------------------------------
    let payload_4kb: Vec<u8> = (0..4096).map(|i| ((i * 131 + 17) & 0xFF) as u8).collect();
    let (v7_frame_4kb, _) = encode_v7_chained_frame(2, 1, WAL_CHAIN_GENESIS, &payload_4kb).unwrap();

    let p_enc = payload_4kb.clone();
    suite
        .bench("wal_v7_encode_4kb/lin", move || {
            black_box(encode_v7_chained_frame(2, 1, WAL_CHAIN_GENESIS, black_box(&p_enc)).unwrap())
        })
        .tag("wal")
        .tag("lin");

    let f_ver = v7_frame_4kb.clone();
    suite
        .bench("wal_v7_verify_dual_crc_4kb/lin", move || {
            black_box(verify_v7_frame_payload(black_box(&f_ver[8..])).unwrap().lsn)
        })
        .tag("wal")
        .tag("lin");

    // Prepare a 4-frame stripe (`4 * ~4 KiB` = `16 KiB` WAL stripe) for FEC build & self-heal:
    let mut stripe_log_bytes = Vec::new();
    let mut stripe_offsets = Vec::new();
    let mut prev_crc = WAL_CHAIN_GENESIS;
    for slot in 0..4u64 {
        let p: Vec<u8> = (0..4096)
            .map(|i| (((i + slot as usize * 37) * 73 + 11) & 0xFF) as u8)
            .collect();
        let (frm, next) = encode_v7_chained_frame(2, slot + 1, prev_crc, &p).unwrap();
        prev_crc = next;
        let off = stripe_log_bytes.len() as u64;
        stripe_offsets.push((off, frm.len()));
        stripe_log_bytes.extend_from_slice(&frm);
    }
    let clean_stripe = {
        let refs: Vec<(u64, &[u8])> = stripe_offsets
            .iter()
            .map(|&(o, l)| (o, &stripe_log_bytes[o as usize..o as usize + l]))
            .collect();
        FecStripeRecord::build(0, 4, &refs)
    };

    let build_bytes = stripe_log_bytes.clone();
    let build_offs = stripe_offsets.clone();
    suite
        .bench("wal_fec_rs4_2_build_16kb/lin", move || {
            let refs: Vec<(u64, &[u8])> = build_offs
                .iter()
                .map(|&(o, l)| (o, &build_bytes[o as usize..o as usize + l]))
                .collect();
            black_box(FecStripeRecord::build(0, 4, black_box(&refs)).max_len)
        })
        .tag("wal")
        .tag("fec")
        .tag("lin");

    let heal1_base = stripe_log_bytes.clone();
    let heal1_stripe = clean_stripe.clone();
    let wipe1_range = (
        stripe_offsets[1].0 as usize,
        stripe_offsets[1].0 as usize + stripe_offsets[1].1,
    );
    suite
        .bench("wal_fec_heal_1sector_4kb_xor/lin", move || {
            let mut work = heal1_base.clone();
            work[wipe1_range.0..wipe1_range.1].fill(0xFF);
            black_box(heal1_stripe.heal_stripe_in_place(&mut work).unwrap())
        })
        .tag("wal")
        .tag("fec")
        .tag("lin");

    let heal2_base = stripe_log_bytes;
    let heal2_stripe = clean_stripe;
    let wipe2_a = (
        stripe_offsets[0].0 as usize,
        stripe_offsets[0].0 as usize + stripe_offsets[0].1,
    );
    let wipe2_b = (
        stripe_offsets[3].0 as usize,
        stripe_offsets[3].0 as usize + stripe_offsets[3].1,
    );
    suite
        .bench("wal_fec_heal_2sectors_8kb_gf256/lin", move || {
            let mut work = heal2_base.clone();
            work[wipe2_a.0..wipe2_a.1].fill(0xAA);
            work[wipe2_b.0..wipe2_b.1].fill(0x55);
            black_box(heal2_stripe.heal_stripe_in_place(&mut work).unwrap())
        })
        .tag("wal")
        .tag("fec")
        .tag("lin");

    suite
}

fn main() -> airbug_bench::Result<()> {
    let mut suite = build_suite();
    let mut config = Config::default();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut selection = Selection::default();
    let mut list = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--bench" => {}
            "--profile" => {
                i += 1;
                config = Config::profile(
                    args.get(i)
                        .ok_or_else(|| airbug_bench::error("--profile requires value"))?,
                )?;
            }
            "--list" => list = true,
            "--filter" => {
                i += 1;
                selection.pattern = args
                    .get(i)
                    .ok_or_else(|| airbug_bench::error("--filter requires value"))?
                    .clone();
            }
            "--tag" => {
                i += 1;
                selection.tags.push(
                    args.get(i)
                        .ok_or_else(|| airbug_bench::error("--tag requires value"))?
                        .clone(),
                );
            }
            "--samples" => {
                i += 1;
                config.samples = args
                    .get(i)
                    .ok_or_else(|| airbug_bench::error("--samples requires value"))?
                    .parse()?;
            }
            "--sample-ms" => {
                i += 1;
                config.sample_time = Duration::from_millis(
                    args.get(i)
                        .ok_or_else(|| airbug_bench::error("--sample-ms requires value"))?
                        .parse()?,
                );
            }
            "--warmup-ms" => {
                i += 1;
                config.warmup = Duration::from_millis(
                    args.get(i)
                        .ok_or_else(|| airbug_bench::error("--warmup-ms requires value"))?
                        .parse()?,
                );
            }
            other => return Err(airbug_bench::error(format!("unknown argument {other}"))),
        }
        i += 1;
    }
    suite.config(config);
    selection.validate()?;
    if list {
        for id in suite.list_selected(&selection) {
            println!("{id}");
        }
        return Ok(());
    }
    let run = suite.run_selected(&selection)?;
    println!("{}", airbug_bench::report::markdown(&run)?);
    Ok(())
}
